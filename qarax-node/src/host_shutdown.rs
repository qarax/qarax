//! What the node does for its VMs when its host shuts down. A node that only
//! restarts leaves them running, and finds them again. A host that shuts down
//! kills them, so their guests are powered off first.

use std::sync::Arc;

use futures::future::join_all;
use tokio::process::Command;
use tracing::{info, warn};

use crate::{
    rpc::node::VmStatus,
    vmm::{VmmError, VmmManager},
};

/// Whether the host is shutting down or rebooting, rather than only this node
/// stopping.
pub async fn is_host_stopping() -> bool {
    // It exits with an error for every state but `running`.
    match Command::new("systemctl")
        .arg("is-system-running")
        .output()
        .await
    {
        Ok(output) => output.stdout.trim_ascii() == b"stopping",
        // A node in a container has no systemd.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            warn!("Can't tell whether the host is shutting down: {e}");
            false
        }
    }
}

/// Power off the guests of the VMs of `managers` that run, all at once, each as
/// a stop of its VM does.
pub async fn power_off_guests(managers: &[Arc<dyn VmmManager>]) {
    let mut stops = Vec::new();
    for manager in managers {
        for vm in manager.list_vms().await {
            if vm.status() == VmStatus::Running
                && let Some(config) = vm.config
            {
                stops.push(async move {
                    let stopped: Result<(), VmmError> = manager.stop_vm(&config.vm_id).await;
                    if let Err(e) = stopped {
                        warn!("Failed to power off the guest of VM {}: {e}", config.vm_id);
                    }
                });
            }
        }
    }
    info!(
        "The host is shutting down: powering off {} guests",
        stops.len()
    );
    join_all(stops).await;
}
