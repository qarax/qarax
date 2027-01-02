//! The NFS lease, which fences a host's VMs on its NFS pools.
//!
//! NFS pools are NFSv4 mounts (see [`super::nfs`]). On one, the lock a Cloud
//! Hypervisor VM takes on each of its disk images is the NFS server's, which
//! holds it for the host for as long as the host's NFS client renews its lease
//! there. A host that stops renewing it, dead or cut off from the server, loses
//! the lock once the lease runs out: until then, another host that asks for the
//! lock ([`is_locked`]) finds it taken, and can't start the VM. That is what
//! lets the control plane fail a VM over from a host it can't reach without an
//! operator confirming the host is off.
//!
//! A host cut off from the server alone still runs the VM. Its disk is safe:
//! the server gives the lock to another host only once it has expired this
//! host's client, whose writes it refuses from then on. But its guest and its
//! network go on, so the node kills the VMs with a disk on a pool whose lease
//! ran out. The kernel says so in `/proc/self/mountstats` (Linux 5.5 or
//! later), which the node reads without asking the server: that can't hang on
//! a server that doesn't answer.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nix::fcntl::{FcntlArg, fcntl};
use tracing::{error, warn};

use crate::rpc::node::{VmConfig, VmStatus};
use crate::vmm::VmmManager;

/// Where NFS pools are mounted, each in a directory named after its id.
const POOLS_DIR: &str = "/var/lib/qarax/pools/";

/// How often the node reads its NFS leases. The kernel counts a lease from
/// when it sent the renewal and the server from when it got it, so the kernel
/// sees the lease run out first: a node that looks this often kills the VM
/// before the server can give its lock to another host. A read takes tens of
/// microseconds.
const CHECK_INTERVAL: Duration = Duration::from_millis(100);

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

/// Whether anyone, on any host that has it over NFSv4, holds a lock on the
/// disk image at `path`: Cloud Hypervisor locks those of a VM it runs. It
/// takes no lock itself. The NFS server may hold up the answer until a host
/// that doesn't answer it has lost its lease.
pub fn is_locked(path: &Path) -> std::io::Result<bool> {
    let image = std::fs::File::open(path)?;
    // The first lock that would keep out one for writing the whole file.
    let mut lock = libc::flock {
        l_type: libc::F_WRLCK as libc::c_short,
        l_whence: libc::SEEK_SET as libc::c_short,
        l_start: 0,
        l_len: 0,
        l_pid: 0,
    };
    fcntl(&image, FcntlArg::F_OFD_GETLK(&mut lock))?;
    Ok(lock.l_type != libc::F_UNLCK as libc::c_short)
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
    let killing = Killing::default();
    let mut ticker = tokio::time::interval(CHECK_INTERVAL);
    loop {
        ticker.tick().await;
        match tokio::fs::read_to_string("/proc/self/mountstats").await {
            Ok(mountstats) => killing.start(&managers, &expired_pools(&mountstats)).await,
            Err(e) => warn!("Can't read the NFS leases in /proc/self/mountstats: {e}"),
        }
    }
}

/// The ids of the VMs being killed for a lease that ran out.
#[derive(Clone, Default)]
struct Killing(Arc<Mutex<HashSet<String>>>);

impl Killing {
    /// Start killing the VMs of `managers` that may still run and have a disk
    /// on one of the `expired` pools, but for those being killed already.
    /// It doesn't wait for the kills: a killed VMM's guest stops at once, but
    /// the VMM exits only once its NFS server answers, which may be never,
    /// and other pools' leases may run out meanwhile.
    async fn start(&self, managers: &[Arc<dyn VmmManager>], expired: &[String]) {
        if expired.is_empty() {
            return;
        }
        for manager in managers {
            let doomed = manager
                .list_vms()
                .await
                .into_iter()
                .filter(|vm| !matches!(vm.status(), VmStatus::Created | VmStatus::Shutdown))
                .filter_map(|vm| vm.config)
                .filter(|config| on_pools(config, expired))
                .map(|config| config.vm_id);
            for vm_id in doomed {
                if !self.0.lock().unwrap().insert(vm_id.clone()) {
                    continue;
                }
                error!(
                    vm_id,
                    "The NFS lease of a pool with this VM's disk ran out, so another host may start the VM: killing it here"
                );
                let (manager, killing) = (manager.clone(), self.clone());
                tokio::spawn(async move {
                    if let Err(e) = manager.force_stop_vm(&vm_id).await {
                        error!(vm_id, "Failed to kill the VM: {e}");
                    }
                    killing.0.lock().unwrap().remove(&vm_id);
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::rpc::node::{DiskConfig, VmState};
    use crate::vmm::VmmError;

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

    /// Cloud Hypervisor locks the bytes of an image, for writing or, a
    /// read-only disk's, for reading. Either keeps out a VM that writes to it.
    #[test]
    fn an_image_is_locked_while_a_hypervisor_holds_a_lock_on_it() {
        let image = tempfile::NamedTempFile::new().unwrap();
        assert!(!is_locked(image.path()).unwrap());
        for lock_type in [libc::F_WRLCK, libc::F_RDLCK] {
            let hypervisor = std::fs::File::options()
                .read(true)
                .write(true)
                .open(image.path())
                .unwrap();
            let lock = libc::flock {
                l_type: lock_type as libc::c_short,
                l_whence: libc::SEEK_SET as libc::c_short,
                l_start: 0,
                l_len: 4096,
                l_pid: 0,
            };
            fcntl(&hypervisor, FcntlArg::F_OFD_SETLK(&lock)).unwrap();
            assert!(is_locked(image.path()).unwrap());
            drop(hypervisor);
            assert!(!is_locked(image.path()).unwrap());
        }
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

    /// Running VMs, each with a disk on a pool, whose kills never end, as a
    /// VMM's exit waits on an NFS server that doesn't answer.
    struct HangingKills {
        vms: Vec<VmState>,
        killed: Mutex<Vec<String>>,
    }

    impl HangingKills {
        fn new(vms: &[(&str, &str)]) -> Self {
            let vm = |(vm_id, pool): &(&str, &str)| VmState {
                config: Some(VmConfig {
                    vm_id: vm_id.to_string(),
                    disks: vec![DiskConfig {
                        path: Some(format!("{POOLS_DIR}{pool}/disk")),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                status: VmStatus::Running.into(),
                ..Default::default()
            };
            Self {
                vms: vms.iter().map(vm).collect(),
                killed: Default::default(),
            }
        }
    }

    #[async_trait::async_trait]
    impl VmmManager for HangingKills {
        async fn list_vms(&self) -> Vec<VmState> {
            self.vms.clone()
        }
        fn vm_ids(&self) -> Vec<String> {
            unreachable!()
        }
        fn has_vm(&self, _: &str) -> bool {
            unreachable!()
        }

        async fn force_stop_vm(&self, vm_id: &str) -> Result<(), VmmError> {
            self.killed.lock().unwrap().push(vm_id.to_string());
            std::future::pending().await
        }

        async fn create_vm(&self, _: VmConfig) -> Result<VmState, VmmError> {
            unreachable!()
        }
        async fn start_vm(&self, _: &str) -> Result<(), VmmError> {
            unreachable!()
        }
        async fn stop_vm(&self, _: &str) -> Result<(), VmmError> {
            unreachable!()
        }
        async fn pause_vm(&self, _: &str) -> Result<(), VmmError> {
            unreachable!()
        }
        async fn resume_vm(&self, _: &str) -> Result<(), VmmError> {
            unreachable!()
        }
        async fn delete_vm(&self, _: &str) -> Result<(), VmmError> {
            unreachable!()
        }
        async fn get_vm_info(&self, _: &str) -> Result<VmState, VmmError> {
            unreachable!()
        }
        async fn snapshot_vm(&self, _: &str, _: &str) -> Result<(), VmmError> {
            unreachable!()
        }
        async fn restore_vm(&self, _: &str, _: &str) -> Result<(), VmmError> {
            unreachable!()
        }
        async fn suspend_vm(&self, _: &str) -> Result<(), VmmError> {
            unreachable!()
        }
        async fn wake_vm(&self, _: &str) -> Result<(), VmmError> {
            unreachable!()
        }
        async fn resume_woken(&self, _: &str) -> Result<(), VmmError> {
            unreachable!()
        }
        fn is_suspended(&self, _: &str) -> bool {
            unreachable!()
        }
        async fn suspended_vms(&self) -> Result<Vec<String>, VmmError> {
            unreachable!()
        }
        fn suspended_vm(&self, _: &str) -> crate::vmm::suspended_copy::SuspendedVm {
            unreachable!()
        }
        async fn recover_vms(&self) {
            unreachable!()
        }
        fn runtime_dir(&self) -> &Path {
            unreachable!()
        }
        fn api_socket(&self, _: &str) -> PathBuf {
            unreachable!()
        }
        async fn guest_agent_socket(&self, _: &str) -> Result<PathBuf, VmmError> {
            unreachable!()
        }
    }

    /// A VMM whose exit hangs on its NFS server holds up neither the next
    /// look at the leases nor the kill of a VM on another pool whose lease
    /// runs out meanwhile, and isn't killed again while its kill goes on.
    #[tokio::test]
    async fn a_kill_that_hangs_holds_up_no_other() {
        let manager = Arc::new(HangingKills::new(&[("a", POOL), ("b", OTHER_POOL)]));
        let managers = [manager.clone() as Arc<dyn VmmManager>];
        let killing = Killing::default();
        let looks = async {
            killing.start(&managers, &[POOL.to_string()]).await;
            killing.start(&managers, &[POOL.to_string()]).await;
            killing
                .start(&managers, &[POOL.to_string(), OTHER_POOL.to_string()])
                .await;
        };
        tokio::time::timeout(Duration::from_secs(5), looks)
            .await
            .expect("a look at the leases waited for a kill");
        let killed = async {
            while manager.killed.lock().unwrap().len() < 2 {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), killed)
            .await
            .expect("the kills never started");
        assert_eq!(*manager.killed.lock().unwrap(), ["a", "b"]);
    }
}
