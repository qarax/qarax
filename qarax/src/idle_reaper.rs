//! Deletes the VMs that are past their idle timeout.

use tokio::time::{Duration, interval};
use tracing::{info, warn};

use crate::sandbox_runtime::destroy_vm;
use crate::{
    App,
    model::{sandboxes, vms},
};

pub async fn start_idle_reaper(env: App) {
    let mut ticker = interval(Duration::from_secs(env.sandbox().reaper_interval_secs));

    loop {
        ticker.tick().await;

        if env.maintenance_mode() {
            continue;
        }

        let idle = match vms::list_idle(env.pool()).await {
            Ok(list) => list,
            Err(e) => {
                warn!("Idle reaper: failed to query idle VMs: {}", e);
                continue;
            }
        };

        for vm in idle {
            info!(vm_id = %vm.id, sandbox_id = ?vm.sandbox_id, "Reaping idle VM");

            if let Some(sandbox_id) = vm.sandbox_id {
                match sandboxes::mark_destroying(env.pool(), sandbox_id).await {
                    Ok(true) => {}
                    // A delete request got there first and destroys it.
                    Ok(false) => continue,
                    Err(e) => {
                        warn!(
                            sandbox_id = %sandbox_id,
                            error = %e,
                            "Idle reaper: failed to update status to DESTROYING"
                        );
                        continue;
                    }
                }
            }

            destroy_vm(env.pool(), vm.id).await;
        }
    }
}
