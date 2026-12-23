//! Suspending a Cloud Hypervisor VM ([`crate::vmm::suspend`]): its snapshot
//! goes in `<vm>.suspended`, and waking it restores that copy-on-write, as a
//! fork restores its source's ([`super::fork`]): from `<vm>.fork`, links to
//! the snapshot's files, which it needs for as long as it runs.
//!
//! A checkpoint keeps the snapshot a VM is suspended with, for the VM to wake
//! from at once. Cloud Hypervisor writes the snapshot of a VM restored
//! copy-on-write as a reflink of the memory file it runs from and the pages
//! the guest changed since, so on a filesystem with reflinks each checkpoint
//! after a VM's first takes the disk of what changed since the one before, and
//! holds all of the VM's memory all the same: any of them can go. Elsewhere
//! each takes the VM's memory size.

use std::ops::Range;

use tokio::sync::MutexGuard;

use super::*;
use crate::vmm::VmmError;
use crate::vmm::fork::{blocking, check_forkable, send_fork_notice};
use crate::vmm::memory::{listening_pid, mapped_pages, read_ahead};
use crate::vmm::suspend::{self, Taking};
use crate::vmm::suspended_copy::SuspendedVm;

/// The file of a Cloud Hypervisor snapshot that holds the VM's memory.
const MEMORY_FILE: &str = "memory-ranges";

/// What a suspended VM's snapshot is named, after the VM's ID.
const SUSPENDED: &str = ".suspended";

impl VmManager {
    /// Where a suspended VM's snapshot is.
    pub(super) fn suspended_dir(&self, vm_id: &str) -> PathBuf {
        self.runtime_dir.join(format!("{vm_id}{SUSPENDED}"))
    }

    pub(super) fn is_suspended(&self, vm_id: &str) -> bool {
        self.suspended_dir(vm_id).is_dir()
    }

    /// See [`crate::vmm::VmmManager::suspended_vms`].
    pub(super) async fn suspended_vms(&self) -> Result<Vec<String>, VmmError> {
        suspend::vms_in(&self.runtime_dir, SUSPENDED).await
    }

    /// See [`crate::vmm::VmmManager::suspended_vm`].
    pub(super) fn suspended_vm(&self, vm_id: &str) -> SuspendedVm {
        SuspendedVm {
            snapshot: self.suspended_dir(vm_id),
            memory: MEMORY_FILE,
            config: self.config_path(vm_id),
            optional: [self.cloud_init_seed_path(vm_id), self.initramfs_path(vm_id)],
        }
    }

    /// Suspend `vm_id` (see [`crate::vmm::VmmManager::suspend_vm`]).
    pub(super) async fn suspend(&self, vm_id: &str) -> Result<(), VmmError> {
        let not_found = || VmmError::VmNotFound(vm_id.to_string());
        let entry = self
            .vms
            .get(vm_id, |vm| vm.instance.clone())
            .ok_or_else(not_found)?;
        let mut slot = entry.lock().await;
        let vm = slot.take().ok_or_else(not_found)?;
        // One woken and not resumed since is as its snapshot has it.
        let saved = if vm.woken {
            Ok(())
        } else {
            self.snapshot_to_suspend(vm_id, &vm).await
        };
        self.stop_once_saved(vm_id, slot, vm, saved).await?;
        info!("VM {vm_id} suspended");
        Ok(())
    }

    /// Suspend `vm_id` and keep its snapshot in `dir` (see
    /// [`crate::vmm::VmmManager::checkpoint_vm`]).
    pub(super) async fn checkpoint(&self, vm_id: &str, dir: &Path) -> Result<(), VmmError> {
        let not_found = || VmmError::VmNotFound(vm_id.to_string());
        let entry = self
            .vms
            .get(vm_id, |vm| vm.instance.clone())
            .ok_or_else(not_found)?;
        let mut slot = entry.lock().await;
        let vm = slot.take().ok_or_else(not_found)?;
        let saved = self.snapshot_to_checkpoint(vm_id, &vm, dir).await;
        self.stop_once_saved(vm_id, slot, vm, saved).await?;
        info!("VM {vm_id} suspended, a checkpoint in {}", dir.display());
        Ok(())
    }

    /// Stop `vm`, taken out of its `slot`, now that its suspended directory
    /// has it: it is none of the manager's VMs any more. If saving it failed,
    /// it runs on, back in its slot.
    async fn stop_once_saved(
        &self,
        vm_id: &str,
        mut slot: MutexGuard<'_, Option<VmInstance>>,
        vm: VmInstance,
        saved: Result<(), VmmError>,
    ) -> Result<(), VmmError> {
        if let Err(e) = saved {
            *slot = Some(vm);
            return Err(e);
        }
        self.vms.remove(vm_id);
        drop(slot);
        self.release(vm_id, vm).await;
        Ok(())
    }

    /// Pause `vm` and write its snapshot to its suspended directory. It runs
    /// on if that fails.
    async fn snapshot_to_suspend(&self, vm_id: &str, vm: &VmInstance) -> Result<(), VmmError> {
        check_forkable(&vm.config())?;
        Self::pause_to_save(vm, async || {
            self.write_snapshot(vm_id, &vm.socket_path)
                .await?
                .keep()
                .await
        })
        .await
    }

    /// Pause `vm` and write its snapshot to its suspended directory and to
    /// `dir`, a new directory, with its writable disks and config there as a
    /// snapshot has them. It runs on, and `dir` is gone, if that fails.
    async fn snapshot_to_checkpoint(
        &self,
        vm_id: &str,
        vm: &VmInstance,
        dir: &Path,
    ) -> Result<(), VmmError> {
        let config = vm.config();
        check_forkable(&config)?;
        crate::snapshot::check_disks(&config)?;
        self.write_back_sources(vm_id, &config).await?;
        let touched = self.touched_memory(vm_id, &vm.socket_path).await;
        let new_dir = dir.to_path_buf();
        blocking("creating the checkpoint's directory", move || {
            if let Some(parent) = new_dir.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::create_dir(&new_dir)
        })
        .await?;

        let saved = Self::pause_to_save(vm, async || {
            let taking = self.write_snapshot(vm_id, &vm.socket_path).await?;
            read_ahead(&taking.path().join(MEMORY_FILE), touched).await;
            let (from, to) = (taking.path().to_path_buf(), dir.to_path_buf());
            blocking("keeping the checkpoint", move || {
                crate::snapshot::link_vm_files(&from, &to)
            })
            .await?;
            crate::snapshot::capture(&dir.display().to_string(), config).await?;
            taking.place().await
        })
        .await;
        if saved.is_err()
            && let Err(e) = tokio::fs::remove_dir_all(dir).await
        {
            warn!("Failed to remove {}: {e}", dir.display());
        }
        saved
    }

    /// Write back, while `vm_id` runs, the files a checkpoint of it clones: the
    /// memory file it was restored from, if it was, and its writable disks. A
    /// clone waits for its source's dirty pages, and one of the memory file a
    /// VM just woke from has all that its guest changed before: seconds, on a
    /// slow disk, which the guest would be paused for.
    async fn write_back_sources(
        &self,
        vm_id: &str,
        config: &ProtoVmConfig,
    ) -> Result<(), VmmError> {
        let (restored_from, config) = (self.fork_dir(vm_id), config.clone());
        blocking("writing back what the checkpoint clones", move || {
            match std::fs::read_dir(&restored_from) {
                Ok(entries) => {
                    for entry in entries {
                        crate::storage::files::write_back(&entry?.path())?;
                    }
                }
                // It booted: its memory is all its own.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            crate::snapshot::write_back_disks(&config)
        })
        .await
    }

    /// The parts of its memory `vm_id`, whose Cloud Hypervisor serves
    /// `api_socket`, has touched since it was restored, for its checkpoint to
    /// read ahead: the page cache has them for the file the VM runs from, not
    /// for the reflink it goes on from, and a guest that reads them back one
    /// at a time stands still for seconds on a busy disk.
    async fn touched_memory(&self, vm_id: &str, api_socket: &Path) -> Vec<Range<u64>> {
        let restored_from = self.fork_dir(vm_id).join(MEMORY_FILE);
        if !restored_from.exists() {
            // It booted: Cloud Hypervisor writes all of its memory, through
            // the page cache.
            return Vec::new();
        }
        let touched = async {
            let pid = listening_pid(api_socket).await?;
            mapped_pages(pid.cast_unsigned(), &restored_from).await
        };
        touched.await.unwrap_or_else(|e| {
            warn!("Failed to read the pages VM {vm_id} touched: {e}");
            Vec::new()
        })
    }

    /// Pause `vm`, which runs, for `save` to put it on the disk. It stays
    /// paused, for its Cloud Hypervisor to be stopped, unless that fails: then
    /// it runs on.
    async fn pause_to_save(
        vm: &VmInstance,
        save: impl AsyncFnOnce() -> Result<(), VmmError>,
    ) -> Result<(), VmmError> {
        if vm.status() != VmStatus::Running {
            return Err(VmmError::ProcessError("VM is not running".into()));
        }
        Self::pause_guest(&vm.socket_path).await?;
        let saved = save().await;
        if saved.is_err() {
            Self::send_api_request(&vm.socket_path, "PUT", "/api/v1/vm.resume", None)
                .await
                .inspect_err(|_| vm.set_status(VmStatus::Paused))?;
        }
        saved
    }

    /// Write the snapshot of `vm_id`, paused, whose Cloud Hypervisor serves
    /// `socket_path`, next to its suspended directory.
    async fn write_snapshot(&self, vm_id: &str, socket_path: &PathBuf) -> Result<Taking, VmmError> {
        let taking = Taking::new(&self.suspended_dir(vm_id)).await?;
        let body = serde_json::json!({
            "destination_url": format!("file://{}", taking.path().display())
        })
        .to_string();
        Self::send_api_request_without_deadline(
            socket_path,
            "PUT",
            "/api/v1/vm.snapshot",
            Some(&body),
        )
        .await?;
        Ok(taking)
    }

    /// Wake `vm_id` (see [`crate::vmm::VmmManager::wake_vm`]).
    pub(super) async fn wake(&self, vm_id: &str) -> Result<(), VmmError> {
        if !self.is_suspended(vm_id) {
            return Err(VmmError::VmNotFound(vm_id.to_string()));
        }
        let adding = self
            .vms
            .reserve(vec![vm_id.to_string()])
            .map_err(VmmError::VmAlreadyExists)?;
        let config = self.load_persisted_vm_config(vm_id).await?.ok_or_else(|| {
            VmmError::InvalidConfig(format!("suspended VM {vm_id} has no config"))
        })?;
        let mut instance = self
            .restore_paused(vm_id, config, &self.suspended_dir(vm_id))
            .await?;
        instance.woken = true;
        // Its new TAPs, for a restart of the node to find.
        self.persist_config(vm_id, &instance.config()).await;
        adding.finish([(vm_id.to_string(), ManagedVm::new(instance))]);
        info!("VM {vm_id} woken, paused");
        Ok(())
    }

    /// Resume `vm_id`, which [`Self::wake`] woke (see
    /// [`crate::vmm::VmmManager::resume_woken`]).
    pub(super) async fn resume_woken(&self, vm_id: &str) -> Result<(), VmmError> {
        {
            let mut vm = self.lock_vm(vm_id).await?;
            if !vm.woken {
                return Err(VmmError::ProcessError(format!("VM {vm_id} wasn't woken")));
            }
            // From here on it runs, and the snapshot it woke from is behind
            // it.
            suspend::remove(&self.suspended_dir(vm_id)).await?;
            vm.woken = false;
        }
        VmManager::resume_vm(self, vm_id).await?;
        send_fork_notice(&self.vsock_socket_path(vm_id)).await
    }
}
