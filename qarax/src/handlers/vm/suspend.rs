//! Suspending a VM to its host's disk, and waking it.
//!
//! A suspended VM (`SUSPENDED`) is its node's snapshot of it, on its host's
//! disk: it holds none of the host's memory or vCPUs (`hosts` doesn't count
//! it). Its idle timeout suspends it ([`suspend_idle`]), as does a request
//! ([`suspend`]). A call to its guest, a keepalive or a resume wakes it on
//! its host, where it left off, its clock set and its random generator
//! reseeded as a fork's are ([`awake`]). It is `PENDING` while it is
//! suspended or woken, and only the one who moved it there moves it on.

use std::time::Duration;

use axum::{Extension, extract::Path};
use http::StatusCode;
use tokio::time::{Instant, sleep};
use tracing::{error, info, instrument};
use uuid::Uuid;

use crate::{
    App,
    errors::Error,
    grpc_client::NodeClient,
    handlers::{
        ApiResponse, Result,
        audit::{AuditEvent, AuditEventExt},
    },
    model::{
        audit_log::{AuditAction, AuditResourceType},
        hosts::{self, Charge, Host, SchedulingRequest},
        vms::{self, Vm, VmOp, VmStatus},
    },
    network_policy,
};

/// How long a call to a `PENDING` VM waits for it to settle.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(60);

/// How often a call waiting for a `PENDING` VM looks at it again.
const SETTLE_POLL: Duration = Duration::from_millis(100);

/// Suspend a VM
///
/// Saves the running VM to its host's disk, its memory included, and stops it
/// there: it holds none of the host's memory or vCPUs until it is woken. A
/// call to its guest (its processes and files), a keepalive or a resume wakes
/// it on that host where it left off, with its clock set and its random
/// generator reseeded. A VM with an idle timeout is suspended once it has been
/// idle that long. Only VMs with the guest agent are suspended, and their
/// node refuses those it can't fork.
#[utoipa::path(
    post,
    path = "/v1/vms/{vm_id}/suspend",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier")
    ),
    responses(
        (status = 204, description = "The VM is suspended"),
        (status = 404, description = "VM not found"),
        (status = 422, description = "The VM isn't running, or can't be suspended"),
        (status = 500, description = "Internal server error"),
        (status = 502, description = "Its node failed to suspend it, and it runs on")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn suspend(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
) -> Result<axum::response::Response> {
    let vm = vms::get(env.pool(), vm_id).await?;
    if !vm.guest_agent {
        return Err(Error::UnprocessableEntity(
            "a VM without the guest agent can't be suspended: the agent sets its clock once \
             it is woken"
                .into(),
        ));
    }
    vms::apply(env.pool(), vm_id, VmOp::Suspend).await?;
    suspend_claimed(&env, &vm).await?;

    Ok(ApiResponse {
        data: (),
        code: StatusCode::NO_CONTENT,
    }
    .with_audit_event(AuditEvent {
        action: AuditAction::Suspend,
        resource_type: AuditResourceType::Vm,
        resource_id: vm_id,
        resource_name: Some(vm.name),
        metadata: None,
    }))
}

/// Suspend VM `vm_id` if it is still running and idle past its timeout: a
/// call to its guest may have come in since the idle reaper listed it.
pub(crate) async fn suspend_idle(env: &App, vm_id: Uuid) -> Result<()> {
    if !vms::claim_idle(env.pool(), vm_id).await? {
        return Ok(());
    }
    info!(vm_id = %vm_id, "Suspending idle VM");
    let vm = vms::get(env.pool(), vm_id).await?;
    suspend_claimed(env, &vm).await
}

/// Have the node of `vm`, which the caller moved from `RUNNING` to
/// `PENDING`, suspend it, and move it on to `SUSPENDED`. If its node
/// doesn't, the VM runs on: `RUNNING` again, its idle timeout counting from
/// now, so that the idle reaper doesn't try again at once.
async fn suspend_claimed(env: &App, vm: &Vm) -> Result<()> {
    let suspended = async {
        let host_id = vm
            .host_id
            .ok_or_else(|| Error::Conflict(format!("VM {} has no host", vm.id)))?;
        let host = hosts::require_by_id(env.pool(), host_id).await?;
        NodeClient::new(&host.address, host.port as u16)
            .suspend_vm(vm.id)
            .await
            .map_err(|e| node_error(vm.id, "suspend", e))
    }
    .await;
    if suspended.is_err() {
        runs_on(env, vm.id).await?;
        return suspended;
    }
    vms::transition(env.pool(), vm.id, &[VmStatus::Pending], VmStatus::Suspended).await?;
    Ok(())
}

/// Move `vm_id`, `PENDING` for its node to suspend or wake it, on to
/// `RUNNING`, its idle timeout counting from now.
pub(super) async fn runs_on(env: &App, vm_id: Uuid) -> Result<()> {
    vms::touch_activity(env.pool(), vm_id).await?;
    vms::transition(env.pool(), vm_id, &[VmStatus::Pending], VmStatus::Running).await?;
    Ok(())
}

/// `vm`, running, its activity touched: woken first if it is suspended, and
/// waited for while it is `PENDING` (being suspended, woken or started), for
/// up to [`SETTLE_TIMEOUT`].
pub(crate) async fn awake(env: &App, mut vm: Vm) -> Result<Vm> {
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        match vm.status {
            VmStatus::Running => {
                if vms::touch_if_running(env.pool(), vm.id).await? {
                    return Ok(vm);
                }
            }
            VmStatus::Suspended => wake(env, &vm).await?,
            VmStatus::Pending if Instant::now() < deadline => sleep(SETTLE_POLL).await,
            VmStatus::Pending => {
                return Err(Error::ServiceUnavailable(format!(
                    "VM {} is still pending",
                    vm.id
                )));
            }
            VmStatus::Unknown
            | VmStatus::Created
            | VmStatus::Paused
            | VmStatus::Shutdown
            | VmStatus::Migrating
            | VmStatus::Committing => {
                return Err(Error::Conflict(format!("VM {} is not running", vm.id)));
            }
        }
        vm = vms::get(env.pool(), vm.id).await?;
    }
}

/// Wake `vm`, `SUSPENDED` when the caller read it, on its host if that is up
/// and has room for it, and move it on to `RUNNING`, its idle timeout
/// counting from now. `Ok` too when another caller moved it on first: then it
/// is theirs to wake. If its node fails to wake it, it stays `SUSPENDED`.
async fn wake(env: &App, vm: &Vm) -> Result<()> {
    let host_id = vm
        .host_id
        .ok_or_else(|| Error::Conflict(format!("VM {} has no host", vm.id)))?;
    let charge = if vms::charged_by_use(env.pool(), vm.id).await? {
        Charge::ByUse
    } else {
        Charge::Reserved
    };
    let mut tx = env.pool().begin().await?;
    let host = hosts::pick_host_tx(
        &mut tx,
        &SchedulingRequest {
            memory_bytes: vm.memory_size,
            vcpus: vm.boot_vcpus,
            charge,
            disk_bytes: 0,
            architecture: None,
            storage_pool_id: None,
            required_network_ids: vec![],
            boots_image: false,
            gpu: None,
            placement_policy: None,
            excluded_host_ids: vec![],
            required_host_id: Some(host_id),
        },
        env.scheduling(),
    )
    .await?
    .ok_or_else(|| {
        Error::ServiceUnavailable(format!(
            "the host of VM {} is not up or has no room to wake it",
            vm.id
        ))
    })?;
    let Some(previous) =
        vms::transition_tx(&mut tx, vm.id, &[VmStatus::Suspended], VmStatus::Pending).await?
    else {
        return Ok(());
    };
    tx.commit().await?;
    vms::announce_transition(env.pool(), vm.id, previous, VmStatus::Pending).await;
    wake_claimed(env, vm, &host).await
}

/// Have `host`, the host of `vm`, which is `PENDING` and suspended there,
/// wake it, and move it on to `RUNNING`. If its node fails to, it is
/// `SUSPENDED`.
pub(super) async fn wake_claimed(env: &App, vm: &Vm, host: &Host) -> Result<()> {
    info!(vm_id = %vm.id, host_id = %host.id, "Waking VM");

    let woken = async {
        let policy = network_policy::policy_for_vm(env, vm.id, host.id).await?;
        NodeClient::new(&host.address, host.port as u16)
            .wake_vm(vm.id, &vm.hypervisor, policy)
            .await
            .map_err(|e| node_error(vm.id, "wake", e))
    }
    .await;
    if woken.is_err() {
        vms::transition(env.pool(), vm.id, &[VmStatus::Pending], VmStatus::Suspended).await?;
        return woken;
    }
    runs_on(env, vm.id).await
}

/// A node's refusal (a 422, [`crate::grpc_client`]'s), or its failure.
pub(super) fn node_error(vm_id: Uuid, what: &str, e: anyhow::Error) -> Error {
    match e.downcast::<Error>() {
        Ok(err) => err,
        Err(err) => {
            error!(vm_id = %vm_id, error = %err, "Failed to {what} VM");
            Error::BadGateway(format!("its node failed to {what} VM {vm_id}: {err}"))
        }
    }
}
