//! Suspending a VM to its host's disk, and waking it.
//!
//! A suspended VM (`SUSPENDED`) is its node's snapshot of it, on its host's
//! disk: it holds none of the host's memory or vCPUs (`hosts` doesn't count
//! it). Its idle timeout suspends it ([`suspend_idle`]), as does a request
//! ([`suspend`]). A call to its guest, a keepalive or a resume wakes it on
//! its host, or on another if that is down or full and there is a copy of the
//! VM ([`crate::suspended_copies`]), where it left off, its clock set and its
//! random generator reseeded as a fork's are ([`awake`]). It is `PENDING` while it is
//! suspended or woken, and only the one who moved it there moves it on.

use std::time::Duration;

use axum::{Extension, extract::Path};
use http::StatusCode;
use tokio::time::{Instant, sleep, timeout};
use tracing::{Instrument, error, info, instrument, warn};
use uuid::Uuid;

use crate::{
    App,
    errors::Error,
    grpc_client::{NodeClient, node::return_suspended_vm_response::Outcome},
    ha_monitor::{pick_host_with_pools_tx, shared_disk_pool_ids},
    handlers::{
        ApiResponse, Result,
        audit::{AuditEvent, AuditEventExt},
        host::handler::evacuation_scheduling_request,
        vm::handler::net_configs_on_host,
    },
    model::{
        audit_log::{AuditAction, AuditResourceType},
        hosts::{self, Charge, Host, HostStatus, SchedulingRequest},
        network_interfaces,
        storage_objects::{self, PgTransaction, StorageObject},
        suspended_copies,
        vms::{self, Vm, VmOp, VmStatus},
    },
    network_policy,
};

/// How long a call to a `PENDING` VM waits for it to settle.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(60);

/// How often a call waiting for a `PENDING` VM looks at it again.
const SETTLE_POLL: Duration = Duration::from_millis(100);

/// How long a suspended VM's host has to answer before another wakes the VM.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(2);

/// Suspend a VM
///
/// Saves the running VM to its host's disk, its memory included, and stops it
/// there: it holds none of the host's memory or vCPUs until it is woken. A
/// call to its guest (its processes and files), a keepalive or a resume wakes
/// it on that host where it left off, with its clock set and its random
/// generator reseeded. If that host is down or full then, another wakes it,
/// provided the control plane has a pool for copies of suspended VMs
/// (`suspend.copy_pool`) and the VM's disks are on shared storage. A VM with an idle timeout is suspended once it has been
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
            VmStatus::Suspended => {
                // On a task of its own: a caller that hangs up would leave the
                // VM halfway, `PENDING` for good.
                let (env, vm) = (env.clone(), vm.clone());
                tokio::spawn(async move { wake(&env, &vm).await }.in_current_span())
                    .await
                    .map_err(|e| {
                        error!(error = %e, "Waking a VM panicked");
                        Error::InternalServerError
                    })??
            }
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

/// Wake `vm`, `SUSPENDED` when the caller read it, and move it on to
/// `RUNNING`, its idle timeout counting from now: on its host if that is up
/// and has room for it, or else, if there is a copy of it in a storage pool
/// ([`crate::suspended_copies`]), on another. `Ok` too when another caller
/// moved it on first: then it is theirs to wake. If it doesn't wake, it stays
/// `SUSPENDED`.
async fn wake(env: &App, vm: &Vm) -> Result<()> {
    let host_id = vm
        .host_id
        .ok_or_else(|| Error::Conflict(format!("VM {} has no host", vm.id)))?;
    let home = hosts::require_by_id(env.pool(), host_id).await?;
    let Some(copy) = suspended_copies::ready(env.pool(), vm.id).await? else {
        if wake_at_home(env, vm, &home).await? {
            return Ok(());
        }
        return Err(Error::ServiceUnavailable(format!(
            "the host of VM {} is not up or has no room to wake it",
            vm.id
        )));
    };
    // Its copy goes once its host is asked to wake it, which may then run it
    // whatever the answer. So a host that is gone, but not marked down yet,
    // isn't asked.
    let home_answers = answers(&home).await;
    if home_answers && wake_at_home(env, vm, &home).await? {
        return Ok(());
    }
    wake_elsewhere(env, vm, &home, home_answers, &copy).await
}

/// Whether `host` is up and answers.
async fn answers(host: &Host) -> bool {
    let client = NodeClient::new(&host.address, host.port as u16);
    host.status == HostStatus::Up
        && timeout(ANSWER_TIMEOUT, client.get_node_info())
            .await
            .is_ok_and(|info| info.is_ok())
}

/// [`wake`] `vm` on `home`, its host. `false` if that isn't up or has no room
/// for it.
async fn wake_at_home(env: &App, vm: &Vm, home: &Host) -> Result<bool> {
    let charge = if vms::charged_by_use(env.pool(), vm.id).await? {
        Charge::ByUse
    } else {
        Charge::Reserved
    };
    let mut tx = env.pool().begin().await?;
    let Some(host) = hosts::pick_host_tx(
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
            required_host_id: Some(home.id),
        },
        env.scheduling(),
    )
    .await?
    else {
        return Ok(false);
    };
    if claim_to_wake(env, tx, vm.id).await? {
        wake_claimed(env, vm, &host).await?;
    }
    Ok(true)
}

/// Commit `tx` with `vm_id` moved from `SUSPENDED` to `PENDING`. `false`,
/// with nothing of `tx` done, if another caller moved it on first.
async fn claim_to_wake(env: &App, mut tx: PgTransaction<'_>, vm_id: Uuid) -> Result<bool> {
    let claimed =
        vms::transition_tx(&mut tx, vm_id, &[VmStatus::Suspended], VmStatus::Pending).await?;
    let Some(previous) = claimed else {
        return Ok(false);
    };
    tx.commit().await?;
    vms::announce_transition(env.pool(), vm_id, previous, VmStatus::Pending).await;
    Ok(true)
}

/// Have `host`, the host of `vm`, which is `PENDING` and suspended there,
/// wake it, and move it on to `RUNNING`. If its node fails to, it is
/// `SUSPENDED`.
pub(super) async fn wake_claimed(env: &App, vm: &Vm, host: &Host) -> Result<()> {
    if let Err(e) = wake_on(env, vm, host).await {
        vms::transition(env.pool(), vm.id, &[VmStatus::Pending], VmStatus::Suspended).await?;
        return Err(e);
    }
    runs_on(env, vm.id).await
}

/// Have `host`, which has `vm` suspended, wake it.
async fn wake_on(env: &App, vm: &Vm, host: &Host) -> Result<()> {
    info!(vm_id = %vm.id, host_id = %host.id, "Waking VM");
    let policy = network_policy::policy_for_vm(env, vm.id, host.id).await?;
    NodeClient::new(&host.address, host.port as u16)
        .wake_vm(vm.id, &vm.hypervisor, policy)
        .await
        .map_err(|e| node_error(vm.id, "wake", e))
}

/// [`wake`] `vm` from `copy` on a host other than `home`, its own, which then
/// removes what it has of it, at once if it `home_answers`. The VM runs
/// nowhere until then, so `home` needn't be fenced.
async fn wake_elsewhere(
    env: &App,
    vm: &Vm,
    home: &Host,
    home_answers: bool,
    copy: &StorageObject,
) -> Result<()> {
    let dir =
        storage_objects::get_path_from_config(&copy.config).ok_or(Error::InternalServerError)?;
    let mut pool_ids = shared_disk_pool_ids(env, vm).await?;
    pool_ids.push(copy.storage_pool_id);
    let mut request = evacuation_scheduling_request(env, vm, home.id, None).await?;
    let mut tx = env.pool().begin().await?;
    let target = loop {
        let candidate =
            pick_host_with_pools_tx(&mut tx, env.scheduling(), request.clone(), &pool_ids)
                .await?
                .ok_or_else(|| {
                    Error::ServiceUnavailable(format!(
                        "neither the host of VM {} nor another that has its storage and networks \
                         is up and has room to wake it",
                        vm.id
                    ))
                })?;
        if answers(&candidate).await {
            break candidate;
        }
        request.excluded_host_ids.push(candidate.id);
    };
    // The VM's row before its copy's, as whoever changes its status locks them.
    vms::update_host_id(tx.as_mut(), vm.id, target.id).await?;
    if !suspended_copies::use_tx(&mut tx, copy.id).await? {
        return Ok(());
    }
    if !claim_to_wake(env, tx, vm.id).await? {
        return Ok(());
    }

    info!(vm_id = %vm.id, from = %home.id, to = %target.id, "Moving suspended VM");
    if let Err(e) = take(env, vm, &target, &dir).await {
        // It isn't there, or nobody woke it.
        back_home(env, vm.id, home, copy.id).await?;
        return Err(e);
    }
    let woken = wake_on(env, vm, &target).await;
    let outcome = match woken {
        Ok(()) => Outcome::Ran,
        // Only the target can tell whether the VM ran, and so whether its
        // copy still goes with its disks.
        Err(_) => NodeClient::new(&target.address, target.port as u16)
            .return_suspended_vm(vm.id, &vm.hypervisor)
            .await
            .unwrap_or_else(|e| {
                warn!(vm_id = %vm.id, host_id = %target.id, error = %format!("{e:#}"),
                    "Failed to find out whether the VM runs");
                Outcome::Ran
            }),
    };
    match outcome {
        Outcome::Returned => back_home(env, vm.id, home, copy.id).await?,
        Outcome::Suspended => {
            leave(env, vm.id, home, home_answers).await?;
            vms::transition(env.pool(), vm.id, &[VmStatus::Pending], VmStatus::Suspended).await?;
        }
        // If it no longer does, the VM monitor finds out.
        Outcome::Ran => {
            leave(env, vm.id, home, home_answers).await?;
            runs_on(env, vm.id).await?;
        }
    }
    woken
}

/// Have `target` take `vm`, suspended, from its copy in `dir`.
async fn take(env: &App, vm: &Vm, target: &Host, dir: &str) -> Result<()> {
    let nics = network_interfaces::list_by_vm(env.pool(), vm.id).await?;
    let (networks, _) = net_configs_on_host(env, &nics, Some(target.id)).await?;
    NodeClient::new(&target.address, target.port as u16)
        .take_suspended_vm(vm.id, &vm.hypervisor, dir, networks)
        .await
        .map_err(|e| node_error(vm.id, "take", e))
}

/// Make `vm_id`, `PENDING` for another host to wake it from copy `copy_id`,
/// `SUSPENDED` on `home` again, as it was: it never ran.
async fn back_home(env: &App, vm_id: Uuid, home: &Host, copy_id: Uuid) -> Result<()> {
    let mut tx = env.pool().begin().await?;
    vms::update_host_id(tx.as_mut(), vm_id, home.id).await?;
    suspended_copies::unuse_tx(&mut tx, copy_id).await?;
    vms::transition_tx(&mut tx, vm_id, &[VmStatus::Pending], VmStatus::Suspended).await?;
    tx.commit().await?;
    vms::announce_transition(env.pool(), vm_id, VmStatus::Pending, VmStatus::Suspended).await;
    Ok(())
}

/// Have `home`, which another host took the suspended `vm_id` from, remove
/// what it has of it: now, if it `answers`, or else once it is back
/// ([`crate::ha_monitor`]).
async fn leave(env: &App, vm_id: Uuid, home: &Host, answers: bool) -> Result<()> {
    let removed = answers
        && match NodeClient::new(&home.address, home.port as u16)
            .delete_vm(vm_id)
            .await
        {
            Ok(()) => true,
            Err(e) if matches!(e.downcast_ref(), Some(Error::NotFound)) => true,
            Err(e) => {
                warn!(vm_id = %vm_id, host_id = %home.id, error = %format!("{e:#}"),
                    "Failed to remove the suspended VM from the host it left");
                false
            }
        };
    // Also when it is removed: the VM may be back on a host it left before,
    // which would remove it.
    let mut config = vms::get(env.pool(), vm_id).await?.config;
    vms::set_failed_over_from(&mut config, (!removed).then_some(home.id));
    vms::update_config(env.pool(), vm_id, &config).await?;
    Ok(())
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
