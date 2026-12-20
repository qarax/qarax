//! The NFS lease, which fences a host's VMs on its NFS pools.
//!
//! NFS pools are NFSv4 mounts (see [`super::nfs`]). On one, the lock a Cloud
//! Hypervisor VM takes on each of its disk images is the NFS server's, which
//! holds it for the host for as long as the host's NFS client renews its lease
//! there. A host that stops renewing it, dead or cut off from the server, loses
//! the lock once the lease runs out: until then, another host's start of the VM
//! fails on the lock, and after it, the start gets the lock. That is what lets
//! the control plane fail a VM over from a host it can't reach without an
//! operator confirming the host is off.
//!
//! A host cut off from the server alone still runs the VM. Its disk is safe:
//! the server gives the lock to another host only once it has expired this
//! host's client, whose writes it refuses from then on. But its guest and its
//! network go on, so the node kills the VMs with a disk on a pool whose lease
//! ran out. The kernel says so in `/proc/self/mountstats` (Linux 5.5 or
//! later), which the node reads without asking the server: that can't hang on
//! a server that doesn't answer.

use std::sync::Arc;
use std::time::Duration;

use futures::future::join_all;
use tracing::{error, warn};

use crate::rpc::node::{VmConfig, VmStatus};
use crate::vmm::VmmManager;

/// Where NFS pools are mounted, each in a directory named after its id.
const POOLS_DIR: &str = "/var/lib/qarax/pools/";

/// How often the node reads its NFS leases: many times within the shortest
/// lease a server gives (10 s).
const CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// The ids of the pools whose NFS lease has run out, from `mountstats`, the
/// text of `/proc/self/mountstats`. Each NFSv4 mount's `nfsv4:` line says
/// for how many seconds the lease has been expired (`lease_expired`, 0 while
/// it holds).
pub fn expired_pools(mountstats: &str) -> Vec<String> {
    let mut expired = Vec::new();
    // The pool of the mount whose lines these are, while it is an NFSv4 one.
    let mut pool = None;
    for line in mountstats.lines() {
        if let Some(device) = line.strip_prefix("device ") {
            pool = device
                .split_once(" mounted on ")
                .and_then(|(_, mount)| mount.split_once(" with fstype nfs4 "))
                .and_then(|(mount_point, _)| mount_point.strip_prefix(POOLS_DIR));
            continue;
        }
        let Some(pool_id) = pool else { continue };
        let Some(fields) = line.trim_start().strip_prefix("nfsv4:") else {
            continue;
        };
        let expired_secs = fields
            .trim()
            .split(',')
            .find_map(|field| field.strip_prefix("lease_expired="))
            .and_then(|secs| secs.parse::<u64>().ok());
        if expired_secs.is_some_and(|secs| secs > 0) {
            expired.push(pool_id.to_string());
        }
    }
    expired
}

/// Whether `config` has a disk on one of `pools`.
fn on_pools(config: &VmConfig, pools: &[String]) -> bool {
    config
        .disks
        .iter()
        .filter_map(|disk| disk.path.as_deref())
        .any(|path| {
            pools.iter().any(|pool_id| {
                path.strip_prefix(POOLS_DIR)
                    .and_then(|rest| rest.strip_prefix(pool_id.as_str()))
                    .is_some_and(|rest| rest.starts_with('/'))
            })
        })
}

/// Kill, for as long as the node runs, the VMs of `managers` that may still
/// run and have a disk on a pool whose NFS lease ran out.
pub async fn fence_vms(managers: Vec<Arc<dyn VmmManager>>) {
    let mut ticker = tokio::time::interval(CHECK_INTERVAL);
    loop {
        ticker.tick().await;
        let mountstats = match tokio::fs::read_to_string("/proc/self/mountstats").await {
            Ok(text) => text,
            Err(e) => {
                warn!("Can't read the NFS leases in /proc/self/mountstats: {e}");
                continue;
            }
        };
        let expired = expired_pools(&mountstats);
        if expired.is_empty() {
            continue;
        }
        for manager in &managers {
            let doomed: Vec<String> = manager
                .list_vms()
                .await
                .into_iter()
                .filter(|vm| !matches!(vm.status(), VmStatus::Created | VmStatus::Shutdown))
                .filter_map(|vm| vm.config)
                .filter(|config| on_pools(config, &expired))
                .map(|config| config.vm_id)
                .collect();
            join_all(doomed.iter().map(|vm_id| async move {
                error!(
                    vm_id,
                    "The NFS lease of a pool with this VM's disk ran out, so another host may start the VM: killing it here"
                );
                if let Err(e) = manager.force_stop_vm(vm_id).await {
                    error!(vm_id, "Failed to kill the VM: {e}");
                }
            }))
            .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::node::DiskConfig;

    const POOL: &str = "753ff67e-b443-4e25-a4ed-7b0d2529a8dd";
    const OTHER_POOL: &str = "00695111-c5e5-4e7d-9b36-fee8532da778";

    /// `/proc/self/mountstats` with an NFSv4 mount of `POOL` whose lease
    /// expired `expired` seconds ago, after an NFSv3 one of `OTHER_POOL`,
    /// which has no lease, and the root.
    fn mountstats(expired: u64) -> String {
        format!(
            "device /dev/nvme0n1p1 mounted on / with fstype ext4\n\
             device nfs-server:/nfs-export mounted on /var/lib/qarax/pools/{OTHER_POOL} with fstype nfs statvers=1.1\n\
             \topts:\trw,vers=3,rsize=1048576,wsize=1048576,namlen=255,acregmin=3\n\
             \tage:\t42\n\
             device 172.31.15.36:/srv/nfs-export mounted on /var/lib/qarax/pools/{POOL} with fstype nfs4 statvers=1.1\n\
             \topts:\trw,vers=4.2,rsize=1048576,wsize=1048576,namlen=255,acregmin=3\n\
             \tage:\t42\n\
             \timpl_id:\tname='',domain='',date='0,0'\n\
             \tcaps:\tcaps=0x3ffbffff,wtmult=512,dtsize=1048576,bsize=0,namlen=255\n\
             \tnfsv4:\tbm0=0xfdffbfff,bm1=0xf9be3e,bm2=0x68800,acl=0x3,sessions,pnfs=not configured,lease_time=90,lease_expired={expired}\n\
             \tsec:\tflavor=1,pseudoflavor=1\n\
             device proc mounted on /proc with fstype proc\n"
        )
    }

    #[test]
    fn a_pool_is_expired_once_its_lease_has_run_out() {
        assert!(expired_pools(&mountstats(0)).is_empty());
        assert_eq!(expired_pools(&mountstats(3)), vec![POOL.to_string()]);
    }

    #[test]
    fn a_vm_is_on_the_pools_its_disks_are_on() {
        let vm = |path: &str| VmConfig {
            disks: vec![
                DiskConfig {
                    path: Some("/var/lib/qarax/erofs/image.erofs".to_string()),
                    ..Default::default()
                },
                DiskConfig {
                    path: Some(path.to_string()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let pools = [POOL.to_string()];
        assert!(on_pools(&vm(&format!("{POOLS_DIR}{POOL}/disk")), &pools));
        assert!(!on_pools(
            &vm(&format!("{POOLS_DIR}{OTHER_POOL}/disk")),
            &pools
        ));
        // A pool whose id starts like another's isn't that one.
        assert!(!on_pools(&vm(&format!("{POOLS_DIR}{POOL}0/disk")), &pools));
    }
}
