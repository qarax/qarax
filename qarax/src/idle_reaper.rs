//! Suspends the running VMs that are past their idle timeout.

use tokio::time::{Duration, interval};
use tracing::warn;

use crate::{App, handlers::vm::suspend::suspend_idle, model::vms};

pub async fn start_idle_reaper(env: App) {
    let mut ticker = interval(Duration::from_secs(env.vm_run().reaper_interval_secs));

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
            if let Err(e) = suspend_idle(&env, vm_id).await {
                warn!(vm_id = %vm_id, error = %e, "Idle reaper: failed to suspend VM");
            }
        }
    }
}
