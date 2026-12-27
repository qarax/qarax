//! Calls to a VM's guest agent from the handlers of what runs in a guest:
//! processes and files.

use std::time::Duration;

use uuid::Uuid;

use crate::{
    App,
    errors::Error,
    grpc_client::NodeClient,
    guest::Guest,
    handlers::{Result, vm::suspend::awake},
    model::{
        hosts,
        vms::{self, Vm},
    },
};

/// How often `vm`'s activity is touched while a call to it runs: often enough,
/// for its idle timeout, that it doesn't count as idle in the middle of one.
fn activity_interval(vm: &Vm) -> Duration {
    const LONGEST: Duration = Duration::from_secs(15);
    vm.idle_timeout_secs.map_or(LONGEST, |secs| {
        // At least a second (`run` refuses less).
        LONGEST.min(Duration::from_secs(secs.unsigned_abs().into()) / 3)
    })
}

/// The guest agent of `vm`, which runs.
async fn guest_of(env: &App, vm: Vm) -> Result<Guest> {
    let host_id = vm
        .host_id
        .ok_or_else(|| Error::Conflict(format!("VM {} has no host", vm.id)))?;
    let host = hosts::get_by_id(env.pool(), host_id)
        .await?
        .ok_or_else(|| Error::Conflict(format!("the host of VM {} is gone", vm.id)))?;
    Ok(Guest {
        vm_id: vm.id,
        node: NodeClient::new(&host.address, host.port as u16),
    })
}

/// The guest agent of a running VM, woken first if it is suspended
/// ([`awake`]), and the VM's activity for as long as the call lasts.
pub(super) async fn vm_guest(env: &App, vm_id: Uuid) -> Result<(Guest, Activity)> {
    let vm = vms::get(env.pool(), vm_id).await?;
    if !vm.guest_agent {
        return Err(Error::UnprocessableEntity(format!(
            "VM {vm_id} has no guest agent"
        )));
    }
    let vm = awake(env, vm).await?;
    let activity = Activity::start(env, &vm);
    Ok((guest_of(env, vm).await?, activity))
}

/// A call to a VM's guest, as activity: touched when it starts ([`awake`]),
/// while it runs and when it ends.
pub(super) struct Activity {
    env: App,
    vm_id: Uuid,
    ticker: tokio::task::JoinHandle<()>,
}

impl Activity {
    fn start(env: &App, vm: &Vm) -> Self {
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
            ticker,
        }
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        self.ticker.abort();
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
