/// Background task that fails over HA-enabled VMs from failed hosts.
///
/// The resource monitor marks hosts `Down` when probes fail, and an operator
/// marks a down host `Fenced` once it is known to run none of its VMs. This
/// monitor re-probes those hosts on every tick and cold-restarts the resident
/// VMs that have `ha_enabled` of a fenced one on another eligible host via
/// the regular scheduling path. A host that is only down may still run its
/// VMs (it may be cut off from the control plane alone). Once it has stayed
/// unreachable for `ha.failover_grace_seconds`, this monitor powers it off
/// and marks it `Fenced` itself, if it was told how (`host_power`) and one of
/// those VMs has a host to go to. Otherwise the VMs its storage lease fences
/// go then, and the others wait for the operator.
///
/// The storage lease: a VM on Cloud Hypervisor locks its disk images, and on
/// an NFS pool the NFS server holds the lock of a writable one for the VM's
/// host only while the host renews its NFS lease. So while the VM still runs
/// there, its start on another host fails on the lock (and it goes back, as
/// below); once the lease has run out, the old host's node has killed it
/// (`qarax_node::storage::lease`), and the start gets the lock.
///
/// Split-brain guards (a VM must never run twice against shared storage):
/// - failover waits for the host to be fenced, which it is once its
///   management controller reads it as off or an operator confirms it, or for
///   the grace period for a VM its storage lease fences, *and* a fresh probe
///   failure immediately before acting,
/// - only VMs whose disks all live on shared pools are eligible,
/// - failed-over VMs are tagged with `failed_over_from` in their config; if
///   the source host ever becomes reachable again while still marked Down,
///   the stale copies are force-stopped and deleted before anything else.
///   A VM that doesn't start where it was failed over to goes back to the
///   dead host as it was, untagged, so that a host that recovers keeps the
///   copy it runs, and is tried again after `ha.retry_cooldown_seconds`.
use std::collections::{HashMap, HashSet};

use sqlx::{Postgres, Transaction};

use tokio::time::{Duration, Instant, interval_at};
use tracing::{info, warn};
use uuid::Uuid;

use crate::App;
use crate::configuration::HaSettings;
use crate::errors::Error;
use crate::grpc_client::NodeClient;
use crate::handlers::host::handler::evacuation_scheduling_request;
use crate::handlers::vm::handler::begin_vm_start;
use crate::model::{
    host_gpus, host_power,
    hosts::{self, Host, HostStatus},
    jobs::{self, JobType, NewJob},
    storage_objects,
    storage_pools::{self, StoragePoolType},
    vm_disks,
    vms::{self, Hypervisor, Vm, VmOp, VmStatus},
};
use crate::redfish::Controller;

/// What the monitor remembers between ticks, and the decisions it makes from
/// that alone: when a down host has been unreachable long enough to fail over
/// from, and when to try a VM again. It does no I/O; the caller probes the
/// hosts and reads the clock.
struct MonitorState {
    /// How long a host that is down but not fenced must stay unreachable
    /// before it is powered off, or the VMs its storage lease fences fail
    /// over.
    grace: Duration,
    cooldown: Duration,
    /// When the monitor itself first confirmed each down host unreachable.
    unreachable_since: HashMap<Uuid, Instant>,
    /// Last failover attempt per VM, for retry cooldown.
    last_attempt: HashMap<Uuid, Instant>,
}

/// What to do about a host marked Down or Fenced, given a fresh probe of it.
#[derive(Debug, PartialEq, Eq)]
enum HostAction {
    /// It answered. Never fail over from a live host (it may have recovered
    /// before an operator re-enabled it); remove the stale copies of VMs
    /// already failed over from it instead.
    CleanUp,
    /// It didn't answer, but may still run its VMs: it isn't fenced, and
    /// hasn't been unreachable for the grace period.
    Wait,
    /// It didn't answer, and the fence shows that some of its HA VMs no
    /// longer run there: fail those over.
    FailOver(Fence),
}

/// What shows that a VM of a host that doesn't answer no longer runs there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fence {
    /// The host is fenced: it was powered off, or an operator confirmed that
    /// none of its VMs runs.
    Confirmed,
    /// The host hasn't answered for the grace period: a VM its storage lease
    /// fences can't start elsewhere while it still runs there.
    StorageLease,
}

impl MonitorState {
    fn new(settings: &HaSettings) -> Self {
        Self {
            grace: Duration::from_secs(settings.failover_grace_seconds),
            cooldown: Duration::from_secs(settings.retry_cooldown_seconds),
            unreachable_since: HashMap::new(),
            last_attempt: HashMap::new(),
        }
    }

    /// Forget the hosts no longer marked Down or Fenced, so that one marked
    /// Down again starts a new grace period.
    fn retain_down_hosts(&mut self, down: impl IntoIterator<Item = Uuid>) {
        let down: HashSet<Uuid> = down.into_iter().collect();
        self.unreachable_since
            .retain(|host_id, _| down.contains(host_id));
    }

    /// What to do about host `host_id`, down or fenced as `status` says,
    /// given whether it answered a probe that ended at `now`.
    fn observe(
        &mut self,
        host_id: Uuid,
        status: &HostStatus,
        reachable: bool,
        now: Instant,
    ) -> HostAction {
        if reachable {
            self.unreachable_since.remove(&host_id);
            return HostAction::CleanUp;
        }
        if *status == HostStatus::Fenced {
            return HostAction::FailOver(Fence::Confirmed);
        }
        let since = *self.unreachable_since.entry(host_id).or_insert(now);
        if now.duration_since(since) < self.grace {
            HostAction::Wait
        } else {
            HostAction::FailOver(Fence::StorageLease)
        }
    }

    /// Start a failover attempt of VM `vm_id` at `now`, unless its last one
    /// was within the cooldown. Returns whether it started.
    fn begin_attempt(&mut self, vm_id: Uuid, now: Instant) -> bool {
        let cooling_down = self
            .last_attempt
            .get(&vm_id)
            .is_some_and(|last| now.duration_since(*last) < self.cooldown);
        if !cooling_down {
            self.last_attempt.insert(vm_id, now);
        }
        !cooling_down
    }
}

pub async fn start_ha_monitor(env: App, settings: HaSettings) {
    if !settings.enabled {
        info!("HA monitor: disabled by configuration");
        return;
    }

    let period = Duration::from_secs(settings.check_interval_seconds.max(1));
    let mut ticker = interval_at(Instant::now() + period, period);
    let mut state = MonitorState::new(&settings);

    loop {
        ticker.tick().await;

        if env.maintenance_mode() {
            continue;
        }

        #[cfg(feature = "otel")]
        let _cycle_start = std::time::Instant::now();

        run_cycle(&env, &mut state).await;

        #[cfg(feature = "otel")]
        crate::vm_monitor::record_monitor_cycle("ha", _cycle_start);
    }
}

async fn run_cycle(env: &App, state: &mut MonitorState) {
    let down_hosts = match hosts::list_down_or_fenced(env.pool()).await {
        Ok(hosts) => hosts,
        Err(e) => {
            warn!("HA monitor: failed to list down hosts: {}", e);
            return;
        }
    };

    state.retain_down_hosts(down_hosts.iter().map(|h| h.id));

    for host in down_hosts {
        let client = NodeClient::new(&host.address, host.port as u16);
        let is_reachable = tokio::time::timeout(Duration::from_secs(5), client.get_node_info())
            .await
            .map(|res| res.is_ok())
            .unwrap_or(false);
        match state.observe(host.id, &host.status, is_reachable, Instant::now()) {
            HostAction::CleanUp => cleanup_stale_copies(env, &host).await,
            HostAction::Wait => {}
            HostAction::FailOver(Fence::StorageLease) if power_off(env, &host).await => {
                failover_host(env, state, &host, Fence::Confirmed).await
            }
            HostAction::FailOver(fence) => failover_host(env, state, &host, fence).await,
        }
    }
}

/// Power `host` off and mark it fenced, if qarax was told how, for its HA VMs
/// to start elsewhere. Returns whether it did. One that isn't read as off may
/// still run its VMs: it stays down, and is tried again on the next tick.
async fn power_off(env: &App, host: &Host) -> bool {
    match try_power_off(env, host).await {
        Ok(fenced) => fenced,
        Err(e) => {
            warn!(
                "HA monitor: failed to power off down host {}: {e:#}",
                host.name
            );
            false
        }
    }
}

async fn try_power_off(env: &App, host: &Host) -> anyhow::Result<bool> {
    let Some(power) = host_power::get(env.pool(), host.id).await? else {
        return Ok(false);
    };
    // Its other VMs may run on: they stop only for one that then starts.
    let mut wanted = false;
    for vm in collect_failover_candidates(env, host.id).await? {
        wanted = failover_target(env, &vm, host).await.is_ok();
        if wanted {
            break;
        }
    }
    if !wanted {
        return Ok(false);
    }

    warn!(
        "HA monitor: powering off down host {} ({}) to fail its HA VMs over",
        host.name, host.id
    );
    let password = env.secret_provider().resolve(&power.credential_ref)?;
    Controller::new(&power, password)?.power_off().await?;
    // Not if an operator took the host over meanwhile.
    let fenced =
        hosts::transition(env.pool(), host.id, &[HostStatus::Down], HostStatus::Fenced).await?;
    info!("HA monitor: host {} ({}) is off", host.name, host.id);
    Ok(fenced)
}

/// Remove leftover VM processes on a recovered host for VMs that were failed
/// over to another host, then clear their `failed_over_from` marker.
async fn cleanup_stale_copies(env: &App, host: &Host) {
    let stale_vms = match vms::list_failed_over_from(env.pool(), host.id).await {
        Ok(vms) => vms,
        Err(e) => {
            warn!(
                "HA monitor: failed to list failed-over VMs for host {}: {}",
                host.name, e
            );
            return;
        }
    };

    if stale_vms.is_empty() {
        return;
    }

    let client = NodeClient::new(&host.address, host.port as u16);
    for vm in stale_vms {
        let _ = client.force_stop_vm(vm.id).await;
        if let Err(e) = client.delete_vm(vm.id).await {
            let not_found = e
                .downcast_ref::<Error>()
                .map(|e| matches!(e, Error::NotFound))
                .unwrap_or(false);
            if !not_found {
                warn!(
                    "HA monitor: failed to delete stale copy of VM {} on host {}: {}",
                    vm.id, host.name, e
                );
                continue;
            }
        }

        info!(
            "HA monitor: removed stale copy of VM {} from recovered host {}",
            vm.id, host.name
        );
        let mut config = vm.config.clone();
        vms::set_failed_over_from(&mut config, None);
        if let Err(e) = vms::update_config(env.pool(), vm.id, &config).await {
            warn!(
                "HA monitor: failed to clear failed_over_from for VM {}: {}",
                vm.id, e
            );
        }
    }
}

/// VMs on the given host that are eligible for automatic failover.
async fn collect_failover_candidates(env: &App, host_id: Uuid) -> Result<Vec<Vm>, sqlx::Error> {
    let resident = vms::list_by_host(env.pool(), host_id).await?;
    Ok(resident
        .into_iter()
        .filter(|vm| vm.ha_enabled && VmOp::Failover.allows(vm.status))
        .collect())
}

async fn failover_host(env: &App, state: &mut MonitorState, host: &Host, fence: Fence) {
    let candidates = match collect_failover_candidates(env, host.id).await {
        Ok(vms) => vms,
        Err(e) => {
            warn!(
                "HA monitor: failed to list resident VMs for host {}: {}",
                host.name, e
            );
            return;
        }
    };

    for vm in candidates {
        let fenced = match fence {
            Fence::Confirmed => true,
            Fence::StorageLease => storage_lease_fences(env, &vm).await.unwrap_or_else(|e| {
                warn!(
                    "HA monitor: failed to read the disks of VM {}: {}",
                    vm.id, e
                );
                false
            }),
        };
        if fenced && state.begin_attempt(vm.id, Instant::now()) {
            failover_vm(env, &vm, host, fence).await;
        }
    }
}

/// Whether `vm`'s storage lease fences it (see the module docs): it runs on
/// Cloud Hypervisor, which locks its disk images, and has a writable disk on
/// an NFS pool, whose lock lasts only as long as its host's NFS lease.
/// Firecracker locks none, and a read lock doesn't keep a second one out.
async fn storage_lease_fences(env: &App, vm: &Vm) -> Result<bool, sqlx::Error> {
    if vm.hypervisor != Hypervisor::CloudHv {
        return Ok(false);
    }
    let object_ids: Vec<Uuid> = vm_disks::list_by_vm(env.pool(), vm.id)
        .await?
        .into_iter()
        .filter(|disk| !disk.read_only)
        .filter_map(|disk| disk.storage_object_id)
        .collect();
    let pool_ids: Vec<Uuid> = storage_objects::get_batch(env.pool(), &object_ids)
        .await?
        .into_iter()
        .map(|object| object.storage_pool_id)
        .collect();
    Ok(storage_pools::get_batch(env.pool(), &pool_ids)
        .await?
        .iter()
        .any(|pool| pool.pool_type == StoragePoolType::Nfs))
}

async fn failover_vm(env: &App, vm: &Vm, dead_host: &Host, fence: Fence) {
    info!(
        "HA monitor: failing over VM {} ({}) from dead host {} ({})",
        vm.name, vm.id, dead_host.name, dead_host.id
    );

    let job = match jobs::create(
        env.pool(),
        NewJob {
            job_type: JobType::VmFailover,
            description: Some(format!(
                "Failing over VM {} from host {}",
                vm.name, dead_host.name
            )),
            resource_id: Some(vm.id),
            resource_type: Some(jobs::resource_types::VM.to_string()),
        },
    )
    .await
    {
        Ok(job) => job,
        Err(e) => {
            warn!(
                "HA monitor: failed to create failover job for VM {}: {}",
                vm.id, e
            );
            return;
        }
    };

    if let Err(e) = jobs::mark_running(env.pool(), job.id).await {
        warn!(
            "HA monitor: failed to mark failover job {} as running: {}",
            job.id, e
        );
    }

    let moved = match move_off_dead_host(env, vm, dead_host, fence).await {
        Ok(moved) => moved,
        Err(error) => {
            warn!(
                "HA monitor: failover of VM {} from host {} failed: {}",
                vm.name, dead_host.name, error
            );
            let _ = jobs::mark_failed(env.pool(), job.id, &error.to_string()).await;
            return;
        }
    };
    // Its own task, so that a slow boot holds up no other failover: one whose
    // disk the dead host's storage still holds a lock on waits for the lock.
    tokio::spawn(start_on_target(
        env.clone(),
        vm.clone(),
        dead_host.clone(),
        moved,
        job.id,
    ));
}

/// Where a failover put a VM, and what it had before.
struct FailoverMove {
    target: Host,
    previous_status: VmStatus,
    gpu_request: Option<hosts::GpuRequest>,
}

/// Start the VM a failover moved, and end failover job `job_id` as the start
/// ends. A VM that doesn't start goes back to the dead host as it was.
async fn start_on_target(env: App, vm: Vm, dead_host: Host, moved: FailoverMove, job_id: Uuid) {
    let started = match begin_vm_start(&env, vm.id).await {
        Ok(start) => start.boot.await.map(|()| start.job_id),
        Err(e) => Err(e.to_string()),
    };
    match started {
        Ok(start_job_id) => {
            info!(
                "HA monitor: VM {} ({}) failed over from host {} to host {} (start job {})",
                vm.name, vm.id, dead_host.name, moved.target.name, start_job_id
            );
            let result = serde_json::json!({
                "source_host_id": dead_host.id,
                "target_host_id": moved.target.id,
                "start_job_id": start_job_id,
            });
            let _ = jobs::mark_completed(env.pool(), job_id, Some(result)).await;
        }
        Err(error) => {
            warn!(
                "HA monitor: VM {} did not start on host {}, so it goes back to host {} to be tried again: {}",
                vm.name, moved.target.name, dead_host.name, error
            );
            if let Err(e) = revert_failover_move(
                &env,
                &vm,
                moved.previous_status,
                dead_host.id,
                &moved.gpu_request,
            )
            .await
            {
                warn!(
                    "HA monitor: failed to put VM {} back on host {} after its start failed: {}",
                    vm.id, dead_host.name, e
                );
            }
            let _ = jobs::mark_failed(env.pool(), job_id, &error).await;
        }
    }
}

/// Pick a host for the VM and point the VM at it, `Created` there.
async fn move_off_dead_host(
    env: &App,
    vm: &Vm,
    dead_host: &Host,
    fence: Fence,
) -> Result<FailoverMove, Error> {
    let (target, gpu_request) = failover_target(env, vm, dead_host).await?;

    match fence {
        // The host may have come back since the probe: a copy still running
        // there is one that shouldn't be, so remove it before starting
        // elsewhere. Best-effort, with a short timeout, as the host most
        // likely still doesn't answer.
        Fence::Confirmed => {
            let old_client = NodeClient::new(&dead_host.address, dead_host.port as u16);
            let cleanup_timeout = Duration::from_secs(2);
            let _ = tokio::time::timeout(cleanup_timeout, old_client.force_stop_vm(vm.id)).await;
            let _ = tokio::time::timeout(cleanup_timeout, old_client.delete_vm(vm.id)).await;
        }
        // A copy still running there holds its disk's lock, which fails the
        // start elsewhere: the lock decides where the VM runs, and a host
        // back since the probe keeps it.
        Fence::StorageLease => {}
    }

    let previous_status =
        move_vm_to_failover_target(env, vm, dead_host.id, target.id, &gpu_request).await?;

    Ok(FailoverMove {
        target,
        previous_status,
        gpu_request,
    })
}

/// The host the VM would fail over to, and the GPUs it needs there.
async fn failover_target(
    env: &App,
    vm: &Vm,
    dead_host: &Host,
) -> Result<(Host, Option<hosts::GpuRequest>), Error> {
    let required_pool_ids = shared_disk_pool_ids(env, vm).await?;
    let gpu_request = gpu_request_for_vm(env, vm).await?;
    let target =
        pick_failover_host(env, vm, dead_host.id, &required_pool_ids, &gpu_request).await?;
    Ok((target, gpu_request))
}

/// Point the VM at `target_host_id` in one transaction: status `Created`
/// (which makes the start path re-create it there), the host, the
/// `failed_over_from` marker that gets the stale copy cleaned up if the dead
/// host recovers, and its GPUs. Returns the status the VM left.
async fn move_vm_to_failover_target(
    env: &App,
    vm: &Vm,
    dead_host_id: Uuid,
    target_host_id: Uuid,
    gpu_request: &Option<hosts::GpuRequest>,
) -> Result<VmStatus, Error> {
    let mut config = vm.config.clone();
    vms::set_failed_over_from(&mut config, Some(dead_host_id));

    let mut tx = env.pool().begin().await?;
    let previous = vms::transition_tx(
        &mut tx,
        vm.id,
        VmOp::Failover.allowed_from(),
        VmOp::Failover.target(),
    )
    .await?
    .ok_or_else(|| {
        Error::Conflict(format!(
            "VM {} is no longer running, paused or unknown",
            vm.id
        ))
    })?;
    vms::update_config(tx.as_mut(), vm.id, &config).await?;
    vms::update_host_id(tx.as_mut(), vm.id, target_host_id).await?;
    if let Some(gpu_request) = gpu_request {
        reallocate_vm_gpus(&mut tx, vm.id, target_host_id, gpu_request).await?;
    }
    tx.commit().await?;

    vms::announce_transition(env.pool(), vm.id, previous, VmOp::Failover.target()).await;
    Ok(previous)
}

/// Undo [`move_vm_to_failover_target`] in one transaction. A VM that is no
/// longer `Created` was taken over by someone else since, and stays as it is.
async fn revert_failover_move(
    env: &App,
    vm: &Vm,
    previous_status: VmStatus,
    dead_host_id: Uuid,
    gpu_request: &Option<hosts::GpuRequest>,
) -> Result<(), Error> {
    let mut tx = env.pool().begin().await?;
    if vms::transition_tx(&mut tx, vm.id, &[VmStatus::Created], previous_status)
        .await?
        .is_none()
    {
        return Ok(());
    }
    vms::update_config(tx.as_mut(), vm.id, &vm.config).await?;
    vms::update_host_id(tx.as_mut(), vm.id, dead_host_id).await?;
    if let Some(gpu_request) = gpu_request {
        reallocate_vm_gpus(&mut tx, vm.id, dead_host_id, gpu_request).await?;
    }
    tx.commit().await?;

    vms::announce_transition(env.pool(), vm.id, VmStatus::Created, previous_status).await;
    Ok(())
}

/// GPU requirements derived from the GPUs currently allocated to the VM on
/// the dead host. `None` means the VM has no GPUs attached.
async fn gpu_request_for_vm(env: &App, vm: &Vm) -> Result<Option<hosts::GpuRequest>, Error> {
    let allocated = host_gpus::list_by_vm(env.pool(), vm.id).await?;
    if allocated.is_empty() {
        return Ok(None);
    }

    Ok(Some(hosts::GpuRequest {
        count: allocated.len() as i32,
        vendor: allocated.iter().find_map(|g| g.vendor.clone()),
        model: allocated.iter().find_map(|g| g.model.clone()),
        min_vram_bytes: allocated.iter().filter_map(|g| g.vram_bytes).min(),
    }))
}

/// Move the VM's GPU allocation to `target_host_id` inside the caller's
/// transaction, which must roll back on error so a partial allocation never
/// leaves the VM without its required GPUs.
async fn reallocate_vm_gpus(
    tx: &mut Transaction<'_, Postgres>,
    vm_id: Uuid,
    target_host_id: Uuid,
    gpu_request: &hosts::GpuRequest,
) -> Result<(), Error> {
    host_gpus::deallocate_by_vm_tx(tx, vm_id).await?;
    let allocated = host_gpus::allocate_gpus(
        tx,
        target_host_id,
        vm_id,
        gpu_request.count,
        gpu_request.vendor.as_deref(),
        gpu_request.model.as_deref(),
        gpu_request.min_vram_bytes,
    )
    .await?;

    if (allocated.len() as i32) < gpu_request.count {
        return Err(Error::UnprocessableEntity(format!(
            "requested {} GPUs for failover but only {} available on target host",
            gpu_request.count,
            allocated.len()
        )));
    }

    Ok(())
}

/// Pool IDs backing the VM's disks. Errors if any of them is not on shared
/// storage — such disks cannot be reattached on another host.
async fn shared_disk_pool_ids(env: &App, vm: &Vm) -> Result<Vec<Uuid>, Error> {
    let db_disks = vm_disks::list_by_vm(env.pool(), vm.id).await?;
    let so_ids: Vec<Uuid> = db_disks
        .iter()
        .filter_map(|d| d.storage_object_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    if so_ids.is_empty() {
        return Ok(Vec::new());
    }

    let objects = storage_objects::get_batch(env.pool(), &so_ids).await?;
    let pool_ids: Vec<Uuid> = objects
        .iter()
        .map(|o| o.storage_pool_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let pools = storage_pools::get_batch(env.pool(), &pool_ids).await?;
    for pool in &pools {
        if !pool.pool_type.is_shared() {
            return Err(Error::UnprocessableEntity(format!(
                "disk on pool '{}' ({:?}) is not on shared storage; cannot fail over",
                pool.name, pool.pool_type
            )));
        }
    }

    Ok(pool_ids)
}

/// Pick a destination host for the VM, excluding the dead host and any
/// candidate that does not have all required storage pools attached.
async fn pick_failover_host(
    env: &App,
    vm: &Vm,
    dead_host_id: Uuid,
    required_pool_ids: &[Uuid],
    gpu_request: &Option<hosts::GpuRequest>,
) -> Result<Host, Error> {
    let base_request =
        evacuation_scheduling_request(env, vm, dead_host_id, gpu_request.clone()).await?;
    let mut excluded_host_ids = base_request.excluded_host_ids.clone();

    loop {
        let mut tx = env.pool().begin().await?;
        let candidate = hosts::pick_host_tx(
            &mut tx,
            &hosts::SchedulingRequest {
                excluded_host_ids: excluded_host_ids.clone(),
                ..base_request.clone()
            },
            env.scheduling(),
        )
        .await?;
        drop(tx);

        let Some(candidate) = candidate else {
            return Err(Error::UnprocessableEntity(format!(
                "no eligible destination host found for VM '{}'",
                vm.name
            )));
        };

        let mut has_all_pools = true;
        for pool_id in required_pool_ids {
            if !storage_pools::host_has_pool(env.pool(), candidate.id, *pool_id).await? {
                has_all_pools = false;
                break;
            }
        }
        if has_all_pools {
            return Ok(candidate);
        }
        excluded_host_ids.push(candidate.id);
    }
}

#[cfg(test)]
mod tests {
    use tokio::time::{Duration, Instant};
    use uuid::Uuid;

    use super::{Fence, HostAction, MonitorState};
    use crate::configuration::HaSettings;
    use crate::model::hosts::HostStatus;

    const GRACE: Duration = Duration::from_secs(60);
    const COOLDOWN: Duration = Duration::from_secs(30);
    const SECOND: Duration = Duration::from_secs(1);

    fn state() -> MonitorState {
        MonitorState::new(&HaSettings {
            failover_grace_seconds: GRACE.as_secs(),
            retry_cooldown_seconds: COOLDOWN.as_secs(),
            ..HaSettings::default()
        })
    }

    /// A down host may only be cut off from the control plane, still running
    /// its VMs: only the VMs its storage lease fences go, once it has been
    /// unreachable for the grace period.
    #[test]
    fn a_down_host_is_failed_over_by_its_storage_lease_after_the_grace_period() {
        let mut state = state();
        let host = Uuid::new_v4();
        let t0 = Instant::now();
        let down = HostStatus::Down;
        assert_eq!(state.observe(host, &down, false, t0), HostAction::Wait);
        assert_eq!(
            state.observe(host, &down, false, t0 + GRACE - SECOND),
            HostAction::Wait
        );
        assert_eq!(
            state.observe(host, &down, false, t0 + GRACE),
            HostAction::FailOver(Fence::StorageLease)
        );
    }

    /// Once an operator confirms a host fenced, all its HA VMs go at once,
    /// unless it answers.
    #[test]
    fn a_confirmed_fenced_host_is_failed_over_at_once() {
        let mut state = state();
        let host = Uuid::new_v4();
        let t0 = Instant::now();
        let fenced = HostStatus::Fenced;
        assert_eq!(state.observe(host, &fenced, true, t0), HostAction::CleanUp);
        assert_eq!(
            state.observe(host, &fenced, false, t0 + SECOND),
            HostAction::FailOver(Fence::Confirmed)
        );
    }

    #[test]
    fn a_down_host_that_answers_starts_a_new_grace_period() {
        let mut state = state();
        let host = Uuid::new_v4();
        let t0 = Instant::now();
        let down = HostStatus::Down;
        state.observe(host, &down, false, t0);
        assert_eq!(
            state.observe(host, &down, true, t0 + GRACE / 2),
            HostAction::CleanUp
        );
        let t1 = t0 + GRACE;
        assert_eq!(state.observe(host, &down, false, t1), HostAction::Wait);
        assert_eq!(
            state.observe(host, &down, false, t1 + GRACE),
            HostAction::FailOver(Fence::StorageLease)
        );
    }

    #[test]
    fn a_host_marked_down_again_starts_a_new_grace_period() {
        let mut state = state();
        let host = Uuid::new_v4();
        let t0 = Instant::now();
        let down = HostStatus::Down;
        state.observe(host, &down, false, t0);
        // Marked Up, then Down again, between two ticks.
        state.retain_down_hosts([]);
        assert_eq!(
            state.observe(host, &down, false, t0 + GRACE),
            HostAction::Wait
        );
    }

    #[test]
    fn a_vm_is_tried_again_only_after_the_cooldown() {
        let mut state = state();
        let vm = Uuid::new_v4();
        let t0 = Instant::now();
        assert!(state.begin_attempt(vm, t0));
        assert!(!state.begin_attempt(vm, t0 + COOLDOWN - SECOND));
        assert!(state.begin_attempt(vm, t0 + COOLDOWN));
    }
}

#[cfg(test)]
mod db_tests {
    use uuid::Uuid;

    use super::{collect_failover_candidates, gpu_request_for_vm, reallocate_vm_gpus};
    use crate::{
        model::{
            host_gpus::{self, GpuDiscovery},
            hosts::{GpuRequest, HostStatus},
            vms::{self, ResolvedNewVm, VmStatus},
        },
        test_support::{TestDatabase, resolved_vm},
    };

    /// Inserts a VM on `host_id` through the writer the create handler uses.
    async fn insert_vm(
        db: &TestDatabase,
        name: &str,
        host_id: Uuid,
        status: VmStatus,
        ha: bool,
    ) -> Uuid {
        let vm = ResolvedNewVm {
            config: serde_json::json!({ "ha_enabled": ha }),
            ..resolved_vm(name)
        };
        let mut tx = db.pool.begin().await.expect("Failed to begin tx");
        let vm_id = vms::create_tx_with_status(&mut tx, &vm, Some(host_id), status)
            .await
            .expect("Failed to insert VM");
        tx.commit().await.expect("Failed to commit");
        vm_id
    }

    #[tokio::test]
    async fn only_active_ha_vms_are_failover_candidates() {
        let db = TestDatabase::new().await;
        let host_id = db.add_host("ha-test-host", HostStatus::Down).await;

        let mut expected = Vec::new();
        for (name, status) in [
            ("ha-running", VmStatus::Running),
            ("ha-paused", VmStatus::Paused),
            ("ha-unknown", VmStatus::Unknown),
        ] {
            expected.push(insert_vm(&db, name, host_id, status, true).await);
        }
        insert_vm(&db, "plain-running", host_id, VmStatus::Running, false).await;
        insert_vm(&db, "ha-stopped", host_id, VmStatus::Shutdown, true).await;
        insert_vm(&db, "ha-never-started", host_id, VmStatus::Created, true).await;

        let candidates = collect_failover_candidates(&db.app(), host_id)
            .await
            .expect("Failed to collect candidates");

        let mut ids: Vec<Uuid> = candidates.iter().map(|vm| vm.id).collect();
        ids.sort();
        expected.sort();
        assert_eq!(ids, expected);
    }

    #[tokio::test]
    async fn failed_over_vms_are_listed_by_source_host() {
        let db = TestDatabase::new().await;
        let host_id = db.add_host("ha-test-host", HostStatus::Down).await;
        let vm_id = insert_vm(&db, "ha-failed-over", host_id, VmStatus::Running, true).await;

        let vm = vms::get(&db.pool, vm_id).await.expect("Failed to get VM");
        let mut config = vm.config.clone();
        vms::set_failed_over_from(&mut config, Some(host_id));
        vms::update_config(&db.pool, vm_id, &config)
            .await
            .expect("Failed to update VM config");

        let listed = vms::list_failed_over_from(&db.pool, host_id)
            .await
            .expect("Failed to list failed-over VMs");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, vm_id);
        // The HA flag must survive the marker updates.
        assert!(listed[0].ha_enabled);

        vms::set_failed_over_from(&mut config, None);
        vms::update_config(&db.pool, vm_id, &config)
            .await
            .expect("Failed to clear marker");

        let listed = vms::list_failed_over_from(&db.pool, host_id)
            .await
            .expect("Failed to list failed-over VMs");
        assert!(listed.is_empty());
        assert!(vms::get(&db.pool, vm_id).await.unwrap().ha_enabled);
    }

    #[tokio::test]
    async fn gpu_request_reflects_current_allocation() {
        let db = TestDatabase::new().await;
        let host_id = db.add_host("ha-test-host", HostStatus::Down).await;
        let vm_id = insert_vm(&db, "gpu-vm", host_id, VmStatus::Running, true).await;

        host_gpus::sync_gpus(
            &db.pool,
            host_id,
            &[GpuDiscovery {
                pci_address: "0000:00:01.0".to_string(),
                model: "A100".to_string(),
                vendor: "nvidia".to_string(),
                vram_bytes: 80 * 1024 * 1024 * 1024,
                iommu_group: 1,
                numa_node: 0,
            }],
        )
        .await
        .expect("Failed to sync GPUs");

        let mut tx = db.pool.begin().await.expect("Failed to begin tx");
        let allocated = host_gpus::allocate_gpus(&mut tx, host_id, vm_id, 1, None, None, None)
            .await
            .expect("Failed to allocate GPU");
        assert_eq!(allocated.len(), 1);
        tx.commit().await.expect("Failed to commit");

        let vm = vms::get(&db.pool, vm_id).await.expect("Failed to get VM");
        let gpu_request = gpu_request_for_vm(&db.app(), &vm)
            .await
            .expect("Failed to compute GPU request")
            .expect("Expected a GPU request");

        assert_eq!(gpu_request.count, 1);
        assert_eq!(gpu_request.vendor, Some("nvidia".to_string()));
        assert_eq!(gpu_request.model, Some("A100".to_string()));
        assert_eq!(gpu_request.min_vram_bytes, Some(80 * 1024 * 1024 * 1024));
    }

    #[tokio::test]
    async fn gpu_request_is_none_without_allocated_gpus() {
        let db = TestDatabase::new().await;
        let host_id = db.add_host("ha-test-host", HostStatus::Down).await;
        let vm_id = insert_vm(&db, "no-gpu-vm", host_id, VmStatus::Running, true).await;

        let vm = vms::get(&db.pool, vm_id).await.expect("Failed to get VM");
        let gpu_request = gpu_request_for_vm(&db.app(), &vm)
            .await
            .expect("Failed to compute GPU request");
        assert!(gpu_request.is_none());
    }

    #[tokio::test]
    async fn reallocate_vm_gpus_moves_allocation_to_target_host() {
        let db = TestDatabase::new().await;
        let dead_host_id = db.add_host("ha-test-host-dead", HostStatus::Down).await;
        let target_host_id = db.add_host("ha-test-host-target", HostStatus::Down).await;
        let vm_id = insert_vm(&db, "gpu-vm", dead_host_id, VmStatus::Running, true).await;

        host_gpus::sync_gpus(
            &db.pool,
            dead_host_id,
            &[GpuDiscovery {
                pci_address: "0000:00:01.0".to_string(),
                model: "A100".to_string(),
                vendor: "nvidia".to_string(),
                vram_bytes: 80 * 1024 * 1024 * 1024,
                iommu_group: 1,
                numa_node: 0,
            }],
        )
        .await
        .expect("Failed to sync GPUs on dead host");

        host_gpus::sync_gpus(
            &db.pool,
            target_host_id,
            &[GpuDiscovery {
                pci_address: "0000:00:02.0".to_string(),
                model: "A100".to_string(),
                vendor: "nvidia".to_string(),
                vram_bytes: 80 * 1024 * 1024 * 1024,
                iommu_group: 1,
                numa_node: 0,
            }],
        )
        .await
        .expect("Failed to sync GPUs on target host");

        let mut tx = db.pool.begin().await.expect("Failed to begin tx");
        host_gpus::allocate_gpus(&mut tx, dead_host_id, vm_id, 1, None, None, None)
            .await
            .expect("Failed to allocate GPU on dead host");
        tx.commit().await.expect("Failed to commit");

        let gpu_request = GpuRequest {
            count: 1,
            vendor: Some("nvidia".to_string()),
            model: Some("A100".to_string()),
            min_vram_bytes: None,
        };
        let mut tx = db.pool.begin().await.expect("Failed to begin tx");
        reallocate_vm_gpus(&mut tx, vm_id, target_host_id, &gpu_request)
            .await
            .expect("Failed to reallocate GPUs");
        tx.commit().await.expect("Failed to commit");

        let allocated = host_gpus::list_by_vm(&db.pool, vm_id)
            .await
            .expect("Failed to list GPUs by VM");
        assert_eq!(allocated.len(), 1);
        assert_eq!(allocated[0].host_id, target_host_id);
        assert_eq!(allocated[0].pci_address, "0000:00:02.0");

        let dead_host_gpus = host_gpus::list_by_host(&db.pool, dead_host_id)
            .await
            .expect("Failed to list GPUs on dead host");
        assert!(dead_host_gpus[0].vm_id.is_none());
    }

    #[tokio::test]
    async fn reallocate_vm_gpus_fails_when_target_lacks_gpus() {
        let db = TestDatabase::new().await;
        let dead_host_id = db.add_host("ha-test-host-dead", HostStatus::Down).await;
        let target_host_id = db.add_host("ha-test-host-target", HostStatus::Down).await;
        let vm_id = insert_vm(&db, "gpu-vm", dead_host_id, VmStatus::Running, true).await;

        host_gpus::sync_gpus(
            &db.pool,
            dead_host_id,
            &[GpuDiscovery {
                pci_address: "0000:00:01.0".to_string(),
                model: "A100".to_string(),
                vendor: "nvidia".to_string(),
                vram_bytes: 80 * 1024 * 1024 * 1024,
                iommu_group: 1,
                numa_node: 0,
            }],
        )
        .await
        .expect("Failed to sync GPUs on dead host");

        let mut tx = db.pool.begin().await.expect("Failed to begin tx");
        host_gpus::allocate_gpus(&mut tx, dead_host_id, vm_id, 1, None, None, None)
            .await
            .expect("Failed to allocate GPU on dead host");
        tx.commit().await.expect("Failed to commit");

        let gpu_request = GpuRequest {
            count: 1,
            vendor: Some("nvidia".to_string()),
            model: Some("A100".to_string()),
            min_vram_bytes: None,
        };
        let mut tx = db.pool.begin().await.expect("Failed to begin tx");
        let result = reallocate_vm_gpus(&mut tx, vm_id, target_host_id, &gpu_request).await;
        assert!(result.is_err());
        drop(tx);

        // The original allocation on the dead host must be untouched since
        // the transaction rolled back without committing the reallocation.
        let dead_host_gpus = host_gpus::list_by_host(&db.pool, dead_host_id)
            .await
            .expect("Failed to list GPUs on dead host");
        assert_eq!(dead_host_gpus[0].vm_id, Some(vm_id));
    }
}
