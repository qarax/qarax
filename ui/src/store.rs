//! What the UI knows about the fleet. It alone calls the API: it loads the
//! fleet and its template pools, keeps them fresh from the live stream of
//! status changes (and a reload every 30 s, as often as hosts report), and
//! runs VM actions.

use crate::{
    api::{Api, ApiError},
    connection::SignIn,
    live::{EventStream, VmStatusEvent},
};
use chrono::{DateTime, Utc};
use futures::AsyncReadExt as _;
use gpui::{AsyncApp, Context, Task, WeakEntity, http_client::Method};
use qarax_api::{
    hosts::{Host, HostResourceCapacity},
    jobs::{Job, JobStatus},
    template_pools::TemplatePool,
    vms::{ForkVmRequest, Vm, VmStartResponse, VmStatus},
};
use serde::Deserialize;
use std::{
    collections::{HashMap, VecDeque},
    str::FromStr,
    time::Duration,
};
use uuid::Uuid;

const REFRESH_EVERY: Duration = Duration::from_secs(30);
const JOB_POLL: Duration = Duration::from_secs(1);
/// How many status changes the activity feed keeps.
const RECENT: usize = 50;
/// How often the watched VM's counters are read.
const SAMPLE_EVERY: Duration = Duration::from_secs(2);
/// How many readings of a VM's I/O the UI keeps: two minutes' worth.
pub const SAMPLES: usize = 60;
/// The most forks one Fork makes: the API's limit.
pub const MAX_FORKS: u32 = 16;

/// Data from the API, through its life on screen.
pub enum Remote<T> {
    Loading,
    Ready(T),
    /// The last data, after a reload failed.
    Stale(T, ApiError),
    Failed(ApiError),
}

impl<T> Remote<T> {
    pub fn data(&self) -> Option<&T> {
        match self {
            Remote::Ready(data) | Remote::Stale(data, _) => Some(data),
            Remote::Loading | Remote::Failed(_) => None,
        }
    }

    fn data_mut(&mut self) -> Option<&mut T> {
        match self {
            Remote::Ready(data) | Remote::Stale(data, _) => Some(data),
            Remote::Loading | Remote::Failed(_) => None,
        }
    }
}

pub struct HostUnit {
    pub host: Host,
    pub capacity: HostResourceCapacity,
}

/// Hosts and VMs, each sorted by name, and the template pools.
pub struct Fleet {
    pub hosts: Vec<HostUnit>,
    pub vms: Vec<Vm>,
    /// By template name.
    pub pools: Vec<TemplatePool>,
}

impl Fleet {
    pub fn vm(&self, id: Uuid) -> Option<&Vm> {
        self.vms.iter().find(|vm| vm.id == id)
    }

    pub fn host_name(&self, id: Option<Uuid>) -> Option<&str> {
        let id = id?;
        self.hosts
            .iter()
            .find(|unit| unit.host.id == id)
            .map(|unit| unit.host.name.as_str())
    }

    /// The VMs deleted once nothing calls them, each with its idle timeout
    /// in seconds.
    pub fn sandboxes(&self) -> impl Iterator<Item = (&Vm, i64)> {
        self.vms
            .iter()
            .filter_map(|vm| Some((vm, i64::from(vm.idle_timeout_secs?))))
    }

    /// The VMs on a host, or with `None` those on none.
    pub fn vms_on(&self, host: Option<Uuid>) -> impl Iterator<Item = &Vm> {
        self.vms.iter().filter(move |vm| vm.host_id == host)
    }

    /// What a VM was forked from, or `None` for one that was booted (or
    /// forked before qarax recorded forks).
    pub fn source(&self, vm: &Vm) -> Option<Source<'_>> {
        let id = vm.forked_from?;
        Some(self.vm(id).map_or(Source::Deleted(id), Source::Vm))
    }

    /// The VMs forked from a VM, by name.
    pub fn forks_of(&self, id: Uuid) -> impl Iterator<Item = &Vm> {
        self.vms.iter().filter(move |vm| vm.forked_from == Some(id))
    }
}

/// The VM a fork was forked from.
#[derive(Clone, Copy)]
pub enum Source<'a> {
    Vm(&'a Vm),
    /// Deleted since: its ID.
    Deleted(Uuid),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Live {
    Connecting,
    Open,
    /// The stream dropped; it reconnects with a growing delay.
    Retrying,
}

/// A VM's status change, as the activity feed shows it.
pub struct Change {
    pub at: DateTime<Utc>,
    pub vm_id: Uuid,
    pub vm_name: String,
    pub from: VmStatus,
    pub to: VmStatus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmAction {
    Start,
    Stop,
    Pause,
    Suspend,
    Resume,
    ForceStop,
    Delete,
    /// Restart a VM's idle timeout, waking it if it's suspended.
    KeepAlive,
    /// Make this many forks of a running VM.
    Fork(u32),
}

impl VmAction {
    /// The actions offered for a VM in each status: those the control plane
    /// allows from it (`VmOp::allowed_from` in qarax/src/model/vms.rs) that
    /// make sense there. It has the last word; a refusal shows as an error.
    /// Delete is offered everywhere, apart from these.
    pub fn offered(status: &VmStatus) -> &'static [VmAction] {
        use VmAction::*;
        match status {
            VmStatus::Created | VmStatus::Shutdown => &[Start],
            VmStatus::Running => &[Stop, Pause, Suspend, ForceStop],
            VmStatus::Paused => &[Resume, Stop, ForceStop],
            VmStatus::Suspended => &[Resume],
            VmStatus::Interrupted => &[Start, Stop],
            VmStatus::Unknown => &[Start, Stop, ForceStop],
            VmStatus::Pending | VmStatus::Migrating | VmStatus::Committing => &[ForceStop],
        }
    }

    /// Whether forking a VM is offered, apart from `offered`: it takes a
    /// guest agent, not only a status.
    pub fn can_fork(vm: &Vm) -> bool {
        vm.status == VmStatus::Running && vm.guest_agent
    }

    /// Whether keeping a VM alive is offered: only a VM deleted when idle
    /// has a timeout to restart.
    pub fn can_keep_alive(vm: &Vm) -> bool {
        vm.idle_timeout_secs.is_some()
            && matches!(vm.status, VmStatus::Running | VmStatus::Suspended)
    }

    /// Its name as offered for `vm`: keeping a suspended VM alive wakes it.
    pub fn label_on(self, vm: &Vm) -> &'static str {
        match (self, &vm.status) {
            (VmAction::KeepAlive, VmStatus::Suspended) => "Wake",
            _ => self.label(),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            VmAction::Start => "Start",
            VmAction::Stop => "Stop",
            VmAction::Pause => "Pause",
            VmAction::Suspend => "Suspend",
            VmAction::Resume => "Resume",
            VmAction::ForceStop => "Force stop",
            VmAction::Delete => "Delete",
            VmAction::KeepAlive => "Keep alive",
            VmAction::Fork(_) => "Fork",
        }
    }

    pub fn progress(self) -> &'static str {
        match self {
            VmAction::Start => "Starting…",
            VmAction::Stop => "Stopping…",
            VmAction::Pause => "Pausing…",
            VmAction::Suspend => "Suspending…",
            VmAction::Resume => "Resuming…",
            VmAction::ForceStop => "Force stopping…",
            VmAction::Delete => "Deleting…",
            VmAction::KeepAlive => "Keeping alive…",
            VmAction::Fork(_) => "Forking…",
        }
    }
}

/// A VM's I/O between two readings of its counters, in bytes a second.
#[derive(Clone, Copy, Debug, Default)]
pub struct Rates {
    pub net_in: f64,
    pub net_out: f64,
    pub disk_read: f64,
    pub disk_write: f64,
}

/// The VM whose I/O the UI follows, and its rates, oldest first.
pub struct Watch {
    pub vm: Uuid,
    pub rates: VecDeque<Rates>,
    _sample: Task<()>,
}

/// An action the UI asked for on a VM.
pub enum ActionState {
    Running(VmAction),
    Failed {
        action: VmAction,
        message: String,
    },
    /// A fork made these VMs, shown until dismissed.
    Forked(Vec<Uuid>),
}

pub struct Store {
    api: Api,
    pub fleet: Remote<Fleet>,
    pub live: Live,
    /// Status changes since the UI opened, newest first.
    pub changes: VecDeque<Change>,
    /// For each VM that changed since the UI opened, its latest change's
    /// number: a new number replays the VM's flash.
    pub changed: HashMap<Uuid, u64>,
    pub actions: HashMap<Uuid, ActionState>,
    pub watched: Option<Watch>,
    seq: u64,
    /// The reload under way, if any; another waits for it.
    reload: Option<Task<()>>,
    _live: Task<()>,
    _reload_every: Task<()>,
}

impl Store {
    pub fn new(api: Api, cx: &mut Context<Self>) -> Self {
        let live_api = api.clone();
        let mut store = Self {
            api,
            fleet: Remote::Loading,
            live: Live::Connecting,
            changes: VecDeque::new(),
            changed: HashMap::new(),
            actions: HashMap::new(),
            watched: None,
            seq: 0,
            reload: None,
            _live: cx.spawn(async move |this, cx| follow(this, live_api, cx).await),
            _reload_every: cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(REFRESH_EVERY).await;
                    if this.update(cx, |store, cx| store.reload(cx)).is_err() {
                        return;
                    }
                }
            }),
        };
        store.reload(cx);
        store
    }

    pub fn server(&self) -> &str {
        self.api.server()
    }

    pub fn has_token(&self) -> bool {
        self.api.has_token()
    }

    /// Where another token comes from.
    pub fn token_from(&self) -> SignIn {
        self.api.token_from()
    }

    /// Starts over with another token. What the last one's calls still
    /// answer goes with them.
    pub fn sign_in(&mut self, token: &str, cx: &mut Context<Self>) {
        let watched = self.watched.as_ref().map(|watch| watch.vm);
        *self = Self::new(self.api.with_token(token), cx);
        self.watch(watched, cx);
        cx.notify();
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        if self.reload.is_some() {
            return;
        }
        let api = self.api.clone();
        self.reload = Some(cx.spawn(async move |this, cx| {
            let result = load(&api).await;
            this.update(cx, |store, cx| {
                store.reload = None;
                store.fleet = match (std::mem::replace(&mut store.fleet, Remote::Loading), result) {
                    (_, Ok(fleet)) => Remote::Ready(fleet),
                    (_, Err(ApiError::Unauthorized)) => Remote::Failed(ApiError::Unauthorized),
                    (Remote::Ready(old) | Remote::Stale(old, _), Err(error)) => {
                        Remote::Stale(old, error)
                    }
                    (Remote::Loading | Remote::Failed(_), Err(error)) => Remote::Failed(error),
                };
                cx.notify();
            })
            .ok();
        }));
    }

    pub fn act(&mut self, vm: Uuid, action: VmAction, cx: &mut Context<Self>) {
        self.actions.insert(vm, ActionState::Running(action));
        cx.notify();
        let api = self.api.clone();
        cx.spawn(async move |this, cx| {
            let result = run(&api, vm, action, cx).await;
            this.update(cx, |store, cx| {
                match result {
                    Ok(made) => {
                        store.actions.remove(&vm);
                        store.settle(vm, action, made);
                    }
                    Err(message) => {
                        store
                            .actions
                            .insert(vm, ActionState::Failed { action, message });
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Brings the fleet up to date with an action that succeeded, ahead of
    /// the next load.
    fn settle(&mut self, vm: Uuid, action: VmAction, made: Vec<Vm>) {
        let Some(fleet) = self.fleet.data_mut() else {
            return;
        };
        match action {
            VmAction::Delete => fleet.vms.retain(|candidate| candidate.id != vm),
            VmAction::KeepAlive => {
                if let Some(kept) = fleet.vms.iter_mut().find(|candidate| candidate.id == vm) {
                    kept.last_activity_at = Utc::now();
                }
            }
            VmAction::Fork(_) => {
                let forks: Vec<Uuid> = made.iter().map(|fork| fork.id).collect();
                for fork in made {
                    // The live stream's reload may have brought it already.
                    if fleet.vm(fork.id).is_none() {
                        fleet.vms.push(fork);
                    }
                }
                fleet.vms.sort_by(|a, b| a.name.cmp(&b.name));
                for fork in &forks {
                    self.seq += 1;
                    self.changed.insert(*fork, self.seq);
                }
                self.actions.insert(vm, ActionState::Forked(forks));
            }
            VmAction::Start
            | VmAction::Stop
            | VmAction::Pause
            | VmAction::Suspend
            | VmAction::Resume
            | VmAction::ForceStop => {}
        }
    }

    /// Follows a VM's I/O, or none, from now on.
    pub fn watch(&mut self, vm: Option<Uuid>, cx: &mut Context<Self>) {
        if self.watched.as_ref().map(|watch| watch.vm) == vm {
            return;
        }
        self.watched = vm.map(|vm| {
            let api = self.api.clone();
            Watch {
                vm,
                rates: VecDeque::new(),
                _sample: cx.spawn(async move |this, cx| sample(this, api, vm, cx).await),
            }
        });
        cx.notify();
    }

    /// Clears what a VM's last action left to show: its error, or its forks.
    pub fn dismiss(&mut self, vm: Uuid, cx: &mut Context<Self>) {
        if let Some(ActionState::Failed { .. } | ActionState::Forked(_)) = self.actions.get(&vm) {
            self.actions.remove(&vm);
            cx.notify();
        }
    }

    fn apply(&mut self, event: VmStatusEvent, cx: &mut Context<Self>) {
        let to = VmStatus::from_str(&event.new_status).unwrap_or(VmStatus::Unknown);
        let from = VmStatus::from_str(&event.previous_status).unwrap_or(VmStatus::Unknown);
        let known = match self.fleet.data_mut() {
            Some(fleet) => match fleet.vms.iter_mut().find(|vm| vm.id == event.vm_id) {
                Some(vm) => {
                    vm.status = to;
                    vm.host_id = event.host_id;
                    true
                }
                None => false,
            },
            None => true,
        };
        if !known {
            // A VM made since the last load: load it.
            self.reload(cx);
        }
        self.seq += 1;
        self.changed.insert(event.vm_id, self.seq);
        self.changes.push_front(Change {
            at: event.timestamp,
            vm_id: event.vm_id,
            vm_name: event.vm_name,
            from,
            to,
        });
        self.changes.truncate(RECENT);
        cx.notify();
    }

    fn set_live(&mut self, live: Live, cx: &mut Context<Self>) {
        self.live = live;
        cx.notify();
    }
}

async fn load(api: &Api) -> Result<Fleet, ApiError> {
    let (hosts, mut vms, pools) = futures::try_join!(
        api.list::<Host>("/hosts"),
        api.list::<Vm>("/vms"),
        api.list::<TemplatePool>("/template-pools"),
    )?;
    let capacities = futures::future::try_join_all(hosts.iter().map(|host| {
        let path = format!("/hosts/{}/resources", host.id);
        async move { api.get::<HostResourceCapacity>(&path).await }
    }))
    .await?;
    let mut hosts: Vec<HostUnit> = hosts
        .into_iter()
        .zip(capacities)
        .map(|(host, capacity)| HostUnit { host, capacity })
        .collect();
    hosts.sort_by(|a, b| a.host.name.cmp(&b.host.name));
    vms.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(Fleet { hosts, vms, pools })
}

/// Runs an action to its end, and returns the VMs it made: a fork's forks.
/// A start is a job that runs after the answer, so it follows the job.
async fn run(api: &Api, vm: Uuid, action: VmAction, cx: &mut AsyncApp) -> Result<Vec<Vm>, String> {
    let verb = match action {
        VmAction::Start => {
            let VmStartResponse { job_id } = api
                .post(&format!("/vms/{vm}/start"))
                .await
                .map_err(|error| error.to_string())?;
            loop {
                let job: Job = api
                    .get(&format!("/jobs/{job_id}"))
                    .await
                    .map_err(|error| error.to_string())?;
                match job.status {
                    JobStatus::Completed => return Ok(Vec::new()),
                    JobStatus::Failed => {
                        return Err(job.error.unwrap_or_else(|| format!("Job {job_id} failed.")));
                    }
                    JobStatus::Pending | JobStatus::Running => {
                        cx.background_executor().timer(JOB_POLL).await
                    }
                }
            }
        }
        VmAction::Delete => {
            return api
                .call(Method::DELETE, &format!("/vms/{vm}"))
                .await
                .map(|()| Vec::new())
                .map_err(|error| error.to_string());
        }
        VmAction::Fork(count) => {
            return api
                .post_json(
                    &format!("/vms/{vm}/fork"),
                    &ForkVmRequest {
                        count: Some(count),
                        snapshot_id: None,
                    },
                )
                .await
                .map_err(|error| error.to_string());
        }
        VmAction::KeepAlive => "keepalive",
        VmAction::Stop => "stop",
        VmAction::Pause => "pause",
        VmAction::Suspend => "suspend",
        VmAction::Resume => "resume",
        VmAction::ForceStop => "force-stop",
    };
    api.call(Method::POST, &format!("/vms/{vm}/{verb}"))
        .await
        .map(|()| Vec::new())
        .map_err(|error| error.to_string())
}

#[derive(Deserialize)]
struct VmMetrics {
    /// For each device, its counters, as its hypervisor names them.
    counters: HashMap<String, HashMap<String, i64>>,
}

/// A VM's I/O counters summed over its devices: Cloud Hypervisor counts
/// `rx_bytes` and `tx_bytes` for each NIC, `read_bytes` and `write_bytes`
/// for each disk. Firecracker reports none.
#[derive(Clone, Copy)]
struct Totals {
    net_in: i64,
    net_out: i64,
    disk_read: i64,
    disk_write: i64,
}

impl Totals {
    fn of(counters: &HashMap<String, HashMap<String, i64>>) -> Self {
        let sum = |name: &str| {
            counters
                .values()
                .filter_map(|device| device.get(name))
                .sum()
        };
        Self {
            net_in: sum("rx_bytes"),
            net_out: sum("tx_bytes"),
            disk_read: sum("read_bytes"),
            disk_write: sum("write_bytes"),
        }
    }
}

/// Reads a VM's counters every few seconds and keeps the rates between
/// readings, until the watch that owns this task ends.
async fn sample(this: WeakEntity<Store>, api: Api, vm: Uuid, cx: &mut AsyncApp) {
    let mut last = None;
    loop {
        match api.get::<VmMetrics>(&format!("/vms/{vm}/metrics")).await {
            Ok(metrics) => {
                let now = cx.background_executor().now();
                let totals = Totals::of(&metrics.counters);
                if let Some((then, before)) = last.replace((now, totals)) {
                    let seconds = now.duration_since(then).as_secs_f64();
                    // Counters start over with the VM's VMM: count nothing
                    // for the reading they went down in.
                    let rate = |after: i64, before: i64| (after - before).max(0) as f64 / seconds;
                    let rates = Rates {
                        net_in: rate(totals.net_in, before.net_in),
                        net_out: rate(totals.net_out, before.net_out),
                        disk_read: rate(totals.disk_read, before.disk_read),
                        disk_write: rate(totals.disk_write, before.disk_write),
                    };
                    let kept = this.update(cx, |store, cx| {
                        if let Some(watch) = &mut store.watched {
                            watch.rates.push_back(rates);
                            if watch.rates.len() > SAMPLES {
                                watch.rates.pop_front();
                            }
                            cx.notify();
                        }
                    });
                    if kept.is_err() {
                        return;
                    }
                }
            }
            Err(error) => log::info!("the counters of VM {vm}: {error}"),
        }
        cx.background_executor().timer(SAMPLE_EVERY).await;
    }
}

/// Follows the live stream for as long as the store lives, reconnecting
/// with a growing delay. After a reconnect it reloads, for the changes it
/// missed meanwhile.
async fn follow(this: WeakEntity<Store>, api: Api, cx: &mut AsyncApp) {
    let mut delay = Duration::from_secs(1);
    let mut reconnect = false;
    loop {
        if this
            .update(cx, |store, cx| store.set_live(Live::Connecting, cx))
            .is_err()
        {
            return;
        }
        match api.events().await {
            Ok(mut body) => {
                let opened = this.update(cx, |store, cx| {
                    store.set_live(Live::Open, cx);
                    if reconnect {
                        store.reload(cx);
                    }
                });
                if opened.is_err() {
                    return;
                }
                reconnect = true;
                delay = Duration::from_secs(1);
                let mut stream = EventStream::default();
                let mut buffer = vec![0; 8192];
                while let Ok(read @ 1..) = body.read(&mut buffer).await {
                    for data in stream.feed(&buffer[..read]) {
                        match serde_json::from_str::<VmStatusEvent>(&data) {
                            Ok(event) => {
                                if this.update(cx, |store, cx| store.apply(event, cx)).is_err() {
                                    return;
                                }
                            }
                            Err(error) => {
                                log::warn!("an event the UI can't read ({error}): {data}")
                            }
                        }
                    }
                }
            }
            Err(ApiError::Unauthorized) => {
                this.update(cx, |store, cx| {
                    store.fleet = Remote::Failed(ApiError::Unauthorized);
                    cx.notify();
                })
                .ok();
                return;
            }
            Err(error) => log::info!("live updates: {error}"),
        }
        if this
            .update(cx, |store, cx| store.set_live(Live::Retrying, cx))
            .is_err()
        {
            return;
        }
        cx.background_executor().timer(delay).await;
        delay = (delay * 2).min(Duration::from_secs(30));
    }
}
