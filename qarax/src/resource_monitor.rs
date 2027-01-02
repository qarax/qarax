/// Background task that periodically asks the hosts' nodes how they are. It
/// persists their resource metrics in the database for resource-aware
/// scheduling, marks an up host whose node doesn't answer down, and brings a
/// down one whose node does back up, with the VMs that ran there.
use std::collections::HashMap;

use anyhow::Result;
use tokio::{
    task::{JoinHandle, JoinSet},
    time::{Duration, Instant, interval_at},
};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::model::host_gpus::{self, GpuDiscovery};
use crate::model::host_numa::{self, NumaNodeDiscovery};
use crate::model::hosts::{self, Host, HostStatus};
use crate::model::vms;
use crate::{
    App,
    grpc_client::{NodeClient, node::NodeInfo},
    host_recovery, interrupted_vms,
};

/// Record what `host`'s node says of it.
pub(crate) async fn record_node_info(env: &App, host: &Host, info: &NodeInfo) {
    if let Err(e) = hosts::update_software(
        env.pool(),
        host.id,
        &info.cloud_hypervisor_version,
        info.firecracker_version.as_deref(),
        &info.kernel_version,
        &info.node_version,
        info.erofs_image_boot,
    )
    .await
    {
        warn!(
            "Resource monitor: failed to update versions for host {}: {}",
            host.name, e
        );
    }

    if let Err(e) = hosts::update_resources(
        env.pool(),
        host.id,
        Some(&info.architecture),
        info.total_cpus,
        info.total_memory_bytes,
        info.available_memory_bytes,
        info.load_average_1m,
        info.disk_total_bytes,
        info.disk_available_bytes,
    )
    .await
    {
        warn!(
            "Resource monitor: failed to update resources for host {}: {}",
            host.name, e
        );
    }

    // A VM id that isn't a UUID matches no VM.
    let memory: Vec<(uuid::Uuid, i64)> = info
        .vm_memory
        .iter()
        .filter_map(|vm| Some((vm.vm_id.parse().ok()?, vm.private_bytes)))
        .collect();
    if let Err(e) = vms::record_private_memory(env.pool(), host.id, &memory).await {
        warn!(
            "Resource monitor: failed to record the memory of the VMs on host {}: {}",
            host.name, e
        );
    }

    // Sync GPU inventory
    let gpu_discoveries: Vec<GpuDiscovery> = info
        .gpus
        .iter()
        .map(|g| GpuDiscovery {
            pci_address: g.pci_address.clone(),
            model: g.model.clone(),
            vendor: g.vendor.clone(),
            vram_bytes: g.vram_bytes,
            iommu_group: g.iommu_group,
            numa_node: g.numa_node,
        })
        .collect();
    if let Err(e) = host_gpus::sync_gpus(env.pool(), host.id, &gpu_discoveries).await {
        warn!(
            "Resource monitor: failed to sync GPUs for host {}: {}",
            host.name, e
        );
    }

    // Sync NUMA topology
    let numa_discoveries: Vec<NumaNodeDiscovery> = info
        .numa_nodes
        .iter()
        .map(|n| NumaNodeDiscovery {
            node_id: n.id,
            cpu_list: host_numa::expand_cpu_list_to_string(&n.cpus),
            memory_bytes: if n.memory_bytes > 0 {
                Some(n.memory_bytes)
            } else {
                None
            },
            distances: n.distances.clone(),
        })
        .collect();
    if let Err(e) = host_numa::sync_numa_nodes(env.pool(), host.id, &numa_discoveries).await {
        warn!(
            "Resource monitor: failed to sync NUMA topology for host {}: {}",
            host.name, e
        );
    }
}

/// What is next for a host whose node answered.
enum Next {
    /// Attach its storage pools and networks on this run of its node.
    Attach { instance_id: String },
    /// Start the VMs that it interrupted: it has all that they need.
    RestartVms,
}

/// Act on the answer of `host`'s node, or its lack of one. Returns what is next
/// for the host, if anything.
async fn handle_probe_result(env: &App, host: &Host, node_info: Result<NodeInfo>) -> Option<Next> {
    let info = match node_info {
        Ok(info) => info,
        Err(e) => {
            // Only an UP host goes DOWN: a host in maintenance stays there,
            // as does one whose status changed since this tick read it.
            mark_down(env, host, &format!("its node doesn't answer: {e:#}")).await;
            return None;
        }
    };
    record_node_info(env, host, &info).await;
    let attached_on = match hosts::attached_instance(env.pool(), host.id).await {
        Ok(attached_on) => attached_on,
        Err(e) => {
            warn!(
                "Resource monitor: failed to look up what is attached on host {}: {e}",
                host.name
            );
            return None;
        }
    };
    let attached = attached_on.as_deref() == Some(info.instance_id.as_str());
    match host.status {
        HostStatus::Up if attached => Some(Next::RestartVms),
        // Its VMs wait until it is up.
        HostStatus::Maintenance if attached => None,
        _ => Some(Next::Attach {
            instance_id: info.instance_id,
        }),
    }
}

async fn mark_down(env: &App, host: &Host, reason: &str) {
    match hosts::transition(env.pool(), host.id, &[HostStatus::Up], HostStatus::Down).await {
        Ok(true) => warn!("Resource monitor: host {} is down: {reason}", host.name),
        Ok(false) => debug!("Resource monitor: host {} isn't up: {reason}", host.name),
        Err(e) => warn!(
            "Resource monitor: failed to mark host {} down ({reason}): {e}",
            host.name
        ),
    }
}

/// Attach the storage pools and networks of `host` on the run `instance_id` of
/// its node, and bring the host up if it is down. One that can't have them is
/// down, and tried again on the next tick.
async fn recover(env: App, host: Host, instance_id: String) {
    match host_recovery::bring_up(&env, &host, &instance_id, &[HostStatus::Down]).await {
        Ok(true) => info!("Resource monitor: host {} is back up", host.name),
        Ok(false) => info!(
            "Resource monitor: attached the storage pools and networks of host {}, whose node restarted",
            host.name
        ),
        Err(e) => {
            // Each time, not only as it goes down: it may have been down
            // already, for not answering, and this is why it still is.
            warn!("Resource monitor: {e}");
            mark_down(&env, &host, "it lacks storage pools or networks").await;
        }
    }
}

pub async fn start_resource_monitor(env: App) {
    let period = Duration::from_secs(env.scheduling().probe_interval_seconds.max(1));
    let mut ticker = interval_at(Instant::now() + period, period);
    // By host, so that one whose storage takes long to attach, or whose VMs
    // take long to start, holds up no other, and has neither done twice at once.
    let mut recoveries: HashMap<Uuid, JoinHandle<()>> = HashMap::new();
    let mut restarts: HashMap<Uuid, JoinHandle<()>> = HashMap::new();

    loop {
        ticker.tick().await;

        if env.maintenance_mode() {
            continue;
        }

        #[cfg(feature = "otel")]
        let _cycle_start = std::time::Instant::now();

        recoveries.retain(|_, recovery| !recovery.is_finished());
        restarts.retain(|_, restart| !restart.is_finished());

        let probed_hosts = match hosts::list_probeable(env.pool()).await {
            Ok(h) => h,
            Err(e) => {
                warn!("Resource monitor: failed to list probeable hosts: {}", e);
                continue;
            }
        };

        if probed_hosts.is_empty() {
            continue;
        }

        let mut join_set = JoinSet::new();
        for host in probed_hosts {
            let env = env.clone();
            join_set.spawn(async move {
                let client = NodeClient::new(&host.address, host.port as u16);
                let next = handle_probe_result(&env, &host, client.get_node_info().await).await;
                (host, next)
            });
        }
        while let Some(result) = join_set.join_next().await {
            match result {
                Ok((host, Some(Next::Attach { instance_id }))) => {
                    recoveries
                        .entry(host.id)
                        .or_insert_with(|| tokio::spawn(recover(env.clone(), host, instance_id)));
                }
                Ok((host, Some(Next::RestartVms))) => {
                    restarts.entry(host.id).or_insert_with(|| {
                        tokio::spawn(interrupted_vms::restart(env.clone(), host))
                    });
                }
                Ok((_, None)) => {}
                Err(e) => warn!("Resource monitor: host probe task panicked: {}", e),
            }
        }

        #[cfg(feature = "otel")]
        crate::vm_monitor::record_monitor_cycle("resource", _cycle_start);
    }
}

#[cfg(test)]
mod db_tests {
    use anyhow::anyhow;

    use super::handle_probe_result;
    use crate::{
        grpc_client::node::{GpuInfo, NodeInfo, NumaNode, VmMemory},
        model::{
            host_gpus, host_numa,
            hosts::{self, Host, HostStatus},
            vms,
        },
        test_support::{TestDatabase, resolved_vm},
    };

    async fn insert_up_host(db: &TestDatabase) -> Host {
        let host_id = db.add_host("test-host", HostStatus::Up).await;
        hosts::get_by_id(&db.pool, host_id)
            .await
            .expect("Failed to fetch host")
            .expect("Host not found")
    }

    #[tokio::test]
    async fn probe_failure_marks_host_down() {
        let db = TestDatabase::new().await;
        let host = insert_up_host(&db).await;

        handle_probe_result(&db.app(), &host, Err(anyhow!("host unreachable"))).await;

        let updated = hosts::get_by_id(&db.pool, host.id)
            .await
            .expect("Failed to fetch updated host")
            .expect("Updated host not found");
        assert_eq!(updated.status, HostStatus::Down);
    }

    #[tokio::test]
    async fn probe_failure_keeps_maintenance_host_in_maintenance() {
        let db = TestDatabase::new().await;
        let host = insert_up_host(&db).await;
        hosts::transition(
            &db.pool,
            host.id,
            &[HostStatus::Up],
            HostStatus::Maintenance,
        )
        .await
        .expect("mark maintenance");
        let host = hosts::get_by_id(&db.pool, host.id)
            .await
            .expect("fetch maintenance host")
            .expect("maintenance host exists");

        handle_probe_result(&db.app(), &host, Err(anyhow!("host unreachable"))).await;

        let updated = hosts::get_by_id(&db.pool, host.id)
            .await
            .expect("Failed to fetch updated host")
            .expect("Updated host not found");
        assert_eq!(updated.status, HostStatus::Maintenance);
    }

    /// A node reports all its GPUs and NUMA nodes on every probe.
    #[tokio::test]
    async fn a_hosts_inventory_is_written_only_when_it_changed() {
        let db = TestDatabase::new().await;
        let host = insert_up_host(&db).await;
        let gpu = |pci_address: &str, model: &str| GpuInfo {
            pci_address: pci_address.to_string(),
            model: model.to_string(),
            vendor: "nvidia".to_string(),
            ..Default::default()
        };
        let numa_node = |id, memory_bytes| NumaNode {
            id,
            cpus: vec![0, 1],
            memory_bytes,
            distances: vec![10, 20],
        };
        let probe = async |gpus: Vec<GpuInfo>, numa_nodes: Vec<NumaNode>| {
            let info = NodeInfo {
                gpus,
                numa_nodes,
                ..Default::default()
            };
            handle_probe_result(&db.app(), &host, Ok(info)).await;
            let gpus = host_gpus::list_by_host(&db.pool, host.id).await.unwrap();
            let numa = host_numa::list_by_host(&db.pool, host.id).await.unwrap();
            (
                gpus.into_iter()
                    .map(|gpu| (gpu.model.unwrap(), gpu.updated_at))
                    .collect::<Vec<_>>(),
                numa.into_iter()
                    .map(|node| (node.memory_bytes.unwrap(), node.updated_at))
                    .collect::<Vec<_>>(),
            )
        };

        // A node lists its GPUs in no order.
        let gpus = vec![gpu("0000:02:00.0", "b"), gpu("0000:01:00.0", "a")];
        let numa_nodes = vec![numa_node(0, 100), numa_node(1, 100)];
        let first = probe(gpus.clone(), numa_nodes.clone()).await;
        assert_eq!((first.0.len(), first.1.len()), (2, 2));
        assert_eq!(probe(gpus, numa_nodes).await, first);

        let (gpus, numa) = probe(
            vec![gpu("0000:01:00.0", "c")],
            vec![numa_node(0, 200), numa_node(1, 100)],
        )
        .await;
        assert_eq!(gpus.len(), 1);
        assert_eq!(gpus[0].0, "c");
        assert_eq!([numa[0].0, numa[1].0], [200, 100]);

        assert_eq!(probe(vec![], vec![]).await, (vec![], vec![]));
    }

    #[tokio::test]
    async fn successful_probe_keeps_host_up_and_updates_resources() {
        let db = TestDatabase::new().await;
        let host = insert_up_host(&db).await;
        let other_host = db.add_host("other-host", HostStatus::Up).await;
        // A fork on each host, whose memory is its source's copy-on-write.
        let mut tx = db.pool.begin().await.unwrap();
        let source = vms::create_tx(&mut tx, &resolved_vm("source"), Some(host.id))
            .await
            .unwrap();
        let fork = vms::create_fork_tx(&mut tx, source, "fork", 0, true)
            .await
            .unwrap();
        let other_source = vms::create_tx(&mut tx, &resolved_vm("other-source"), Some(other_host))
            .await
            .unwrap();
        let elsewhere = vms::create_fork_tx(&mut tx, other_source, "elsewhere", 0, true)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        handle_probe_result(
            &db.app(),
            &host,
            Ok(NodeInfo {
                hostname: "node-1".to_string(),
                cloud_hypervisor_version: "44.0".to_string(),
                firecracker_version: Some("Firecracker v1.11.0".to_string()),
                migration_tls: false,
                erofs_image_boot: true,
                kernel_version: "6.12.0".to_string(),
                node_version: "0.1.0".to_string(),
                total_cpus: 8,
                total_memory_bytes: 16 * 1024 * 1024,
                available_memory_bytes: 8 * 1024 * 1024,
                load_average_1m: 0.5,
                disk_total_bytes: 100 * 1024 * 1024,
                disk_available_bytes: 60 * 1024 * 1024,
                gpus: vec![],
                numa_nodes: vec![],
                architecture: "x86_64".to_string(),
                vm_memory: [source, fork, elsewhere]
                    .map(|id| VmMemory {
                        vm_id: id.to_string(),
                        private_bytes: 7 * 1024 * 1024,
                    })
                    .to_vec(),
                instance_id: "run-1".to_string(),
            }),
        )
        .await;

        let updated = hosts::get_by_id(&db.pool, host.id)
            .await
            .expect("Failed to fetch updated host")
            .expect("Updated host not found");
        assert_eq!(updated.status, HostStatus::Up);
        assert_eq!(updated.architecture.as_deref(), Some("x86_64"));
        assert_eq!(updated.total_cpus, Some(8));
        assert_eq!(updated.available_memory_bytes, Some(8 * 1024 * 1024));
        assert_eq!(
            updated.firecracker_version.as_deref(),
            Some("Firecracker v1.11.0")
        );
        assert!(updated.erofs_image_boot);
        // Only a fork's memory is recorded, since only a fork is charged by
        // it, and only what its own host's node measured.
        let memory: Vec<(String, Option<i64>)> = sqlx::query_as(
            "SELECT name, memory_private_bytes FROM vms WHERE id = ANY($1) ORDER BY name",
        )
        .bind([source, fork, elsewhere])
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert_eq!(
            memory,
            [
                ("elsewhere".to_string(), None),
                ("fork".to_string(), Some(7 * 1024 * 1024)),
                ("source".to_string(), None),
            ]
        );
    }
}
