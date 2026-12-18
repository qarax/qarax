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

    /// The PTY of the guest's console: the serial port's if it has one on a
    /// PTY, otherwise the virtio-console's (a guest booted with
    /// `console=hvc0` has its serial port off).
    ///
    /// If the path was not discovered at create/start time (e.g. for recovered
    /// VMs), queries Cloud Hypervisor's vm.info API to obtain it on demand and
    /// caches the result in the instance for subsequent calls.
    pub async fn get_console_pty_path(
        &self,
        vm_id: &str,
    ) -> Result<Option<String>, VmManagerError> {
        // Fast path: return cached value if available.
        let (socket_path, proto_config) = {
            let instance = self.lock_vm(vm_id).await?;

            if let Some(path) = instance
                .serial_pty_path
                .as_ref()
                .or(instance.console_pty_path.as_ref())
            {
                return Ok(Some(path.clone()));
            }

            (instance.socket_path.clone(), instance.config())
        };

        let (serial_pty, console_pty) = self.query_pty_paths(&socket_path, &proto_config).await;

        // Cache the result so subsequent calls don't re-query the API
        if (serial_pty.is_some() || console_pty.is_some())
            && let Ok(mut instance) = self.lock_vm(vm_id).await
        {
            instance.serial_pty_path = serial_pty.clone();
            instance.console_pty_path = console_pty.clone();
        }

        Ok(serial_pty.or(console_pty))
    }
}
