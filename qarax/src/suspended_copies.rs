//! Copies suspended VMs to a storage pool (`suspend.copy_pool`), so that a VM
//! whose host is down or full when it is woken wakes on another
//! ([`crate::handlers::vm::suspend`]).
//!
//! Suspending a VM doesn't wait for its copy, nor does a wake: a VM that is
//! woken first is woken where it is, and what there was of its copy goes.
use std::time::Duration;

use anyhow::{Context, ensure};
use futures::{StreamExt, stream};
use tracing::{info, warn};

use crate::{
    App,
    grpc_client::NodeClient,
    model::{
        storage_objects,
        storage_pools::{self, StoragePool, StoragePoolType},
        suspended_copies::{self, Uncopied},
    },
};

/// How often to look for suspended VMs without a copy.
const INTERVAL: Duration = Duration::from_secs(5);

/// How long to leave them after a copy failed: what failed it (a full pool,
/// say) likely fails the next one too, once it has written as much.
const RETRY_AFTER: Duration = Duration::from_secs(30);

/// How many VMs are copied at once.
const CONCURRENCY: usize = 4;

/// Copy suspended VMs to the storage pool named `pool_name`.
pub async fn start(env: App, pool_name: String) {
    // Those of a control plane that stopped while its hosts wrote them.
    if let Err(e) = abandon_unfinished(&env).await {
        warn!("Failed to drop unfinished copies of suspended VMs: {e}");
    }
    let mut wait = INTERVAL;
    loop {
        tokio::time::sleep(wait).await;
        if env.maintenance_mode() {
            continue;
        }
        wait = match copy_all(&env, &pool_name).await {
            Ok(()) => INTERVAL,
            Err(e) => {
                warn!("Failed to copy suspended VMs to pool {pool_name:?}: {e:#}");
                RETRY_AFTER
            }
        };
    }
}

async fn abandon_unfinished(env: &App) -> Result<(), sqlx::Error> {
    for id in suspended_copies::list_unfinished(env.pool()).await? {
        suspended_copies::abandon(env.pool(), id).await?;
    }
    Ok(())
}

/// Copy the suspended VMs without a copy. Each is tried, and the first error
/// returned.
async fn copy_all(env: &App, pool_name: &str) -> anyhow::Result<()> {
    let pool = storage_pools::get_by_name(env.pool(), pool_name)
        .await?
        .context("there is no such storage pool")?;
    ensure!(
        pool.pool_type == StoragePoolType::Nfs,
        "suspend.copy_pool has to be an NFS pool"
    );
    let vms = suspended_copies::list_uncopied(env.pool(), pool.id).await?;
    let pool = &pool;
    stream::iter(vms)
        .map(|vm| async move {
            copy(env, pool, &vm)
                .await
                .with_context(|| format!("VM {}", vm.vm_id))
        })
        .buffer_unordered(CONCURRENCY)
        .fold(Ok(()), async |all, copied| all.and(copied))
        .await
}

/// Have the host of `vm` copy it to `pool`.
async fn copy(env: &App, pool: &StoragePool, vm: &Uncopied) -> anyhow::Result<()> {
    let Some(object) = suspended_copies::begin(env.pool(), vm, pool.id).await? else {
        return Ok(());
    };
    let dir = storage_objects::get_path_from_config(&object.config)
        .context("the copy's storage object has no path")?;
    let client = NodeClient::new(&vm.address, vm.port as u16);
    if let Err(e) = client
        .copy_suspended_vm(vm.vm_id, &vm.hypervisor, &dir)
        .await
    {
        // One of a VM that woke meanwhile fails for that.
        let failed = suspended_copies::abandon(env.pool(), object.id).await?;
        return if failed { Err(e) } else { Ok(()) };
    }
    if suspended_copies::finish(env.pool(), object.id).await? {
        info!(vm_id = %vm.vm_id, pool = %pool.name, "Copied suspended VM");
        return Ok(());
    }
    // Dropped meanwhile: its files may have been written after those of its
    // storage object were removed.
    client.delete_storage_files(pool, object.id).await
}
