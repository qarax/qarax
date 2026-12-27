//! Starts the VMs that their host interrupted again. A host that reboots takes
//! its VMs with it: once its node answers and doesn't have them, the VM monitor
//! moves those that ran to `Interrupted`. They start once the host is up, with
//! its storage pools and networks attached ([`crate::resource_monitor`]).

use futures::{StreamExt, stream};
use tracing::{info, warn};

use crate::{
    App,
    handlers::vm::handler::begin_vm_start,
    model::{
        hosts::Host,
        vms::{self, VmOp},
    },
};

/// How many of a host's VMs boot at once, for a host that ran many not to be
/// swamped by them.
const AT_ONCE: usize = 4;

/// How long a VM that failed to start is left alone.
const RETRY_AFTER_SECS: f64 = 120.0;

/// Start the VMs that `host`, which is up, interrupted, and wait until they run
/// or failed to. One that fails is `Interrupted` again.
pub(crate) async fn restart(env: App, host: Host) {
    let interrupted = match vms::list_to_restart(env.pool(), host.id, RETRY_AFTER_SECS).await {
        Ok(interrupted) => interrupted,
        Err(e) => {
            warn!(
                "Failed to list the VMs that host {} interrupted: {e}",
                host.name
            );
            return;
        }
    };
    stream::iter(interrupted)
        .for_each_concurrent(AT_ONCE, |vm_id| {
            let env = &env;
            let host = &host;
            async move {
                match begin_vm_start(env, vm_id, VmOp::Restart).await {
                    Ok(start) => {
                        info!(
                            "Starting VM {vm_id}, which host {} interrupted, again",
                            host.name
                        );
                        // How it fails is logged, and in its job.
                        let _ = start.boot.await;
                    }
                    Err(e) => warn!("Failed to start interrupted VM {vm_id} again: {e}"),
                }
            }
        })
        .await;
}
