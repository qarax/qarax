//! Calls to a VM's guest agent from the handlers of what runs in a guest:
//! processes and files, for sandboxes and VMs alike.

use std::time::Duration;

use uuid::Uuid;

use crate::{
    App,
    errors::Error,
    grpc_client::NodeClient,
    guest::Guest,
    handlers::Result,
    model::{
        hosts,
        sandboxes::{self, SandboxStatus},
        vms::{self, Vm, VmStatus},
    },
};

/// How often a sandbox's activity is touched while a call to it runs, so
/// that it doesn't count as idle in the middle of one.
const ACTIVITY_INTERVAL: Duration = Duration::from_secs(15);

/// The guest agent of `vm`, which must be running.
async fn guest_of(env: &App, vm: Vm) -> Result<Guest> {
    if !vm.guest_agent {
        return Err(Error::UnprocessableEntity(format!(
            "VM {} has no guest agent",
            vm.id
        )));
    }
    if vm.status != VmStatus::Running {
        return Err(Error::Conflict(format!("VM {} is not running", vm.id)));
    }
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

pub(super) async fn vm_guest(env: &App, vm_id: Uuid) -> Result<Guest> {
    let vm = vms::get(env.pool(), vm_id).await?;
    guest_of(env, vm).await
}

/// The guest agent of a ready sandbox, and the sandbox's activity for as
/// long as the call lasts.
pub(super) async fn sandbox_guest(env: &App, sandbox_id: Uuid) -> Result<(Guest, Activity)> {
    let sandbox = sandboxes::get(env.pool(), sandbox_id).await?;
    if sandbox.status != SandboxStatus::Ready {
        return Err(Error::Conflict(format!(
            "sandbox {sandbox_id} is not ready"
        )));
    }
    let vm = vms::get(env.pool(), sandbox.vm_id).await?;
    let guest = guest_of(env, vm).await?;
    Ok((guest, Activity::start(env, sandbox_id).await?))
}

/// A call to a sandbox, as activity: touched when it starts, while it runs
/// and when it ends.
pub(super) struct Activity {
    env: App,
    sandbox_id: Uuid,
    ticker: tokio::task::JoinHandle<()>,
}

impl Activity {
    async fn start(env: &App, sandbox_id: Uuid) -> Result<Self> {
        sandboxes::touch_activity(env.pool(), sandbox_id).await?;
        let ticker = tokio::spawn({
            let env = env.clone();
            async move {
                let mut ticks = tokio::time::interval(ACTIVITY_INTERVAL);
                // The first tick is now, and touched already.
                ticks.tick().await;
                loop {
                    ticks.tick().await;
                    touch(&env, sandbox_id).await;
                }
            }
        });
        Ok(Activity {
            env: env.clone(),
            sandbox_id,
            ticker,
        })
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        self.ticker.abort();
        let env = self.env.clone();
        let sandbox_id = self.sandbox_id;
        tokio::spawn(async move { touch(&env, sandbox_id).await });
    }
}

async fn touch(env: &App, sandbox_id: Uuid) {
    if let Err(e) = sandboxes::touch_activity(env.pool(), sandbox_id).await {
        tracing::warn!(sandbox_id = %sandbox_id, error = %e, "Failed to touch sandbox activity");
    }
}
