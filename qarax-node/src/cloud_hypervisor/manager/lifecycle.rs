use super::*;
use crate::vmm::VmmError;

impl VmManager {
    async fn load_persisted_vm_config(
        &self,
        vm_id: &str,
    ) -> Result<Option<ProtoVmConfig>, VmManagerError> {
        let config_path = self.config_path(vm_id);
        if !config_path.exists() {
            return Ok(None);
        }

        let config_bytes = tokio::fs::read(&config_path)
            .await
            .map_err(VmManagerError::SpawnError)?;

        let config = ProtoVmConfig::decode(config_bytes.as_slice()).map_err(|e| {
            VmManagerError::InvalidConfig(format!(
                "Failed to decode persisted config for VM {}: {}",
                vm_id, e
            ))
        })?;

        Ok(Some(config))
    }

    async fn ensure_vm_registered(&self, vm_id: &str) -> Result<(), VmManagerError> {
        if self.vms.get(vm_id, |_| ()).is_some() {
            return Ok(());
        }

        let Some(config) = self.load_persisted_vm_config(vm_id).await? else {
            return Err(VmManagerError::VmNotFound(vm_id.to_string()));
        };

        info!(
            "VM {} missing from manager state; recreating from persisted config",
            vm_id
        );
        self.create_vm(config).await?;
        Ok(())
    }

    /// Scan for surviving Cloud Hypervisor processes and reconnect to them.
    /// Called on startup to recover VMs that survived a qarax-node restart.
    pub async fn recover_vms(&self) {
        info!(
            "Scanning for surviving VM processes in {:?}",
            self.runtime_dir
        );

        let mut read_dir = match tokio::fs::read_dir(&self.runtime_dir).await {
            Ok(rd) => rd,
            Err(e) => {
                warn!("Failed to read runtime dir for recovery: {}", e);
                return;
            }
        };

        while let Ok(Some(entry)) = read_dir.next_entry().await {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("sock") {
                continue;
            }

            let vm_id = match path.file_stem().and_then(|s| s.to_str()) {
                Some(id) => id.to_string(),
                None => continue,
            };

            // Load persisted proto config
            let proto_config = match self.load_persisted_vm_config(&vm_id).await {
                Ok(Some(c)) => c,
                Ok(None) => continue,
                Err(e) => {
                    warn!("Failed to load config for VM {}: {}", vm_id, e);
                    continue;
                }
            };

            // Parse VM ID as UUID for SDK
            let vm_uuid = match Uuid::parse_str(&vm_id) {
                Ok(u) => u,
                Err(_) => continue,
            };

            let socket_path = path.clone();
            // A surviving Cloud Hypervisor answers on its socket right away; a
            // dead one's socket refuses at once. Machine::connect would retry
            // for 5 s (it is built for a process that is still starting), which
            // held up node startup by 5 s for every VM that died with it.
            if let Err(e) = UnixStream::connect(&socket_path).await {
                warn!(
                    "VM {} socket is not answering (process has died): {}",
                    vm_id, e
                );
                continue;
            }
            let machine_config = MachineConfig {
                vm_id: vm_uuid,
                socket_path: Cow::Owned(socket_path.clone()),
                exec_path: Cow::Owned(self.ch_binary.clone()),
            };

            let vm = match Machine::connect(machine_config).await {
                Ok(v) => v,
                Err(e) => {
                    warn!(
                        "Failed to connect to VM {} socket (process may have died): {}",
                        vm_id, e
                    );
                    continue;
                }
            };

            // Get current status from Cloud Hypervisor
            let status = match Self::query_vm_info(&socket_path).await {
                Ok(info) => vm_status_from_sdk(info.state),
                Err(e) => {
                    warn!("Failed to get info for recovered VM {}: {}", vm_id, e);
                    VmStatus::Unknown
                }
            };

            // Re-derive managed TAP devices from the persisted config (tap names
            // were written into the config at create time).
            let tap_devices: Vec<String> = proto_config
                .networks
                .iter()
                .filter_map(|n| n.tap.clone())
                .filter(|t| t.starts_with("qt"))
                .collect();

            let vsock_socket_path = Self::vsock_socket_path_from_config(&proto_config.vsock);

            // create_vm persists resolved /dev paths after clearing OCI fields.
            // Recover ownership from the backend's durable state instead.
            let storage_backend_kind = match self.storage_backends.get(StoragePoolKind::Overlaybd) {
                Some(backend) if backend.has_mapping(&vm_id).await => {
                    Some(StoragePoolKind::Overlaybd)
                }
                _ => None,
            };

            let instance = VmInstance {
                summary: watch::Sender::new(VmSummary {
                    config: proto_config,
                    status,
                }),
                process: None, // We don't have the child process handle for recovered VMs
                vm,
                socket_path,
                tap_devices,
                passt_processes: Vec::new(),
                serial_pty_path: None,
                console_pty_path: None,
                vsock_socket_path,
                storage_backend_kind,
                seed_snapshot: None,
            };

            self.vms.insert(vm_id.clone(), ManagedVm::new(instance));
            info!("Recovered VM {} with status {:?}", vm_id, status);
        }
    }

    /// Create a new VM
    pub async fn create_vm(&self, config: ProtoVmConfig) -> Result<VmState, VmManagerError> {
        let vm_id = config.vm_id.clone();
        info!("Creating VM: {}", vm_id);

        let adding = self
            .vms
            .reserve(vec![vm_id.clone()])
            .map_err(VmManagerError::VmAlreadyExists)?;

        // Create TAP devices for networks that need them, injecting the names
        // into the config so CH uses our managed devices (and we can clean them up).
        let mut config = config;
        if let Some(vsock) = config.vsock.as_mut() {
            self.resolve_vsock_config(&vm_id, vsock);
        }
        let mut tap_devices: Vec<String> = Vec::new();
        let mut passt_processes: Vec<Child> = Vec::new();
        for (i, net) in config.networks.iter_mut().enumerate() {
            if Self::should_spawn_passt(net) {
                let socket_path = self.passt_socket_path(&vm_id, i);
                let passt = Self::start_passt_backend(&socket_path).await?;
                net.vhost_socket = Some(socket_path.to_string_lossy().to_string());
                passt_processes.push(passt);
                continue;
            }

            if !net.vhost_user.unwrap_or(false) && net.tap.is_none() {
                let tap_name = Self::tap_name_for_net(&vm_id, i);
                if let Err(e) = Self::create_tap_device(&tap_name).await {
                    for tap in &tap_devices {
                        Self::delete_tap_device(tap).await;
                    }
                    Self::cleanup_passt_processes(&mut passt_processes).await;
                    return Err(e);
                }
                net.tap = Some(tap_name.clone());
                tap_devices.push(tap_name);
            }
        }

        // Attach TAP devices to bridges if specified
        for net in config.networks.iter() {
            if let (Some(tap_name), Some(bridge_name)) = (&net.tap, &net.bridge)
                && let Err(e) =
                    crate::networking::bridge::attach_to_bridge(tap_name, bridge_name).await
            {
                tracing::error!(
                    "Failed to attach TAP {} to bridge {}: {}",
                    tap_name,
                    bridge_name,
                    e
                );
                // Clean up TAPs we created
                for tap in &tap_devices {
                    Self::delete_tap_device(tap).await;
                }
                Self::cleanup_passt_processes(&mut passt_processes).await;
                return Err(VmManagerError::TapError(format!(
                    "Failed to attach TAP {} to bridge {}: {}",
                    tap_name, bridge_name, e
                )));
            }
        }

        // Ensure runtime directory exists before creating per-VM initramfs,
        // ephemeral upper disk, or cloud-init seed image inside it.
        tokio::fs::create_dir_all(&self.runtime_dir)
            .await
            .map_err(VmManagerError::SpawnError)?;

        let ephemeral_upper_path = self.ephemeral_upper_path(&vm_id);
        let _image_pin = match crate::image_boot::prepare(
            self.image_boot.as_deref(),
            crate::image_boot::HypervisorCaps::CLOUD_HYPERVISOR,
            &mut config,
            &self.initramfs_path(&vm_id),
            Some(&ephemeral_upper_path),
        )
        .await
        {
            Ok(pin) => pin,
            Err(e) => {
                for tap in &tap_devices {
                    Self::delete_tap_device(tap).await;
                }
                Self::cleanup_passt_processes(&mut passt_processes).await;
                let _ = tokio::fs::remove_file(&ephemeral_upper_path).await;
                return Err(VmManagerError::StorageError(e.to_string()));
            }
        };

        // Resolve storage-backed disks: map each disk that has oci_image_ref set
        // through the appropriate storage backend.
        let storage_backend_kind = crate::storage::overlaybd::map_oci_disks(
            self.storage_backends
                .get(StoragePoolKind::Overlaybd)
                .map(|backend| backend.as_ref()),
            &vm_id,
            &mut config.disks,
        )
        .await
        .map_err(|e| VmManagerError::StorageError(e.to_string()))?
        .then_some(StoragePoolKind::Overlaybd);

        // Generate a cloud-init NoCloud seed image and attach it as a read-only
        // disk if the VM has cloud-init data configured.
        if let Some(ci) = &config.cloud_init
            && !ci.user_data.is_empty()
        {
            let seed_path = self.cloud_init_seed_path(&vm_id);
            // runtime_dir is created unconditionally below; seed_path lives there.
            let network_config =
                (!ci.network_config.is_empty()).then_some(ci.network_config.as_str());
            let buf = super::super::cloud_init::build_seed_image(
                &ci.user_data,
                &ci.meta_data,
                network_config,
            )
            .map_err(|e| VmManagerError::InvalidConfig(e.to_string()))?;
            tokio::fs::write(&seed_path, buf)
                .await
                .map_err(VmManagerError::SpawnError)?;
            config.disks.push(ProtoDiskConfig {
                id: "cidata".to_string(),
                path: Some(seed_path.display().to_string()),
                readonly: Some(true),
                ..Default::default()
            });
            info!("Cloud-init seed disk attached for VM {}", vm_id);
        }

        let socket_path = self.socket_path(&vm_id);
        let vsock_socket_path = Self::vsock_socket_path_from_config(&config.vsock);
        let log_path = self.log_path(&vm_id);

        // Remove old socket if it exists
        if socket_path.exists() {
            let _ = tokio::fs::remove_file(&socket_path).await;
        }
        if let Some(path) = &vsock_socket_path
            && path.exists()
        {
            let _ = tokio::fs::remove_file(path).await;
        }

        // Spawn Cloud Hypervisor process directly
        debug!(
            "Spawning Cloud Hypervisor with socket: {}",
            socket_path.display()
        );

        let log_file = tokio::fs::File::create(&log_path)
            .await
            .map_err(VmManagerError::SpawnError)?
            .into_std()
            .await;

        let process = match self.spawn_cloud_hypervisor(&vm_id, log_file) {
            Ok(p) => p,
            Err(e) => {
                for tap in &tap_devices {
                    Self::delete_tap_device(tap).await;
                }
                Self::cleanup_passt_processes(&mut passt_processes).await;
                return Err(VmManagerError::SpawnError(e));
            }
        };

        info!(
            "Cloud Hypervisor process started with PID: {:?}",
            process.id()
        );

        if let Err(e) = Self::wait_for_api_socket(&socket_path).await {
            for tap in &tap_devices {
                Self::delete_tap_device(tap).await;
            }
            Self::cleanup_passt_processes(&mut passt_processes).await;
            return Err(e);
        }

        // Validate kernel path before sending to CH
        if let Some(payload) = &config.payload {
            if let Some(kernel) = &payload.kernel {
                let kernel_path = std::path::Path::new(kernel);
                if kernel_path.exists() {
                    info!("Kernel path validated: {} (exists)", kernel);
                } else {
                    warn!("Kernel path does NOT exist: {}", kernel);
                }
            } else {
                warn!("No kernel path in payload config");
            }
            if let Some(initramfs) = &payload.initramfs {
                let initramfs_path = std::path::Path::new(initramfs);
                if initramfs_path.exists() {
                    info!("Initramfs path validated: {} (exists)", initramfs);
                } else {
                    warn!("Initramfs path does NOT exist: {}", initramfs);
                }
            }
        }

        // Convert proto config to SDK config
        let sdk_config = self.proto_to_sdk_config(&config)?;
        let json_config = serde_json::to_string(&sdk_config)
            .map_err(|e| VmManagerError::InvalidConfig(e.to_string()))?;

        info!("Creating VM with CH config: {}", json_config);

        // Send create request via raw API
        if let Err(e) =
            Self::send_api_request(&socket_path, "PUT", "/api/v1/vm.create", Some(&json_config))
                .await
        {
            for tap in &tap_devices {
                Self::delete_tap_device(tap).await;
            }
            Self::cleanup_passt_processes(&mut passt_processes).await;
            return Err(e);
        }

        info!("VM {} created on Cloud Hypervisor", vm_id);

        // Query vm.info API to discover PTY paths.
        // Cloud Hypervisor exposes the allocated PTY device path in the
        // vm.info response (config.serial.file / config.console.file) after
        // vm.create completes.
        let (serial_pty, console_pty) = self.query_pty_paths(&socket_path, &config).await;

        self.persist_config(&vm_id, &config).await;

        // Parse VM ID as UUID for SDK
        let vm_uuid = Uuid::parse_str(&vm_id)
            .map_err(|e| VmManagerError::InvalidConfig(format!("Invalid VM ID: {}", e)))?;

        // Connect to the CH instance via SDK
        let machine_config = MachineConfig {
            vm_id: vm_uuid,
            socket_path: Cow::Owned(socket_path.clone()),
            exec_path: Cow::Owned(self.ch_binary.clone()),
        };

        let vm = match Machine::connect(machine_config).await {
            Ok(vm) => vm,
            Err(e) => {
                for tap in &tap_devices {
                    Self::delete_tap_device(tap).await;
                }
                Self::cleanup_passt_processes(&mut passt_processes).await;
                return Err(e.into());
            }
        };

        let instance = VmInstance {
            summary: watch::Sender::new(VmSummary {
                config,
                status: VmStatus::Created,
            }),
            process: Some(process),
            vm,
            socket_path: socket_path.clone(),
            tap_devices,
            passt_processes,
            serial_pty_path: serial_pty,
            console_pty_path: console_pty,
            vsock_socket_path,
            storage_backend_kind,
            seed_snapshot: None,
        };

        let state = instance.summary.borrow().to_vm_state();

        adding.finish([(vm_id.clone(), ManagedVm::new(instance))]);

        info!("VM {} registered in manager", vm_id);
        Ok(state)
    }

    /// Start a VM
    pub async fn start_vm(&self, vm_id: &str) -> Result<(), VmManagerError> {
        info!("Starting VM: {}", vm_id);

        self.ensure_vm_registered(vm_id).await?;

        let (socket_path, proto_config) = {
            let instance = self.lock_vm(vm_id).await?;
            (instance.socket_path.clone(), instance.config())
        };

        // Use raw API for boot so we get the full error response body
        Self::send_api_request(&socket_path, "PUT", "/api/v1/vm.boot", None).await?;

        if let Ok(instance) = self.lock_vm(vm_id).await {
            instance.set_status(VmStatus::Running);
        }

        // Re-query PTY paths after boot in case they weren't available at create time.
        let (serial_pty, console_pty) = self.query_pty_paths(&socket_path, &proto_config).await;
        if (serial_pty.is_some() || console_pty.is_some())
            && let Ok(mut instance) = self.lock_vm(vm_id).await
        {
            if serial_pty.is_some() {
                instance.serial_pty_path = serial_pty;
            }
            if console_pty.is_some() {
                instance.console_pty_path = console_pty;
            }
        }

        info!("VM {} started successfully", vm_id);
        Ok(())
    }

    /// Stop a VM, letting a running guest shut itself down first.
    ///
    /// The guest gets the ACPI power button and `graceful_stop_timeout` to
    /// power off. A guest that is still up then, or that can't take the button
    /// (paused, never booted, or served by a Cloud Hypervisor that would exit
    /// with it), is stopped with `vm.shutdown`, which halts it without telling
    /// it. Both leave the VM defined in Cloud Hypervisor, ready for `start_vm`.
    pub async fn stop_vm(&self, vm_id: &str) -> Result<(), VmManagerError> {
        info!("Stopping VM: {}", vm_id);

        let socket_path = self.lock_vm(vm_id).await?.socket_path.clone();

        let takes_power_button = matches!(
            Self::query_vm_state(&socket_path).await,
            Ok(models::VmState::Running)
        ) && Self::keeps_vm_after_guest_power_off(&socket_path).await;
        if !(takes_power_button && self.power_off_guest(vm_id, &socket_path).await) {
            // Best-effort: if CH is already gone (socket missing, connection refused),
            // log a warning and continue — the VM is effectively stopped.
            match Self::send_api_request(&socket_path, "PUT", "/api/v1/vm.shutdown", None).await {
                Ok(_) => {}
                Err(e) => {
                    warn!(
                        "VM {} CH shutdown request failed (treating as already stopped): {}",
                        vm_id, e
                    );
                }
            }
        }

        if let Ok(mut instance) = self.lock_vm(vm_id).await {
            instance.stopped();
        }

        info!("VM {} stopped successfully", vm_id);
        Ok(())
    }

    /// Press the guest's power button until it powers off, for up to
    /// `graceful_stop_timeout`. Returns whether it powered off.
    async fn power_off_guest(&self, vm_id: &str, socket_path: &PathBuf) -> bool {
        // A guest still booting has no handler for the button yet and drops
        // the press, so press it again while waiting.
        const PRESS_INTERVAL: Duration = Duration::from_secs(5);
        const POLL_INTERVAL: Duration = Duration::from_millis(250);

        let deadline = tokio::time::Instant::now() + self.graceful_stop_timeout;
        let mut next_press = tokio::time::Instant::now();
        loop {
            if tokio::time::Instant::now() >= next_press {
                // Fails if the guest powered off since the last poll, which the
                // poll below then sees.
                if let Err(e) =
                    Self::send_api_request(socket_path, "PUT", "/api/v1/vm.power-button", None)
                        .await
                {
                    debug!("VM {} power button press failed: {}", vm_id, e);
                }
                next_press += PRESS_INTERVAL;
            }

            sleep(POLL_INTERVAL).await;
            match Self::query_vm_state(socket_path).await {
                Ok(models::VmState::Running) => {}
                // A VM whose guest powered off is `Created` again.
                Ok(models::VmState::Created | models::VmState::Shutdown) => {
                    info!("VM {} guest powered off", vm_id);
                    return true;
                }
                // Paused meanwhile, or Cloud Hypervisor stopped answering:
                // leave it to vm.shutdown.
                Ok(state @ (models::VmState::Paused | models::VmState::BreakPoint)) => {
                    warn!(
                        "VM {} went {:?} while waiting for it to power off",
                        vm_id, state
                    );
                    return false;
                }
                Err(e) => {
                    warn!("VM {} state unavailable while powering off: {}", vm_id, e);
                    return false;
                }
            }

            if tokio::time::Instant::now() >= deadline {
                warn!(
                    "VM {} did not power off within {}s of its power button; forcing it off",
                    vm_id,
                    self.graceful_stop_timeout.as_secs()
                );
                return false;
            }
        }
    }

    /// Force stop (hard power-off) a VM by killing the Cloud Hypervisor process.
    ///
    /// Unlike `stop_vm` (graceful shutdown), this immediately kills the CH process.
    /// Unlike `delete_vm`, this preserves all VM resources (TAP devices, sockets,
    /// configs) so the VM can be deleted or recreated later.
    pub async fn force_stop_vm(&self, vm_id: &str) -> Result<(), VmManagerError> {
        info!("Force stopping VM: {}", vm_id);

        let mut instance = self.lock_vm(vm_id).await?;

        if let Some(mut process) = instance.process.take()
            && let Err(e) = process.kill().await
        {
            warn!("Failed to kill CH process for VM {}: {}", vm_id, e);
        }

        instance.stopped();

        info!("VM {} force stopped successfully", vm_id);
        Ok(())
    }

    /// Pause a VM
    pub async fn pause_vm(&self, vm_id: &str) -> Result<(), VmManagerError> {
        info!("Pausing VM: {}", vm_id);

        let socket_path = self.lock_vm(vm_id).await?.socket_path.clone();

        Self::send_api_request(&socket_path, "PUT", "/api/v1/vm.pause", None).await?;

        if let Ok(instance) = self.lock_vm(vm_id).await {
            instance.set_status(VmStatus::Paused);
        }

        info!("VM {} paused successfully", vm_id);
        Ok(())
    }

    /// Resume a VM
    pub async fn resume_vm(&self, vm_id: &str) -> Result<(), VmManagerError> {
        info!("Resuming VM: {}", vm_id);

        let socket_path = self.lock_vm(vm_id).await?.socket_path.clone();

        Self::send_api_request(&socket_path, "PUT", "/api/v1/vm.resume", None).await?;

        if let Ok(instance) = self.lock_vm(vm_id).await {
            instance.set_status(VmStatus::Running);
        }

        info!("VM {} resumed successfully", vm_id);
        Ok(())
    }

    /// Run `work` with the guest of `vm`, whose lock the caller holds,
    /// paused. A running VM is paused for as long as `work` takes and resumed
    /// even when it fails; a paused one stays paused. No status query reports
    /// this pause: the lock keeps them from asking the VMM, and the VM's
    /// published status stays as it was, unless the VM isn't resumed.
    pub(super) async fn while_paused<T>(
        vm: &VmInstance,
        work: impl AsyncFnOnce() -> Result<T, VmmError>,
    ) -> Result<T, VmmError> {
        let was_running = match vm.status() {
            VmStatus::Running => true,
            VmStatus::Paused => false,
            _ => return Err(VmmError::ProcessError("VM is not running".into())),
        };
        if was_running {
            Self::send_api_request(&vm.socket_path, "PUT", "/api/v1/vm.pause", None).await?;
        }
        let done = work().await;
        if was_running {
            Self::send_api_request(&vm.socket_path, "PUT", "/api/v1/vm.resume", None)
                .await
                .inspect_err(|_| vm.set_status(VmStatus::Paused))?;
        }
        done
    }

    /// Delete a VM
    pub async fn delete_vm(&self, vm_id: &str) -> Result<(), VmManagerError> {
        info!("Deleting VM: {}", vm_id);

        let mut instance = self
            .remove_vm(vm_id)
            .await
            .ok_or_else(|| VmManagerError::VmNotFound(vm_id.to_string()))?;

        // Try to shutdown via SDK first, without waiting on a VMM that has
        // stopped answering.
        match tokio::time::timeout(VMM_ANSWER_TIMEOUT, instance.vm.shutdown()).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => warn!("Failed to shutdown VM via SDK: {}", e),
            Err(_) => warn!(
                "VM {} Cloud Hypervisor did not answer vm.shutdown within {}s",
                vm_id,
                VMM_ANSWER_TIMEOUT.as_secs()
            ),
        }

        // Kill the process if we have it
        if let Some(mut process) = instance.process.take()
            && let Err(e) = process.kill().await
        {
            warn!("Failed to kill CH process: {}", e);
        }

        // Clean up socket
        if instance.socket_path.exists() {
            let _ = tokio::fs::remove_file(&instance.socket_path).await;
        }
        if let Some(vsock_socket_path) = &instance.vsock_socket_path
            && vsock_socket_path.exists()
        {
            let _ = tokio::fs::remove_file(vsock_socket_path).await;
        }

        // Clean up persisted config and Cloud Hypervisor's events
        for path in [self.config_path(vm_id), self.events_path(vm_id)] {
            if path.exists() {
                let _ = tokio::fs::remove_file(&path).await;
            }
        }

        // A fork's snapshot, which its memory mapped.
        if let Err(e) = tokio::fs::remove_dir_all(self.fork_dir(vm_id)).await
            && e.kind() != std::io::ErrorKind::NotFound
        {
            warn!("Failed to remove the fork snapshot of VM {}: {}", vm_id, e);
        }

        // Clean up cloud-init seed image if present
        let seed_path = self.cloud_init_seed_path(vm_id);
        if tokio::fs::try_exists(&seed_path).await.unwrap_or(false) {
            let _ = tokio::fs::remove_file(&seed_path).await;
        }
        let _ = tokio::fs::remove_file(self.initramfs_path(vm_id)).await;
        let _ = tokio::fs::remove_file(self.ephemeral_upper_path(vm_id)).await;

        // Clean up TAP devices created by qarax-node
        for tap in &instance.tap_devices {
            Self::delete_tap_device(tap).await;
        }

        // Stop passt backends created by qarax-node
        Self::cleanup_passt_processes(&mut instance.passt_processes).await;

        // Unmap storage backend device if this VM used one
        if let Some(kind) = instance.storage_backend_kind
            && let Some(backend) = self.storage_backends.get(kind)
            && let Err(e) = backend.unmap(vm_id).await
        {
            warn!("Failed to unmap storage for VM {}: {}", vm_id, e);
        }

        info!("VM {} deleted successfully", vm_id);
        Ok(())
    }

    /// Get VM info
    pub async fn get_vm_info(&self, vm_id: &str) -> Result<VmState, VmManagerError> {
        // An operation that holds the VM for longer, such as a snapshot
        // copying its disks, isn't waited for: the VM is as it last was.
        let Ok(instance) = tokio::time::timeout(VMM_ANSWER_TIMEOUT, self.lock_vm(vm_id)).await
        else {
            return self
                .vms
                .get(vm_id, |vm| vm.summary.borrow().to_vm_state())
                .ok_or_else(|| VmManagerError::VmNotFound(vm_id.to_string()));
        };
        let instance = instance?;

        // Live status from CH; the last known one if it can't be had.
        let mut memory_actual_size = None;
        if let Ok(info) = Self::query_vm_info(&instance.socket_path).await {
            instance.set_status(vm_status_from_sdk(info.state));
            memory_actual_size = Some(info.memory_actual_size);
        }

        Ok(VmState {
            memory_actual_size,
            ..instance.summary.borrow().to_vm_state()
        })
    }

    /// Get VM counters from Cloud Hypervisor's /vm.counters endpoint
    pub async fn get_vm_counters(
        &self,
        vm_id: &str,
    ) -> Result<HashMap<String, HashMap<String, i64>>, VmManagerError> {
        let socket_path = self.lock_vm(vm_id).await?.socket_path.clone();

        let body =
            match Self::send_api_request(&socket_path, "GET", "/api/v1/vm.counters", None).await {
                Ok(b) => b,
                Err(e) => {
                    debug!("VM {} counters not available: {}", vm_id, e);
                    return Ok(HashMap::new());
                }
            };

        if body.is_empty() {
            return Ok(HashMap::new());
        }

        serde_json::from_str(&body).map_err(|e| VmManagerError::ProcessError(e.to_string()))
    }

    /// List all VMs
    pub async fn list_vms(&self) -> Vec<VmState> {
        self.vms.list(|vm| vm.summary.borrow().to_vm_state())
    }

    /// Manifest digests (`sha256:<hex>`) of EROFS images currently referenced by
    /// VMs managed on this node (protected from cache GC eviction).
    pub async fn active_erofs_digests(&self) -> std::collections::HashSet<String> {
        self.list_vms()
            .await
            .into_iter()
            .filter_map(|state| state.config)
            .filter_map(|config| crate::image_boot::active_erofs_digest(&config))
            .collect()
    }

    /// Check whether the Cloud Hypervisor process for a VM is still alive.
    ///
    /// Returns `false` if the process has exited, is a zombie, or was never
    /// tracked (e.g. a recovered VM).
    pub async fn is_vm_process_alive(&self, vm_id: &str) -> bool {
        let Ok(mut instance) = self.lock_vm(vm_id).await else {
            return false;
        };
        match &mut instance.process {
            Some(child) => child.try_wait().ok().flatten().is_none(),
            None => {
                // No process handle (recovered VM) — check socket reachability
                instance.socket_path.exists()
            }
        }
    }
}

fn vm_status_from_sdk(state: models::VmState) -> VmStatus {
    match state {
        models::VmState::Created => VmStatus::Created,
        models::VmState::Running => VmStatus::Running,
        models::VmState::Paused => VmStatus::Paused,
        models::VmState::Shutdown => VmStatus::Shutdown,
        // Stopped at a gdb breakpoint: the vCPUs are halted, like a pause.
        models::VmState::BreakPoint => VmStatus::Paused,
    }
}
