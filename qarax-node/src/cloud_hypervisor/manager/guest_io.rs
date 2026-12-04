use super::*;

impl VmManager {
    /// The host end of `vm_id`'s guest-agent vsock, while the VM runs.
    pub(super) async fn guest_agent_socket(&self, vm_id: &str) -> Result<PathBuf, VmManagerError> {
        let instance = self.lock_vm(vm_id).await?;
        if instance.status() != VmStatus::Running {
            return Err(VmManagerError::GuestAgentUnavailable(format!(
                "VM {} is not running",
                vm_id
            )));
        }
        instance
            .vsock_socket_path
            .clone()
            .ok_or_else(|| VmManagerError::GuestAgentUnavailable(vm_id.to_string()))
    }

    /// Get the serial console PTY path if available.
    ///
    /// If the path was not discovered at create/start time (e.g. for recovered
    /// VMs), queries Cloud Hypervisor's vm.info API to obtain it on demand and
    /// caches the result in the instance for subsequent calls.
    pub async fn get_serial_pty_path(&self, vm_id: &str) -> Result<Option<String>, VmManagerError> {
        // Fast path: return cached value if available.
        let (socket_path, proto_config) = {
            let instance = self.lock_vm(vm_id).await?;

            if let Some(path) = &instance.serial_pty_path {
                return Ok(Some(path.clone()));
            }

            (instance.socket_path.clone(), instance.config())
        };

        let (pty_path, _) = self.query_pty_paths(&socket_path, &proto_config).await;

        // Cache the result so subsequent calls don't re-query the API
        if let Some(path) = &pty_path {
            info!("Discovered serial PTY path via vm.info: {}", path);
            if let Ok(mut instance) = self.lock_vm(vm_id).await {
                instance.serial_pty_path = Some(path.clone());
                let mut config = instance.config();
                if !config
                    .serial
                    .as_ref()
                    .map(|serial| serial.mode == ProtoConsoleMode::Pty as i32)
                    .unwrap_or(false)
                {
                    config.serial = Some(ProtoConsoleConfig {
                        mode: ProtoConsoleMode::Pty as i32,
                        file: None,
                        socket: None,
                        iommu: None,
                    });
                    instance.set_config(config);
                }
            }
        }

        Ok(pty_path)
    }

    /// Get the console device PTY path if available
    pub async fn get_console_pty_path(
        &self,
        vm_id: &str,
    ) -> Result<Option<String>, VmManagerError> {
        let instance = self.lock_vm(vm_id).await?;

        // Check if console is configured in PTY mode
        if let Some(console) = &instance.config().console
            && console.mode == ProtoConsoleMode::Pty as i32
        {
            return Ok(instance.console_pty_path.clone());
        }

        Ok(None)
    }
}
