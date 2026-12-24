//! Removes what VMs left on hosts that they are no longer on: a VM that failed
//! over, was migrated, or was woken on another host, and one that was deleted
//! while its host didn't answer. A host that was only cut off may still run
//! its copy, so that goes as soon as the host answers, whatever the host's
//! status.
use std::{collections::HashMap, time::Duration};

use sqlx::PgPool;
use tokio::{
    task::JoinHandle,
    time::{MissedTickBehavior, interval},
};
use tracing::{info, warn};
use uuid::Uuid;

use crate::{
    App,
    grpc_client::NodeClient,
    model::{
        hosts::{self, Host},
        stale_vm_copies, vms,
    },
};

/// How often the hosts with stale copies are asked whether they are back.
const CHECK_INTERVAL: Duration = Duration::from_secs(5);

/// How long a node has to say that it is back.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

/// The tasks that remove hosts' stale copies, by host, so that a slow one
/// holds up no other.
type Removals = HashMap<Uuid, JoinHandle<()>>;

pub async fn start(env: App) {
    let mut ticker = interval(CHECK_INTERVAL);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut removals = Removals::new();
    loop {
        ticker.tick().await;
        if env.maintenance_mode() {
            continue;
        }
        removals.retain(|_, removal| !removal.is_finished());
        if let Err(e) = remove_all(env.pool(), &mut removals).await {
            warn!("Failed to look for stale copies of VMs: {e}");
        }
    }
}

/// Start to remove the stale copies on the hosts where no task does yet.
async fn remove_all(pool: &PgPool, removals: &mut Removals) -> Result<(), sqlx::Error> {
    let mut by_host: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    for copy in stale_vm_copies::list(pool).await? {
        by_host.entry(copy.host_id).or_default().push(copy.vm_id);
    }
    by_host.retain(|host_id, _| !removals.contains_key(host_id));
    for (host_id, vm_ids) in by_host {
        // Deleted since, its copies with it.
        let Some(host) = hosts::get_by_id(pool, host_id).await? else {
            continue;
        };
        let removal = tokio::spawn(remove_all_from(pool.clone(), host, vm_ids));
        removals.insert(host_id, removal);
    }
    Ok(())
}

/// Remove `host`'s stale copies of `vm_ids`, if it answers.
async fn remove_all_from(pool: PgPool, host: Host, vm_ids: Vec<Uuid>) {
    let client = NodeClient::new(&host.address, host.port as u16);
    if client.answers(ANSWER_TIMEOUT).await {
        for vm_id in vm_ids {
            remove(&pool, vm_id, &host).await;
        }
    }
}

/// Record that `vm_id` is no longer on `host`, and remove what it left there:
/// now, or if that fails, once the host answers.
pub(crate) async fn leave(pool: &PgPool, vm_id: Uuid, host: &Host) -> Result<(), sqlx::Error> {
    stale_vm_copies::add(pool, vm_id, host.id).await?;
    remove(pool, vm_id, host).await;
    Ok(())
}

/// Delete `vm_id` with the storage objects of its own, and what `host`, the
/// one it is on, has of it. A host that doesn't answer doesn't keep the VM
/// from being deleted: what it has is stale from then on.
pub(crate) async fn delete_vm(
    pool: &PgPool,
    vm_id: Uuid,
    host: Option<&Host>,
) -> Result<(), sqlx::Error> {
    let mut left_on = None;
    if let Some(host) = host
        && let Err(e) = remove_from(host, vm_id).await
    {
        warn!(
            %vm_id, host = %host.name, error = %format!("{e:#}"),
            "Failed to remove a deleted VM from its host; it will be tried again"
        );
        left_on = Some(host.id);
    }
    let mut tx = pool.begin().await?;
    let deleted = vms::delete_tx(&mut tx, vm_id).await?;
    if let Some(host_id) = left_on {
        stale_vm_copies::add(tx.as_mut(), vm_id, host_id).await?;
    }
    tx.commit().await?;
    crate::storage_cleanup::process_now(pool, &deleted).await;
    Ok(())
}

/// Have `host` remove its stale copy of `vm_id`, if it still is one. One that
/// it doesn't remove is tried again.
pub(crate) async fn remove(pool: &PgPool, vm_id: Uuid, host: &Host) {
    match try_remove(pool, vm_id, host).await {
        Ok(true) => info!(%vm_id, host = %host.name, "Removed a stale copy of a VM"),
        Ok(false) => {}
        Err(e) => warn!(
            %vm_id, host = %host.name, error = %format!("{e:#}"),
            "Failed to remove a stale copy of a VM; it will be tried again"
        ),
    }
}

/// The record stays locked until the node has answered, so that nobody puts
/// the VM back on `host` while it is being removed there.
async fn try_remove(pool: &PgPool, vm_id: Uuid, host: &Host) -> anyhow::Result<bool> {
    let mut tx = pool.begin().await?;
    if !stale_vm_copies::lock_tx(&mut tx, vm_id, host.id).await? {
        return Ok(false);
    }
    remove_from(host, vm_id).await?;
    stale_vm_copies::delete_tx(&mut tx, vm_id, host.id).await?;
    tx.commit().await?;
    Ok(true)
}

/// Without a time limit, but for a host that stops answering: a node forgets
/// the VM before it kills its hypervisor, so one whose caller gave up on it
/// would next say that the VM is gone.
async fn remove_from(host: &Host, vm_id: Uuid) -> anyhow::Result<()> {
    NodeClient::new(&host.address, host.port as u16)
        .remove_vm(vm_id)
        .await
}
