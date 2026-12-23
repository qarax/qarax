//! Suspending a Firecracker VM ([`crate::vmm::suspend`]): a full snapshot of
//! it goes in `<vm>.fc.suspended`, and waking it loads that with the `File`
//! memory backend, as a fork loads its source's ([`super::fork`]): it maps
//! the memory image privately, which outlives its name once it runs.

use firecracker_rust_sdk::models::snapshot_create_params::SnapshotType;

use super::*;
use crate::vmm::fork::{check_forkable, send_fork_notice};
use crate::vmm::suspend::{self, Taking};
use crate::vmm::suspended_copy::SuspendedVm;

/// The file of a Firecracker snapshot that holds the VM's memory.
const MEMORY_FILE: &str = "mem.snap";

/// What a suspended VM's snapshot is named, after the VM's ID.
const SUSPENDED: &str = ".fc.suspended";

impl FirecrackerManager {
    /// Where a suspended VM's snapshot is.
    pub(super) fn suspended_dir(&self, vm_id: &str) -> PathBuf {
        self.runtime_dir.join(format!("{vm_id}{SUSPENDED}"))
    }

    pub(super) fn is_suspended(&self, vm_id: &str) -> bool {
        self.suspended_dir(vm_id).is_dir()
    }

    /// See [`VmmManager::suspended_vms`].
    pub(super) async fn suspended_vms(&self) -> Result<Vec<String>, VmmError> {
        suspend::vms_in(&self.runtime_dir, SUSPENDED).await
    }

    /// See [`VmmManager::suspended_vm`].
    pub(super) fn suspended_vm(&self, vm_id: &str) -> SuspendedVm {
        SuspendedVm {
            snapshot: self.suspended_dir(vm_id),
            memory: MEMORY_FILE,
            config: self.config_path(vm_id),
            optional: [self.cloud_init_seed_path(vm_id), self.initramfs_path(vm_id)],
        }
    }

    /// Suspend `vm_id` (see [`VmmManager::suspend_vm`]).
    pub(super) async fn suspend(&self, vm_id: &str) -> Result<(), VmmError> {
        let not_found = || VmmError::VmNotFound(vm_id.to_string());
        let entry = self
            .vms
            .get(vm_id, |vm| vm.instance.clone())
            .ok_or_else(not_found)?;
        let mut slot = entry.lock().await;
        let mut vm = slot.take().ok_or_else(not_found)?;
        // One woken and not resumed since is as its snapshot has it.
        let taken = if vm.woken {
            Ok(())
        } else {
            self.snapshot_to_suspend(vm_id, &mut vm).await
        };
        if let Err(e) = taken {
            vm.published.send_replace(vm.phase.status());
            *slot = Some(vm);
            return Err(e);
        }
        self.vms.remove(vm_id);
        drop(slot);
        self.release(vm).await;
        info!("FC: VM {vm_id} suspended");
        Ok(())
    }

    /// Pause `vm`, which runs, and write a full snapshot of it to its
    /// suspended directory. It runs on if that fails.
    async fn snapshot_to_suspend(
        &self,
        vm_id: &str,
        vm: &mut FcVmInstance,
    ) -> Result<(), VmmError> {
        check_forkable(&vm.proto_config)?;
        let (micro_vm, state) = vm.live("VM is not running")?;
        if *state != LiveState::Running {
            return Err(VmmError::ProcessError("VM is not running".into()));
        }
        micro_vm
            .patch_vm(&Vm::new(FcVmState::Paused))
            .await
            .map_err(sdk_err)?;
        *state = LiveState::Paused;
        let taken = self.write_snapshot(vm_id, micro_vm).await;
        if taken.is_err() {
            micro_vm
                .patch_vm(&Vm::new(FcVmState::Resumed))
                .await
                .map_err(sdk_err)?;
            *state = LiveState::Running;
        }
        taken
    }

    /// Write a full snapshot of `vm_id`, paused, whose Firecracker is
    /// `micro_vm`, to its suspended directory.
    async fn write_snapshot(
        &self,
        vm_id: &str,
        micro_vm: &mut MicroVm<'static>,
    ) -> Result<(), VmmError> {
        let taking = Taking::new(&self.suspended_dir(vm_id)).await?;
        micro_vm
            .create_snapshot(&SnapshotCreateParams {
                mem_file_path: taking.path().join(MEMORY_FILE).display().to_string(),
                snapshot_path: taking.path().join("vm.snap").display().to_string(),
                snapshot_type: Some(SnapshotType::Full),
                // Taking::keep writes them to the disk.
                sync_snapshot_files: Some(false),
            })
            .await
            .map_err(sdk_err)?;
        taking.keep().await
    }

    /// Wake `vm_id` (see [`VmmManager::wake_vm`]).
    pub(super) async fn wake(&self, vm_id: &str) -> Result<(), VmmError> {
        if !self.is_suspended(vm_id) {
            return Err(VmmError::VmNotFound(vm_id.to_string()));
        }
        let adding = self
            .vms
            .reserve(vec![vm_id.to_string()])
            .map_err(VmmError::VmAlreadyExists)?;
        let mut config = self.load_persisted_config(vm_id).await?.ok_or_else(|| {
            VmmError::InvalidConfig(format!("suspended VM {vm_id} has no config"))
        })?;
        // Its TAPs went with its last run: it gets new ones, of the same names.
        for net in &mut config.networks {
            if net.tap.as_deref().is_some_and(|tap| tap.starts_with("qf")) {
                net.tap = None;
            }
        }
        let dir = self.suspended_dir(vm_id);
        let mut instance = self
            .load_snapshot(config, &[], &dir, &dir.join(MEMORY_FILE))
            .await?;
        instance.woken = true;
        if let Err(e) = tokio::fs::write(
            self.config_path(vm_id),
            instance.proto_config.encode_to_vec(),
        )
        .await
        {
            warn!("FC: Failed to persist config for VM {}: {}", vm_id, e);
        }
        adding.finish([(vm_id.to_string(), ManagedVm::new(instance))]);
        info!("FC: VM {vm_id} woken, paused");
        Ok(())
    }

    /// Resume `vm_id`, which [`Self::wake`] woke (see
    /// [`VmmManager::resume_woken`]).
    pub(super) async fn resume_woken(&self, vm_id: &str) -> Result<(), VmmError> {
        {
            let mut vm = self.lock_vm(vm_id).await?;
            if !vm.woken {
                return Err(VmmError::ProcessError(format!("VM {vm_id} wasn't woken")));
            }
            // From here on it runs, and the snapshot it woke from is behind
            // it. Its memory image stays mapped.
            suspend::remove(&self.suspended_dir(vm_id)).await?;
            vm.woken = false;
        }
        self.resume_vm(vm_id).await?;
        send_fork_notice(&self.vsock_socket_path(vm_id)).await
    }

    /// Stop `instance`'s Firecracker, and remove its sockets and TAPs. Its
    /// files stay.
    pub(super) async fn release(&self, mut instance: FcVmInstance) {
        // The process this node started, or the one it found at startup.
        crate::vmm::kill_vmm(instance.process.take(), &instance.socket_path).await;

        if instance.socket_path.exists() {
            let _ = tokio::fs::remove_file(&instance.socket_path).await;
        }
        if let Some(vsock_socket_path) =
            Self::vsock_socket_path_from_config(&instance.proto_config.vsock)
            && vsock_socket_path.exists()
        {
            let _ = tokio::fs::remove_file(vsock_socket_path).await;
        }
        for tap in &instance.tap_devices {
            Self::delete_tap_device(tap).await;
        }
    }
}
