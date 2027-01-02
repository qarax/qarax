//! VMM abstraction layer.
//!
//! `VmmManager` is the trait that all hypervisor backends implement.  The VM
//! service dispatches lifecycle operations to the correct backend based on the
//! `HypervisorType` field in the VM config.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;

use crate::rpc::node::{
    DiskConfig as ProtoDiskConfig, Fork, ImageFormat, NetConfig as ProtoNetConfig,
    SendMigrationRequest, VmConfig as ProtoVmConfig, VmState,
};

pub mod fork;
pub mod guest_agent;
pub mod memory;
pub mod seed;
pub mod suspend;
pub mod suspended_copy;
pub(crate) mod vms;

/// How long a VMM gets to answer a request it serves at once (its VM's
/// status, a shutdown) before it is taken to have stopped answering: far
/// longer than one takes on a loaded host. One busy with a long request (a
/// snapshot, an incoming migration) can take longer still, and the callers
/// carry on without the answer: a status query keeps the VM's last known
/// status. A status query also waits this long, and no longer, for an
/// operation that holds its VM.
pub const VMM_ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

/// Stop a VMM: `process`, if this node started it, or else the process that
/// serves its API on `api_socket` (one the node found running at startup), and
/// wait until it is gone, so that nothing it had open, such as its VM's disks,
/// is still written to.
pub(crate) async fn kill_vmm(process: Option<tokio::process::Child>, api_socket: &Path) {
    const GONE_TIMEOUT: Duration = Duration::from_secs(5);
    const POLL_INTERVAL: Duration = Duration::from_millis(10);

    if let Some(mut process) = process {
        if let Err(e) = process.kill().await {
            tracing::warn!("Failed to kill the VMM on {}: {e}", api_socket.display());
        }
        return;
    }
    let pid = match memory::listening_pid(api_socket).await {
        Ok(pid) => pid,
        // Nothing serves the socket: the VMM is gone already.
        Err(e) => {
            tracing::debug!("No VMM answers on {}: {e}", api_socket.display());
            return;
        }
    };
    // SAFETY: kill only sends a signal.
    if unsafe { nix::libc::kill(pid, nix::libc::SIGKILL) } < 0 {
        tracing::warn!(
            "Failed to kill VMM {pid}: {}",
            std::io::Error::last_os_error()
        );
        return;
    }
    let proc_dir = PathBuf::from(format!("/proc/{pid}"));
    let deadline = tokio::time::Instant::now() + GONE_TIMEOUT;
    while proc_dir.exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

#[derive(Debug, thiserror::Error)]
pub enum VmmError {
    #[error("VM {0} not found")]
    VmNotFound(String),

    #[error("VM {0} already exists")]
    VmAlreadyExists(String),

    #[error("Failed to spawn VMM process: {0}")]
    SpawnError(std::io::Error),

    #[error("Invalid configuration: {0}")]
    InvalidConfig(String),

    #[error("Process error: {0}")]
    ProcessError(String),

    #[error("TAP device error: {0}")]
    TapError(String),

    #[error("Migration error: {0}")]
    MigrationError(String),

    #[error("Storage backend error: {0}")]
    StorageError(String),

    #[error("Guest agent unavailable: {0}")]
    GuestAgentUnavailable(String),

    #[error("Guest agent error: {0}")]
    GuestAgentError(String),

    #[error("Guest agent did not answer within {0}s")]
    GuestAgentTimeout(u64),

    #[error("Operation not supported by this hypervisor: {0}")]
    Unsupported(&'static str),
}

impl From<crate::cloud_init::CloudInitError> for VmmError {
    fn from(e: crate::cloud_init::CloudInitError) -> Self {
        use crate::cloud_init::CloudInitError as E;
        match e {
            E::Io(e) => VmmError::SpawnError(e),
            E::Fat(msg) => VmmError::InvalidConfig(msg),
        }
    }
}

impl From<crate::snapshot::SnapshotDisksError> for VmmError {
    fn from(e: crate::snapshot::SnapshotDisksError) -> Self {
        use crate::snapshot::SnapshotDisksError as E;
        match e {
            E::Uncapturable(msg) => VmmError::InvalidConfig(msg),
            e @ (E::InvalidPath(..) | E::Io(..)) => VmmError::StorageError(e.to_string()),
        }
    }
}

impl From<crate::cloud_hypervisor::VmManagerError> for VmmError {
    fn from(e: crate::cloud_hypervisor::VmManagerError) -> Self {
        use crate::cloud_hypervisor::VmManagerError as E;
        match e {
            E::VmNotFound(id) => VmmError::VmNotFound(id),
            E::VmAlreadyExists(id) => VmmError::VmAlreadyExists(id),
            E::SpawnError(e) => VmmError::SpawnError(e),
            E::InvalidConfig(msg) => VmmError::InvalidConfig(msg),
            E::ProcessError(msg) => VmmError::ProcessError(msg),
            e @ E::NoAnswer(_) => VmmError::ProcessError(e.to_string()),
            E::TapError(msg) => VmmError::TapError(msg),
            E::MigrationError(msg) => VmmError::MigrationError(msg),
            E::StorageError(msg) => VmmError::StorageError(msg),
            E::GuestAgentUnavailable(msg) => VmmError::GuestAgentUnavailable(msg),
            E::SdkError(e) => VmmError::ProcessError(format!("SDK error: {}", e)),
        }
    }
}

/// Core VM lifecycle operations that all hypervisor backends must implement.
///
/// Infrastructure concerns (storage backends, networking, node info)
/// stay in `VmServiceImpl` since they are either VMM-agnostic or CH-specific.
#[async_trait]
pub trait VmmManager: Send + Sync + 'static {
    // ── Core lifecycle ──────────────────────────────────────────────────────

    async fn create_vm(&self, config: ProtoVmConfig) -> Result<VmState, VmmError>;
    async fn start_vm(&self, vm_id: &str) -> Result<(), VmmError>;
    async fn stop_vm(&self, vm_id: &str) -> Result<(), VmmError>;
    async fn force_stop_vm(&self, vm_id: &str) -> Result<(), VmmError>;
    async fn pause_vm(&self, vm_id: &str) -> Result<(), VmmError>;
    async fn resume_vm(&self, vm_id: &str) -> Result<(), VmmError>;
    async fn delete_vm(&self, vm_id: &str) -> Result<(), VmmError>;

    async fn get_vm_info(&self, vm_id: &str) -> Result<VmState, VmmError>;
    async fn list_vms(&self) -> Vec<VmState>;
    /// The ids of the VMs in [`Self::list_vms`].
    fn vm_ids(&self) -> Vec<String>;
    /// Whether the VM is one of [`Self::list_vms`].
    fn has_vm(&self, vm_id: &str) -> bool;

    // ── Snapshots ───────────────────────────────────────────────────────────

    /// Write the VM's memory and device state to the directory
    /// `destination_url` names, with its config and copies of its writable
    /// disks ([`crate::snapshot::capture`]). A running VM is paused for as long
    /// as that takes, and [`Self::get_vm_info`] doesn't report that pause; a
    /// paused one stays paused. A VM with a disk that can't be captured is
    /// refused before anything is written.
    async fn snapshot_vm(&self, vm_id: &str, destination_url: &str) -> Result<(), VmmError>;
    async fn restore_vm(&self, vm_id: &str, source_url: &str) -> Result<(), VmmError>;

    // ── Suspend ─────────────────────────────────────────────────────────────

    /// Suspend a running VM with the guest agent ([`suspend`]): write its
    /// memory and device state to the node's disk, stop its VMM, and let go
    /// of what its run held but its files. It is then none of the manager's
    /// VMs. One that fails to suspend runs on. A VM [`Self::wake_vm`] woke
    /// and that hasn't run since is suspended again from the snapshot it
    /// woke from.
    async fn suspend_vm(&self, vm_id: &str) -> Result<(), VmmError>;

    /// Suspend a running VM as [`Self::suspend_vm`] does, and keep the
    /// snapshot it wakes from in `dir` too, a new directory, as
    /// [`Self::snapshot_vm`] writes one: with its config and copies of its
    /// writable disks. One that fails to runs on, and leaves no `dir`.
    async fn checkpoint_vm(&self, _vm_id: &str, _dir: &Path) -> Result<(), VmmError> {
        Err(VmmError::Unsupported("checkpoint_vm"))
    }

    /// Restore a suspended VM, paused, for its firewall to come first, from
    /// its snapshot, which stays until [`Self::resume_woken`]. It stays
    /// suspended when this fails.
    async fn wake_vm(&self, vm_id: &str) -> Result<(), VmmError>;

    /// Resume a VM [`Self::wake_vm`] woke, its snapshot gone, and give its
    /// guest the notice a fork's gets, which sets its clock.
    async fn resume_woken(&self, vm_id: &str) -> Result<(), VmmError>;

    /// Whether `vm_id` is suspended on this node, or woken and not resumed.
    fn is_suspended(&self, vm_id: &str) -> bool;

    /// The VMs for which [`Self::is_suspended`]. One that is being suspended
    /// is among them before it leaves [`Self::list_vms`], and one that wakes
    /// is in that before it leaves these.
    async fn suspended_vms(&self) -> Result<Vec<String>, VmmError>;

    /// Where this node has `vm_id` while it is suspended.
    fn suspended_vm(&self, vm_id: &str) -> suspended_copy::SuspendedVm;

    // ── Recovery ────────────────────────────────────────────────────────────

    /// Scan for surviving VMM processes and reconnect to them on node restart.
    async fn recover_vms(&self);

    // ── Runtime info ────────────────────────────────────────────────────────

    fn runtime_dir(&self) -> &Path;

    /// The socket the VM's hypervisor serves its API on.
    fn api_socket(&self, vm_id: &str) -> PathBuf;

    // ── Operations with default Unsupported responses ───────────────────────
    // Cloud Hypervisor supports all of these; Firecracker returns Unsupported.

    async fn add_network_device(
        &self,
        _vm_id: &str,
        _config: &ProtoNetConfig,
    ) -> Result<(), VmmError> {
        Err(VmmError::Unsupported("add_network_device"))
    }

    async fn remove_network_device(&self, _vm_id: &str, _device_id: &str) -> Result<(), VmmError> {
        Err(VmmError::Unsupported("remove_network_device"))
    }

    async fn add_disk_device(
        &self,
        _vm_id: &str,
        _config: &ProtoDiskConfig,
    ) -> Result<(), VmmError> {
        Err(VmmError::Unsupported("add_disk_device"))
    }

    async fn remove_disk_device(&self, _vm_id: &str, _device_id: &str) -> Result<(), VmmError> {
        Err(VmmError::Unsupported("remove_disk_device"))
    }

    async fn resize_vm(
        &self,
        _vm_id: &str,
        _desired_vcpus: Option<i32>,
        _desired_ram: Option<i64>,
    ) -> Result<(), VmmError> {
        Err(VmmError::Unsupported("resize_vm"))
    }

    async fn resize_disk(
        &self,
        _vm_id: &str,
        _disk_id: &str,
        _path: &str,
        _new_size: i64,
        _image_format: ImageFormat,
    ) -> Result<(), VmmError> {
        Err(VmmError::Unsupported("resize_disk"))
    }

    async fn receive_migration(
        &self,
        _vm_id: &str,
        _config: ProtoVmConfig,
        _port: u16,
    ) -> Result<String, VmmError> {
        Err(VmmError::Unsupported("receive_migration"))
    }

    async fn send_migration(&self, _req: &SendMigrationRequest) -> Result<(), VmmError> {
        Err(VmmError::Unsupported("send_migration"))
    }

    /// The host end of a running VM's guest-agent vsock.
    async fn guest_agent_socket(&self, vm_id: &str) -> Result<PathBuf, VmmError>;

    /// Load `forks`, new VMs that continue from `source_id`'s current state,
    /// each with its own NICs, and leave them paused, for their firewall to
    /// come first. The source keeps running. Either all of them load or none
    /// is left. Returns the source's config as they continue from it, for
    /// [`VmmManager::resume_forks`].
    async fn fork_vm(&self, _source_id: &str, _forks: &[Fork]) -> Result<ProtoVmConfig, VmmError> {
        Err(VmmError::Unsupported("fork_vm"))
    }

    /// Load forks of `seed_id`, a seed, paused as [`VmmManager::fork_vm`]
    /// leaves them, from the snapshot of the seed the node keeps, taking it at
    /// the seed's first fork as a seed ([`seed::KeptSnapshot`]): they continue
    /// from the seed's state then, not its current one. Either all of them
    /// load or none is left.
    async fn fork_seed(&self, _seed_id: &str, _forks: &[Fork]) -> Result<ProtoVmConfig, VmmError> {
        Err(VmmError::Unsupported("fork_seed"))
    }

    /// Load forks of `source_id`, paused as [`VmmManager::fork_vm`] leaves
    /// them, from `snapshot`, the directory of a snapshot
    /// [`VmmManager::snapshot_vm`] took of it. The source needn't run, nor be
    /// one of the manager's VMs. Either all of them load or none is left.
    async fn fork_snapshot(
        &self,
        _source_id: &str,
        _snapshot: &Path,
        _forks: &[Fork],
    ) -> Result<ProtoVmConfig, VmmError> {
        Err(VmmError::Unsupported("fork_snapshot"))
    }

    /// Resume `forks`, loaded from a source whose config was `source`, and
    /// tell each one's guest that it is a fork, its NICs' addresses and its
    /// identity.
    async fn resume_forks(&self, _source: &ProtoVmConfig, _forks: &[Fork]) -> Result<(), VmmError> {
        Err(VmmError::Unsupported("resume_forks"))
    }

    async fn get_vm_counters(
        &self,
        _vm_id: &str,
    ) -> Result<HashMap<String, HashMap<String, i64>>, VmmError> {
        Err(VmmError::Unsupported("get_vm_counters"))
    }

    async fn get_console_pty_path(&self, _vm_id: &str) -> Result<Option<String>, VmmError> {
        Err(VmmError::Unsupported("get_console_pty_path"))
    }

    async fn is_vm_process_alive(&self, _vm_id: &str) -> bool {
        false
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use std::sync::Arc;
    use std::time::Duration;

    use std::sync::atomic::{AtomicBool, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{UnixListener, UnixStream};
    use tokio::sync::{Notify, watch};

    /// Longer than a request to a VMM that doesn't answer takes to be given
    /// up, even on a loaded machine.
    pub(crate) const PAST_VMM_ANSWER_TIMEOUT: Duration =
        Duration::from_secs(super::VMM_ANSWER_TIMEOUT.as_secs() + 5);

    /// Serves `listener` as a VMM that answers each request with the JSON
    /// `answer` holds, and while it holds none, as one that has stopped
    /// answering: it takes requests and answers none, and notifies the
    /// returned `Notify` of each.
    pub(crate) fn serve_vmm(
        listener: UnixListener,
        answer: watch::Receiver<Option<String>>,
    ) -> Arc<Notify> {
        let asked = Arc::new(Notify::new());
        let notify_asked = asked.clone();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let (asked, answer) = (notify_asked.clone(), answer.clone());
                tokio::spawn(async move {
                    let mut request = vec![0; 4096];
                    // One connection can carry several requests (an SDK handle's does).
                    while let Ok(1..) = stream.read(&mut request).await {
                        let body = answer.borrow().clone();
                        let Some(body) = body else {
                            asked.notify_one();
                            return std::future::pending().await;
                        };
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        stream.write_all(response.as_bytes()).await.unwrap();
                    }
                });
            }
        });
        asked
    }

    /// The VM of a VMM that [`serve_pausable_vmm`] serves.
    #[derive(Default)]
    pub(crate) struct PausableVm {
        pub(crate) paused: AtomicBool,
        /// Whether the VMM refuses the next pause, though the VM runs.
        pub(crate) refuse_next_pause: AtomicBool,
        /// Notified when the VMM is asked for a snapshot, which it answers
        /// once `finish_snapshot` is notified.
        pub(crate) snapshot_asked: Notify,
        pub(crate) finish_snapshot: Notify,
    }

    /// What a request asks a VMM that [`serve_pausable_vmm`] serves.
    pub(crate) enum Asked {
        Pause,
        Resume,
        Snapshot,
        Shutdown,
        Status,
    }

    /// Serves `listener` as a VMM that pauses and resumes `vm` when asked,
    /// refusing to pause a paused VM or resume a running one as the real ones
    /// do, and answers a status query with `status(paused)`. `asked` reads
    /// a request's method, path and body.
    pub(crate) fn serve_pausable_vmm(
        listener: UnixListener,
        vm: Arc<PausableVm>,
        asked: fn(&str, &str, &str) -> Asked,
        status: fn(bool) -> String,
    ) {
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let vm = vm.clone();
                tokio::spawn(async move {
                    let mut received = Vec::new();
                    // One connection can carry several requests (an SDK handle's does).
                    while let Some((method, path, body)) =
                        read_request(&mut stream, &mut received).await
                    {
                        let answer = match asked(&method, &path, &body) {
                            Asked::Pause if vm.refuse_next_pause.swap(false, Ordering::SeqCst) => {
                                Err(false)
                            }
                            Asked::Pause => vm
                                .paused
                                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                                .map(|_| String::new()),
                            Asked::Resume => vm
                                .paused
                                .compare_exchange(true, false, Ordering::SeqCst, Ordering::SeqCst)
                                .map(|_| String::new()),
                            Asked::Snapshot => {
                                vm.snapshot_asked.notify_one();
                                vm.finish_snapshot.notified().await;
                                Ok(String::new())
                            }
                            Asked::Shutdown => Ok(String::new()),
                            Asked::Status => Ok(status(vm.paused.load(Ordering::SeqCst))),
                        };
                        let (code, body) = match answer {
                            Ok(body) => ("200 OK", body),
                            Err(_) => ("400 Bad Request", String::new()),
                        };
                        let response = format!(
                            "HTTP/1.1 {code}\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        stream.write_all(response.as_bytes()).await.unwrap();
                    }
                });
            }
        });
    }

    /// The method, path and body of the next HTTP request on `stream`, of
    /// which `received` holds what was read past the last one.
    async fn read_request(
        stream: &mut UnixStream,
        received: &mut Vec<u8>,
    ) -> Option<(String, String, String)> {
        loop {
            if let Some(head_end) = received.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&received[..head_end]).into_owned();
                let length = head
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .map_or(0, |(_, value)| value.trim().parse::<usize>().unwrap());
                let end = head_end + 4 + length;
                if received.len() >= end {
                    let body = String::from_utf8_lossy(&received[head_end + 4..end]).into_owned();
                    received.drain(..end);
                    let mut request_line = head.split_whitespace();
                    let method = request_line.next().unwrap().to_string();
                    let path = request_line.next().unwrap().to_string();
                    return Some((method, path, body));
                }
            }
            let mut chunk = [0; 4096];
            match stream.read(&mut chunk).await {
                Ok(size @ 1..) => received.extend_from_slice(&chunk[..size]),
                _ => return None,
            }
        }
    }
}
