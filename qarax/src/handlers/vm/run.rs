//! Running a VM of a template: one request for a VM that runs and whose
//! guest agent answers, from the template's pool when it has one to give.

use axum::{Extension, Json, extract::Path};
use http::StatusCode;
use tracing::instrument;
use uuid::Uuid;

use super::{
    fork::{ForkFrom, create_forks_tx, start_seed_forks},
    handler::{
        CreateVmResponse, create_vm_internal, create_vm_with_image_internal, start_vm_internal,
    },
};
use crate::{
    App,
    errors::Error,
    handlers::{
        ApiResponse, Result,
        audit::{AuditEvent, AuditEventExt},
    },
    model::{
        audit_log::{AuditAction, AuditResourceType},
        hosts::Charge,
        jobs::{self, JobType, NewJob},
        template_pool_members, vm_templates,
        vms::{self, RunVmRequest},
    },
    template_pool_manager,
    template_vms::{self, ReadyOutcome, ReadyWait, destroy_vm, resolve_template_vm},
};

#[utoipa::path(
    post,
    path = "/v1/vm-templates/{vm_template_id}/run",
    params(
        ("vm_template_id" = uuid::Uuid, Path, description = "VM template unique identifier")
    ),
    request_body = RunVmRequest,
    responses(
        (status = 202, description = "The VM, and the job that completes once it runs and its guest agent answers, and for a template with a fork point once its workload waits there: already, when the VM came from the template's pool", body = CreateVmResponse),
        (status = 404, description = "VM template not found"),
        (status = 422, description = "Invalid input or no available hosts"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn run(
    Extension(env): Extension<App>,
    Path(vm_template_id): Path<Uuid>,
    Json(req): Json<RunVmRequest>,
) -> Result<axum::response::Response> {
    if req.idle_timeout_secs.is_some_and(|secs| secs < 1) {
        return Err(Error::UnprocessableEntity(
            "idle_timeout_secs must be at least 1".into(),
        ));
    }
    let started = match from_pool(&env, vm_template_id, &req).await? {
        Some(started) => started,
        None => boot(&env, vm_template_id, &req).await?,
    };
    let vm_id = started.vm_id;

    Ok(ApiResponse {
        data: started,
        code: StatusCode::ACCEPTED,
    }
    .with_audit_event(AuditEvent {
        action: AuditAction::Create,
        resource_type: AuditResourceType::Vm,
        resource_id: vm_id,
        resource_name: Some(req.name),
        metadata: None,
    }))
}

/// A VM from the template's pool, when it has one to give: a ready member,
/// or else a fork of one of its seeds; either starts a refill of the pool.
/// `None` when the request asks for what a pool's VMs don't have (an
/// instance type, a network) or the pool has neither: the VM is booted.
async fn from_pool(
    env: &App,
    vm_template_id: Uuid,
    req: &RunVmRequest,
) -> Result<Option<CreateVmResponse>> {
    if req.instance_type_id.is_some() || req.network_id.is_some() {
        return Ok(None);
    }
    let started = match claim_ready_member(env, vm_template_id, req).await? {
        Some(claimed) => claimed,
        None => match fork_pool_seed(env, vm_template_id, req).await? {
            Some(forked) => forked,
            None => return Ok(None),
        },
    };
    // The pool makes up for what it handed out.
    let env = env.clone();
    tokio::spawn(async move {
        let _ = template_pool_manager::sync_pool_for_template(&env, vm_template_id).await;
    });
    Ok(Some(started))
}

fn run_job(vm_id: Uuid, description: String) -> NewJob {
    NewJob {
        job_type: JobType::VmRun,
        description: Some(description),
        resource_id: Some(vm_id),
        resource_type: Some(jobs::resource_types::VM.to_string()),
    }
}

/// The pool's oldest ready member, no longer the pool's: named as the
/// request says, its idle timeout counting from now.
async fn claim_ready_member(
    env: &App,
    vm_template_id: Uuid,
    req: &RunVmRequest,
) -> Result<Option<CreateVmResponse>> {
    let mut tx = env.pool().begin().await?;
    let Some(member) =
        template_pool_members::claim_ready_for_template_tx(&mut tx, vm_template_id).await?
    else {
        return Ok(None);
    };
    let job = jobs::create_completed_tx(
        &mut tx,
        run_job(
            member.vm_id,
            format!("Handed out VM {} from its template's pool", req.name),
        ),
        Some(serde_json::json!({ "source": "prewarmed_pool" })),
    )
    .await?;
    vms::update_name_tx(&mut tx, member.vm_id, &req.name).await?;
    vms::set_idle_timeout(tx.as_mut(), member.vm_id, req.idle_timeout_secs).await?;
    template_pool_members::delete_tx(&mut tx, member.id).await?;
    tx.commit().await?;

    Ok(Some(CreateVmResponse {
        vm_id: member.vm_id,
        job_id: job.id,
    }))
}

/// A fork of one of the template's pool's seeds made for the request, ready
/// when this returns as a fork is: when the pool forks and a seed runs. It
/// tries the seeds in the order the pool forks its members from them, the one
/// whose host holds the fewest members first; a seed that can't be forked (its
/// host has no room, say) leaves the request to the next. With none left, the
/// VM is booted, as a pool without seeds leaves it to be. Like the pool's
/// members, it continues from the snapshot of its seed that the seed's node
/// keeps.
async fn fork_pool_seed(
    env: &App,
    vm_template_id: Uuid,
    req: &RunVmRequest,
) -> Result<Option<CreateVmResponse>> {
    let mut forked = None;
    for seed in template_pool_members::forkable_seeds(env.pool(), vm_template_id).await? {
        match start_seed_fork(env, req, seed.vm_id).await {
            Ok(vm_id) => {
                forked = Some((seed.vm_id, vm_id));
                break;
            }
            Err(e) => tracing::warn!(
                seed_vm_id = %seed.vm_id,
                vm_template_id = %vm_template_id,
                error = %e,
                "Couldn't fork a seed of the template's pool for a VM"
            ),
        }
    }
    let Some((seed_vm_id, vm_id)) = forked else {
        return Ok(None);
    };
    let job = jobs::create_completed(
        env.pool(),
        run_job(
            vm_id,
            format!("Forked VM {} from a seed of its template's pool", req.name),
        ),
        Some(serde_json::json!({ "source": "pool_seed", "seed_vm_id": seed_vm_id })),
    )
    .await?;
    Ok(Some(CreateVmResponse {
        vm_id,
        job_id: job.id,
    }))
}

/// Start a fork of the seed named as the request says; its rows go when the
/// node can't start it. Its idle timeout counts from when it runs.
async fn start_seed_fork(env: &App, req: &RunVmRequest, seed_vm_id: Uuid) -> Result<Uuid> {
    let seed = vms::get(env.pool(), seed_vm_id).await?;
    let mut tx = env.pool().begin().await?;
    let forks = create_forks_tx(
        env,
        &mut tx,
        &seed,
        ForkFrom::Now,
        std::slice::from_ref(&req.name),
    )
    .await?;
    let vm_id = forks.vm_ids[0];
    tx.commit().await?;
    start_seed_forks(env, forks).await?;
    vms::set_idle_timeout(env.pool(), vm_id, req.idle_timeout_secs).await?;
    Ok(vm_id)
}

/// Make a VM of the template and start it: at once, or once its image is
/// pulled. The job returned follows it until its guest agent answers, and
/// for a template with a fork point until its workload waits there.
async fn boot(env: &App, vm_template_id: Uuid, req: &RunVmRequest) -> Result<CreateVmResponse> {
    let template = vm_templates::get(env.pool(), vm_template_id).await?;
    let resolved_vm = resolve_template_vm(
        env,
        &template,
        req.name.clone(),
        req.instance_type_id,
        req.network_id,
    )
    .await?;
    // Placed as it will be charged once it is ready and has its idle
    // timeout: by use, as the pool's forks are, so that a host too loaded to
    // fork one of them is no more given a booted VM instead. Until then its
    // row is charged its memory size, which errs toward refusing others.
    let charge = if req.idle_timeout_secs.is_some() {
        Charge::ByUse
    } else {
        Charge::Reserved
    };
    let (vm_id, image_pull_job) = if resolved_vm.image_ref.is_some() {
        let (vm_id, job_id) = create_vm_with_image_internal(env, resolved_vm, charge).await?;
        (vm_id, Some(job_id))
    } else {
        (create_vm_internal(env, resolved_vm, charge).await?, None)
    };

    // A VM that couldn't be started, or that no job follows, is of no use to
    // the request, which fails.
    let wait = match image_pull_job {
        Some(job_id) => ReadyWait::PullingImage { job_id },
        None => match start_vm_internal(env, vm_id).await {
            Ok(job_id) => ReadyWait::Starting { job_id },
            Err(e) => {
                destroy_vm(env.pool(), vm_id).await;
                return Err(e);
            }
        },
    };
    let job = match jobs::create(
        env.pool(),
        run_job(vm_id, format!("Running VM {} of its template", req.name)),
    )
    .await
    {
        Ok(job) => job,
        Err(e) => {
            destroy_vm(env.pool(), vm_id).await;
            return Err(e.into());
        }
    };

    tokio::spawn(follow_boot(
        env.clone(),
        job.id,
        vm_id,
        wait,
        template.fork_point,
        req.idle_timeout_secs,
    ));

    Ok(CreateVmResponse {
        vm_id,
        job_id: job.id,
    })
}

/// Complete the job once the VM runs and its guest agent answers, and with
/// `at_fork_point` its workload waits at its fork point, which is when its
/// idle timeout starts to count, or fail it with why it didn't get there. A
/// VM that didn't is left as it is, without an idle timeout, for whoever
/// asked for it to look at.
async fn follow_boot(
    env: App,
    job_id: Uuid,
    vm_id: Uuid,
    wait: ReadyWait,
    at_fork_point: bool,
    idle_timeout_secs: Option<i32>,
) {
    let pool = env.pool();
    if let Err(e) = jobs::mark_running(pool, job_id).await {
        tracing::error!(job_id = %job_id, error = %e, "Failed to mark VM run job running");
    }
    let outcome = match template_vms::watch_for_ready(&env, vm_id, wait, at_fork_point).await {
        ReadyOutcome::Ready => vms::set_idle_timeout(pool, vm_id, idle_timeout_secs)
            .await
            .map_err(|e| format!("failed to set the VM's idle timeout: {e}")),
        ReadyOutcome::Failed(error) => Err(error),
        ReadyOutcome::TimedOut => Err("timed out waiting for the VM to start".to_string()),
        ReadyOutcome::Gone => Err("the VM was deleted before it was ready".to_string()),
    };
    let recorded = match &outcome {
        Ok(()) => {
            tracing::info!(vm_id = %vm_id, job_id = %job_id, "VM ready");
            jobs::mark_completed(pool, job_id, None).await
        }
        Err(error) => {
            tracing::warn!(vm_id = %vm_id, job_id = %job_id, error = %error, "VM didn't get ready");
            jobs::mark_failed(pool, job_id, error).await
        }
    };
    if let Err(e) = recorded {
        tracing::error!(job_id = %job_id, error = %e, "Failed to record how a VM run ended");
    }
}
