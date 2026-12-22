/// Background task that periodically polls resource metrics from UP hosts
/// and persists them in the database for resource-aware scheduling.
use anyhow::Result;
use tokio::time::{Duration, Instant, interval_at};
use tracing::warn;

use crate::model::host_gpus::{self, GpuDiscovery};
use crate::model::host_numa::{self, NumaNodeDiscovery};
use crate::model::hosts::{self, Host, HostStatus};
use crate::model::vms;
use crate::{
    App,
    grpc_client::{NodeClient, node::NodeInfo},
};

async fn handle_probe_result(env: &App, host: &Host, node_info: Result<NodeInfo>) {
    match node_info {
        Ok(info) => {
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
            if let Err(e) = host_numa::sync_numa_nodes(env.pool(), host.id, &numa_discoveries).await
            {
                warn!(
                    "Resource monitor: failed to sync NUMA topology for host {}: {}",
                    host.name, e
                );
            }
        }
        Err(e) => {
            warn!(
                "Resource monitor: failed to get node info from host {}: {}",
                host.name, e
            );

            // Only an UP host goes DOWN: a host in maintenance stays there,
            // as does one whose status changed since this tick read it.
            if let Err(update_error) =
                hosts::transition(env.pool(), host.id, &[HostStatus::Up], HostStatus::Down).await
            {
                warn!(
                    "Resource monitor: failed to mark host {} DOWN after probe failure: {}",
                    host.name, update_error
                );
            }
        }
    }
}

pub async fn start_resource_monitor(env: App) {
    let period = Duration::from_secs(30);
    let mut ticker = interval_at(Instant::now() + period, period);

    loop {
        ticker.tick().await;

        if env.maintenance_mode() {
            continue;
        }

        #[cfg(feature = "otel")]
        let _cycle_start = std::time::Instant::now();

        let up_hosts = match hosts::list_probeable(env.pool()).await {
            Ok(h) => h,
            Err(e) => {
                warn!("Resource monitor: failed to list probeable hosts: {}", e);
                continue;
            }
        };

        if up_hosts.is_empty() {
            continue;
        }

        let mut join_set = tokio::task::JoinSet::new();
        for host in up_hosts {
            let env = env.clone();
            join_set.spawn(async move {
                let client = NodeClient::new(&host.address, host.port as u16);
                handle_probe_result(&env, &host, client.get_node_info().await).await;
            });
        }
        while let Some(result) = join_set.join_next().await {
            if let Err(e) = result {
                warn!("Resource monitor: host probe task panicked: {}", e);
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
        grpc_client::node::{NodeInfo, VmMemory},
        model::{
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
