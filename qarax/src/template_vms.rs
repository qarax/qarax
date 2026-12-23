use sqlx::PgPool;
use tokio::time::{Duration, Instant, interval, sleep_until};
use uuid::Uuid;

use crate::{
    App,
    errors::Error,
    grpc_client::NodeClient,
    handlers::vm::handler::start_vm_internal,
    model::{
        events, hosts, jobs,
        vm_templates::VmTemplate,
        vms::{self, Hypervisor, NewVm, ResolvedNewVm, VmStatus},
    },
};

/// The VM a run of the template makes, or its pool: with the guest agent,
/// and on Firecracker unless the template says otherwise.
pub(crate) async fn resolve_template_vm(
    env: &App,
    template: &VmTemplate,
    name: String,
    instance_type_id: Option<Uuid>,
    network_id: Option<Uuid>,
) -> Result<ResolvedNewVm, Error> {
    let hypervisor = template
        .hypervisor
        .clone()
        .unwrap_or(Hypervisor::Firecracker);

    let new_vm = NewVm {
        name,
        tags: None,
        vm_template_id: Some(template.id),
        instance_type_id,
        hypervisor: Some(hypervisor),
        architecture: None,
        boot_vcpus: None,
        max_vcpus: None,
        cpu_topology: None,
        kvm_hyperv: None,
        memory_size: None,
        memory_hotplug_size: None,
        memory_mergeable: None,
        memory_shared: None,
        memory_hugepages: None,
        memory_hugepage_size: None,
        memory_prefault: None,
        memory_thp: None,
        boot_source_id: None,
        root_disk_object_id: None,
        boot_mode: None,
        description: None,
        image_ref: None,
        cloud_init_user_data: None,
        cloud_init_meta_data: None,
        cloud_init_network_config: None,
        network_id,
        networks: None,
        security_group_ids: None,
        secrets: None,
        accelerator_config: None,
        numa_config: None,
        persistent_upper_pool_id: None,
        image_upper_size_bytes: None,
        image_transport: None,
        placement_policy: None,
        guest_agent: Some(true),
        ha_enabled: None,
        disk_rate_limiter: None,
        config: serde_json::json!({}),
    };

    let resolved_vm = vms::resolve_create_request(env.pool(), new_vm).await?;
    Ok(resolved_vm)
}

#[derive(Debug)]
pub(crate) enum ReadyOutcome {
    Ready,
    Failed(String),
    TimedOut,
    Gone,
}

/// What a new VM waits on before it can be ready.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ReadyWait {
    /// An OCI VM pulling its image; the watcher starts it once it reaches
    /// `Created`.
    PullingImage { job_id: Uuid },
    /// A VM whose start job is running.
    Starting { job_id: Uuid },
}

impl ReadyWait {
    /// The job whose failure fails the wait.
    pub(crate) fn job_id(self) -> Uuid {
        match self {
            ReadyWait::PullingImage { job_id } | ReadyWait::Starting { job_id } => job_id,
        }
    }
}

/// Event-driven wait until the VM runs and its guest agent answers, so
/// `exec` works, and with `at_fork_point` until its workload waits at its
/// fork point too, or it fails.
///
/// Listens on the broadcast event bus emitted by `vms::transition`, with a
/// low-cadence look at the job and the VM as a backstop for what no event tells:
/// a failure that doesn't transition the VM (e.g. `start_vm` failing reverts the
/// VM to its previous state and only marks the job as failed), or that the VM was
/// deleted. For a VM pulling its image, transitioning to `Created` triggers
/// `start_vm_internal` exactly once.
pub(crate) async fn watch_for_ready(
    env: &App,
    vm_id: Uuid,
    mut wait: ReadyWait,
    at_fork_point: bool,
) -> ReadyOutcome {
    // Subscribe first so we don't miss events between the initial poll and the loop.
    let mut events_rx = events::subscribe();

    let cfg = env.vm_run();
    let deadline = Instant::now()
        + Duration::from_secs(
            cfg.ready_watcher_interval_secs * cfg.ready_watcher_max_attempts as u64,
        );
    // Cadence is intentionally coarse.
    let mut backstop = interval(Duration::from_secs(cfg.ready_watcher_interval_secs.max(5)));
    backstop.tick().await; // consume the immediate first tick

    // Initial state check (covers races where the VM is already Running/failed by
    // the time we subscribe, and gets VMs whose image is pulled off the launchpad).
    if let Some(outcome) = look_at_vm(env, &mut wait, vm_id, at_fork_point, deadline).await {
        return outcome;
    }

    loop {
        tokio::select! {
            biased;

            _ = sleep_until(deadline) => return ReadyOutcome::TimedOut,

            evt = events_rx.recv() => {
                match evt {
                    Ok(evt) if evt.vm_id == vm_id => {
                        let parsed: Option<VmStatus> = evt.new_status.parse().ok();
                        if let Some(status) = parsed
                            && let Some(outcome) = handle_vm_status(env, status, &mut wait, vm_id, at_fork_point, deadline).await
                        {
                            return outcome;
                        }
                    }
                    Ok(_) => { /* event for a different VM */ }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        // We may have missed events; re-sync from the DB.
                        if let Some(outcome) = look_at_vm(env, &mut wait, vm_id, at_fork_point, deadline).await {
                            return outcome;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        // Should not happen — bus is a static; treat as timeout to be safe.
                        return ReadyOutcome::TimedOut;
                    }
                }
            }

            _ = backstop.tick() => {
                // The job first: a failed one says why.
                if let Ok(job) = jobs::get(env.pool(), wait.job_id()).await
                    && job.status == jobs::JobStatus::Failed
                {
                    let msg = job.error.unwrap_or_else(|| "VM failed to start".to_string());
                    return ReadyOutcome::Failed(msg);
                }
                if let Some(outcome) = look_at_vm(env, &mut wait, vm_id, at_fork_point, deadline).await {
                    return outcome;
                }
            }
        }
    }
}

/// React to the VM as it is now, or to its being deleted. Returns Some(outcome)
/// when the wait should terminate.
async fn look_at_vm(
    env: &App,
    wait: &mut ReadyWait,
    vm_id: Uuid,
    at_fork_point: bool,
    deadline: Instant,
) -> Option<ReadyOutcome> {
    match vms::get(env.pool(), vm_id).await {
        Ok(vm) => handle_vm_status(env, vm.status, wait, vm_id, at_fork_point, deadline).await,
        Err(sqlx::Error::RowNotFound) => Some(ReadyOutcome::Gone),
        Err(e) => {
            tracing::warn!(vm_id = %vm_id, error = %e, "watch_for_ready: VM fetch failed");
            None
        }
    }
}

/// React to a VM status. Returns Some(outcome) when the wait should terminate.
async fn handle_vm_status(
    env: &App,
    status: VmStatus,
    wait: &mut ReadyWait,
    vm_id: Uuid,
    at_fork_point: bool,
    deadline: Instant,
) -> Option<ReadyOutcome> {
    match status {
        VmStatus::Running => Some(wait_for_guest_agent(env, vm_id, at_fork_point, deadline).await),
        VmStatus::Shutdown | VmStatus::Unknown => {
            Some(ReadyOutcome::Failed("VM failed to start".to_string()))
        }
        VmStatus::Created => match *wait {
            ReadyWait::PullingImage { .. } => match start_vm_internal(env, vm_id).await {
                Ok(job_id) => {
                    *wait = ReadyWait::Starting { job_id };
                    tracing::info!(
                        vm_id = %vm_id,
                        job_id = %job_id,
                        "Image pulled; starting VM"
                    );
                    None
                }
                Err(e) => Some(ReadyOutcome::Failed(e.to_string())),
            },
            ReadyWait::Starting { .. } => None,
        },
        VmStatus::Pending
        | VmStatus::Paused
        | VmStatus::Suspended
        | VmStatus::Migrating
        | VmStatus::Committing => None,
    }
}

/// Wait, until `deadline`, for the guest agent of a running VM to answer:
/// for an image, a while after the VM runs; with `at_fork_point`, until its
/// workload waits at its fork point too.
async fn wait_for_guest_agent(
    env: &App,
    vm_id: Uuid,
    at_fork_point: bool,
    deadline: Instant,
) -> ReadyOutcome {
    let vm = match vms::get(env.pool(), vm_id).await {
        Ok(vm) => vm,
        Err(sqlx::Error::RowNotFound) => return ReadyOutcome::Gone,
        Err(e) => return ReadyOutcome::Failed(e.to_string()),
    };
    let host = match vm.host_id {
        Some(host_id) => hosts::get_by_id(env.pool(), host_id).await,
        None => Ok(None),
    };
    let host = match host {
        Ok(Some(host)) => host,
        Ok(None) => return ReadyOutcome::Failed(format!("VM {vm_id} has no host")),
        Err(e) => return ReadyOutcome::Failed(e.to_string()),
    };

    let client = NodeClient::new(&host.address, host.port as u16);
    match client
        .wait_for_guest_agent(
            vm_id,
            deadline.saturating_duration_since(Instant::now()),
            at_fork_point,
        )
        .await
    {
        Ok(()) => ReadyOutcome::Ready,
        Err(e) => ReadyOutcome::Failed(format!("the guest agent did not answer: {e:#}")),
    }
}

pub(crate) async fn destroy_vm(pool: &PgPool, vm_id: Uuid) {
    use crate::model::host_gpus;

    if let Err(e) = host_gpus::deallocate_by_vm(pool, vm_id).await {
        tracing::warn!(vm_id = %vm_id, error = %e, "Failed to deallocate GPUs for VM");
    }

    let vm = match vms::get(pool, vm_id).await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(vm_id = %vm_id, error = %e, "Failed to get VM for deletion");
            if let Ok(deleted) = vms::delete(pool, vm_id).await {
                crate::storage_cleanup::process_now(pool, &deleted).await;
            }
            return;
        }
    };

    if let Some(host_id) = vm.host_id
        && let Ok(Some(host)) = hosts::get_by_id(pool, host_id).await
    {
        let client = NodeClient::new(&host.address, host.port as u16);
        if let Err(e) = client.delete_vm(vm_id).await {
            let not_found = e
                .downcast_ref::<crate::errors::Error>()
                .map(|err| matches!(err, crate::errors::Error::NotFound))
                .unwrap_or(false);
            if !not_found {
                tracing::warn!(vm_id = %vm_id, error = %e, "delete_vm on node failed (ignoring)");
            }
        }
    }

    match vms::delete(pool, vm_id).await {
        Ok(deleted) => crate::storage_cleanup::process_now(pool, &deleted).await,
        Err(e) => {
            tracing::error!(vm_id = %vm_id, error = %e, "Failed to delete VM from DB")
        }
    }
}

#[cfg(test)]
mod db_tests {
    use super::*;
    use crate::{
        model::{hosts::HostStatus, jobs::JobType},
        test_support::{TestDatabase, resolved_vm},
    };

    /// A VM deleted as its start ends isn't waited for: nothing announces that
    /// it is gone, and its start job may have completed.
    #[tokio::test]
    async fn the_wait_for_a_vm_ends_when_the_vm_is_deleted() {
        events::init_event_bus();
        let db = TestDatabase::new().await;
        let host_id = db.add_host("host", HostStatus::Up).await;
        let mut tx = db.pool.begin().await.unwrap();
        let vm_id = vms::create_tx_with_status(
            &mut tx,
            &resolved_vm("deleted"),
            Some(host_id),
            VmStatus::Pending,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let start = jobs::create_completed(
            &db.pool,
            jobs::NewJob {
                job_type: JobType::VmStart,
                description: None,
                resource_id: Some(vm_id),
                resource_type: Some(jobs::resource_types::VM.to_string()),
            },
            None,
        )
        .await
        .unwrap();

        let app = db.app();
        let wait = tokio::spawn(async move {
            let wait = ReadyWait::Starting { job_id: start.id };
            watch_for_ready(&app, vm_id, wait, false).await
        });
        // Past its first look at the VM, which finds it.
        tokio::time::sleep(Duration::from_secs(1)).await;
        vms::delete(&db.pool, vm_id).await.unwrap();

        let outcome = tokio::time::timeout(Duration::from_secs(20), wait)
            .await
            .expect("the wait went on without the VM")
            .unwrap();
        assert!(matches!(outcome, ReadyOutcome::Gone), "{outcome:?}");
    }
}
