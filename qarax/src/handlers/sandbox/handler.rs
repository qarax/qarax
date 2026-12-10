use axum::{Extension, Json, extract::Path, response::IntoResponse};
use http::StatusCode;
use tracing::instrument;
use uuid::Uuid;

use crate::{
    App,
    handlers::{ApiResponse, Result},
    model::{
        jobs::{self, JobType, NewJob},
        sandbox_pool_members,
        sandboxes::{self, CreateSandboxResponse, NewSandbox, Sandbox, SandboxStatus},
        vms,
    },
    pagination::{PageQuery, PageRequest, time_key},
    sandbox_pool_manager,
    sandbox_runtime::{self, ReadyOutcome, ReadyWait, destroy_vm, resolve_sandbox_vm},
};

use super::super::vm::{
    fork::{create_forks_tx, start_seed_forks},
    handler::{create_vm_internal, create_vm_with_image_internal, start_vm_internal},
};

#[utoipa::path(
    post,
    path = "/v1/sandboxes",
    request_body = NewSandbox,
    responses(
        (status = 202, description = "Sandbox creation started", body = CreateSandboxResponse),
        (status = 422, description = "Invalid input or no available hosts"),
        (status = 500, description = "Internal server error")
    ),
    tag = "sandboxes"
)]
#[instrument(skip(env))]
pub async fn create(
    Extension(env): Extension<App>,
    Json(req): Json<NewSandbox>,
) -> Result<axum::response::Response> {
    let idle_timeout_secs = req
        .idle_timeout_secs
        .unwrap_or(env.sandbox().default_idle_timeout_secs);
    if let Some(response) = claim_from_pool(&env, &req, idle_timeout_secs).await? {
        return Ok(ApiResponse {
            data: response,
            code: StatusCode::ACCEPTED,
        }
        .into_response());
    }

    let resolved_vm = resolve_sandbox_vm(&env, &req).await?;

    let (vm_id, image_pull_job) = if resolved_vm.image_ref.is_some() {
        let (vm_id, job_id) = create_vm_with_image_internal(&env, resolved_vm).await?;
        (vm_id, Some(job_id))
    } else {
        (create_vm_internal(&env, resolved_vm).await?, None)
    };

    // Create the sandbox record
    let sandbox_id = Uuid::new_v4();
    if let Err(e) = sandboxes::create(
        env.pool(),
        sandbox_id,
        vm_id,
        Some(req.vm_template_id),
        &req.name,
        idle_timeout_secs,
    )
    .await
    {
        destroy_vm(env.pool(), vm_id).await;
        return Err(crate::errors::Error::Sqlx(e));
    }

    // For OCI: the image-pull job is the user-visible job; start_vm_internal
    // is invoked later by the watcher once the VM transitions to Created.
    // For non-OCI: start the VM eagerly.
    let wait = match image_pull_job {
        Some(job_id) => ReadyWait::PullingImage { job_id },
        None => match start_vm_internal(&env, vm_id).await {
            Ok(job_id) => ReadyWait::Starting { job_id },
            Err(e) => {
                destroy_vm(env.pool(), vm_id).await;
                let _ = sandboxes::delete(env.pool(), sandbox_id).await;
                return Err(e);
            }
        },
    };

    spawn_sandbox_ready_watcher(env.clone(), sandbox_id, vm_id, wait);

    Ok(ApiResponse {
        data: CreateSandboxResponse {
            id: sandbox_id,
            vm_id,
            job_id: wait.job_id(),
        },
        code: StatusCode::ACCEPTED,
    }
    .into_response())
}

/// A sandbox from the template's pool, when it has one to give: a ready
/// member, or else a fork of its seed; either starts a refill of the pool.
/// `None` when the request asks for what a pool's VMs don't have (an
/// instance type, a network) or the pool has neither: the sandbox boots a VM
/// of its own.
async fn claim_from_pool(
    env: &App,
    req: &NewSandbox,
    idle_timeout_secs: i32,
) -> Result<Option<CreateSandboxResponse>> {
    if req.instance_type_id.is_some() || req.network_id.is_some() {
        return Ok(None);
    }
    let claimed = match claim_ready_member(env, req, idle_timeout_secs).await? {
        Some(claimed) => claimed,
        None => match fork_pool_seed(env, req, idle_timeout_secs).await? {
            Some(forked) => forked,
            None => return Ok(None),
        },
    };
    // The pool makes up for what it handed out.
    let env = env.clone();
    let vm_template_id = req.vm_template_id;
    tokio::spawn(async move {
        let _ = sandbox_pool_manager::sync_pool_for_template(&env, vm_template_id).await;
    });
    Ok(Some(claimed))
}

/// The pool's oldest ready member, renamed as the sandbox and handed to it.
async fn claim_ready_member(
    env: &App,
    req: &NewSandbox,
    idle_timeout_secs: i32,
) -> Result<Option<CreateSandboxResponse>> {
    let mut tx = env
        .pool()
        .begin()
        .await
        .map_err(crate::errors::Error::Sqlx)?;
    let Some(member) =
        sandbox_pool_members::claim_ready_for_template_tx(&mut tx, req.vm_template_id)
            .await
            .map_err(crate::errors::Error::Sqlx)?
    else {
        return Ok(None);
    };

    let sandbox_id = Uuid::new_v4();
    let job = jobs::create_completed_tx(
        &mut tx,
        NewJob {
            job_type: JobType::SandboxClaim,
            description: Some(format!("Claimed prewarmed sandbox {}", req.name)),
            resource_id: Some(sandbox_id),
            resource_type: Some(jobs::resource_types::SANDBOX.to_string()),
        },
        Some(serde_json::json!({ "source": "prewarmed_pool" })),
    )
    .await
    .map_err(crate::errors::Error::Sqlx)?;

    vms::update_name_tx(&mut tx, member.vm_id, &req.name)
        .await
        .map_err(crate::errors::Error::Sqlx)?;
    sandboxes::create_tx_with_status(
        &mut tx,
        sandbox_id,
        member.vm_id,
        Some(req.vm_template_id),
        &req.name,
        idle_timeout_secs,
        SandboxStatus::Ready,
    )
    .await
    .map_err(crate::errors::Error::Sqlx)?;
    sandbox_pool_members::delete_tx(&mut tx, member.id)
        .await
        .map_err(crate::errors::Error::Sqlx)?;
    tx.commit().await.map_err(crate::errors::Error::Sqlx)?;

    Ok(Some(CreateSandboxResponse {
        id: sandbox_id,
        vm_id: member.vm_id,
        job_id: job.id,
    }))
}

/// A fork of one of the template's pool's seeds made for the request, ready
/// when this returns as a fork is: when the pool forks and a seed runs. It
/// tries the seeds in the order the pool forks its members from them, the one
/// whose host holds the fewest members first; a seed that can't be forked (its
/// host has no room, say) leaves the request to the next. With none left, the
/// sandbox boots a VM of its own, as a pool without seeds leaves it to. Like
/// the pool's members, it continues from the snapshot of its seed that the
/// seed's node keeps.
async fn fork_pool_seed(
    env: &App,
    req: &NewSandbox,
    idle_timeout_secs: i32,
) -> Result<Option<CreateSandboxResponse>> {
    let mut started = None;
    for seed in sandbox_pool_members::forkable_seeds(env.pool(), req.vm_template_id).await? {
        let sandbox_id = Uuid::new_v4();
        match start_seed_fork(env, req, idle_timeout_secs, seed.vm_id, sandbox_id).await {
            Ok(vm_id) => {
                started = Some((seed.vm_id, sandbox_id, vm_id));
                break;
            }
            Err(e) => tracing::warn!(
                seed_vm_id = %seed.vm_id,
                vm_template_id = %req.vm_template_id,
                error = %e,
                "Couldn't fork a seed of the sandbox pool for a sandbox"
            ),
        }
    }
    let Some((seed_vm_id, sandbox_id, vm_id)) = started else {
        return Ok(None);
    };
    sandboxes::mark_ready(env.pool(), sandbox_id).await?;
    let job = jobs::create_completed(
        env.pool(),
        NewJob {
            job_type: JobType::SandboxClaim,
            description: Some(format!("Forked sandbox {} from its pool's seed", req.name)),
            resource_id: Some(sandbox_id),
            resource_type: Some(jobs::resource_types::SANDBOX.to_string()),
        },
        Some(serde_json::json!({ "source": "pool_seed", "seed_vm_id": seed_vm_id })),
    )
    .await?;
    Ok(Some(CreateSandboxResponse {
        id: sandbox_id,
        vm_id,
        job_id: job.id,
    }))
}

/// Start the sandbox's VM, a fork of the seed named as the sandbox; its rows
/// go when the node can't start it.
async fn start_seed_fork(
    env: &App,
    req: &NewSandbox,
    idle_timeout_secs: i32,
    seed_vm_id: Uuid,
    sandbox_id: Uuid,
) -> Result<Uuid> {
    let seed = vms::get(env.pool(), seed_vm_id).await?;
    let mut tx = env.pool().begin().await?;
    let forks = create_forks_tx(env, &mut tx, &seed, std::slice::from_ref(&req.name)).await?;
    let vm_id = forks.vm_ids[0];
    sandboxes::create_tx_with_status(
        &mut tx,
        sandbox_id,
        vm_id,
        Some(req.vm_template_id),
        &req.name,
        idle_timeout_secs,
        SandboxStatus::Provisioning,
    )
    .await?;
    tx.commit().await?;
    start_seed_forks(env, forks).await?;
    Ok(vm_id)
}

fn spawn_sandbox_ready_watcher(env: App, sandbox_id: Uuid, vm_id: Uuid, wait: ReadyWait) {
    tokio::spawn(async move {
        let outcome = sandbox_runtime::watch_for_ready(&env, vm_id, wait).await;
        let error = match outcome {
            ReadyOutcome::Ready => {
                let _ = sandboxes::mark_ready(env.pool(), sandbox_id).await;
                tracing::info!(sandbox_id = %sandbox_id, vm_id = %vm_id, "Sandbox ready");
                return;
            }
            ReadyOutcome::Failed(msg) => msg,
            ReadyOutcome::TimedOut => "timed out waiting for VM to start".to_string(),
            // VM row vanished; nothing to mark.
            ReadyOutcome::Gone => return,
        };
        tracing::warn!(
            sandbox_id = %sandbox_id,
            vm_id = %vm_id,
            error = %error,
            "Sandbox VM failed to become ready"
        );
        let _ = sandboxes::mark_error(env.pool(), sandbox_id, &error).await;
    });
}

#[utoipa::path(
    get,
    path = "/v1/sandboxes",
    params(PageQuery),
    responses(
        (status = 200, description = "Sandboxes, newest first", body = crate::pagination::SandboxPage),
        (status = 422, description = "Invalid limit or cursor"),
        (status = 500, description = "Internal server error")
    ),
    tag = "sandboxes"
)]
#[instrument(skip(env))]
pub async fn list(
    Extension(env): Extension<App>,
    axum::extract::Query(page): axum::extract::Query<PageQuery>,
) -> Result<ApiResponse<crate::pagination::SandboxPage>> {
    let page = PageRequest::try_from(page)?;
    let sandboxes: Vec<Sandbox> = sandboxes::list_with_details(env.pool(), &page)
        .await
        .map_err(crate::errors::Error::Sqlx)?
        .into_iter()
        .map(Into::into)
        .collect();

    Ok(ApiResponse {
        data: crate::pagination::SandboxPage::new(sandboxes, &page, |sandbox| {
            (time_key(sandbox.created_at), sandbox.id)
        }),
        code: StatusCode::OK,
    })
}

#[utoipa::path(
    get,
    path = "/v1/sandboxes/{sandbox_id}",
    params(
        ("sandbox_id" = uuid::Uuid, Path, description = "Sandbox unique identifier")
    ),
    responses(
        (status = 200, description = "Sandbox details", body = Sandbox),
        (status = 404, description = "Sandbox not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "sandboxes"
)]
#[instrument(skip(env))]
pub async fn get(
    Extension(env): Extension<App>,
    Path(sandbox_id): Path<Uuid>,
) -> Result<ApiResponse<Sandbox>> {
    let row = sandboxes::get_with_details(env.pool(), sandbox_id).await?;
    let sandbox: Sandbox = row.into();

    Ok(ApiResponse {
        data: sandbox,
        code: StatusCode::OK,
    })
}

#[utoipa::path(
    post,
    path = "/v1/sandboxes/{sandbox_id}/keepalive",
    params(
        ("sandbox_id" = uuid::Uuid, Path, description = "Sandbox unique identifier")
    ),
    responses(
        (status = 204, description = "Sandbox idle clock reset"),
        (status = 404, description = "Sandbox not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "sandboxes"
)]
#[instrument(skip(env))]
pub async fn keepalive(
    Extension(env): Extension<App>,
    Path(sandbox_id): Path<Uuid>,
) -> Result<ApiResponse<()>> {
    let sandbox = sandboxes::get(env.pool(), sandbox_id).await?;
    vms::touch_activity(env.pool(), sandbox.vm_id).await?;

    Ok(ApiResponse {
        data: (),
        code: StatusCode::NO_CONTENT,
    })
}

#[utoipa::path(
    delete,
    path = "/v1/sandboxes/{sandbox_id}",
    params(
        ("sandbox_id" = uuid::Uuid, Path, description = "Sandbox unique identifier")
    ),
    responses(
        (status = 204, description = "Sandbox deleted"),
        (status = 404, description = "Sandbox not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "sandboxes"
)]
#[instrument(skip(env))]
pub async fn delete(
    Extension(env): Extension<App>,
    Path(sandbox_id): Path<Uuid>,
) -> Result<ApiResponse<()>> {
    let sandbox = sandboxes::get(env.pool(), sandbox_id).await?;
    let vm_id = sandbox.vm_id;

    // Destroy even when the sandbox was already DESTROYING: a delete that
    // failed half way must be retryable.
    sandboxes::mark_destroying(env.pool(), sandbox_id)
        .await
        .map_err(crate::errors::Error::Sqlx)?;

    destroy_vm(env.pool(), vm_id).await;

    Ok(ApiResponse {
        data: (),
        code: StatusCode::NO_CONTENT,
    })
}
