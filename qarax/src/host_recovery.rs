//! Brings hosts up. VMs are placed on a host by the storage pools and networks
//! it is on record to have, so it is up only once its node has them attached.
//! A node that restarts loses the networks' DHCP and DNS servers, and one whose
//! host reboots the networks and pools themselves. So they are attached again
//! before a host comes up, and when the node of one that is up turns out to
//! have restarted ([`crate::resource_monitor`]).

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
};

use tracing::warn;
use uuid::Uuid;

use crate::{
    App,
    errors::Error,
    grpc_client::NodeClient,
    handlers::network::handler::reattach_host_networks,
    model::{
        hosts::{self, Host, HostStatus},
        storage_pools,
    },
    pagination::PageRequest,
};

/// Attach `host`'s storage pools and networks on its node, whose run is
/// `instance_id`, and then move the host to `Up` if its status is one of
/// `from`. Returns whether it did. Fails, naming each one, if some can't be
/// attached.
pub(crate) async fn bring_up(
    env: &App,
    host: &Host,
    instance_id: &str,
    from: &[HostStatus],
) -> Result<bool, Error> {
    let lock = attach_lock(host.id);
    let _attaching = lock.lock().await;
    let mut failures = attach_pools(env, host).await?;
    failures.extend(reattach_host_networks(env, host).await?);
    if !failures.is_empty() {
        return Err(Error::UnprocessableEntity(format!(
            "host {} can't be brought up: {}",
            host.name,
            failures.join("; ")
        )));
    }
    hosts::set_attached_instance(env.pool(), host.id, instance_id).await?;
    Ok(hosts::transition(env.pool(), host.id, from, HostStatus::Up).await?)
}

/// The lock that keeps one [`bring_up`] of a host at a time: two at once (the
/// monitor's and an operator's) would each find a pool or bridge missing on
/// the node and make it, and the second fail.
fn attach_lock(host_id: Uuid) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: LazyLock<Mutex<HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>>> =
        LazyLock::new(Default::default);
    LOCKS.lock().unwrap().entry(host_id).or_default().clone()
}

/// Attach the pools that `host` is on record to have, and the shared ones that
/// it doesn't have yet, such as those created while it was down. Returns what
/// is wrong with those of the first kind that can't be attached.
async fn attach_pools(env: &App, host: &Host) -> Result<Vec<String>, Error> {
    let client = NodeClient::new(&host.address, host.port as u16);
    let attached = storage_pools::list_for_host(env.pool(), host.id).await?;
    let mut failures = Vec::new();
    for pool in &attached {
        if let Err(e) = client.attach_storage_pool(pool).await {
            failures.push(format!("storage pool {}: {e:#}", pool.name));
        }
    }
    for pool in storage_pools::list(env.pool(), None, &PageRequest::all()).await? {
        if !pool.pool_type.is_shared() || attached.iter().any(|has| has.id == pool.id) {
            continue;
        }
        // Nothing that needs the pool is placed on a host without it, so one
        // that can't have it is up all the same.
        let joined = async {
            client.attach_storage_pool(&pool).await?;
            storage_pools::attach_host(env.pool(), pool.id, host.id).await?;
            anyhow::Ok(())
        };
        if let Err(e) = joined.await {
            warn!(
                host_id = %host.id, pool_id = %pool.id, error = %format!("{e:#}"),
                "Failed to attach a shared storage pool to a host that doesn't have it yet"
            );
        }
    }
    Ok(failures)
}
