use futures::{Stream, StreamExt, TryStreamExt};
use prost::Message;
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::OnceCell;
use tonic::{Request, Response, Status};
use tracing::{debug, error, info, instrument, warn};

use crate::cloud_hypervisor::VmManager;
use crate::erofs::CacheRegistry;
use crate::firecracker::FirecrackerManager;
use crate::image_boot::{self, HypervisorCaps};
use crate::networking::{
    Ipv4Cidr,
    dhcp::{DhcpNetwork, Reservations},
    egress,
    firewall::{self, Nic},
    nic_mac, parse_mac,
};
use crate::rpc::node::NetConfig;
use crate::rpc::node::return_suspended_vm_response::Outcome;
use crate::rpc::node::{
    AddDiskDeviceRequest, AddNetworkDeviceRequest, AttachNetworkRequest, AttachNetworkResponse,
    AttachStoragePoolRequest, AttachStoragePoolResponse, ConsoleInput, ConsoleLogResponse,
    ConsoleOutput, CopySuspendedVmRequest, DeleteSnapshotRequest, DetachNetworkRequest,
    DetachNetworkResponse, DetachStoragePoolRequest, DeviceCounters, Fork, ForkSnapshotRequest,
    ForkVmRequest, GpuInfo, GuestCallInput, GuestCallOutput, HypervisorType,
    ImportErofsImageRequest, ImportErofsImageResponse, IsDiskLockedRequest, IsDiskLockedResponse,
    NodeInfo, NumaNode, PreflightCheck, PreflightImageRequest, PreflightImageResponse,
    ProbeImageFormatRequest, ProbeImageFormatResponse, ReceiveMigrationRequest,
    ReceiveMigrationResponse, RemoveDeviceRequest, ResizeDiskRequest, ResizeVmRequest,
    RestoreVmRequest, ReturnSuspendedVmRequest, ReturnSuspendedVmResponse, SendMigrationRequest,
    SnapshotVmRequest, StoragePoolKind, SyncNetworkIsolationRequest, SyncVmPolicyRequest,
    SyncVpcOverlaysRequest, TakeSuspendedVmRequest, VmConfig, VmCounters, VmId, VmMemory,
    VmNetworkPolicy, VmState, VmStatuses, WaitForGuestAgentRequest, WakeVmRequest,
    guest_call_input, vm_service_server::VmService,
};
use crate::vmm::{VmmError, VmmManager, guest_agent, suspended_copy};
use common::cpu_list::expand_cpu_list;

/// Give each fork's NICs MACs of their own.
fn assign_fork_macs(forks: &mut [Fork]) {
    for fork in forks {
        assign_nic_macs(&fork.vm_id, &mut fork.networks);
    }
}

/// Give every NIC without a MAC its derived one, so the node knows the MAC of
/// each NIC it runs (Cloud Hypervisor and Firecracker would pick random ones).
fn assign_nic_macs(vm_id: &str, networks: &mut [NetConfig]) {
    for net in networks {
        net.mac.get_or_insert_with(|| nic_mac(vm_id, &net.id));
    }
}

/// The VMs on this node, across backends. Its NICs are the DHCP servers'
/// reservations (the address of each NIC on its bridge, by MAC) and what the
/// per-NIC firewall covers.
struct NodeVms {
    ch: Arc<VmManager>,
    fc: Option<Arc<FirecrackerManager>>,
    egress: Arc<egress::Policies>,
}

impl NodeVms {
    async fn states(&self) -> Vec<VmState> {
        let mut vms = self.ch.list_vms().await;
        if let Some(fc) = &self.fc {
            vms.extend(fc.list_vms().await);
        }
        vms
    }

    fn managers(&self) -> Vec<Arc<dyn VmmManager>> {
        let ch = self.ch.clone() as Arc<dyn VmmManager>;
        let fc = self.fc.clone().map(|fc| fc as Arc<dyn VmmManager>);
        std::iter::once(ch).chain(fc).collect()
    }

    /// The memory each VM holds of its own. A VM no hypervisor process
    /// serves (one that never started, say) isn't in it.
    async fn memory(&self) -> Vec<VmMemory> {
        let mut memory = Vec::new();
        for manager in self.managers() {
            for vm_id in manager.vm_ids() {
                match crate::vmm::memory::private_memory(&manager.api_socket(&vm_id)).await {
                    Ok(bytes) => memory.push(VmMemory {
                        vm_id,
                        private_bytes: bytes as i64,
                    }),
                    Err(e) => debug!(%vm_id, "no memory measured: {e}"),
                }
            }
        }
        memory
    }

    /// The status of each VM, by its id, asked of the hypervisors. Several are
    /// asked at a time, so that one that doesn't answer
    /// ([`crate::vmm::VMM_ANSWER_TIMEOUT`]) holds up few others.
    async fn statuses(&self) -> Result<HashMap<String, i32>, VmmError> {
        const AT_ONCE: usize = 16;
        let mut asked = Vec::new();
        for manager in self.managers() {
            for vm_id in manager.vm_ids() {
                let manager = manager.clone();
                asked.push(async move {
                    match manager.get_vm_info(&vm_id).await {
                        Ok(state) => Ok(Some((vm_id, state.status))),
                        // Gone since its id was read.
                        Err(VmmError::VmNotFound(_)) => Ok(None),
                        Err(e) => Err(e),
                    }
                });
            }
        }
        futures::stream::iter(asked)
            .buffer_unordered(AT_ONCE)
            .try_filter_map(async |status| Ok(status))
            .try_collect()
            .await
    }

    /// Bring the per-NIC firewall in line with the node's VMs: chains for
    /// every NIC, none for NICs that are gone.
    async fn sync_nic_firewall(&self) -> anyhow::Result<()> {
        let mut nics: Vec<Nic> = Vec::new();
        for vm in self.states().await {
            if let Some(config) = &vm.config {
                nics.extend(Nic::from_config(&config.networks)?);
            }
        }
        let mut host_addrs = std::collections::HashMap::new();
        for bridge in nics.iter().filter_map(|nic| nic.bridge.as_deref()) {
            if !host_addrs.contains_key(bridge) {
                let addrs = crate::networking::bridge::ipv4_addrs_of(bridge).await?;
                host_addrs.insert(bridge.to_string(), addrs);
            }
        }
        firewall::sync_nics(&nics, &host_addrs, &self.egress).await
    }

    /// `vm_id`'s config, from the node's own state: asking the hypervisor
    /// (get_vm_info) blocks while a VM waits for an incoming migration, which
    /// waits on a firewall sync.
    async fn config(&self, vm_id: &str) -> Option<VmConfig> {
        self.states()
            .await
            .into_iter()
            .filter_map(|vm| vm.config)
            .find(|config| config.vm_id == vm_id)
    }

    /// Hold `vm_id`'s NICs to `policy`, its security groups and secrets.
    #[allow(clippy::result_large_err)]
    async fn sync_policy(&self, vm_id: &str, policy: &VmNetworkPolicy) -> Result<(), Status> {
        let config = self
            .config(vm_id)
            .await
            .ok_or_else(|| Status::not_found(format!("VM {} not found", vm_id)))?;
        let nics = Nic::from_config(&config.networks)
            .map_err(|e| Status::internal(format!("Failed to sync VM firewall: {e:#}")))?;
        firewall::sync_vm_policy(&nics, policy, &self.egress)
            .await
            .map_err(|e| Status::internal(format!("Failed to sync VM firewall: {e:#}")))
    }
}

#[tonic::async_trait]
impl Reservations for NodeVms {
    async fn reserved_ip(&self, bridge: &str, mac: [u8; 6]) -> Option<Ipv4Addr> {
        self.states()
            .await
            .iter()
            .filter_map(|vm| vm.config.as_ref())
            .flat_map(|config| &config.networks)
            .find(|net| {
                net.bridge.as_deref() == Some(bridge)
                    && net.mac.as_deref().and_then(parse_mac) == Some(mac)
            })
            .and_then(|net| net.ip.as_deref()?.split('/').next()?.parse().ok())
    }
}

/// After an operation that changed the node's NICs, sync their firewall. A
/// failure fails the operation when a NIC was added (it would run unfiltered),
/// and is only logged when NICs went away (their chains go on the next sync).
#[allow(clippy::result_large_err)]
fn firewall_status(result: anyhow::Result<()>, nics_added: bool) -> Result<(), Status> {
    match result {
        Ok(()) => Ok(()),
        Err(e) if nics_added => {
            error!("Failed to sync the NIC firewall: {e:#}");
            Err(Status::internal(format!(
                "Failed to sync the NIC firewall: {e:#}"
            )))
        }
        Err(e) => {
            warn!("Failed to sync the NIC firewall: {e:#}");
            Ok(())
        }
    }
}

/// Implementation of VmService supporting multiple hypervisor backends.
#[derive(Clone)]
pub struct VmServiceImpl {
    /// Direct reference to the Cloud Hypervisor manager for infrastructure
    /// operations (storage, networking, node info, console PTY).
    ch_manager: Arc<VmManager>,
    /// Firecracker manager (None if the binary is not configured / not found).
    fc_manager: Option<Arc<FirecrackerManager>>,
    /// What the gateways of the node's isolated networks hold its VMs to.
    egress: Arc<egress::Policies>,
    /// Identifies this run of the node ([`NodeInfo::instance_id`]).
    instance_id: uuid::Uuid,
    versions: Arc<Versions>,
}

/// The versions of the node's hypervisors, each asked of its binary once: a new
/// one comes with a new image of the host, which takes a reboot.
#[derive(Default)]
struct Versions {
    cloud_hypervisor: OnceCell<String>,
    firecracker: OnceCell<String>,
}

impl VmServiceImpl {
    /// Create a VmServiceImpl with both CH and FC support.
    pub fn new(
        ch_manager: Arc<VmManager>,
        fc_manager: Option<Arc<FirecrackerManager>>,
        egress: Arc<egress::Policies>,
    ) -> Self {
        Self {
            ch_manager,
            fc_manager,
            egress,
            instance_id: uuid::Uuid::new_v4(),
            versions: Arc::default(),
        }
    }

    fn node_vms(&self) -> NodeVms {
        NodeVms {
            ch: self.ch_manager.clone(),
            fc: self.fc_manager.clone(),
            egress: self.egress.clone(),
        }
    }

    /// Set up the per-NIC firewall for the VMs recovered at startup.
    pub async fn init_firewall(&self) -> anyhow::Result<()> {
        self.node_vms().sync_nic_firewall().await
    }

    /// Return the correct manager for a `create_vm` call based on the
    /// `hypervisor` field in the config.
    #[allow(clippy::result_large_err)]
    fn manager_for_create(&self, hypervisor: i32) -> Result<Arc<dyn VmmManager>, Status> {
        match HypervisorType::try_from(hypervisor).unwrap_or(HypervisorType::CloudHv) {
            HypervisorType::Firecracker => self
                .fc_manager
                .as_ref()
                .map(|m| m.clone() as Arc<dyn VmmManager>)
                .ok_or_else(|| {
                    Status::unavailable(
                        "Firecracker is not configured on this node (binary not found)",
                    )
                }),
            _ => Ok(self.ch_manager.clone() as Arc<dyn VmmManager>),
        }
    }

    /// The manager of `req`'s source, with each fork's NICs given MACs of
    /// their own.
    #[allow(clippy::result_large_err)]
    async fn fork_manager(&self, req: &mut ForkVmRequest) -> Result<Arc<dyn VmmManager>, Status> {
        assign_fork_macs(&mut req.forks);
        self.find_manager(&req.source_vm_id)
            .await
            .ok_or_else(|| Status::not_found(format!("VM {} not found", req.source_vm_id)))
    }

    /// Resume `forks`, which `manager` loaded from a source whose config was
    /// `source`, once their firewall is in place. When that fails, they go.
    #[allow(clippy::result_large_err)]
    async fn start_loaded_forks(
        &self,
        manager: Arc<dyn VmmManager>,
        source: &VmConfig,
        forks: &[Fork],
    ) -> Result<Response<()>, Status> {
        let fork_ids: Vec<String> = forks.iter().map(|fork| fork.vm_id.clone()).collect();
        // Loaded and paused: their NICs are filtered before they run. Forks
        // without NICs leave the node's NICs as they were.
        let nics_added = forks.iter().any(|fork| !fork.networks.is_empty());
        let node_vms = self.node_vms();
        let started = async {
            if nics_added {
                firewall_status(node_vms.sync_nic_firewall().await, true)?;
            }
            for fork in forks {
                node_vms
                    .sync_policy(&fork.vm_id, &fork.policy.clone().unwrap_or_default())
                    .await?;
            }
            manager
                .resume_forks(source, forks)
                .await
                .map_err(map_vmm_error)
        }
        .await;
        if let Err(status) = started {
            error!(
                "Failed to start the forks of VM {}: {}",
                source.vm_id,
                status.message()
            );
            for fork_id in &fork_ids {
                if let Err(e) = manager.delete_vm(fork_id).await {
                    error!("Failed to delete fork {fork_id}: {e}");
                }
            }
            if nics_added {
                firewall_status(node_vms.sync_nic_firewall().await, false)?;
            }
            return Err(status);
        }
        info!("VM {} forked into {:?}", source.vm_id, fork_ids);
        Ok(Response::new(()))
    }

    /// The manager that owns the given VM, a suspended one too, from the
    /// node's own state: the VM's hypervisor isn't asked.
    fn owner(&self, vm_id: &str) -> Option<Arc<dyn VmmManager>> {
        self.node_vms()
            .managers()
            .into_iter()
            .find(|manager| manager.has_vm(vm_id) || manager.is_suspended(vm_id))
    }

    /// The manager that owns the given VM, a suspended one too, which has asked
    /// the VM's hypervisor how it is: an operation on a VM whose hypervisor
    /// exited on its own, such as a start, has to find it stopped.
    async fn find_manager(&self, vm_id: &str) -> Option<Arc<dyn VmmManager>> {
        let manager = self.owner(vm_id)?;
        // A suspended VM has no hypervisor to ask.
        let _ = manager.get_vm_info(vm_id).await;
        Some(manager)
    }

    /// Run `suspend`, which suspends `vm_id`, and take the VM's NICs, gone
    /// with it, out of the firewall.
    async fn stop_suspended(
        &self,
        vm_id: &str,
        suspend: impl Future<Output = Result<(), VmmError>>,
    ) -> Result<(), Status> {
        let node_vms = self.node_vms();
        let nics_removed = node_vms
            .config(vm_id)
            .await
            .is_some_and(|config| !config.networks.is_empty());
        suspend.await.map_err(|e| {
            error!("Failed to suspend VM {vm_id}: {e}");
            map_vmm_error(e)
        })?;
        if nics_removed {
            firewall_status(node_vms.sync_nic_firewall().await, false)?;
        }
        Ok(())
    }

    /// See [`image_boot::image_to_restore`].
    async fn image_to_restore(
        &self,
        hypervisor: i32,
        config: &VmConfig,
    ) -> Result<Option<String>, Status> {
        let caps = match HypervisorType::try_from(hypervisor) {
            Ok(HypervisorType::Firecracker) => HypervisorCaps::FIRECRACKER,
            _ => HypervisorCaps::CLOUD_HYPERVISOR,
        };
        let image_boot = self.ch_manager.image_boot().map(Arc::as_ref);
        image_boot::image_to_restore(image_boot, caps, config)
            .await
            .map_err(|e| Status::internal(e.to_string()))
    }

    /// Run a unit-returning VM operation, logging start/success/failure uniformly.
    #[allow(clippy::result_large_err)]
    async fn run_vm_op(
        &self,
        op_name: &str,
        vm_id: String,
        f: impl AsyncFnOnce() -> Result<(), VmmError>,
    ) -> Result<Response<()>, Status> {
        info!("{} VM: {}", op_name, vm_id);
        match f().await {
            Ok(()) => {
                info!("VM {} {}d successfully", vm_id, op_name.to_lowercase());
                Ok(Response::new(()))
            }
            Err(e) => {
                error!("Failed to {} VM {}: {}", op_name.to_lowercase(), vm_id, e);
                Err(map_vmm_error(e))
            }
        }
    }

    /// The version that the binary at `path` prints, kept in `known`. One that
    /// couldn't be had is asked for again the next time.
    async fn binary_version(known: &OnceCell<String>, path: &Path) -> Option<String> {
        known
            .get_or_try_init(async || Self::ask_version(path).await.ok_or(()))
            .await
            .ok()
            .cloned()
    }

    async fn ask_version(path: &Path) -> Option<String> {
        match tokio::process::Command::new(path)
            .arg("--version")
            .output()
            .await
        {
            Ok(output) if output.status.success() => {
                parse_version_output(&String::from_utf8_lossy(&output.stdout))
            }
            Ok(output) => {
                warn!(
                    "Binary {} returned non-zero exit code {}: {}",
                    path.display(),
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                );
                None
            }
            Err(e) => {
                warn!(
                    "Failed to get binary version from {}: {}",
                    path.display(),
                    e
                );
                None
            }
        }
    }
}

/// Extract the version from `<binary> --version` stdout: the first non-empty
/// line. Firecracker prints a trailing "exiting successfully" log line after
/// the version, which must not end up in the reported version string.
fn parse_version_output(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

#[tonic::async_trait]
impl VmService for VmServiceImpl {
    async fn create_vm(&self, request: Request<VmConfig>) -> Result<Response<VmState>, Status> {
        let mut config = request.into_inner();
        let vm_id = config.vm_id.clone();
        assign_nic_macs(&vm_id, &mut config.networks);
        let hypervisor = config.hypervisor;

        info!("Creating VM: {} (hypervisor={})", vm_id, hypervisor);
        debug!("VM config: {:?}", config);

        let manager = self.manager_for_create(hypervisor)?;
        let nics_added = !config.networks.is_empty();
        match manager.create_vm(config).await {
            Ok(state) => {
                // A VM whose NICs can't be filtered isn't created. One without
                // NICs leaves the node's NICs as they were.
                if nics_added
                    && let Err(status) =
                        firewall_status(self.node_vms().sync_nic_firewall().await, true)
                {
                    if let Err(e) = manager.delete_vm(&vm_id).await {
                        error!("Failed to delete VM {vm_id} after the firewall failed: {e}");
                    }
                    return Err(status);
                }
                info!("VM {} created successfully", vm_id);
                Ok(Response::new(state))
            }
            Err(e) => {
                error!("Failed to create VM {}: {}", vm_id, e);
                Err(map_vmm_error(e))
            }
        }
    }

    async fn start_vm(&self, request: Request<VmId>) -> Result<Response<()>, Status> {
        let vm_id = request.into_inner().id;
        let manager = self
            .find_manager(&vm_id)
            .await
            .ok_or_else(|| Status::not_found(format!("VM {} not found", vm_id)))?;
        self.run_vm_op("Start", vm_id.clone(), || manager.start_vm(&vm_id))
            .await
    }

    async fn stop_vm(&self, request: Request<VmId>) -> Result<Response<()>, Status> {
        let vm_id = request.into_inner().id;
        let manager = self
            .find_manager(&vm_id)
            .await
            .ok_or_else(|| Status::not_found(format!("VM {} not found", vm_id)))?;
        self.run_vm_op("Stop", vm_id.clone(), || manager.stop_vm(&vm_id))
            .await
    }

    async fn force_stop_vm(&self, request: Request<VmId>) -> Result<Response<()>, Status> {
        let vm_id = request.into_inner().id;
        let manager = self
            .find_manager(&vm_id)
            .await
            .ok_or_else(|| Status::not_found(format!("VM {} not found", vm_id)))?;
        self.run_vm_op("ForceStop", vm_id.clone(), || manager.force_stop_vm(&vm_id))
            .await
    }

    async fn pause_vm(&self, request: Request<VmId>) -> Result<Response<()>, Status> {
        let vm_id = request.into_inner().id;
        let manager = self
            .find_manager(&vm_id)
            .await
            .ok_or_else(|| Status::not_found(format!("VM {} not found", vm_id)))?;
        self.run_vm_op("Pause", vm_id.clone(), || manager.pause_vm(&vm_id))
            .await
    }

    async fn resume_vm(&self, request: Request<VmId>) -> Result<Response<()>, Status> {
        let vm_id = request.into_inner().id;
        let manager = self
            .find_manager(&vm_id)
            .await
            .ok_or_else(|| Status::not_found(format!("VM {} not found", vm_id)))?;
        self.run_vm_op("Resume", vm_id.clone(), || manager.resume_vm(&vm_id))
            .await
    }

    async fn snapshot_vm(
        &self,
        request: Request<SnapshotVmRequest>,
    ) -> Result<Response<()>, Status> {
        let req = request.into_inner();
        info!("Snapshotting VM: {}", req.vm_id);
        let manager = self
            .find_manager(&req.vm_id)
            .await
            .ok_or_else(|| Status::not_found(format!("VM {} not found", req.vm_id)))?;
        match manager.snapshot_vm(&req.vm_id, &req.snapshot_url).await {
            Ok(()) => {
                info!("VM {} snapshotted successfully", req.vm_id);
                Ok(Response::new(()))
            }
            Err(e) => {
                error!("Failed to snapshot VM {}: {}", req.vm_id, e);
                Err(map_vmm_error(e))
            }
        }
    }

    async fn restore_vm(&self, request: Request<RestoreVmRequest>) -> Result<Response<()>, Status> {
        let req = request.into_inner();
        info!("Restoring VM: {}", req.vm_id);
        let manager = self.manager_for_create(req.hypervisor)?;
        match manager.restore_vm(&req.vm_id, &req.source_url).await {
            Ok(()) => {
                info!("VM {} restored successfully", req.vm_id);
                Ok(Response::new(()))
            }
            Err(e) => {
                error!("Failed to restore VM {}: {}", req.vm_id, e);
                Err(map_vmm_error(e))
            }
        }
    }

    async fn fork_vm(&self, request: Request<ForkVmRequest>) -> Result<Response<()>, Status> {
        let mut req = request.into_inner();
        info!("Forking VM {}", req.source_vm_id);
        let manager = self.fork_manager(&mut req).await?;
        let source = manager
            .fork_vm(&req.source_vm_id, &req.forks)
            .await
            .map_err(|e| {
                error!("Failed to fork VM {}: {}", req.source_vm_id, e);
                map_vmm_error(e)
            })?;
        self.start_loaded_forks(manager, &source, &req.forks).await
    }

    async fn fork_seed(&self, request: Request<ForkVmRequest>) -> Result<Response<()>, Status> {
        let mut req = request.into_inner();
        info!("Forking seed {}", req.source_vm_id);
        let manager = self.fork_manager(&mut req).await?;
        let source = manager
            .fork_seed(&req.source_vm_id, &req.forks)
            .await
            .map_err(|e| {
                error!("Failed to fork seed {}: {}", req.source_vm_id, e);
                map_vmm_error(e)
            })?;
        self.start_loaded_forks(manager, &source, &req.forks).await
    }

    async fn fork_snapshot(
        &self,
        request: Request<ForkSnapshotRequest>,
    ) -> Result<Response<()>, Status> {
        let mut req = request.into_inner();
        info!("Forking VM {} from a snapshot", req.source_vm_id);
        let snapshot = crate::snapshot::snapshot_dir(&req.snapshot_url)
            .map_err(|why| Status::invalid_argument(format!("{}: {why}", req.snapshot_url)))?;
        assign_fork_macs(&mut req.forks);
        let manager = self.manager_for_create(req.hypervisor)?;
        let source = manager
            .fork_snapshot(&req.source_vm_id, snapshot, &req.forks)
            .await
            .map_err(|e| {
                error!(
                    "Failed to fork VM {} from {}: {}",
                    req.source_vm_id, req.snapshot_url, e
                );
                map_vmm_error(e)
            })?;
        self.start_loaded_forks(manager, &source, &req.forks).await
    }

    async fn delete_snapshot(
        &self,
        request: Request<DeleteSnapshotRequest>,
    ) -> Result<Response<()>, Status> {
        let url = request.into_inner().snapshot_url;
        match crate::snapshot::delete_snapshot_dir(&url).await {
            Ok(_) => Ok(Response::new(())),
            Err(e @ crate::snapshot::SnapshotDeleteError::Io(..)) => {
                error!("{}", e);
                Err(Status::internal(e.to_string()))
            }
            Err(e) => Err(Status::invalid_argument(e.to_string())),
        }
    }

    async fn delete_vm(&self, request: Request<VmId>) -> Result<Response<()>, Status> {
        let vm_id = request.into_inner().id;
        let manager = self
            .find_manager(&vm_id)
            .await
            .ok_or_else(|| Status::not_found(format!("VM {} not found", vm_id)))?;
        let node_vms = self.node_vms();
        // A VM without NICs leaves the node's NICs as they were.
        let nics_removed = node_vms
            .config(&vm_id)
            .await
            .is_some_and(|config| !config.networks.is_empty());
        let response = self
            .run_vm_op("Delete", vm_id.clone(), || manager.delete_vm(&vm_id))
            .await?;
        if nics_removed {
            firewall_status(node_vms.sync_nic_firewall().await, false)?;
        }
        Ok(response)
    }

    async fn suspend_vm(&self, request: Request<VmId>) -> Result<Response<()>, Status> {
        let vm_id = request.into_inner().id;
        info!("Suspending VM {}", vm_id);
        let manager = self
            .find_manager(&vm_id)
            .await
            .ok_or_else(|| Status::not_found(format!("VM {} not found", vm_id)))?;
        self.stop_suspended(&vm_id, manager.suspend_vm(&vm_id))
            .await?;
        Ok(Response::new(()))
    }

    async fn checkpoint_vm(
        &self,
        request: Request<SnapshotVmRequest>,
    ) -> Result<Response<()>, Status> {
        let req = request.into_inner();
        info!("Checkpointing VM {}", req.vm_id);
        let dir = crate::snapshot::snapshot_dir(&req.snapshot_url)
            .map_err(|why| Status::invalid_argument(format!("{}: {why}", req.snapshot_url)))?;
        let manager = self
            .find_manager(&req.vm_id)
            .await
            .ok_or_else(|| Status::not_found(format!("VM {} not found", req.vm_id)))?;
        self.stop_suspended(&req.vm_id, manager.checkpoint_vm(&req.vm_id, dir))
            .await?;
        Ok(Response::new(()))
    }

    async fn copy_suspended_vm(
        &self,
        request: Request<CopySuspendedVmRequest>,
    ) -> Result<Response<()>, Status> {
        let req = request.into_inner();
        info!("Copying suspended VM {} to {}", req.vm_id, req.dir);
        let dir = copy_dir(&req.dir)?;
        let manager = self.manager_for_create(req.hypervisor)?;
        if !manager.is_suspended(&req.vm_id) {
            return Err(Status::not_found(format!(
                "VM {} is not suspended here",
                req.vm_id
            )));
        }
        let vm = manager.suspended_vm(&req.vm_id);
        let config = tokio::fs::read(&vm.config)
            .await
            .map_err(|e| Status::internal(format!("read {}: {e}", vm.config.display())))?;
        let image = self
            .image_to_restore(req.hypervisor, &decode_config(&config)?)
            .await?;
        suspended_copy::copy(vm, image, dir).await.map_err(|e| {
            error!("Failed to copy suspended VM {}: {e}", req.vm_id);
            map_vmm_error(e)
        })?;
        info!("Suspended VM {} copied to {}", req.vm_id, req.dir);
        Ok(Response::new(()))
    }

    async fn take_suspended_vm(
        &self,
        request: Request<TakeSuspendedVmRequest>,
    ) -> Result<Response<()>, Status> {
        let mut req = request.into_inner();
        info!("Taking suspended VM {} from {}", req.vm_id, req.dir);
        let dir = copy_dir(&req.dir)?;
        let manager = self.manager_for_create(req.hypervisor)?;
        if is_live(manager.as_ref(), &req.vm_id).await {
            return Err(Status::already_exists(format!(
                "VM {} already exists",
                req.vm_id
            )));
        }
        let vm = manager.suspended_vm(&req.vm_id);
        let unreadable = |e| Status::internal(format!("read the copy in {}: {e}", req.dir));
        let config = suspended_copy::config(&vm, &dir)
            .await
            .map_err(unreadable)?;
        let mut config = decode_config(&config)?;
        let suspended_with = suspended_copy::image_sha256(&dir)
            .await
            .map_err(unreadable)?;
        if self.image_to_restore(req.hypervisor, &config).await? != suspended_with {
            return Err(Status::failed_precondition(format!(
                "this node's EROFS image of VM {} differs from the one it was suspended with",
                req.vm_id
            )));
        }
        assign_nic_macs(&req.vm_id, &mut req.networks);
        config.networks = req.networks;
        // It was one on the node that suspended the VM.
        config.numa_placement = None;
        suspended_copy::take(vm, config.encode_to_vec(), dir)
            .await
            .map_err(|e| {
                error!("Failed to take suspended VM {}: {e}", req.vm_id);
                map_vmm_error(e)
            })?;
        info!("VM {} is suspended here now", req.vm_id);
        Ok(Response::new(()))
    }

    async fn return_suspended_vm(
        &self,
        request: Request<ReturnSuspendedVmRequest>,
    ) -> Result<Response<ReturnSuspendedVmResponse>, Status> {
        let req = request.into_inner();
        let manager = self.manager_for_create(req.hypervisor)?;
        let vm = manager.suspended_vm(&req.vm_id);
        // The snapshot it was taken with goes just before its guest runs, so
        // only one that is still there tells that the guest hasn't.
        let outcome = if is_live(manager.as_ref(), &req.vm_id).await {
            Outcome::Ran
        } else if suspended_copy::memory_in_pool(&vm).await.is_some() {
            manager.delete_vm(&req.vm_id).await.map_err(map_vmm_error)?;
            Outcome::Returned
        } else if manager.is_suspended(&req.vm_id) {
            Outcome::Suspended
        } else {
            Outcome::Ran
        };
        info!("Asked to return VM {}: {outcome:?}", req.vm_id);
        Ok(Response::new(ReturnSuspendedVmResponse {
            outcome: outcome.into(),
        }))
    }

    async fn wake_vm(&self, request: Request<WakeVmRequest>) -> Result<Response<()>, Status> {
        let req = request.into_inner();
        info!("Waking VM {}", req.vm_id);
        let manager = self.manager_for_create(req.hypervisor)?;
        // Read now: what names it is gone once the VM runs.
        let pool_memory = suspended_copy::memory_in_pool(&manager.suspended_vm(&req.vm_id)).await;
        manager.wake_vm(&req.vm_id).await.map_err(|e| {
            error!("Failed to wake VM {}: {}", req.vm_id, e);
            map_vmm_error(e)
        })?;
        // Woken paused: its NICs are filtered before it runs.
        let node_vms = self.node_vms();
        let nics_added = node_vms
            .config(&req.vm_id)
            .await
            .is_some_and(|config| !config.networks.is_empty());
        let started = async {
            if nics_added {
                firewall_status(node_vms.sync_nic_firewall().await, true)?;
            }
            node_vms
                .sync_policy(&req.vm_id, &req.policy.unwrap_or_default())
                .await?;
            manager
                .resume_woken(&req.vm_id)
                .await
                .map_err(map_vmm_error)
        }
        .await;
        if let Err(status) = started {
            error!(
                "Failed to start VM {} once woken: {}",
                req.vm_id,
                status.message()
            );
            // Suspended again: from the snapshot it woke from, or, once it
            // ran, a new one.
            if let Err(e) = manager.suspend_vm(&req.vm_id).await {
                error!("Failed to suspend VM {} again: {}", req.vm_id, e);
            }
            if nics_added {
                firewall_status(node_vms.sync_nic_firewall().await, false)?;
            }
            return Err(status);
        }
        if let Some(memory) = pool_memory {
            tokio::spawn(suspended_copy::read_memory(memory));
        }
        info!("VM {} woken", req.vm_id);
        Ok(Response::new(()))
    }

    async fn get_vm_info(&self, request: Request<VmId>) -> Result<Response<VmState>, Status> {
        let vm_id = request.into_inner().id;
        debug!("Getting VM info: {}", vm_id);

        // A manager's answer also tells whether the VM is its own, where
        // find_manager would ask the hypervisor once more.
        let mut info = VmmManager::get_vm_info(self.ch_manager.as_ref(), &vm_id).await;
        if let (Err(VmmError::VmNotFound(_)), Some(fc)) = (&info, &self.fc_manager) {
            info = fc.get_vm_info(&vm_id).await;
        }
        info.map(Response::new).map_err(map_vmm_error)
    }

    async fn list_vm_statuses(
        &self,
        _request: Request<()>,
    ) -> Result<Response<VmStatuses>, Status> {
        let statuses = self.node_vms().statuses().await.map_err(map_vmm_error)?;
        Ok(Response::new(VmStatuses { statuses }))
    }

    async fn get_vm_counters(
        &self,
        request: Request<VmId>,
    ) -> Result<Response<VmCounters>, Status> {
        let vm_id = request.into_inner().id;
        info!("Getting VM counters: {}", vm_id);

        let manager = self
            .find_manager(&vm_id)
            .await
            .ok_or_else(|| Status::not_found(format!("VM {} not found", vm_id)))?;
        match manager.get_vm_counters(&vm_id).await {
            Ok(counters) => {
                let proto_counters = counters
                    .into_iter()
                    .map(|(device, values)| (device, DeviceCounters { values }))
                    .collect();
                Ok(Response::new(VmCounters {
                    counters: proto_counters,
                }))
            }
            Err(e) => {
                error!("Failed to get VM counters {}: {}", vm_id, e);
                Err(map_vmm_error(e))
            }
        }
    }

    async fn guest_call(
        &self,
        request: Request<tonic::Streaming<GuestCallInput>>,
    ) -> Result<Response<Self::GuestCallStream>, Status> {
        let mut input = request.into_inner();
        let open = match input.message().await? {
            Some(GuestCallInput {
                input: Some(guest_call_input::Input::Open(open)),
            }) => open,
            _ => {
                return Err(Status::invalid_argument(
                    "a guest call starts with an open message",
                ));
            }
        };
        let vm_id = open.vm_id;
        debug!("Guest call to VM {vm_id}");
        let manager = self
            .owner(&vm_id)
            .ok_or_else(|| Status::not_found(format!("VM {} not found", vm_id)))?;
        let agent = guest_agent::connect_to(manager.as_ref(), &vm_id)
            .await
            .map_err(|e| match e {
                VmmError::GuestAgentError(_) | VmmError::GuestAgentTimeout(_) => {
                    Status::unavailable(format!(
                        "the guest agent of VM {vm_id} does not answer: {e}"
                    ))
                }
                e => map_vmm_error(e),
            })?;
        let idle = Duration::from_secs(open.idle_timeout_secs.max(1).into());

        let (tx, rx) = tokio::sync::mpsc::channel(8);
        tokio::spawn(tunnel(vm_id, input, agent, idle, tx));
        Ok(Response::new(
            Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx)) as Self::GuestCallStream,
        ))
    }

    async fn wait_for_guest_agent(
        &self,
        request: Request<WaitForGuestAgentRequest>,
    ) -> Result<Response<()>, Status> {
        let req = request.into_inner();
        info!("Waiting for the guest agent of VM: {}", req.vm_id);

        let manager = self
            .find_manager(&req.vm_id)
            .await
            .ok_or_else(|| Status::not_found(format!("VM {} not found", req.vm_id)))?;
        guest_agent::wait_until_up(
            manager.as_ref(),
            &req.vm_id,
            Duration::from_secs(req.timeout_secs),
            req.fork_point,
        )
        .await
        .map_err(|e| {
            warn!("Guest agent of VM {} did not answer: {}", req.vm_id, e);
            map_vmm_error(e)
        })?;
        Ok(Response::new(()))
    }

    async fn add_network_device(
        &self,
        request: Request<AddNetworkDeviceRequest>,
    ) -> Result<Response<()>, Status> {
        let req = request.into_inner();
        info!("Adding network device to VM: {}", req.vm_id);

        let mut config = req
            .config
            .ok_or_else(|| Status::invalid_argument("Missing network config"))?;
        assign_nic_macs(&req.vm_id, std::slice::from_mut(&mut config));

        let manager = self
            .find_manager(&req.vm_id)
            .await
            .ok_or_else(|| Status::not_found(format!("VM {} not found", req.vm_id)))?;
        match manager.add_network_device(&req.vm_id, &config).await {
            Ok(()) => {
                firewall_status(self.node_vms().sync_nic_firewall().await, true)?;
                info!("Network device added to VM {}", req.vm_id);
                Ok(Response::new(()))
            }
            Err(e) => {
                error!("Failed to add network device to VM {}: {}", req.vm_id, e);
                Err(map_vmm_error(e))
            }
        }
    }

    async fn remove_network_device(
        &self,
        request: Request<RemoveDeviceRequest>,
    ) -> Result<Response<()>, Status> {
        let req = request.into_inner();
        info!(
            "Removing network device {} from VM: {}",
            req.device_id, req.vm_id
        );

        let manager = self
            .find_manager(&req.vm_id)
            .await
            .ok_or_else(|| Status::not_found(format!("VM {} not found", req.vm_id)))?;
        match manager
            .remove_network_device(&req.vm_id, &req.device_id)
            .await
        {
            Ok(()) => {
                firewall_status(self.node_vms().sync_nic_firewall().await, false)?;
                info!(
                    "Network device {} removed from VM {}",
                    req.device_id, req.vm_id
                );
                Ok(Response::new(()))
            }
            Err(e) => {
                error!(
                    "Failed to remove network device {} from VM {}: {}",
                    req.device_id, req.vm_id, e
                );
                Err(map_vmm_error(e))
            }
        }
    }

    async fn add_disk_device(
        &self,
        request: Request<AddDiskDeviceRequest>,
    ) -> Result<Response<()>, Status> {
        let req = request.into_inner();
        info!("Adding disk device to VM: {}", req.vm_id);

        let config = req
            .config
            .ok_or_else(|| Status::invalid_argument("Missing disk config"))?;

        let manager = self
            .find_manager(&req.vm_id)
            .await
            .ok_or_else(|| Status::not_found(format!("VM {} not found", req.vm_id)))?;
        match manager.add_disk_device(&req.vm_id, &config).await {
            Ok(()) => {
                info!("Disk device added to VM {}", req.vm_id);
                Ok(Response::new(()))
            }
            Err(e) => {
                error!("Failed to add disk device to VM {}: {}", req.vm_id, e);
                Err(map_vmm_error(e))
            }
        }
    }

    async fn remove_disk_device(
        &self,
        request: Request<RemoveDeviceRequest>,
    ) -> Result<Response<()>, Status> {
        let req = request.into_inner();
        info!(
            "Removing disk device {} from VM: {}",
            req.device_id, req.vm_id
        );

        let manager = self
            .find_manager(&req.vm_id)
            .await
            .ok_or_else(|| Status::not_found(format!("VM {} not found", req.vm_id)))?;
        match manager.remove_disk_device(&req.vm_id, &req.device_id).await {
            Ok(()) => {
                info!(
                    "Disk device {} removed from VM {}",
                    req.device_id, req.vm_id
                );
                Ok(Response::new(()))
            }
            Err(e) => {
                error!(
                    "Failed to remove disk device {} from VM {}: {}",
                    req.device_id, req.vm_id, e
                );
                Err(map_vmm_error(e))
            }
        }
    }

    async fn resize_disk(
        &self,
        request: Request<ResizeDiskRequest>,
    ) -> Result<Response<()>, Status> {
        let req = request.into_inner();
        info!(
            "Resizing disk {} for VM {}: path={} new_size={}",
            req.disk_id, req.vm_id, req.path, req.new_size
        );

        let result = match self.find_manager(&req.vm_id).await {
            Some(manager) => {
                manager
                    .resize_disk(
                        &req.vm_id,
                        &req.disk_id,
                        &req.path,
                        req.new_size,
                        req.image_format(),
                    )
                    .await
            }
            // Never started here, so nothing has the image open.
            None => crate::disk_image::grow_image(
                std::path::Path::new(&req.path),
                req.new_size,
                req.image_format(),
            )
            .await
            .map_err(VmmError::StorageError),
        };
        match result {
            Ok(()) => {
                info!("Disk {} resized successfully", req.disk_id);
                Ok(Response::new(()))
            }
            Err(e) => {
                error!("Failed to resize disk {}: {}", req.disk_id, e);
                Err(map_vmm_error(e))
            }
        }
    }

    async fn probe_image_format(
        &self,
        request: Request<ProbeImageFormatRequest>,
    ) -> Result<Response<ProbeImageFormatResponse>, Status> {
        let path = request.into_inner().path;
        let image_format = crate::disk_image::probe_image_format(std::path::Path::new(&path))
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => Status::not_found(format!("{path} not found")),
                _ => Status::internal(format!("failed to read {path}: {e}")),
            })?;
        Ok(Response::new(ProbeImageFormatResponse {
            image_format: image_format as i32,
        }))
    }

    async fn is_disk_locked(
        &self,
        request: Request<IsDiskLockedRequest>,
    ) -> Result<Response<IsDiskLockedResponse>, Status> {
        let path = request.into_inner().path;
        let image = PathBuf::from(&path);
        // An NFS server may take the length of a lease to answer.
        let locked = tokio::task::spawn_blocking(move || crate::storage::lease::is_locked(&image))
            .await
            .map_err(|e| Status::internal(format!("looking for locks on {path} panicked: {e}")))?
            .map_err(|e| Status::internal(format!("failed to look for locks on {path}: {e}")))?;
        Ok(Response::new(IsDiskLockedResponse { locked }))
    }

    async fn resize_vm(&self, request: Request<ResizeVmRequest>) -> Result<Response<()>, Status> {
        let req = request.into_inner();
        info!(
            "Resizing VM {}: vcpus={:?} ram={:?}",
            req.vm_id, req.desired_vcpus, req.desired_ram
        );

        let manager = self
            .find_manager(&req.vm_id)
            .await
            .ok_or_else(|| Status::not_found(format!("VM {} not found", req.vm_id)))?;
        match manager
            .resize_vm(&req.vm_id, req.desired_vcpus, req.desired_ram)
            .await
        {
            Ok(()) => {
                info!("VM {} resized successfully", req.vm_id);
                Ok(Response::new(()))
            }
            Err(e) => {
                error!("Failed to resize VM {}: {}", req.vm_id, e);
                Err(map_vmm_error(e))
            }
        }
    }

    async fn preflight_image(
        &self,
        request: Request<PreflightImageRequest>,
    ) -> Result<Response<PreflightImageResponse>, Status> {
        let req = request.into_inner();
        let boot_mode = if req.boot_mode.trim().is_empty() {
            "kernel"
        } else {
            req.boot_mode.trim()
        };
        let architecture = if req.architecture.trim().is_empty() {
            common::architecture::current_architecture()
        } else {
            common::architecture::normalize_architecture(req.architecture.trim())
                .ok_or_else(|| {
                    Status::invalid_argument(format!(
                        "Unsupported architecture '{}'",
                        req.architecture
                    ))
                })?
                .to_string()
        };

        info!(
            "Preflighting OCI image {} with architecture={} boot_mode={}",
            req.image_ref, architecture, boot_mode
        );

        let image_boot = self.ch_manager.image_boot().ok_or_else(|| {
            Status::unimplemented("EROFS image boot is not configured on this node")
        })?;
        let cache = req
            .cache_registry
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(CacheRegistry::parse)
            .transpose()
            .map_err(|e| Status::invalid_argument(format!("invalid cache registry: {e}")))?;

        let response = match image_boot
            .images()
            .preflight_boot(
                &req.image_ref,
                cache.as_ref(),
                &architecture,
                boot_mode,
                Some(image_boot.qarax_init()),
            )
            .await
        {
            Ok((resolved_image_ref, checks)) => {
                preflight_response(resolved_image_ref, architecture, checks)
            }
            Err(e) => preflight_response(
                req.image_ref,
                architecture,
                vec![crate::image_preflight::PreflightCheckResult::fail(
                    "erofs_import",
                    e.to_string(),
                )],
            ),
        };
        Ok(Response::new(response))
    }

    async fn import_erofs_image(
        &self,
        request: Request<ImportErofsImageRequest>,
    ) -> Result<Response<ImportErofsImageResponse>, Status> {
        let ImportErofsImageRequest {
            image_ref,
            cache_registry,
        } = request.into_inner();
        let source = oci_client::Reference::try_from(image_ref.as_str())
            .map_err(|e| Status::invalid_argument(format!("invalid image {image_ref}: {e}")))?;
        let cache = cache_registry
            .as_deref()
            .map(CacheRegistry::parse)
            .transpose()
            .map_err(|e| Status::invalid_argument(format!("invalid cache registry: {e}")))?;
        let image_boot = self.ch_manager.image_boot().ok_or_else(|| {
            Status::unimplemented("EROFS image boot is not configured on this node")
        })?;
        let image = image_boot
            .images()
            .import(&image_ref, cache.as_ref())
            .await
            .map_err(|e| {
                error!("Failed to import EROFS image {image_ref}: {e}");
                Status::internal(format!("EROFS import of {image_ref} failed: {e}"))
            })?;
        let pinned = oci_client::Reference::with_digest(
            source.registry().to_string(),
            source.repository().to_string(),
            image.digest.clone(),
        );
        info!(
            "EROFS image of {image_ref} ready at {} ({} bytes)",
            image.path.display(),
            image.size_bytes
        );
        Ok(Response::new(ImportErofsImageResponse {
            image_ref: pinned.whole(),
            digest: image.digest,
            size_bytes: i64::try_from(image.size_bytes).unwrap_or(i64::MAX),
            image_sha256: image.image_sha256,
        }))
    }

    async fn read_console_log(
        &self,
        request: Request<VmId>,
    ) -> Result<Response<ConsoleLogResponse>, Status> {
        let vm_id = request.into_inner().id;
        info!("Reading console log for VM: {}", vm_id);

        let log_path = self
            .ch_manager
            .runtime_dir()
            .join(format!("{}.console.log", vm_id));

        if !log_path.exists() {
            return Ok(Response::new(ConsoleLogResponse {
                content: String::new(),
                available: false,
            }));
        }

        match tokio::fs::read_to_string(&log_path).await {
            Ok(content) => Ok(Response::new(ConsoleLogResponse {
                content,
                available: true,
            })),
            Err(e) => {
                error!("Failed to read console log for VM {}: {}", vm_id, e);
                Err(Status::internal(format!(
                    "Failed to read console log: {}",
                    e
                )))
            }
        }
    }

    #[instrument(skip(self, _request))]
    async fn get_node_info(&self, _request: Request<()>) -> Result<Response<NodeInfo>, Status> {
        let hostname = gethostname::gethostname().to_string_lossy().into_owned();
        let architecture = common::architecture::current_architecture();

        let ch_version =
            Self::binary_version(&self.versions.cloud_hypervisor, self.ch_manager.ch_binary())
                .await
                .unwrap_or_else(|| "unknown".to_string());
        let firecracker_version = if let Some(fc_manager) = &self.fc_manager {
            Self::binary_version(&self.versions.firecracker, fc_manager.fc_binary()).await
        } else {
            None
        };

        // Get kernel version
        let kernel_version = tokio::fs::read_to_string("/proc/version")
            .await
            .unwrap_or_else(|_| "unknown".to_string())
            .split_whitespace()
            .nth(2)
            .unwrap_or("unknown")
            .to_string();

        // Resource info
        let total_cpus = num_cpus::get() as i32;

        let (total_memory_bytes, available_memory_bytes) = parse_meminfo().await;

        let load_average_1m = parse_loadavg().await;

        let (disk_total_bytes, disk_available_bytes) = disk_usage(self.ch_manager.runtime_dir());

        let gpus = discover_gpus().await;
        let numa_nodes = discover_numa_topology("/sys/devices/system/node").await;

        Ok(Response::new(NodeInfo {
            hostname,
            cloud_hypervisor_version: ch_version,
            kernel_version,
            total_cpus,
            total_memory_bytes,
            available_memory_bytes,
            load_average_1m,
            disk_total_bytes,
            disk_available_bytes,
            gpus,
            // Used in e2e tests to simulate deploying a different version.
            node_version: std::env::var("QARAX_NODE_VERSION")
                .unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_string()),
            numa_nodes,
            architecture,
            firecracker_version,
            migration_tls: self.ch_manager.has_migration_tls(),
            erofs_image_boot: self.ch_manager.image_boot().is_some(),
            vm_memory: self.node_vms().memory().await,
            instance_id: self.instance_id.to_string(),
        }))
    }

    async fn attach_console(
        &self,
        request: Request<tonic::Streaming<ConsoleInput>>,
    ) -> Result<Response<Self::AttachConsoleStream>, Status> {
        let mut input_stream = request.into_inner();

        // Read first message to get VM ID
        let first_msg = input_stream
            .message()
            .await
            .map_err(|e| Status::invalid_argument(format!("Failed to read first message: {}", e)))?
            .ok_or_else(|| Status::invalid_argument("Empty input stream"))?;

        let vm_id = first_msg.vm_id.clone();
        info!("Attaching to console for VM: {}", vm_id);

        // Get PTY path from VM manager
        let pty_path = self
            .ch_manager
            .get_console_pty_path(&vm_id)
            .await
            .map_err(|e| {
                error!("Failed to get PTY path for VM {}: {}", vm_id, e);
                map_vmm_error(e.into())
            })?
            .ok_or_else(|| {
                Status::failed_precondition("VM console is not configured for PTY mode")
            })?;

        info!("Opening PTY for VM {}: {}", vm_id, pty_path);

        // Verify the PTY device still exists before trying to open it.
        // When the Cloud Hypervisor process exits, the kernel removes the PTY
        // slave device, but we may still have the path cached.
        if !std::path::Path::new(&pty_path).exists() {
            let is_running = self.ch_manager.is_vm_process_alive(&vm_id).await;
            error!(
                "PTY {} for VM {} does not exist (process alive: {})",
                pty_path, vm_id, is_running
            );
            return Err(Status::failed_precondition(format!(
                "VM console PTY {} no longer exists — the VM process may have crashed",
                pty_path
            )));
        }

        // Open two independent file descriptors for the PTY slave — one for
        // reading (VM output) and one for writing (user input).
        //
        // Using a single tokio::fs::File with tokio::io::split does NOT work
        // here: tokio::fs::File serialises all I/O through one file handle via
        // spawn_blocking.  When the read task is blocked in the thread pool
        // waiting for VM output, the write task cannot acquire the handle and
        // deadlocks — the user's keystrokes never reach the VM.  Two separate
        // fds solve this: reads and writes run independently.
        let pty_path_read = pty_path.clone();
        let pty_read_std = tokio::task::spawn_blocking(move || {
            std::fs::OpenOptions::new().read(true).open(&pty_path_read)
        })
        .await
        .map_err(|e| {
            error!("spawn_blocking join error: {}", e);
            Status::internal(format!("Failed to open PTY: {}", e))
        })?
        .map_err(|e| {
            error!("Failed to open PTY {} for reading: {}", pty_path, e);
            Status::internal(format!("Failed to open PTY {}: {}", pty_path, e))
        })?;

        // Put the PTY slave into raw mode (termios is device-wide, so one
        // tcsetattr call covers both fds).
        {
            use nix::sys::termios::{self, SetArg};
            use std::os::unix::io::AsFd;
            match termios::tcgetattr(pty_read_std.as_fd()) {
                Ok(mut t) => {
                    termios::cfmakeraw(&mut t);
                    if let Err(e) = termios::tcsetattr(pty_read_std.as_fd(), SetArg::TCSANOW, &t) {
                        warn!("Failed to set PTY to raw mode: {}", e);
                    }
                }
                Err(e) => warn!("Failed to get PTY termios: {}", e),
            }
        }

        let pty_path_write = pty_path.clone();
        let pty_write_std = tokio::task::spawn_blocking(move || {
            std::fs::OpenOptions::new()
                .write(true)
                .open(&pty_path_write)
        })
        .await
        .map_err(|e| {
            error!("spawn_blocking join error: {}", e);
            Status::internal(format!("Failed to open PTY: {}", e))
        })?
        .map_err(|e| {
            error!("Failed to open PTY {} for writing: {}", pty_path, e);
            Status::internal(format!("Failed to open PTY: {}", e))
        })?;

        let pty_reader = tokio::fs::File::from(pty_read_std);
        let mut pty_writer = tokio::fs::File::from(pty_write_std);

        // Channel for sending output to client
        let (tx, rx) = tokio::sync::mpsc::channel(128);

        // Spawn task to read from PTY and send to client
        let tx_clone = tx.clone();
        tokio::spawn(async move {
            let mut reader = tokio::io::BufReader::new(pty_reader);
            let mut buffer = vec![0u8; 4096];

            loop {
                match reader.read(&mut buffer).await {
                    Ok(0) => {
                        debug!("PTY read EOF");
                        break;
                    }
                    Ok(n) => {
                        let output = ConsoleOutput {
                            data: buffer[..n].to_vec(),
                            error: false,
                            error_message: String::new(),
                        };
                        if tx_clone.send(Ok(output)).await.is_err() {
                            debug!("Client disconnected");
                            break;
                        }
                    }
                    Err(e) => {
                        warn!("PTY read error: {}", e);
                        let error_output = ConsoleOutput {
                            data: vec![],
                            error: true,
                            error_message: format!("PTY read error: {}", e),
                        };
                        let _ = tx_clone.send(Ok(error_output)).await;
                        break;
                    }
                }
            }
        });

        // Spawn task to read from client and write to PTY
        tokio::spawn(async move {
            // Process first message if it has data
            if !first_msg.data.is_empty()
                && let Err(e) = pty_writer.write_all(&first_msg.data).await
            {
                warn!("Failed to write to PTY: {}", e);
                return;
            }

            // Process remaining messages
            while let Ok(Some(msg)) = input_stream.message().await {
                if msg.resize {
                    // Handle terminal resize (would need ioctl TIOCSWINSZ)
                    debug!("Terminal resize requested: {}x{}", msg.cols, msg.rows);
                    // TODO: Implement terminal resize using nix crate
                } else if !msg.data.is_empty() {
                    if let Err(e) = pty_writer.write_all(&msg.data).await {
                        warn!("Failed to write to PTY: {}", e);
                        break;
                    }
                    if let Err(e) = pty_writer.flush().await {
                        warn!("Failed to flush PTY: {}", e);
                        break;
                    }
                }
            }
            debug!("Console input stream ended");
        });

        let output_stream = tokio_stream::wrappers::ReceiverStream::new(rx);
        Ok(Response::new(
            Box::pin(output_stream) as Self::AttachConsoleStream
        ))
    }

    async fn attach_storage_pool(
        &self,
        request: Request<AttachStoragePoolRequest>,
    ) -> Result<Response<AttachStoragePoolResponse>, Status> {
        let req = request.into_inner();
        let pool_id = &req.pool_id;
        let kind = StoragePoolKind::try_from(req.pool_kind).unwrap_or(StoragePoolKind::Local);
        info!("Attaching storage pool {} (kind={:?})", pool_id, kind);

        let backend = self.ch_manager.storage_backend(kind).ok_or_else(|| {
            Status::unimplemented(format!("{:?} storage backend not configured", kind))
        })?;

        match backend.attach(pool_id, &req.config_json).await {
            Ok(msg) => {
                info!("Storage pool {} attached: {}", pool_id, msg);
                Ok(Response::new(AttachStoragePoolResponse {
                    success: true,
                    message: msg,
                }))
            }
            Err(e) => {
                error!("Failed to attach storage pool {}: {}", pool_id, e);
                Ok(Response::new(AttachStoragePoolResponse {
                    success: false,
                    message: e.to_string(),
                }))
            }
        }
    }

    async fn attach_network(
        &self,
        request: Request<AttachNetworkRequest>,
    ) -> Result<Response<AttachNetworkResponse>, Status> {
        let req = request.into_inner();
        info!("Attaching network bridge: {}", req.bridge_name);

        let bridged = !req.parent_interface.is_empty();
        let subnet: Ipv4Cidr = req
            .subnet
            .parse()
            .map_err(|e| Status::invalid_argument(format!("Invalid subnet: {e}")))?;
        let gateway: Ipv4Addr = req
            .gateway
            .parse()
            .map_err(|_| Status::invalid_argument(format!("Invalid gateway {:?}", req.gateway)))?;
        let dns: Ipv4Addr = if req.dns.is_empty() {
            gateway
        } else {
            req.dns
                .parse()
                .map_err(|_| Status::invalid_argument(format!("Invalid DNS {:?}", req.dns)))?
        };
        // Attaching is idempotent: host init re-attaches every network after a
        // node restart, when the bridge may survive (a process restart) or be
        // gone (a reboot), and the in-process DHCP server always is.
        let exists = crate::networking::bridge::link_exists(&req.bridge_name)
            .await
            .map_err(|e| Status::internal(format!("Failed to look up bridge: {}", e)))?;

        if bridged {
            // Bridged mode: bridge an existing NIC (its IP moves to the bridge)
            if !exists {
                crate::networking::bridge::bridge_interface(
                    &req.bridge_name,
                    &req.parent_interface,
                )
                .await
                .map_err(|e| Status::internal(format!("Failed to bridge interface: {}", e)))?;
            }
        } else {
            // Isolated mode: create a new bridge with its own gateway IP
            let gateway_cidr = Ipv4Cidr {
                addr: gateway,
                prefix: subnet.prefix,
            };

            if !exists {
                crate::networking::bridge::create_bridge(&req.bridge_name, gateway)
                    .await
                    .map_err(|e| Status::internal(format!("Failed to create bridge: {}", e)))?;
            }

            crate::networking::bridge::set_bridge_ip(&req.bridge_name, gateway_cidr)
                .await
                .map_err(|e| Status::internal(format!("Failed to set bridge IP: {}", e)))?;
        }

        // Both modes serve DHCP, to this node's VM NICs only.
        crate::networking::dhcp::start_dhcp_server(
            &req.bridge_name,
            DhcpNetwork {
                subnet,
                gateway,
                dns,
            },
            Arc::new(self.node_vms()),
        )
        .await
        .map_err(|e| Status::internal(format!("Failed to start DHCP server: {}", e)))?;

        // NAT and the gateway's services are only needed in isolated mode: on
        // a bridged network the gateway is the LAN's router.
        if !bridged {
            crate::networking::iptables::setup_nat(&req.bridge_name, &req.subnet)
                .await
                .map_err(|e| Status::internal(format!("Failed to setup NAT: {}", e)))?;
            crate::networking::gateway::start(&req.bridge_name, gateway, self.egress.clone())
                .await
                .map_err(|e| {
                    Status::internal(format!("Failed to start gateway services: {e:#}"))
                })?;
        }

        info!(
            "Network bridge {} attached successfully (bridged={})",
            req.bridge_name, bridged
        );
        Ok(Response::new(AttachNetworkResponse {}))
    }

    async fn detach_network(
        &self,
        request: Request<DetachNetworkRequest>,
    ) -> Result<Response<DetachNetworkResponse>, Status> {
        let req = request.into_inner();
        info!("Detaching network bridge: {}", req.bridge_name);

        // Stop DHCP server (both modes run it for DHCP)
        if let Err(e) = crate::networking::dhcp::stop_dhcp_server(&req.bridge_name).await {
            warn!("Failed to stop DHCP server for {}: {}", req.bridge_name, e);
        }
        crate::networking::gateway::stop(&req.bridge_name).await;

        if let Err(e) =
            crate::networking::iptables::teardown_network_isolation(&req.bridge_name).await
        {
            warn!(
                "Failed to tear down network isolation rules for {}: {}",
                req.bridge_name, e
            );
        }

        if !req.subnet.is_empty()
            && let Err(e) =
                crate::networking::iptables::teardown_nat(&req.bridge_name, &req.subnet).await
        {
            warn!("Failed to tear down NAT for {}: {}", req.bridge_name, e);
        }

        if crate::networking::bridge::is_bridged_interface(&req.bridge_name).await {
            // Bridged mode: move IP back to parent NIC and delete bridge
            if let Err(e) = crate::networking::bridge::unbridge_interface(&req.bridge_name).await {
                warn!("Failed to unbridge {}: {}", req.bridge_name, e);
            }
        } else {
            // Isolated mode: delete bridge
            if let Err(e) = crate::networking::bridge::delete_bridge(&req.bridge_name).await {
                warn!("Failed to delete bridge {}: {}", req.bridge_name, e);
            }
        }

        info!("Network bridge {} detached", req.bridge_name);
        Ok(Response::new(DetachNetworkResponse {}))
    }

    async fn sync_network_isolation(
        &self,
        request: Request<SyncNetworkIsolationRequest>,
    ) -> Result<Response<()>, Status> {
        let req = request.into_inner();
        crate::networking::iptables::sync_network_isolation(
            &req.bridge_name,
            &req.local_subnet,
            &req.blocked_subnets,
            &req.nat_exempt_subnets,
        )
        .await
        .map_err(|e| Status::internal(format!("Failed to sync network isolation: {e}")))?;
        Ok(Response::new(()))
    }

    async fn sync_vpc_overlays(
        &self,
        request: Request<SyncVpcOverlaysRequest>,
    ) -> Result<Response<()>, Status> {
        let req = request.into_inner();
        crate::networking::vxlan::sync_vpc_overlays(&req.overlays)
            .await
            .map_err(|e| Status::internal(format!("Failed to sync VPC overlays: {e}")))?;
        Ok(Response::new(()))
    }

    async fn sync_vm_policy(
        &self,
        request: Request<SyncVmPolicyRequest>,
    ) -> Result<Response<()>, Status> {
        let req = request.into_inner();
        self.node_vms()
            .sync_policy(&req.vm_id, &req.policy.unwrap_or_default())
            .await?;
        Ok(Response::new(()))
    }

    async fn detach_storage_pool(
        &self,
        request: Request<DetachStoragePoolRequest>,
    ) -> Result<Response<()>, Status> {
        let req = request.into_inner();
        let pool_id = &req.pool_id;
        let kind = StoragePoolKind::try_from(req.pool_kind).unwrap_or(StoragePoolKind::Local);
        info!("Detaching storage pool {} (kind={:?})", pool_id, kind);

        let backend = self.ch_manager.storage_backend(kind).ok_or_else(|| {
            Status::unimplemented(format!("{:?} storage backend not configured", kind))
        })?;

        backend
            .detach(pool_id, &req.config_json)
            .await
            .map_err(|e| {
                error!("Failed to detach storage pool {}: {}", pool_id, e);
                Status::internal(format!("Detach failed: {}", e))
            })?;

        Ok(Response::new(()))
    }

    async fn receive_migration(
        &self,
        request: Request<ReceiveMigrationRequest>,
    ) -> Result<Response<ReceiveMigrationResponse>, Status> {
        let req = request.into_inner();
        let vm_id = req.vm_id.clone();
        info!("Receiving migration for VM: {}", vm_id);

        let mut config = req
            .config
            .ok_or_else(|| Status::invalid_argument("Missing VM config for receive_migration"))?;
        assign_nic_macs(&vm_id, &mut config.networks);
        let port = req.migration_port as u16;

        match self
            .ch_manager
            .receive_migration(&vm_id, config, port)
            .await
        {
            Ok(receiver_url) => {
                firewall_status(self.node_vms().sync_nic_firewall().await, true)?;
                info!(
                    "VM {} ready to receive migration at {}",
                    vm_id, receiver_url
                );
                Ok(Response::new(ReceiveMigrationResponse { receiver_url }))
            }
            Err(e) => {
                error!(
                    "Failed to prepare receive migration for VM {}: {}",
                    vm_id, e
                );
                Err(map_vmm_error(e.into()))
            }
        }
    }

    async fn send_migration(
        &self,
        request: Request<SendMigrationRequest>,
    ) -> Result<Response<()>, Status> {
        let req = request.into_inner();
        let vm_id = req.vm_id.clone();
        info!(
            "Sending migration for VM {} to {}",
            vm_id, req.destination_url
        );

        match self.ch_manager.send_migration(&req).await {
            Ok(()) => {
                info!("VM {} migrated out successfully", vm_id);
                Ok(Response::new(()))
            }
            Err(e) => {
                error!("Failed to send migration for VM {}: {}", vm_id, e);
                Err(map_vmm_error(e.into()))
            }
        }
    }

    type AttachConsoleStream =
        Pin<Box<dyn Stream<Item = Result<ConsoleOutput, Status>> + Send + 'static>>;

    type GuestCallStream =
        Pin<Box<dyn Stream<Item = Result<GuestCallOutput, Status>> + Send + 'static>>;
}
/// Discover GPUs bound to vfio-pci by scanning /sys/bus/pci/devices.
// PCI class codes for display controllers
const PCI_CLASS_VGA: &str = "0x030000"; // VGA compatible controller
const PCI_CLASS_3D: &str = "0x030200"; // 3D controller

// PCI vendor IDs
const PCI_VENDOR_NVIDIA: &str = "0x10de";
const PCI_VENDOR_AMD: &str = "0x1002";
const PCI_VENDOR_INTEL: &str = "0x8086";

async fn discover_gpus() -> Vec<GpuInfo> {
    let mut gpus = Vec::new();

    let devices_dir = std::path::Path::new("/sys/bus/pci/devices");
    let entries = match tokio::fs::read_dir(devices_dir).await {
        Ok(e) => e,
        Err(_) => return gpus,
    };

    let mut entries = entries;
    while let Ok(Some(entry)) = entries.next_entry().await {
        let dev_path = entry.path();

        // Check PCI class — VGA (0x030000) or 3D controller (0x030200)
        let class_path = dev_path.join("class");
        let class_str = match tokio::fs::read_to_string(&class_path).await {
            Ok(s) => s.trim().to_string(),
            Err(_) => continue,
        };
        if class_str != PCI_CLASS_VGA && class_str != PCI_CLASS_3D {
            continue;
        }

        // Check device is bound to vfio-pci
        let driver_link = dev_path.join("driver");
        match tokio::fs::read_link(&driver_link).await {
            Ok(target) => {
                let driver_name = target.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if driver_name != "vfio-pci" {
                    continue;
                }
            }
            Err(_) => continue,
        }

        let pci_address = entry.file_name().to_string_lossy().to_string();

        // Read vendor ID
        let vendor_id = tokio::fs::read_to_string(dev_path.join("vendor"))
            .await
            .unwrap_or_default()
            .trim()
            .to_string();
        let vendor = match vendor_id.as_str() {
            PCI_VENDOR_NVIDIA => "nvidia".to_string(),
            PCI_VENDOR_AMD => "amd".to_string(),
            PCI_VENDOR_INTEL => "intel".to_string(),
            _ => vendor_id.clone(),
        };

        // Read device ID for model name
        let device_id = tokio::fs::read_to_string(dev_path.join("device"))
            .await
            .unwrap_or_default()
            .trim()
            .to_string();
        let model = format!("{}:{}", vendor_id, device_id);

        // Read IOMMU group
        let iommu_group = match tokio::fs::read_link(dev_path.join("iommu_group")).await {
            Ok(target) => target
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|s| s.parse::<i32>().ok())
                .unwrap_or(-1),
            Err(_) => -1,
        };

        // Estimate VRAM from BAR sizes in the resource file
        let vram_bytes = estimate_vram(&dev_path).await;

        // Read NUMA node affinity from sysfs (-1 if not available or unknown)
        let numa_node = tokio::fs::read_to_string(dev_path.join("numa_node"))
            .await
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
            .unwrap_or(-1);

        gpus.push(GpuInfo {
            pci_address,
            model,
            vendor,
            vram_bytes,
            iommu_group,
            numa_node,
        });
    }

    gpus
}

/// Discover NUMA topology by reading sysfs. `base_path` should be "/sys/devices/system/node"
/// in production; it is parameterised for unit testing with a mock directory.
pub(crate) async fn discover_numa_topology(base_path: &str) -> Vec<NumaNode> {
    let base = std::path::Path::new(base_path);
    let mut entries = match tokio::fs::read_dir(base).await {
        Ok(e) => e,
        Err(_) => return vec![],
    };

    let mut nodes = Vec::new();

    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();

        // Only process directories named "nodeN"
        let node_id: i32 = match name_str.strip_prefix("node") {
            Some(rest) => match rest.parse() {
                Ok(n) => n,
                Err(_) => continue,
            },
            None => continue,
        };

        let node_path = entry.path();

        // Read CPU list (e.g. "0-11" or "0-5,12-17")
        let cpu_list = tokio::fs::read_to_string(node_path.join("cpulist"))
            .await
            .unwrap_or_default()
            .trim()
            .to_string();

        let cpus = expand_cpu_list(&cpu_list);

        // Parse MemTotal from meminfo
        let memory_bytes = parse_node_meminfo(&node_path).await;

        // Parse distance list (space-separated integers)
        let distances = tokio::fs::read_to_string(node_path.join("distance"))
            .await
            .unwrap_or_default()
            .split_whitespace()
            .filter_map(|s| s.parse::<i32>().ok())
            .collect();

        nodes.push(NumaNode {
            id: node_id,
            cpus,
            memory_bytes: memory_bytes.unwrap_or(0),
            distances,
        });
    }

    nodes.sort_by_key(|n| n.id);
    nodes
}

/// Parse MemTotal from a NUMA node's meminfo file.
async fn parse_node_meminfo(node_path: &std::path::Path) -> Option<i64> {
    let content = tokio::fs::read_to_string(node_path.join("meminfo"))
        .await
        .ok()?;
    for line in content.lines() {
        // Format: "Node 0 MemTotal:       32505856 kB"
        if line.contains("MemTotal:") {
            let kb = line
                .split_whitespace()
                .rev()
                .nth(1)
                .and_then(|s| s.parse::<i64>().ok())?;
            return Some(kb * 1024);
        }
    }
    None
}

/// Estimate GPU VRAM by summing large BARs from the PCI resource file.
async fn estimate_vram(dev_path: &std::path::Path) -> i64 {
    let resource_content = match tokio::fs::read_to_string(dev_path.join("resource")).await {
        Ok(s) => s,
        Err(_) => return 0,
    };

    let mut max_bar: i64 = 0;
    for line in resource_content.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 3
            && let (Ok(start), Ok(end)) = (
                i64::from_str_radix(parts[0].trim_start_matches("0x"), 16),
                i64::from_str_radix(parts[1].trim_start_matches("0x"), 16),
            )
        {
            let size = end.saturating_sub(start) + 1;
            if size > max_bar {
                max_bar = size;
            }
        }
    }
    max_bar
}

/// Parse /proc/meminfo to get total and available memory in bytes.
async fn parse_meminfo() -> (i64, i64) {
    let content = match tokio::fs::read_to_string("/proc/meminfo").await {
        Ok(c) => c,
        Err(_) => return (0, 0),
    };
    let mut total: i64 = 0;
    let mut available: i64 = 0;
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total = parse_meminfo_kb(rest) * 1024;
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            available = parse_meminfo_kb(rest) * 1024;
        }
    }
    (total, available)
}

fn parse_meminfo_kb(s: &str) -> i64 {
    s.trim()
        .strip_suffix("kB")
        .unwrap_or(s)
        .trim()
        .parse::<i64>()
        .unwrap_or(0)
}

/// Parse 1-minute load average from /proc/loadavg.
async fn parse_loadavg() -> f64 {
    tokio::fs::read_to_string("/proc/loadavg")
        .await
        .ok()
        .and_then(|s| s.split_whitespace().next().and_then(|v| v.parse().ok()))
        .unwrap_or(0.0)
}

/// Get total and available disk bytes for a path via statvfs.
fn disk_usage(path: &std::path::Path) -> (i64, i64) {
    match nix::sys::statvfs::statvfs(path) {
        Ok(stat) => {
            let total = stat.blocks() as i64 * stat.fragment_size() as i64;
            let available = stat.blocks_available() as i64 * stat.fragment_size() as i64;
            (total, available)
        }
        Err(_) => (0, 0),
    }
}

/// Whether a hypervisor process of `manager` has `vm_id`, as far as it can tell.
async fn is_live(manager: &dyn VmmManager, vm_id: &str) -> bool {
    !matches!(
        manager.get_vm_info(vm_id).await,
        Err(VmmError::VmNotFound(_))
    )
}

/// The directory `dir`, a request's, of a suspended VM's copy.
#[allow(clippy::result_large_err)]
fn copy_dir(dir: &str) -> Result<PathBuf, Status> {
    crate::snapshot::snapshot_dir(dir)
        .map(Path::to_path_buf)
        .map_err(|why| Status::invalid_argument(format!("{dir}: {why}")))
}

/// A VM's persisted config.
#[allow(clippy::result_large_err)]
fn decode_config(config: &[u8]) -> Result<VmConfig, Status> {
    VmConfig::decode(config)
        .map_err(|e| Status::internal(format!("invalid persisted VM config: {e}")))
}

fn map_vmm_error(e: VmmError) -> Status {
    match e {
        VmmError::VmNotFound(id) => Status::not_found(format!("VM {} not found", id)),
        VmmError::VmAlreadyExists(id) => {
            Status::already_exists(format!("VM {} already exists", id))
        }
        VmmError::InvalidConfig(msg) => Status::invalid_argument(msg),
        VmmError::SpawnError(e) => Status::internal(format!("Failed to spawn VMM: {}", e)),
        VmmError::ProcessError(msg) => Status::internal(msg),
        VmmError::TapError(msg) => Status::internal(format!("TAP device error: {}", msg)),
        VmmError::MigrationError(msg) => Status::internal(format!("Migration error: {}", msg)),
        VmmError::StorageError(msg) => Status::internal(format!("Storage error: {}", msg)),
        VmmError::GuestAgentUnavailable(msg) => Status::failed_precondition(msg),
        VmmError::GuestAgentError(msg) => Status::unavailable(msg),
        VmmError::GuestAgentTimeout(secs) => {
            Status::deadline_exceeded(format!("the guest agent did not answer within {secs}s"))
        }
        VmmError::Unsupported(op) => Status::unimplemented(format!(
            "Operation not supported by this hypervisor: {}",
            op
        )),
    }
}

fn preflight_response(
    resolved_image_ref: impl Into<String>,
    architecture: impl Into<String>,
    checks: Vec<crate::image_preflight::PreflightCheckResult>,
) -> PreflightImageResponse {
    let bootable = checks.iter().all(|check| check.ok);
    PreflightImageResponse {
        bootable,
        resolved_image_ref: resolved_image_ref.into(),
        architecture: architecture.into(),
        checks: checks
            .into_iter()
            .map(|check| PreflightCheck {
                name: check.name,
                ok: check.ok,
                detail: check.detail,
            })
            .collect(),
    }
}

/// Pass a guest call's bytes between its caller and the guest agent, until
/// the agent closes the connection, no bytes pass either way for `idle`, or
/// the caller goes away. Bytes from the caller count, so that a long upload
/// keeps its call. The caller's end of its input is not the end of the call:
/// the agent's answer follows the request.
async fn tunnel(
    vm_id: String,
    mut input: impl Stream<Item = Result<GuestCallInput, Status>> + Unpin,
    agent: impl AsyncRead + AsyncWrite,
    idle: Duration,
    tx: tokio::sync::mpsc::Sender<Result<GuestCallOutput, Status>>,
) {
    let (mut from_agent, mut to_agent) = tokio::io::split(agent);
    let (passed, mut passing) = tokio::sync::watch::channel(());
    // Each direction on its own: a server in the guest that waits for its
    // answer to be read reads no more of what the caller sends.
    let to_caller = async {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let quiet = async {
                while let Ok(Ok(())) = tokio::time::timeout(idle, passing.changed()).await {}
            };
            let read = tokio::select! {
                read = from_agent.read(&mut buf) => read.map_err(|e| {
                    Status::unavailable(format!("reading from the guest agent of VM {vm_id}: {e}"))
                })?,
                () = quiet => return Err(Status::deadline_exceeded(format!(
                    "no bytes passed between the guest agent of VM {vm_id} and its caller for {}s",
                    idle.as_secs()
                ))),
            };
            let output = GuestCallOutput {
                data: buf[..read].to_vec(),
            };
            // A failed send: the caller went away.
            if read == 0 || tx.send(Ok(output)).await.is_err() {
                return Ok(());
            }
        }
    };
    let from_caller = async {
        while let Some(message) = input.next().await {
            let Ok(message) = message else {
                return Ok(());
            };
            let Some(guest_call_input::Input::Data(data)) = message.input else {
                return Err(Status::invalid_argument("a guest call opens once"));
            };
            to_agent.write_all(&data).await.map_err(|e| {
                Status::unavailable(format!("writing to the guest agent of VM {vm_id}: {e}"))
            })?;
            passed.send_replace(());
        }
        // That is all the caller sends; the answer is still to come.
        std::future::pending().await
    };
    let ended = tokio::select! {
        ended = to_caller => ended,
        ended = from_caller => ended,
        // The caller went away while the agent was quiet.
        () = tx.closed() => Ok(()),
    };
    if let Err(status) = ended {
        let _ = tx.send(Err(status)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use tokio::net::UnixStream;
    use tokio::sync::mpsc;
    use tokio_stream::wrappers::ReceiverStream;

    fn data(bytes: &[u8]) -> GuestCallInput {
        GuestCallInput {
            input: Some(guest_call_input::Input::Data(bytes.to_vec())),
        }
    }

    #[tokio::test]
    async fn a_guest_call_carries_the_answer_after_the_request_ends() {
        let (agent, mut guest) = UnixStream::pair().unwrap();
        let (caller, input) = mpsc::channel(4);
        let (tx, mut rx) = mpsc::channel(8);
        let call = tokio::spawn(tunnel(
            "vm".into(),
            ReceiverStream::new(input),
            agent,
            Duration::from_secs(5),
            tx,
        ));

        caller.send(Ok(data(b"{\"op\":"))).await.unwrap();
        caller.send(Ok(data(b"\"list\"}\n"))).await.unwrap();
        // The caller has sent all it will, well before the agent answers.
        drop(caller);
        let mut request = [0u8; 14];
        guest.read_exact(&mut request).await.unwrap();
        assert_eq!(&request, b"{\"op\":\"list\"}\n");
        tokio::time::sleep(Duration::from_millis(50)).await;
        guest.write_all(b"the answer").await.unwrap();
        drop(guest);

        let mut answer = Vec::new();
        while let Some(output) = rx.recv().await {
            answer.extend(output.unwrap().data);
        }
        assert_eq!(answer, b"the answer");
        call.await.unwrap();
    }

    #[tokio::test]
    async fn a_guest_call_stays_open_while_its_caller_sends() {
        let (agent, mut guest) = UnixStream::pair().unwrap();
        let (caller, input) = mpsc::channel(4);
        let (tx, mut rx) = mpsc::channel(8);
        let call = tokio::spawn(tunnel(
            "vm".into(),
            ReceiverStream::new(input),
            agent,
            Duration::from_millis(200),
            tx,
        ));

        // An upload that lasts three times the idle time, while the agent
        // only reads.
        for _ in 0..6 {
            caller.send(Ok(data(b"chunk"))).await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        drop(caller);
        let mut upload = [0u8; 30];
        guest.read_exact(&mut upload).await.unwrap();
        guest.write_all(b"stored").await.unwrap();
        drop(guest);

        let mut answer = Vec::new();
        while let Some(output) = rx.recv().await {
            answer.extend(output.unwrap().data);
        }
        assert_eq!(answer, b"stored");
        call.await.unwrap();
    }

    /// The guest echoes what it is sent, and so reads on only as its answer is
    /// taken.
    #[tokio::test]
    async fn a_guest_call_passes_bytes_both_ways_at_once() {
        const CHUNKS: usize = 64;
        let (agent, guest) = UnixStream::pair().unwrap();
        let (caller, input) = mpsc::channel(4);
        let (tx, mut rx) = mpsc::channel(8);
        let call = tokio::spawn(tunnel(
            "vm".into(),
            ReceiverStream::new(input),
            agent,
            Duration::from_secs(2),
            tx,
        ));
        let echo = tokio::spawn(async move {
            let (mut from, mut to) = guest.into_split();
            tokio::io::copy(&mut from, &mut to).await
        });
        let sending = tokio::spawn(async move {
            // More at once than the socket holds.
            let chunk = vec![7u8; 1024 * 1024];
            for _ in 0..CHUNKS {
                caller.send(Ok(data(&chunk))).await.unwrap();
            }
        });

        let mut echoed = 0;
        while echoed < CHUNKS * 1024 * 1024 {
            echoed += rx.recv().await.unwrap().unwrap().data.len();
        }
        sending.await.unwrap();
        drop(rx);
        call.await.unwrap();
        echo.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_guest_call_ends_when_its_caller_goes_away() {
        let (agent, mut guest) = UnixStream::pair().unwrap();
        let (caller, input) = mpsc::channel(1);
        let (tx, rx) = mpsc::channel(8);
        let call = tokio::spawn(tunnel(
            "vm".into(),
            ReceiverStream::new(input),
            agent,
            Duration::from_secs(30),
            tx,
        ));
        drop(caller);
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(rx);

        tokio::time::timeout(Duration::from_secs(2), call)
            .await
            .expect("the call outlived its caller")
            .unwrap();
        // The agent sees its connection close.
        assert_eq!(guest.read(&mut [0u8; 1]).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn a_guest_call_ends_when_the_agent_stops_reading() {
        let (agent, _guest) = UnixStream::pair().unwrap();
        let (caller, input) = mpsc::channel(64);
        let (tx, mut rx) = mpsc::channel(8);
        let call = tokio::spawn(tunnel(
            "vm".into(),
            ReceiverStream::new(input),
            agent,
            Duration::from_millis(200),
            tx,
        ));
        // Far more than the socket holds, which the agent never reads.
        let chunk = vec![0u8; 64 * 1024];
        for _ in 0..64 {
            if caller.send(Ok(data(&chunk))).await.is_err() {
                break;
            }
        }

        let status = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("the call outlived its idle time")
            .unwrap()
            .unwrap_err();
        assert_eq!(status.code(), tonic::Code::DeadlineExceeded);
        call.await.unwrap();
    }

    #[tokio::test]
    async fn a_guest_call_ends_when_the_agent_goes_quiet() {
        let (agent, _guest) = UnixStream::pair().unwrap();
        let (_caller, input) = mpsc::channel(1);
        let (tx, mut rx) = mpsc::channel(8);
        tunnel(
            "vm".into(),
            ReceiverStream::new(input),
            agent,
            Duration::from_millis(200),
            tx,
        )
        .await;

        let status = rx.recv().await.unwrap().unwrap_err();
        assert_eq!(status.code(), tonic::Code::DeadlineExceeded);
        assert!(rx.recv().await.is_none());
    }

    #[test]
    fn parse_version_output_takes_first_non_empty_line() {
        let firecracker = "Firecracker v1.11.0\n\n2026-10-03T09:37:21.432830422 [anonymous-instance:main] Firecracker exiting successfully. exit_code=0\n";
        assert_eq!(
            parse_version_output(firecracker).as_deref(),
            Some("Firecracker v1.11.0")
        );
        assert_eq!(
            parse_version_output("cloud-hypervisor v51.1\n").as_deref(),
            Some("cloud-hypervisor v51.1")
        );
        assert_eq!(parse_version_output("\n  \n"), None);
    }

    fn make_numa_dir(dir: &TempDir, node_id: u32, cpulist: &str, mem_kb: u64, distances: &str) {
        let node_dir = dir.path().join(format!("node{}", node_id));
        std::fs::create_dir(&node_dir).unwrap();
        std::fs::write(node_dir.join("cpulist"), cpulist).unwrap();
        let meminfo = format!("Node {} MemTotal:       {} kB\n", node_id, mem_kb);
        std::fs::write(node_dir.join("meminfo"), meminfo).unwrap();
        std::fs::write(node_dir.join("distance"), distances).unwrap();
    }

    #[tokio::test]
    async fn discover_numa_topology_single_node() {
        let dir = TempDir::new().unwrap();
        make_numa_dir(&dir, 0, "0-11", 32505856, "10");

        let nodes = discover_numa_topology(dir.path().to_str().unwrap()).await;

        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].id, 0);
        assert_eq!(nodes[0].cpus, (0..=11).collect::<Vec<_>>());
        assert_eq!(nodes[0].memory_bytes, 32505856 * 1024);
        assert_eq!(nodes[0].distances, vec![10]);
    }

    #[tokio::test]
    async fn discover_numa_topology_two_nodes() {
        let dir = TempDir::new().unwrap();
        make_numa_dir(&dir, 0, "0-5", 16384000, "10 20");
        make_numa_dir(&dir, 1, "6-11", 16384000, "20 10");
        // Add a non-node directory that should be ignored
        std::fs::create_dir(dir.path().join("huge")).unwrap();

        let nodes = discover_numa_topology(dir.path().to_str().unwrap()).await;

        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0].id, 0);
        assert_eq!(nodes[0].cpus, (0..=5).collect::<Vec<_>>());
        assert_eq!(nodes[1].id, 1);
        assert_eq!(nodes[1].cpus, (6..=11).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn discover_numa_topology_empty_dir() {
        let dir = TempDir::new().unwrap();
        let nodes = discover_numa_topology(dir.path().to_str().unwrap()).await;
        assert!(nodes.is_empty());
    }

    #[tokio::test]
    async fn discover_numa_topology_missing_dir() {
        let nodes = discover_numa_topology("/nonexistent/path").await;
        assert!(nodes.is_empty());
    }
}
