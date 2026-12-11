//! Deletes the running VMs that are past their idle timeout.

use tokio::time::{Duration, interval};
use tracing::{info, warn};

use crate::{App, model::vms, sandbox_runtime::destroy_vm};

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

        for vm_id in idle {
            info!(vm_id = %vm_id, "Reaping idle VM");
            destroy_vm(env.pool(), vm_id).await;
        }
    }
}
