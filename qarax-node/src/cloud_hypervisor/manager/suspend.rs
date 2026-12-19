//! Suspending a Cloud Hypervisor VM ([`crate::vmm::suspend`]): its snapshot
//! goes in `<vm>.suspended`, and waking it restores that copy-on-write, as a
//! fork restores its source's ([`super::fork`]): from `<vm>.fork`, links to
//! the snapshot's files, which it needs for as long as it runs.

use super::*;
use crate::vmm::VmmError;
use crate::vmm::fork::{check_forkable, send_fork_notice};
use crate::vmm::suspend::{self, Taking};

impl VmManager {
    /// Where a suspended VM's snapshot is.
    pub(super) fn suspended_dir(&self, vm_id: &str) -> PathBuf {
        self.runtime_dir.join(format!("{vm_id}.suspended"))
    }

    pub(super) fn is_suspended(&self, vm_id: &str) -> bool {
        self.suspended_dir(vm_id).is_dir()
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
        let taken = if vm.woken {
            Ok(())
        } else {
            self.snapshot_to_suspend(vm_id, &vm).await
        };
        if let Err(e) = taken {
            *slot = Some(vm);
            return Err(e);
        }
        self.vms.remove(vm_id);
        drop(slot);
        self.release(vm_id, vm).await;
        info!("VM {vm_id} suspended");
        Ok(())
    }

    /// Pause `vm`, which runs, and write its snapshot to its suspended
    /// directory. It runs on if that fails.
    async fn snapshot_to_suspend(&self, vm_id: &str, vm: &VmInstance) -> Result<(), VmmError> {
        check_forkable(&vm.config())?;
        if vm.status() != VmStatus::Running {
            return Err(VmmError::ProcessError("VM is not running".into()));
        }
        Self::send_api_request(&vm.socket_path, "PUT", "/api/v1/vm.pause", None).await?;
        let taken = self.write_snapshot(vm_id, &vm.socket_path).await;
        if taken.is_err() {
            Self::send_api_request(&vm.socket_path, "PUT", "/api/v1/vm.resume", None)
                .await
                .inspect_err(|_| vm.set_status(VmStatus::Paused))?;
        }
        taken
    }

    /// Write the snapshot of `vm_id`, paused, whose Cloud Hypervisor serves
    /// `socket_path`, to its suspended directory.
    async fn write_snapshot(&self, vm_id: &str, socket_path: &PathBuf) -> Result<(), VmmError> {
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
        taking.keep().await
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
