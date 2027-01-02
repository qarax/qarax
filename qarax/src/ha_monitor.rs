/// Background task that fails over HA-enabled VMs from failed hosts.
///
/// The resource monitor marks hosts `Down` when probes fail. A down host may
/// still run its VMs (it may be cut off from the control plane alone), and a
/// VM must never run twice against shared storage. So a VM leaves its host
/// only once it is fenced, which one of these shows:
/// - its host is `Fenced`: an operator confirmed that it runs none of its VMs,
///   or this monitor powered it off, once it had stayed unreachable for
///   `ha.failover_grace_seconds`, if it was told how (`host_power`) and one of
///   those VMs has a host to go to;
/// - its storage lease has run out, after the same grace period. A VM on Cloud
///   Hypervisor locks its disk images, and on an NFS pool the NFS server holds
///   the lock of a writable one for the VM's host only while the host renews
///   its NFS lease. Once it is free, the VM no longer runs there, or the host's
///   node is killing it (`qarax_node::storage::lease`).
///
/// The host must also fail a fresh probe immediately before, and all of the
/// VM's disks must live on shared pools.
///
/// A fenced VM is moved to another eligible host, picked by the regular
/// scheduling path, and cold-started there. Whatever it left on its old host
/// is stale from then on, and removed once that host answers
/// ([`crate::stale_vm_copies`]). Until the VM runs, its failover is on record
/// (`vm_failovers`): one whose VM doesn't start goes back to the old host as it
/// was, to be tried again after `ha.retry_cooldown_seconds`, and one that a
/// restart of the control plane interrupted is ended by the next.
use std::collections::{HashMap, HashSet};

use futures::future::join_all;
use sqlx::{Postgres, Transaction};
use tokio::{
    task::JoinHandle,
    time::{Duration, Instant, interval_at, timeout},
};
use tracing::{info, warn};
use uuid::Uuid;

use crate::App;
use crate::configuration::{HaSettings, SchedulingSettings};
use crate::errors::Error;
use crate::grpc_client::{NodeClient, is_not_found, node};
use crate::handlers::host::handler::evacuation_scheduling_request;
use crate::handlers::storage_pool::handler::require_up_host_for_pool;
use crate::handlers::vm::handler::begin_vm_start;
use crate::model::{
    host_gpus, host_power,
    hosts::{self, Host, HostStatus},
    jobs::{self, JobType, NewJob},
    stale_vm_copies, storage_objects,
    storage_pools::{self, StoragePoolType},
    vm_disks,
    vm_failovers::{self, VmFailover},
    vms::{self, Hypervisor, Vm, VmOp, VmStatus},
};
use crate::redfish::Controller;

/// How long a down host has to answer the probe before a failover from it.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a node has to say whether a disk is locked. The NFS server holds
/// its answer up while it waits for a host that doesn't answer it either.
const LOCK_TIMEOUT: Duration = Duration::from_secs(5);

/// What the monitor remembers between ticks, and the decisions it makes from
/// that alone: when a down host has been unreachable long enough to fail over
/// from, and when to try a VM again. It does no I/O; the caller probes the
/// hosts and reads the clock.
struct MonitorState {
    /// How long a host that is down but not fenced must stay unreachable
    /// before its VMs may be fenced without an operator.
    grace: Duration,
    cooldown: Duration,
    /// When the monitor itself first confirmed each down host unreachable.
    unreachable_since: HashMap<Uuid, Instant>,
    /// Last failover attempt per VM, for retry cooldown.
    last_attempt: HashMap<Uuid, Instant>,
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

    /// Whether to fail over from host `host_id`, down or fenced as `status`
    /// says, given whether it answered a probe that ended at `now`. Never from
    /// one that did: it may have recovered before it was marked up again.
    fn is_lost(
        &mut self,
        host_id: Uuid,
        status: &HostStatus,
        answered: bool,
        now: Instant,
    ) -> bool {
        if answered {
            self.unreachable_since.remove(&host_id);
            return false;
        }
        if *status == HostStatus::Fenced {
            return true;
        }
        let since = *self.unreachable_since.entry(host_id).or_insert(now);
        now.duration_since(since) >= self.grace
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

/// The tasks that see the failovers on record to their end, by VM. One without
/// a task was interrupted: the control plane restarted, or failed to end it.
type Failovers = HashMap<Uuid, JoinHandle<()>>;

pub async fn start_ha_monitor(env: App, settings: HaSettings) {
    if !settings.enabled {
        info!("HA monitor: disabled by configuration");
        return;
    }

    let period = Duration::from_secs(settings.check_interval_seconds.max(1));
    let mut ticker = interval_at(Instant::now() + period, period);
    let mut state = MonitorState::new(&settings);
    let mut failovers = Failovers::new();

    loop {
        ticker.tick().await;

        if env.maintenance_mode() {
            continue;
        }

        #[cfg(feature = "otel")]
        let _cycle_start = std::time::Instant::now();

        if let Err(e) = run_cycle(&env, &mut state, &mut failovers).await {
            warn!("HA monitor: check failed: {e}");
        }

        #[cfg(feature = "otel")]
        crate::vm_monitor::record_monitor_cycle("ha", _cycle_start);
    }
}

async fn run_cycle(
    env: &App,
    state: &mut MonitorState,
    failovers: &mut Failovers,
) -> Result<(), sqlx::Error> {
    failovers.retain(|_, task| !task.is_finished());
    for failover in vm_failovers::list(env.pool()).await? {
        failovers
            .entry(failover.vm_id)
            .or_insert_with(|| tokio::spawn(end_interrupted(env.clone(), failover)));
    }

    let down_hosts = hosts::list_down_or_fenced(env.pool()).await?;
    state.retain_down_hosts(down_hosts.iter().map(|h| h.id));
    for host in down_hosts {
        let answered = NodeClient::new(&host.address, host.port as u16)
            .answers(ANSWER_TIMEOUT)
            .await;
        if state.is_lost(host.id, &host.status, answered, Instant::now())
            && let Err(e) = failover_host(env, state, failovers, &host).await
        {
            warn!(
                "HA monitor: failed to fail over from host {}: {e}",
                host.name
            );
        }
    }
    Ok(())
}

/// Fail over the HA VMs of `host`, which is lost, that are fenced.
async fn failover_host(
    env: &App,
    state: &mut MonitorState,
    failovers: &mut Failovers,
    host: &Host,
) -> Result<(), sqlx::Error> {
    let candidates = collect_failover_candidates(env, host.id).await?;
    let fenced = if host.status == HostStatus::Fenced || power_off(env, host, &candidates).await {
        candidates
    } else {
        lease_ran_out(env, candidates).await
    };
    for vm in fenced {
        if state.begin_attempt(vm.id, Instant::now()) {
            match failover_vm(env, &vm, host).await {
                Ok(task) => {
                    failovers.insert(vm.id, task);
                }
                Err(e) => warn!(
                    "HA monitor: failover of VM {} from host {} failed: {e}",
                    vm.name, host.name
                ),
            }
        }
    }
    Ok(())
}

/// VMs on the given host that are eligible for automatic failover.
async fn collect_failover_candidates(env: &App, host_id: Uuid) -> Result<Vec<Vm>, sqlx::Error> {
    let resident = vms::list_by_host(env.pool(), host_id).await?;
    Ok(resident
        .into_iter()
        .filter(|vm| vm.ha_enabled && VmOp::Failover.allows(vm.status))
        .collect())
}

/// Power `host` off and mark it fenced, if qarax was told how, for its HA VMs
/// `candidates` to start elsewhere. Returns whether it did. One that isn't
/// read as off may still run its VMs: it stays down, and is tried again on the
/// next tick.
async fn power_off(env: &App, host: &Host, candidates: &[Vm]) -> bool {
    match try_power_off(env, host, candidates).await {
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

async fn try_power_off(env: &App, host: &Host, candidates: &[Vm]) -> anyhow::Result<bool> {
    let Some(power) = host_power::get(env.pool(), host.id).await? else {
        return Ok(false);
    };
    // Its other VMs may run on: they stop only for one that then starts.
    let mut wanted = false;
    for vm in candidates {
        wanted = pick_target(env, vm, host.id).await.is_ok();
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

/// Those of `vms`, on a host that doesn't answer, whose storage lease has run
/// out (see the module docs).
async fn lease_ran_out(env: &App, vms: Vec<Vm>) -> Vec<Vm> {
    let ran_out = join_all(vms.iter().map(async |vm| {
        has_lost_its_locks(env, vm).await.unwrap_or_else(|e| {
            warn!(
                "HA monitor: failed to find out whether VM {} still holds its disks' locks: {e:#}",
                vm.id
            );
            false
        })
    }))
    .await;
    vms.into_iter()
        .zip(ran_out)
        .filter_map(|(vm, ran_out)| ran_out.then_some(vm))
        .collect()
}

/// Whether `vm` had locks that last only as long as its host's NFS lease, and
/// holds none of them: those that Cloud Hypervisor takes on its writable disks
/// on NFS pools. Firecracker locks none, and a read lock doesn't keep a second
/// one out.
async fn has_lost_its_locks(env: &App, vm: &Vm) -> anyhow::Result<bool> {
    if vm.hypervisor != Hypervisor::CloudHv {
        return Ok(false);
    }
    let object_ids: Vec<Uuid> = vm_disks::list_by_vm(env.pool(), vm.id)
        .await?
        .into_iter()
        .filter(|disk| !disk.read_only)
        .filter_map(|disk| disk.storage_object_id)
        .collect();
    let mut had_locks = false;
    for object in storage_objects::get_batch(env.pool(), &object_ids).await? {
        let pool = storage_pools::get(env.pool(), object.storage_pool_id).await?;
        if pool.pool_type != StoragePoolType::Nfs {
            continue;
        }
        let path = storage_objects::get_path_from_config(&object.config)
            .ok_or_else(|| anyhow::anyhow!("disk {} has no path", object.id))?;
        // Any host that has the pool: the NFS server answers for all of them.
        let host = require_up_host_for_pool(env, pool.id).await?;
        let node = NodeClient::new(&host.address, host.port as u16);
        let Ok(locked) = timeout(LOCK_TIMEOUT, node.is_disk_locked(&path)).await else {
            return Ok(false);
        };
        if locked? {
            return Ok(false);
        }
        had_locks = true;
    }
    Ok(had_locks)
}

/// Fail `vm`, which is fenced, over from `dead_host`: move it, and start it
/// on a task of its own, so that a slow boot holds up no other failover.
async fn failover_vm(env: &App, vm: &Vm, dead_host: &Host) -> Result<JoinHandle<()>, Error> {
    info!(
        "HA monitor: failing over VM {} ({}) from dead host {} ({})",
        vm.name, vm.id, dead_host.name, dead_host.id
    );
    let job = jobs::create(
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
    .await?;
    jobs::mark_running(env.pool(), job.id).await?;

    match move_to_target(env, vm, dead_host.id, job.id).await {
        Ok(failover) => Ok(tokio::spawn(start_on_target(env.clone(), failover))),
        Err(e) => {
            jobs::mark_failed(env.pool(), job.id, &e.to_string()).await?;
            Err(e)
        }
    }
}

/// Pick a host for `vm` and point the VM at it, in one transaction: `Created`
/// there (which makes the start path define it), with its GPUs. What it left on
/// the dead host is stale.
async fn move_to_target(
    env: &App,
    vm: &Vm,
    dead_host_id: Uuid,
    job_id: Uuid,
) -> Result<VmFailover, Error> {
    let (mut tx, target, gpu_request) = pick_target(env, vm, dead_host_id).await?;
    let previous_status = vms::transition_tx(
        &mut tx,
        vm.id,
        VmOp::Failover.allowed_from(),
        VmOp::Failover.target(),
    )
    .await?
    .ok_or_else(|| {
        Error::Conflict(format!(
            "VM {} is no longer running, paused, interrupted or unknown",
            vm.id
        ))
    })?;
    let failover = VmFailover {
        vm_id: vm.id,
        source_host_id: dead_host_id,
        previous_status,
        job_id,
    };
    vms::update_host_id(tx.as_mut(), vm.id, target.id).await?;
    if let Some(gpu_request) = &gpu_request {
        reallocate_vm_gpus(&mut tx, vm.id, target.id, gpu_request).await?;
    }
    vm_failovers::begin_tx(&mut tx, &failover).await?;
    stale_vm_copies::add(tx.as_mut(), vm.id, dead_host_id).await?;
    tx.commit().await?;

    vms::announce_transition(env.pool(), vm.id, previous_status, VmOp::Failover.target()).await;
    Ok(failover)
}

/// The host `vm` would fail over to, locked until the transaction ends, and
/// the GPUs it needs there.
async fn pick_target(
    env: &App,
    vm: &Vm,
    dead_host_id: Uuid,
) -> Result<
    (
        Transaction<'static, Postgres>,
        Host,
        Option<hosts::GpuRequest>,
    ),
    Error,
> {
    let required_pool_ids = shared_disk_pool_ids(env, vm).await?;
    let gpu_request = gpu_request_for_vm(env, vm.id).await?;
    let request = evacuation_scheduling_request(env, vm, dead_host_id, gpu_request.clone()).await?;
    let mut tx = env.pool().begin().await?;
    let target = pick_host_with_pools_tx(&mut tx, env.scheduling(), request, &required_pool_ids)
        .await?
        .ok_or_else(|| {
            Error::UnprocessableEntity(format!(
                "no eligible destination host found for VM '{}'",
                vm.name
            ))
        })?;
    Ok((tx, target, gpu_request))
}

/// Start the VM a failover moved, and end the failover as the start ends.
async fn start_on_target(env: App, failover: VmFailover) {
    let started = match begin_vm_start(&env, failover.vm_id, VmOp::Start).await {
        Ok(start) => start.boot.await,
        Err(e) => Err(e.to_string()),
    };
    let ended = match started {
        Ok(()) => complete(&env, &failover).await,
        Err(error) => go_back(&env, &failover, &[VmStatus::Created], &error).await,
    };
    warn_unless_ended(&failover, ended);
}

/// End a failover whose start nobody waits for any more.
async fn end_interrupted(env: App, failover: VmFailover) {
    let ended = end_as_target_says(&env, &failover).await;
    warn_unless_ended(&failover, ended);
}

fn warn_unless_ended(failover: &VmFailover, ended: Result<(), Error>) {
    if let Err(e) = ended {
        warn!(
            "HA monitor: failed to end the failover of VM {}; it will be tried again: {e}",
            failover.vm_id
        );
    }
}

/// End a failover according to whether its target, which knows, runs the VM.
async fn end_as_target_says(env: &App, failover: &VmFailover) -> Result<(), Error> {
    const HELD_BY_START: &[VmStatus] = &[VmStatus::Created, VmStatus::Pending];
    let vm = vms::get(env.pool(), failover.vm_id).await?;
    if !HELD_BY_START.contains(&vm.status) {
        return complete(env, failover).await;
    }
    let target_id = vm
        .host_id
        .ok_or_else(|| Error::Conflict(format!("VM {} has no host", vm.id)))?;
    let target = hosts::require_by_id(env.pool(), target_id).await?;
    let runs = target.status != HostStatus::Fenced && {
        let node = NodeClient::new(&target.address, target.port as u16);
        let runs = match node.get_vm_info(vm.id).await {
            Ok(state) => state.status == node::VmStatus::Running as i32,
            Err(e) if is_not_found(&e) => false,
            Err(e) => return Err(Error::BadGateway(format!("{}: {e:#}", target.name))),
        };
        if !runs {
            node.remove_vm(vm.id)
                .await
                .map_err(|e| Error::BadGateway(format!("{}: {e:#}", target.name)))?;
        }
        runs
    };
    if runs {
        vms::transition(env.pool(), vm.id, HELD_BY_START, VmStatus::Running).await?;
        complete(env, failover).await
    } else {
        go_back(
            env,
            failover,
            HELD_BY_START,
            "the control plane stopped while it started the VM",
        )
        .await
    }
}

/// End a failover whose VM is where it went.
async fn complete(env: &App, failover: &VmFailover) -> Result<(), Error> {
    let target_id = vms::get(env.pool(), failover.vm_id).await?.host_id;
    vm_failovers::end(env.pool(), failover.vm_id).await?;
    info!(
        "HA monitor: VM {} failed over from host {} to host {target_id:?}",
        failover.vm_id, failover.source_host_id
    );
    let result = serde_json::json!({
        "source_host_id": failover.source_host_id,
        "target_host_id": target_id,
    });
    jobs::mark_completed(env.pool(), failover.job_id, Some(result)).await?;
    Ok(())
}

/// End a failover whose VM didn't start, because of `error`: put the VM back
/// on the host it came from as it was, to be tried again. One whose status is
/// none of `from` was taken over by someone else since, and stays as it is.
async fn go_back(
    env: &App,
    failover: &VmFailover,
    from: &[VmStatus],
    error: &str,
) -> Result<(), Error> {
    let &VmFailover {
        vm_id,
        source_host_id,
        previous_status,
        job_id,
    } = failover;
    warn!("HA monitor: VM {vm_id} did not start where it failed over to: {error}");
    let gpu_request = gpu_request_for_vm(env, vm_id).await?;
    let mut tx = env.pool().begin().await?;
    let left = if vm_failovers::end(tx.as_mut(), vm_id).await? {
        vms::transition_tx(&mut tx, vm_id, from, previous_status).await?
    } else {
        None
    };
    if left.is_some() {
        vms::update_host_id(tx.as_mut(), vm_id, source_host_id).await?;
        stale_vm_copies::delete_tx(&mut tx, vm_id, source_host_id).await?;
        if let Some(gpu_request) = &gpu_request {
            reallocate_vm_gpus(&mut tx, vm_id, source_host_id, gpu_request).await?;
        }
    }
    tx.commit().await?;

    if let Some(left) = left {
        vms::announce_transition(env.pool(), vm_id, left, previous_status).await;
    }
    jobs::mark_failed(env.pool(), job_id, error).await?;
    Ok(())
}

/// GPU requirements derived from the GPUs currently allocated to the VM.
/// `None` means the VM has no GPUs attached.
async fn gpu_request_for_vm(env: &App, vm_id: Uuid) -> Result<Option<hosts::GpuRequest>, Error> {
    let allocated = host_gpus::list_by_vm(env.pool(), vm_id).await?;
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
pub(crate) async fn shared_disk_pool_ids(env: &App, vm: &Vm) -> Result<Vec<Uuid>, Error> {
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

/// Pick a host for `request` that has all of the storage pools
/// `required_pool_ids` attached. It stays locked until `tx` ends.
pub(crate) async fn pick_host_with_pools_tx(
    tx: &mut Transaction<'_, Postgres>,
    scheduling: &SchedulingSettings,
    mut request: hosts::SchedulingRequest,
    required_pool_ids: &[Uuid],
) -> Result<Option<Host>, sqlx::Error> {
    'candidates: while let Some(candidate) = hosts::pick_host_tx(tx, &request, scheduling).await? {
        for pool_id in required_pool_ids {
            if !storage_pools::host_has_pool(tx.as_mut(), candidate.id, *pool_id).await? {
                request.excluded_host_ids.push(candidate.id);
                continue 'candidates;
            }
        }
        return Ok(Some(candidate));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use tokio::time::{Duration, Instant};
    use uuid::Uuid;

    use super::MonitorState;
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

    /// A down host may only be cut off from the control plane for a moment.
    #[test]
    fn a_down_host_is_lost_after_the_grace_period() {
        let mut state = state();
        let host = Uuid::new_v4();
        let t0 = Instant::now();
        let down = HostStatus::Down;
        assert!(!state.is_lost(host, &down, false, t0));
        assert!(!state.is_lost(host, &down, false, t0 + GRACE - SECOND));
        assert!(state.is_lost(host, &down, false, t0 + GRACE));
    }

    /// Once an operator confirms a host fenced, its HA VMs go at once, unless
    /// it answers.
    #[test]
    fn a_confirmed_fenced_host_is_lost_at_once() {
        let mut state = state();
        let host = Uuid::new_v4();
        let t0 = Instant::now();
        let fenced = HostStatus::Fenced;
        assert!(!state.is_lost(host, &fenced, true, t0));
        assert!(state.is_lost(host, &fenced, false, t0 + SECOND));
    }

    #[test]
    fn a_down_host_that_answers_starts_a_new_grace_period() {
        let mut state = state();
        let host = Uuid::new_v4();
        let t0 = Instant::now();
        let down = HostStatus::Down;
        state.is_lost(host, &down, false, t0);
        assert!(!state.is_lost(host, &down, true, t0 + GRACE / 2));
        let t1 = t0 + GRACE;
        assert!(!state.is_lost(host, &down, false, t1));
        assert!(state.is_lost(host, &down, false, t1 + GRACE));
    }

    #[test]
    fn a_host_marked_down_again_starts_a_new_grace_period() {
        let mut state = state();
        let host = Uuid::new_v4();
        let t0 = Instant::now();
        let down = HostStatus::Down;
        state.is_lost(host, &down, false, t0);
        // Marked Up, then Down again, between two ticks.
        state.retain_down_hosts([]);
        assert!(!state.is_lost(host, &down, false, t0 + GRACE));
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

    use super::{collect_failover_candidates, gpu_request_for_vm, pick_target, reallocate_vm_gpus};
    use crate::{
        errors::Error,
        model::{
            host_gpus::{self, GpuDiscovery},
            hosts::{GpuRequest, HostStatus},
            stale_vm_copies,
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
            ("ha-interrupted", VmStatus::Interrupted),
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

    /// Removing the stale copy would remove the VM that went back there.
    #[tokio::test]
    async fn a_vm_does_not_fail_over_to_a_host_with_a_stale_copy_of_it() {
        let db = TestDatabase::new().await;
        let dead = db.add_host("dead", HostStatus::Down).await;
        let left_before = db.add_host("left-before", HostStatus::Up).await;
        let vm_id = insert_vm(&db, "ha-vm", dead, VmStatus::Running, true).await;
        let vm = vms::get(&db.pool, vm_id).await.unwrap();
        let env = db.app();
        let target = async || {
            let picked = pick_target(&env, &vm, dead).await;
            picked.map(|(_, host, _)| host.id)
        };

        stale_vm_copies::add(&db.pool, vm_id, left_before)
            .await
            .unwrap();
        let refused = target().await.unwrap_err();
        assert!(
            matches!(refused, Error::UnprocessableEntity(_)),
            "{refused}"
        );

        let mut tx = db.pool.begin().await.unwrap();
        stale_vm_copies::delete_tx(&mut tx, vm_id, left_before)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(target().await.unwrap(), left_before);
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

        let gpu_request = gpu_request_for_vm(&db.app(), vm_id)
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

        let gpu_request = gpu_request_for_vm(&db.app(), vm_id)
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
