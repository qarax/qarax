//! Calls to a VM's guest agent from the handlers of what runs in a guest:
//! processes and files.

use std::time::{Duration, Instant};

use uuid::Uuid;

use crate::{
    App,
    errors::Error,
    grpc_client::NodeClient,
    guest::Guest,
    handlers::{Result, vm::suspend::awake},
    model::vms::{self, RunningVm},
};

/// A call no longer than this isn't touched again as it ends: idle timeouts are
/// whole seconds.
const BRIEF: Duration = Duration::from_secs(1);

/// How often `vm`'s activity is touched while a call to it runs: often enough,
/// for its idle timeout, that it doesn't count as idle in the middle of one.
fn activity_interval(vm: &RunningVm) -> Duration {
    const LONGEST: Duration = Duration::from_secs(15);
    vm.idle_timeout_secs.map_or(LONGEST, |secs| {
        // At least a second (`run` refuses less).
        LONGEST.min(Duration::from_secs(secs.unsigned_abs().into()) / 3)
    })
}

/// The guest agent of a running VM, woken first if it is suspended
/// ([`awake`]), and the VM's activity for as long as the call lasts.
pub(super) async fn vm_guest(env: &App, vm_id: Uuid) -> Result<(Guest, Activity)> {
    let require_agent = |guest_agent| {
        if guest_agent {
            Ok(())
        } else {
            Err(Error::UnprocessableEntity(format!(
                "VM {vm_id} has no guest agent"
            )))
        }
    };
    // Most calls are to a VM that runs, for which the touch is all they need of
    // the database.
    let vm = match vms::touch_running(env.pool(), vm_id).await? {
        Some(vm) => vm,
        None => {
            let vm = vms::get(env.pool(), vm_id).await?;
            require_agent(vm.guest_agent)?;
            awake(env, vm).await?
        }
    };
    require_agent(vm.guest_agent)?;
    let guest = Guest {
        vm_id,
        node: NodeClient::new(&vm.node_address, vm.node_port as u16),
    };
    Ok((guest, Activity::start(env, &vm)))
}

/// A call to a VM's guest, as activity: touched when it starts ([`vm_guest`]),
/// while it runs, and when it ends unless it was [`BRIEF`].
pub(super) struct Activity {
    env: App,
    vm_id: Uuid,
    started: Instant,
    ticker: tokio::task::JoinHandle<()>,
}

impl Activity {
    fn start(env: &App, vm: &RunningVm) -> Self {
        let vm_id = vm.id;
        let mut ticks = tokio::time::interval(activity_interval(vm));
        let ticker = tokio::spawn({
            let env = env.clone();
            async move {
                // The first tick is now, and touched already.
                ticks.tick().await;
                loop {
                    ticks.tick().await;
                    touch(&env, vm_id).await;
                }
            }
        });
        Activity {
            env: env.clone(),
            vm_id,
            started: Instant::now(),
            ticker,
        }
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        self.ticker.abort();
        if self.started.elapsed() <= BRIEF {
            return;
        }
        let env = self.env.clone();
        let vm_id = self.vm_id;
        tokio::spawn(async move { touch(&env, vm_id).await });
    }
}

async fn touch(env: &App, vm_id: Uuid) {
    if let Err(e) = vms::touch_activity(env.pool(), vm_id).await {
        tracing::warn!(vm_id = %vm_id, error = %e, "Failed to touch VM activity");
    }
}
