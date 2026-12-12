/// Background task that periodically reconciles VM status between the database
/// and the live state reported by qarax-node. Detects drift caused by node
/// restarts or unexpected VM terminations and updates the DB accordingly.
use std::collections::HashMap;
use tokio::time::{Duration, interval};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::App;
use crate::grpc_client::NodeClient;
use crate::model::{
    hosts,
    vms::{self, VmStatus},
};

pub async fn start_vm_monitor(env: App) {
    let mut ticker = interval(Duration::from_secs(30));

    loop {
        ticker.tick().await;

        if env.maintenance_mode() {
            continue;
        }

        #[cfg(feature = "otel")]
        let _cycle_start = std::time::Instant::now();

        let active_vms = match vms::list_active(env.pool()).await {
            Ok(vms) => vms,
            Err(e) => {
                warn!("VM monitor: failed to list active VMs: {}", e);
                continue;
            }
        };

        if active_vms.is_empty() {
            #[cfg(feature = "otel")]
            record_monitor_cycle("vm", _cycle_start);
            continue;
        }

        // Group VMs by host so we open one gRPC connection per host per tick
        let mut by_host: HashMap<Uuid, Vec<_>> = HashMap::new();
        for vm in active_vms {
            by_host.entry(vm.host_id).or_default().push(vm);
        }

        let mut join_set = tokio::task::JoinSet::new();

        for (host_id, vms) in by_host {
            let env = env.clone();
            join_set.spawn(async move {
                let host = match hosts::get_by_id(env.pool(), host_id).await {
                    Ok(Some(h)) => h,
                    Ok(None) => {
                        warn!("VM monitor: host {} not found in DB", host_id);
                        return;
                    }
                    Err(e) => {
                        warn!("VM monitor: failed to look up host {}: {}", host_id, e);
                        return;
                    }
                };

                // One channel per host per tick; reused for all VMs on this host.
                let client = NodeClient::new(&host.address, host.port as u16);

                for vm in vms {
                    match client.get_vm_info(vm.id).await {
                        Ok(state) => {
                            let live_status = proto_status_to_db(state.status, vm.status);
                            if live_status != vm.status {
                                record_status(&env, &vm, live_status, "status changed on node")
                                    .await;
                            }
                        }
                        Err(e) => {
                            if e.downcast_ref::<crate::errors::Error>()
                                .map(|e| matches!(e, crate::errors::Error::NotFound))
                                .unwrap_or(false)
                            {
                                if let Some(status) = status_when_missing_on_node(vm.status) {
                                    record_status(&env, &vm, status, "not found on node").await;
                                }
                            } else {
                                warn!(
                                    "VM monitor: failed to get VM {} info from host {} (node may be down): {}",
                                    vm.id, host.name, e
                                );
                            }
                        }
                    }
                }
            });
        }

        while let Some(result) = join_set.join_next().await {
            if let Err(e) = result {
                warn!("VM monitor: host task panicked: {}", e);
            }
        }

        #[cfg(feature = "otel")]
        record_monitor_cycle("vm", _cycle_start);
    }
}

/// Write a status this tick derived for `vm`, unless another writer (a lifecycle
/// handler, a job) changed the VM after `list_active` read it. That newer
/// status wins; the next tick compares it against the node again.
async fn record_status(env: &App, vm: &vms::ActiveVm, status: VmStatus, reason: &str) {
    match vms::transition(env.pool(), vm.id, &[vm.status], status).await {
        Ok(Some(_)) => info!(
            "VM monitor: VM {} {}: {:?} -> {:?}",
            vm.id, reason, vm.status, status
        ),
        Ok(None) => debug!(
            "VM monitor: VM {} changed since this tick read it, leaving it to the next tick",
            vm.id
        ),
        Err(e) => warn!("VM monitor: failed to update VM {} status: {}", vm.id, e),
    }
}

#[cfg(feature = "otel")]
pub fn record_monitor_cycle(monitor: &str, start: std::time::Instant) {
    use opentelemetry::KeyValue;

    let meter = opentelemetry::global::meter("qarax");
    let duration = start.elapsed().as_secs_f64();
    meter
        .f64_histogram("qarax.monitor.cycle.duration")
        .with_unit("s")
        .build()
        .record(duration, &[KeyValue::new("monitor", monitor.to_string())]);
    meter
        .u64_counter("qarax.monitor.cycles.total")
        .build()
        .add(1, &[KeyValue::new("monitor", monitor.to_string())]);
}

/// New status for a VM its host reports as unknown, or `None` to leave it.
///
/// A `Created` VM has a host (OCI image VMs are placed when their image is
/// imported) but is only defined on the node when it is first started, so
/// "not found" is its normal state. Any other VM its node doesn't have was
/// lost with it (a restart, a reboot); starting it defines it there again.
fn status_when_missing_on_node(current: VmStatus) -> Option<VmStatus> {
    match current {
        VmStatus::Created => None,
        _ => Some(VmStatus::Unknown),
    }
}

fn proto_status_to_db(status: i32, previous_status: VmStatus) -> VmStatus {
    // Proto VmStatus values:
    // VM_STATUS_UNKNOWN = 0, VM_STATUS_CREATED = 1, VM_STATUS_RUNNING = 2,
    // VM_STATUS_PAUSED = 3, VM_STATUS_SHUTDOWN = 4
    match status {
        // Cloud Hypervisor can report a stopped-but-still-defined VM as "Created".
        // Preserve the user-visible stopped state when we already knew this VM had
        // progressed past initial creation.
        1 if matches!(
            previous_status,
            VmStatus::Running | VmStatus::Paused | VmStatus::Shutdown
        ) =>
        {
            VmStatus::Shutdown
        }
        1 => VmStatus::Created,
        2 => VmStatus::Running,
        // A running VM is paused on its node for as long as a snapshot or a
        // fork of it takes. Only the control plane pauses a VM for longer,
        // and it records that itself.
        3 if previous_status == VmStatus::Running => VmStatus::Running,
        3 => VmStatus::Paused,
        4 => VmStatus::Shutdown,
        _ => VmStatus::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::{proto_status_to_db, status_when_missing_on_node};
    use crate::model::vms::VmStatus;

    #[test]
    fn never_started_vm_missing_on_node_stays_created() {
        assert_eq!(status_when_missing_on_node(VmStatus::Created), None);
    }

    #[test]
    fn deployed_vm_missing_on_node_becomes_unknown() {
        for status in [VmStatus::Running, VmStatus::Paused, VmStatus::Migrating] {
            assert_eq!(status_when_missing_on_node(status), Some(VmStatus::Unknown));
        }
    }

    #[test]
    fn a_running_vm_its_node_has_paused_stays_running() {
        assert_eq!(proto_status_to_db(3, VmStatus::Running), VmStatus::Running);
        assert_eq!(proto_status_to_db(3, VmStatus::Paused), VmStatus::Paused);
    }

    #[test]
    fn created_state_stays_created_for_never_started_vms() {
        assert_eq!(proto_status_to_db(1, VmStatus::Created), VmStatus::Created);
    }

    #[test]
    fn created_state_normalizes_to_shutdown_after_stop() {
        assert_eq!(proto_status_to_db(1, VmStatus::Running), VmStatus::Shutdown);
        assert_eq!(proto_status_to_db(1, VmStatus::Paused), VmStatus::Shutdown);
        assert_eq!(
            proto_status_to_db(1, VmStatus::Shutdown),
            VmStatus::Shutdown
        );
    }
}
