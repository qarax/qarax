// gRPC client for communicating with qarax-node

use futures::StreamExt;
use futures::future::{BoxFuture, FutureExt, Shared, TryFutureExt};
use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::task::{Context as TaskContext, Poll};

use anyhow::{Context, Result};
use http::Uri;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::{Duration, sleep};
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint, Identity};
use tracing::{debug, instrument, warn};
use uuid::Uuid;

use crate::model::network_interfaces::{NetworkInterface, RateLimiterConfig, TokenBucket};
use crate::model::vms::{
    CpuTopology, MigrationMemoryMode, MigrationOptions, MigrationTimeoutAction,
};

/// How long to wait for a connection to a qarax-node, its TCP and TLS
/// handshakes. Without a limit, a host whose address drops packets holds the
/// request for the kernel's full SYN retry budget, about two minutes, and a
/// node that takes the connection but never answers (hung), for good.
const NODE_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// How often a connection to a node that has sent nothing for that long is
/// pinged, and how long the node has to answer before the connection is taken
/// for dead and closed. Together, about [`NODE_CONNECT_TIMEOUT`]: a call to a
/// host that went away without closing the connection (powered off, its
/// network gone) fails within that, as one that has to connect anew does.
const NODE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(2);
const NODE_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(3);

/// The connection to each node, by address, which every [`NodeClient`]
/// shares: a connection of its own would cost each call a TCP and TLS
/// handshake. Made by the first call to the node, and again by the first after
/// it closes (the node restarted, or keepalive found it gone) or fails to be
/// made. Calls that come while it is being made wait for it, and have its
/// outcome all at once.
static NODE_CHANNELS: LazyLock<Mutex<HashMap<String, NodeConnection>>> =
    LazyLock::new(Default::default);

/// A connection to a node, made or being made.
type NodeConnection = Shared<BoxFuture<'static, Result<NodeChannel, Arc<anyhow::Error>>>>;

/// A channel to a node, and whether its connection has closed. A closed one
/// is replaced rather than left to reconnect: tonic reconnects for one call at
/// a time, so calls to a node that is gone would each wait out the connect
/// timeouts of the calls before them.
#[derive(Clone)]
struct NodeChannel {
    channel: Channel,
    closed: Arc<AtomicBool>,
}

/// The TCP connection under a [`NodeChannel`], which marks it closed when
/// the connection ends.
struct NodeStream {
    stream: TcpStream,
    closed: Arc<AtomicBool>,
}

impl Drop for NodeStream {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Relaxed);
    }
}

impl AsyncRead for NodeStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for NodeStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

fn hypervisor_type(hypervisor: &crate::model::vms::Hypervisor) -> HypervisorType {
    match hypervisor {
        crate::model::vms::Hypervisor::Firecracker => HypervisorType::Firecracker,
        crate::model::vms::Hypervisor::CloudHv => HypervisorType::CloudHv,
    }
}

/// What a node's refusal means to the caller: what the node can't do for what
/// the request asks (a fork it can't make, a snapshot of a VM with a disk it
/// can't capture) is the request's to fix (422); anything else is the node's
/// failure.
fn refusal_error(status: tonic::Status, context: &'static str) -> anyhow::Error {
    match status.code() {
        tonic::Code::NotFound
        | tonic::Code::InvalidArgument
        | tonic::Code::FailedPrecondition
        | tonic::Code::Unimplemented => {
            crate::errors::Error::UnprocessableEntity(status.message().to_string()).into()
        }
        _ => anyhow::Error::new(NodeError(status)).context(context),
    }
}

/// An error a node answered with, which reads as the node's message. tonic's
/// own `Display` of a `Status` adds its code, details and metadata and quotes
/// the message, escaping its line breaks, so a node's multi-line error (an
/// `nft` failure, say) reached job errors and logs as one unreadable line.
/// No `source()`: anyhow would print the `Status` that way again as a cause.
#[derive(Debug)]
struct NodeError(tonic::Status);

impl std::fmt::Display for NodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0.message() {
            // A peer may send a status without a message; its code still says something.
            "" => write!(f, "{}", self.0.code()),
            message => f.write_str(message),
        }
    }
}

impl std::error::Error for NodeError {}

/// The TLS every [`NodeClient`] connects with, set by [`init_node_tls`].
static NODE_TLS: OnceLock<ClientTlsConfig> = OnceLock::new();

/// The control plane's TLS identity towards the nodes, whose gRPC API only
/// serves clients with a certificate from their CA.
pub struct NodeTls(ClientTlsConfig);

impl NodeTls {
    /// Reads `ca-cert.pem` (the CA that issued the nodes' certificates),
    /// `client-cert.pem` and `client-key.pem` from `dir`, as
    /// scripts/gen-node-tls.sh writes them. Fails if one is missing or invalid.
    pub fn load(dir: &Path) -> Result<Self> {
        // tonic builds its rustls configs from the process-wide crypto
        // provider, and the dependency tree enables both of rustls' providers,
        // so rustls can't pick one itself. Err only means one is installed
        // already.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let read = |name: &str| {
            let path = dir.join(name);
            std::fs::read(&path).with_context(|| format!("failed to read {}", path.display()))
        };
        let config = ClientTlsConfig::new()
            .ca_certificate(Certificate::from_pem(read("ca-cert.pem")?))
            .identity(Identity::from_pem(
                read("client-cert.pem")?,
                read("client-key.pem")?,
            ));
        // Parses the files, which tonic otherwise leaves until the first connect.
        Endpoint::from_static("https://qarax-node")
            .tls_config(config.clone())
            .with_context(|| format!("invalid node TLS files in {}", dir.display()))?;
        Ok(Self(config))
    }
}

/// Makes every [`NodeClient`] connect with `tls`. Like
/// [`crate::model::events::init_event_bus`], the first call wins: tests start
/// several apps in one process, all with the same identity.
pub fn init_node_tls(tls: NodeTls) {
    let _ = NODE_TLS.set(tls.0);
}

// Include the generated proto code
#[allow(clippy::result_large_err)]
pub mod node {
    tonic::include_proto!("node");

    /// What keeps the values and the CA's key out of the logs.
    impl std::fmt::Debug for VmSecrets {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("VmSecrets(..)")
        }
    }
}

// --- Trace context propagation for gRPC calls ---

#[cfg(feature = "otel")]
mod trace_propagation {
    use tonic::metadata::{MetadataKey, MetadataMap};

    /// Injects OpenTelemetry context into tonic metadata (W3C traceparent/tracestate).
    pub struct MetadataInjector<'a>(pub &'a mut MetadataMap);

    impl opentelemetry::propagation::Injector for MetadataInjector<'_> {
        fn set(&mut self, key: &str, value: String) {
            if let Ok(key) = MetadataKey::from_bytes(key.as_bytes())
                && let Ok(val) = value.parse()
            {
                self.0.insert(key, val);
            }
        }
    }

    /// Tonic interceptor that injects the current span's trace context into
    /// outgoing gRPC request metadata.
    #[allow(clippy::result_large_err)]
    pub fn inject_trace_context(
        mut request: tonic::Request<()>,
    ) -> std::result::Result<tonic::Request<()>, tonic::Status> {
        use tracing_opentelemetry::OpenTelemetrySpanExt;

        let context = tracing::Span::current().context();
        opentelemetry::global::get_text_map_propagator(|propagator| {
            propagator.inject_context(&context, &mut MetadataInjector(request.metadata_mut()));
        });
        Ok(request)
    }
}

/// Type alias for the VM service client — intercepted when otel is enabled.
#[cfg(feature = "otel")]
type VmClient = node::vm_service_client::VmServiceClient<
    tonic::service::interceptor::InterceptedService<
        tonic::transport::Channel,
        fn(tonic::Request<()>) -> std::result::Result<tonic::Request<()>, tonic::Status>,
    >,
>;

#[cfg(not(feature = "otel"))]
type VmClient = node::vm_service_client::VmServiceClient<tonic::transport::Channel>;

/// Type alias for the file transfer service client.
#[cfg(feature = "otel")]
type FileTransferClient = node::file_transfer_service_client::FileTransferServiceClient<
    tonic::service::interceptor::InterceptedService<
        tonic::transport::Channel,
        fn(tonic::Request<()>) -> std::result::Result<tonic::Request<()>, tonic::Status>,
    >,
>;

#[cfg(not(feature = "otel"))]
type FileTransferClient =
    node::file_transfer_service_client::FileTransferServiceClient<tonic::transport::Channel>;

/// Type alias for the snapshot copy service client.
#[cfg(feature = "otel")]
type SnapshotCopyClient = node::snapshot_copy_service_client::SnapshotCopyServiceClient<
    tonic::service::interceptor::InterceptedService<
        tonic::transport::Channel,
        fn(tonic::Request<()>) -> std::result::Result<tonic::Request<()>, tonic::Status>,
    >,
>;

#[cfg(not(feature = "otel"))]
type SnapshotCopyClient =
    node::snapshot_copy_service_client::SnapshotCopyServiceClient<tonic::transport::Channel>;

use node::{
    AddDiskDeviceRequest, AddNetworkDeviceRequest, AttachNetworkRequest, AttachStoragePoolRequest,
    BlankDiskSource, CloudInitConfig, ConsoleConfig, ConsoleInput, ConsoleLogResponse,
    CopyFileRequest, CpusConfig, CreateDiskRequest, DeleteSnapshotRequest, DetachNetworkRequest,
    DetachStoragePoolRequest, DiskConfig, DownloadFileRequest, Fork, ForkSnapshotRequest,
    ForkVmRequest, GuestCallInput, GuestCallOpen, GuestCallOutput, HypervisorType, ImageBoot,
    ImportErofsImageRequest, ImportErofsImageResponse, MemoryConfig, NetConfig, NodeInfo,
    NumaPlacement, PayloadConfig, PreflightImageRequest, PreflightImageResponse,
    ReceiveMigrationRequest, RemoveDeviceRequest, ResizeDiskRequest, ResizeVmRequest,
    RestoreVmRequest, SendMigrationRequest, SnapshotVmRequest, StoragePoolKind,
    SyncNetworkIsolationRequest, SyncVmPolicyRequest, SyncVpcOverlaysRequest, TransferResponse,
    UrlDiskSource, VfioDeviceConfig, VmConfig, VmCounters, VmId, VmNetworkPolicy, VmState,
    VpcOverlayConfig, VsockConfig, WaitForGuestAgentRequest, WakeVmRequest,
    file_transfer_service_client::FileTransferServiceClient, guest_call_input,
    vm_service_client::VmServiceClient,
};

/// Client for communicating with qarax-node via gRPC, over the connection to
/// the node that all its clients share ([`NODE_CHANNELS`]).
pub struct NodeClient {
    address: String,
}

/// Parameters for creating a VM on the node
#[derive(Debug)]
pub struct CreateVmRequest {
    pub vm_id: Uuid,
    pub boot_vcpus: i32,
    pub max_vcpus: i32,
    pub cpu_topology: Option<CpuTopology>,
    pub kvm_hyperv: bool,
    pub memory_size: i64,
    /// Let the host merge the VM's identical memory pages (KSM)
    pub memory_mergeable: bool,
    /// Huge page size in bytes; the host's default when None
    pub memory_hugepage_size: Option<i64>,
    pub memory_prefault: bool,
    pub memory_thp: bool,
    pub networks: Vec<NetConfig>,
    pub kernel: Option<String>,
    pub firmware: Option<String>,
    pub initramfs: Option<String>,
    pub cmdline: Option<String>,
    /// Whether to enable shared memory (required for vhost-user-fs)
    pub memory_shared: bool,
    /// Maximum hotplug memory in bytes (enables memory hotplug when > 0)
    pub memory_hotplug_size: Option<i64>,
    /// Whether to use hugepages for VM memory
    pub memory_hugepages: bool,
    /// Disk configurations resolved from vm_disks + storage objects
    pub disks: Vec<DiskConfig>,
    /// Cloud-init user-data (raw YAML)
    pub cloud_init_user_data: Option<String>,
    /// Cloud-init meta-data (raw YAML); auto-generated if None
    pub cloud_init_meta_data: Option<String>,
    /// Cloud-init network-config (optional raw YAML)
    pub cloud_init_network_config: Option<String>,
    /// VFIO device configs for GPU passthrough
    pub devices: Vec<VfioDeviceConfig>,
    /// Optional virtio-vsock device for guest agent communication
    pub vsock: Option<VsockConfig>,
    /// NUMA placement (optional; computed at start time for GPU-local or explicit pinning)
    pub numa_placement: Option<NumaPlacement>,
    /// Hypervisor backend to use
    pub hypervisor: crate::model::vms::Hypervisor,
    /// Limits shared by several disks, which name one as their
    /// `rate_limit_group`
    pub rate_limit_groups: Vec<node::RateLimitGroupConfig>,
    /// The OCI image the node boots from its EROFS image, if the VM boots one
    /// that way
    pub image: Option<ImageBoot>,
}

/// What a node is asked to run. Starting a VM and receiving a migrating one
/// both go through here.
impl From<CreateVmRequest> for VmConfig {
    fn from(req: CreateVmRequest) -> Self {
        let CreateVmRequest {
            vm_id,
            boot_vcpus,
            max_vcpus,
            cpu_topology,
            kvm_hyperv,
            memory_size,
            memory_mergeable,
            memory_hugepage_size,
            memory_prefault,
            memory_thp,
            networks,
            kernel,
            firmware,
            initramfs,
            cmdline,
            memory_shared,
            memory_hotplug_size,
            memory_hugepages,
            disks,
            cloud_init_user_data,
            cloud_init_meta_data,
            cloud_init_network_config,
            devices,
            vsock,
            numa_placement,
            hypervisor,
            rate_limit_groups,
            image,
        } = req;
        let (serial, console) = guest_consoles(cmdline.as_deref());

        VmConfig {
            vm_id: vm_id.to_string(),
            hypervisor: hypervisor_type(&hypervisor) as i32,
            cpus: Some(CpusConfig {
                boot_vcpus,
                max_vcpus,
                topology: cpu_topology.map(|topology| node::CpuTopology {
                    threads_per_core: Some(topology.threads_per_core.into()),
                    cores_per_die: Some(topology.cores_per_die.into()),
                    dies_per_package: Some(topology.dies_per_package.into()),
                    packages: Some(topology.packages.into()),
                }),
                kvm_hyperv: Some(kvm_hyperv),
                max_phys_bits: None,
            }),
            memory: Some(MemoryConfig {
                size: memory_size,
                hotplug_size: memory_hotplug_size,
                mergeable: Some(memory_mergeable),
                shared: if memory_shared { Some(true) } else { None },
                hugepages: if memory_hugepages { Some(true) } else { None },
                hugepage_size: memory_hugepage_size,
                prefault: Some(memory_prefault),
                thp: Some(memory_thp),
            }),
            payload: Some(PayloadConfig {
                kernel: kernel.filter(|s| !s.is_empty()),
                cmdline: cmdline.filter(|s| !s.is_empty()),
                initramfs: initramfs.filter(|s| !s.trim().is_empty()),
                firmware: firmware.filter(|s| !s.is_empty()),
            }),
            disks,
            networks,
            rng: None,
            serial,
            console,
            rate_limit_groups,
            cloud_init: cloud_init_user_data.map(|user_data| CloudInitConfig {
                user_data,
                meta_data: cloud_init_meta_data.unwrap_or_default(),
                network_config: cloud_init_network_config.unwrap_or_default(),
            }),
            devices,
            vsock,
            numa_placement,
            // The node adds the device of `image`.
            pmem: vec![],
            image,
        }
    }
}

/// The guest's console, a PTY, which `AttachConsole` reads: the virtio
/// console when the kernel puts its console there alone (`console=hvc0`),
/// otherwise the serial port. With the serial port off the kernel's log costs
/// nothing to write, where the emulated UART takes one exit per byte.
/// Firecracker has no virtio console: its node puts the serial port on the
/// VMM's log whatever this says.
fn guest_consoles(cmdline: Option<&str>) -> (Option<ConsoleConfig>, Option<ConsoleConfig>) {
    let consoles: Vec<&str> = cmdline
        .unwrap_or_default()
        .split_whitespace()
        .filter_map(|param| param.strip_prefix("console="))
        .collect();
    let virtio_only = !consoles.is_empty() && consoles.iter().all(|c| c.starts_with("hvc"));
    if virtio_only {
        (
            Some(console_mode(node::ConsoleMode::Off)),
            Some(pty_console()),
        )
    } else {
        (Some(pty_console()), None)
    }
}

fn pty_console() -> ConsoleConfig {
    console_mode(node::ConsoleMode::Pty)
}

fn console_mode(mode: node::ConsoleMode) -> ConsoleConfig {
    ConsoleConfig {
        mode: mode as i32,
        file: None,
        socket: None,
        iommu: None,
    }
}

/// A node's refusal to stop or delete a VM. Only a VM the node doesn't have
/// is `Error::NotFound`: a node that fails says nothing about whether the VM
/// still runs.
fn stop_or_delete_error(status: tonic::Status, context: &'static str) -> anyhow::Error {
    match status.code() {
        tonic::Code::NotFound => crate::errors::Error::NotFound.into(),
        _ => anyhow::Error::new(NodeError(status)).context(context),
    }
}

/// Whether `error`, a [`NodeClient`] call's, says that the node doesn't have
/// the VM.
pub fn is_not_found(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<crate::errors::Error>(),
        Some(crate::errors::Error::NotFound)
    )
}

impl From<&RateLimiterConfig> for node::RateLimiterConfig {
    fn from(limiter: &RateLimiterConfig) -> Self {
        node::RateLimiterConfig {
            bandwidth: limiter.bandwidth.as_ref().map(Into::into),
            ops: limiter.ops.as_ref().map(Into::into),
        }
    }
}

impl From<&TokenBucket> for node::TokenBucket {
    fn from(bucket: &TokenBucket) -> Self {
        node::TokenBucket {
            size: bucket.size,
            refill_time: bucket.refill_time,
            one_time_burst: bucket.one_time_burst,
        }
    }
}

/// Convert DB network interfaces to proto NetConfig for the node.
pub fn net_configs_from_db(networks: &[NetworkInterface]) -> Vec<NetConfig> {
    fn normalize_ip(value: &Option<String>) -> Option<String> {
        value
            .as_deref()
            .map(|v| v.split('/').next().unwrap_or(v).to_string())
    }
    fn normalize_num_queues(value: i32) -> Option<i32> {
        if value <= 1 { None } else { Some(value) }
    }

    networks
        .iter()
        .map(|n| NetConfig {
            id: n.device_id.clone(),
            tap: n.tap_name.clone(),
            ip: normalize_ip(&n.ip_address),
            mask: None,
            mac: n.mac_address.clone(),
            host_mac: n.host_mac.clone(),
            mtu: Some(n.mtu),
            vhost_user: if n.vhost_user { Some(true) } else { None },
            vhost_socket: n.vhost_socket.clone(),
            vhost_mode: n.vhost_mode.as_deref().map(|m| match m {
                "server" => node::VhostMode::Server as i32,
                _ => node::VhostMode::Client as i32,
            }),
            num_queues: normalize_num_queues(n.num_queues),
            queue_size: Some(n.queue_size),
            rate_limiter: n.rate_limiter.as_ref().map(Into::into),
            offload_tso: Some(n.offload_tso),
            offload_ufo: Some(n.offload_ufo),
            offload_csum: Some(n.offload_csum),
            pci_segment: if n.pci_segment != 0 {
                Some(n.pci_segment)
            } else {
                None
            },
            iommu: Some(n.iommu),
            bridge: None, // populated later from host_networks lookup
        })
        .collect()
}

impl NodeClient {
    /// Create a new client for the specified qarax-node address. It connects
    /// with the TLS identity [`init_node_tls`] set; the node's certificate
    /// must be valid for `host`.
    pub fn new(host: &str, port: u16) -> Self {
        Self {
            address: format!("https://{}:{}", host, port),
        }
    }

    fn endpoint(&self) -> Result<Endpoint> {
        let tls = NODE_TLS.get().context("node TLS is not configured")?;
        Ok(Endpoint::from_shared(self.address.clone())
            .context("invalid qarax-node address")?
            .tls_config(tls.clone())
            .context("invalid node TLS configuration")?
            .connect_timeout(NODE_CONNECT_TIMEOUT)
            .http2_keep_alive_interval(NODE_KEEPALIVE_INTERVAL)
            .keep_alive_timeout(NODE_KEEPALIVE_TIMEOUT)
            .keep_alive_while_idle(true))
    }

    /// The connection to the node: the one open or being made, or else a new
    /// one.
    async fn channel(&self) -> Result<Channel> {
        let connection = {
            let mut nodes = NODE_CHANNELS
                .lock()
                .expect("the node connections' lock is never poisoned");
            match nodes.get(&self.address) {
                Some(connection)
                    if connection.peek().is_none_or(|made| {
                        made.as_ref()
                            .is_ok_and(|node| !node.closed.load(Ordering::Relaxed))
                    }) =>
                {
                    connection.clone()
                }
                _ => {
                    let connection = self.connect();
                    nodes.insert(self.address.clone(), connection.clone());
                    connection
                }
            }
        };
        match connection.await {
            Ok(node) => Ok(node.channel),
            // Every call that waited has the one error, which anyhow can't clone.
            Err(error) => Err(anyhow::anyhow!("{error:#}")),
        }
    }

    /// Connects to the node, for [`Self::channel`] to share.
    fn connect(&self) -> NodeConnection {
        let endpoint = self.endpoint();
        async move {
            let closed = Arc::new(AtomicBool::new(false));
            let connector = {
                let closed = closed.clone();
                tower::service_fn(move |uri: Uri| {
                    let closed = closed.clone();
                    async move {
                        let address = uri.authority().expect("a node address has a host and port");
                        let stream = TcpStream::connect(address.as_str()).await?;
                        stream.set_nodelay(true)?;
                        Ok::<_, io::Error>(TokioIo::new(NodeStream { stream, closed }))
                    }
                })
            };
            let channel = endpoint?
                .connect_with_connector(connector)
                .await
                .context("Failed to connect to qarax-node")?;
            Ok::<_, anyhow::Error>(NodeChannel { channel, closed })
        }
        .map_err(Arc::new)
        .boxed()
        .shared()
    }

    async fn connect_vm_service(&self) -> Result<VmClient> {
        let channel = self.channel().await?;

        #[cfg(feature = "otel")]
        {
            Ok(VmServiceClient::with_interceptor(
                channel,
                trace_propagation::inject_trace_context as fn(_) -> _,
            ))
        }
        #[cfg(not(feature = "otel"))]
        {
            Ok(VmServiceClient::new(channel))
        }
    }

    async fn connect_file_transfer_service(&self) -> Result<FileTransferClient> {
        let channel = self.channel().await?;

        #[cfg(feature = "otel")]
        {
            Ok(FileTransferServiceClient::with_interceptor(
                channel,
                trace_propagation::inject_trace_context as fn(_) -> _,
            ))
        }
        #[cfg(not(feature = "otel"))]
        {
            Ok(FileTransferServiceClient::new(channel))
        }
    }

    async fn connect_snapshot_copy_service(&self) -> Result<SnapshotCopyClient> {
        let channel = self.channel().await?;

        #[cfg(feature = "otel")]
        {
            Ok(
                node::snapshot_copy_service_client::SnapshotCopyServiceClient::with_interceptor(
                    channel,
                    trace_propagation::inject_trace_context as fn(_) -> _,
                ),
            )
        }
        #[cfg(not(feature = "otel"))]
        {
            Ok(node::snapshot_copy_service_client::SnapshotCopyServiceClient::new(channel))
        }
    }

    async fn connect_vm_service_with_retry(
        &self,
        attempts: usize,
        delay: Duration,
    ) -> Result<VmClient> {
        let mut last_error = None;

        for attempt in 1..=attempts {
            match self.connect_vm_service().await {
                Ok(client) => return Ok(client),
                Err(error) => {
                    let is_refused = error
                        .chain()
                        .any(|cause| cause.to_string().contains("Connection refused"));
                    if !is_refused || attempt == attempts {
                        return Err(error);
                    }

                    warn!(
                        address = %self.address,
                        attempt,
                        attempts,
                        error = %error,
                        "qarax-node connection refused, retrying"
                    );
                    last_error = Some(error);
                    sleep(delay).await;
                }
            }
        }

        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("Failed to connect to qarax-node")))
    }

    /// Create a VM on the qarax-node
    #[instrument(skip(self))]
    pub async fn create_vm(&self, req: CreateVmRequest) -> Result<()> {
        let vm_id = req.vm_id;
        debug!("Creating VM {} on node {}", vm_id, self.address);

        let mut client = self.connect_vm_service().await?;

        client
            .create_vm(VmConfig::from(req))
            .await
            .map_err(NodeError)
            .context("Failed to create VM on qarax-node")?;

        debug!("VM {} created successfully", vm_id);
        Ok(())
    }

    /// Start a VM on the qarax-node
    #[instrument(skip(self))]
    pub async fn start_vm(&self, vm_id: Uuid) -> Result<()> {
        debug!("Starting VM {} on node {}", vm_id, self.address);

        let mut client = self
            .connect_vm_service_with_retry(8, Duration::from_secs(1))
            .await?;

        client
            .start_vm(VmId {
                id: vm_id.to_string(),
            })
            .await
            .map_err(NodeError)
            .context("Failed to start VM on qarax-node")?;

        debug!("VM {} started successfully", vm_id);
        Ok(())
    }

    /// Stop a VM on the qarax-node. `Error::NotFound` when the node doesn't
    /// have the VM, which callers take as already stopped.
    #[instrument(skip(self))]
    pub async fn stop_vm(&self, vm_id: Uuid) -> Result<()> {
        debug!("Stopping VM {} on node {}", vm_id, self.address);

        let mut client = self.connect_vm_service().await?;

        client
            .stop_vm(VmId {
                id: vm_id.to_string(),
            })
            .await
            .map_err(|s| stop_or_delete_error(s, "Failed to stop VM on qarax-node"))?;

        debug!("VM {} stopped successfully", vm_id);
        Ok(())
    }

    /// Force stop (hard power-off) a VM on the qarax-node. `Error::NotFound`
    /// as for [`Self::stop_vm`].
    #[instrument(skip(self))]
    pub async fn force_stop_vm(&self, vm_id: Uuid) -> Result<()> {
        debug!("Force stopping VM {} on node {}", vm_id, self.address);

        let mut client = self.connect_vm_service().await?;

        client
            .force_stop_vm(VmId {
                id: vm_id.to_string(),
            })
            .await
            .map_err(|s| stop_or_delete_error(s, "Failed to force stop VM on qarax-node"))?;

        debug!("VM {} force stopped successfully", vm_id);
        Ok(())
    }

    /// Pause a VM on the qarax-node
    #[instrument(skip(self))]
    pub async fn pause_vm(&self, vm_id: Uuid) -> Result<()> {
        debug!("Pausing VM {} on node {}", vm_id, self.address);

        let mut client = self.connect_vm_service().await?;

        client
            .pause_vm(VmId {
                id: vm_id.to_string(),
            })
            .await
            .map_err(NodeError)
            .context("Failed to pause VM on qarax-node")?;

        debug!("VM {} paused successfully", vm_id);
        Ok(())
    }

    /// Resume a VM on the qarax-node
    #[instrument(skip(self))]
    pub async fn resume_vm(&self, vm_id: Uuid) -> Result<()> {
        debug!("Resuming VM {} on node {}", vm_id, self.address);

        let mut client = self.connect_vm_service().await?;

        client
            .resume_vm(VmId {
                id: vm_id.to_string(),
            })
            .await
            .map_err(NodeError)
            .context("Failed to resume VM on qarax-node")?;

        debug!("VM {} resumed successfully", vm_id);
        Ok(())
    }

    /// Suspend a running VM on the node: its snapshot goes to the node's
    /// disk, and its hypervisor process stops. A refusal is a 422
    /// ([`refusal_error`]).
    #[instrument(skip(self))]
    pub async fn suspend_vm(&self, vm_id: Uuid) -> Result<()> {
        let mut client = self.connect_vm_service().await?;
        client
            .suspend_vm(VmId {
                id: vm_id.to_string(),
            })
            .await
            .map_err(|status| refusal_error(status, "Failed to suspend VM on qarax-node"))?;
        Ok(())
    }

    /// Suspend a running Cloud Hypervisor VM on the node, its snapshot kept at
    /// `snapshot_url` too, for [`Self::wake_vm`] to follow. A refusal is a 422
    /// ([`refusal_error`]).
    #[instrument(skip(self))]
    pub async fn checkpoint_vm(&self, vm_id: Uuid, snapshot_url: &str) -> Result<()> {
        let mut client = self.connect_vm_service().await?;
        client
            .checkpoint_vm(SnapshotVmRequest {
                vm_id: vm_id.to_string(),
                snapshot_url: snapshot_url.to_string(),
            })
            .await
            .map_err(|status| refusal_error(status, "Failed to checkpoint VM on qarax-node"))?;
        Ok(())
    }

    /// Wake a VM the node suspended: restored from its snapshot, its NICs
    /// under `policy` before it runs, and running. A refusal is a
    /// 422 ([`refusal_error`]).
    #[instrument(skip(self, policy))]
    pub async fn wake_vm(
        &self,
        vm_id: Uuid,
        hypervisor: &crate::model::vms::Hypervisor,
        policy: VmNetworkPolicy,
    ) -> Result<()> {
        let mut client = self.connect_vm_service().await?;
        client
            .wake_vm(WakeVmRequest {
                vm_id: vm_id.to_string(),
                hypervisor: hypervisor_type(hypervisor) as i32,
                policy: Some(policy),
            })
            .await
            .map_err(|status| refusal_error(status, "Failed to wake VM on qarax-node"))?;
        Ok(())
    }

    /// Have the node copy a VM suspended on it to `dir`, a new directory in a
    /// storage pool.
    #[instrument(skip(self))]
    pub async fn copy_suspended_vm(
        &self,
        vm_id: Uuid,
        hypervisor: &crate::model::vms::Hypervisor,
        dir: &str,
    ) -> Result<()> {
        let mut client = self.connect_vm_service().await?;
        client
            .copy_suspended_vm(node::CopySuspendedVmRequest {
                vm_id: vm_id.to_string(),
                hypervisor: hypervisor_type(hypervisor) as i32,
                dir: dir.to_string(),
            })
            .await
            .map_err(NodeError)
            .context("Failed to copy the suspended VM on qarax-node")?;
        Ok(())
    }

    /// Make the VM whose copy is in `dir` one the node has suspended, with
    /// `networks` as its NICs, for [`Self::wake_vm`] to follow. A refusal is
    /// a 422 ([`refusal_error`]).
    #[instrument(skip(self, networks))]
    pub async fn take_suspended_vm(
        &self,
        vm_id: Uuid,
        hypervisor: &crate::model::vms::Hypervisor,
        dir: &str,
        networks: Vec<NetConfig>,
    ) -> Result<()> {
        let mut client = self.connect_vm_service().await?;
        client
            .take_suspended_vm(node::TakeSuspendedVmRequest {
                vm_id: vm_id.to_string(),
                hypervisor: hypervisor_type(hypervisor) as i32,
                dir: dir.to_string(),
                networks,
            })
            .await
            .map_err(|status| refusal_error(status, "Failed to take the VM on qarax-node"))?;
        Ok(())
    }

    /// Have the node give up a VM it took ([`Self::take_suspended_vm`]),
    /// unless it has run there since. Returns which it was.
    #[instrument(skip(self))]
    pub async fn return_suspended_vm(
        &self,
        vm_id: Uuid,
        hypervisor: &crate::model::vms::Hypervisor,
    ) -> Result<node::return_suspended_vm_response::Outcome> {
        let mut client = self.connect_vm_service().await?;
        let response = client
            .return_suspended_vm(node::ReturnSuspendedVmRequest {
                vm_id: vm_id.to_string(),
                hypervisor: hypervisor_type(hypervisor) as i32,
            })
            .await
            .map_err(NodeError)
            .context("Failed to return the VM on qarax-node")?;
        Ok(response.into_inner().outcome())
    }

    /// Snapshot a VM on the qarax-node: its memory, devices and writable
    /// disks, which it must have paused.
    #[instrument(skip(self))]
    pub async fn snapshot_vm(&self, vm_id: Uuid, snapshot_url: &str) -> Result<()> {
        let mut client = self.connect_vm_service().await?;
        client
            .snapshot_vm(SnapshotVmRequest {
                vm_id: vm_id.to_string(),
                snapshot_url: snapshot_url.to_string(),
            })
            .await
            .map_err(|status| refusal_error(status, "Failed to snapshot VM on qarax-node"))?;
        Ok(())
    }

    /// Offer the files of the snapshot directory at `snapshot_url` on the
    /// node's NBD server as `export_id`'s, for another node to copy. Returns
    /// the server's port and the files' paths in the directory.
    #[instrument(skip(self))]
    pub async fn export_snapshot(
        &self,
        export_id: &str,
        snapshot_url: &str,
    ) -> Result<(u16, Vec<String>)> {
        let mut client = self.connect_snapshot_copy_service().await?;
        let response = client
            .export_snapshot(node::ExportSnapshotRequest {
                export_id: export_id.to_string(),
                snapshot_url: snapshot_url.to_string(),
            })
            .await
            .map_err(NodeError)
            .context("Failed to export the snapshot on qarax-node")?
            .into_inner();
        let port = u16::try_from(response.port)
            .with_context(|| format!("the node's NBD port {} is out of range", response.port))?;
        Ok((port, response.files))
    }

    /// Withdraw the exports of `export_id`.
    #[instrument(skip(self))]
    pub async fn unexport_snapshot(&self, export_id: &str) -> Result<()> {
        let mut client = self.connect_snapshot_copy_service().await?;
        client
            .unexport_snapshot(node::UnexportSnapshotRequest {
                export_id: export_id.to_string(),
            })
            .await
            .map_err(NodeError)
            .context("Failed to withdraw the snapshot's exports on qarax-node")?;
        Ok(())
    }

    /// Copy `files` of the snapshot the node at `address` exports as
    /// `export_id` on NBD port `port` into `snapshot_url`, a new directory
    /// on this node. Returns the bytes of data copied.
    #[instrument(skip(self, files))]
    pub async fn pull_snapshot(
        &self,
        address: &str,
        port: u16,
        export_id: &str,
        files: Vec<String>,
        snapshot_url: &str,
    ) -> Result<u64> {
        let mut client = self.connect_snapshot_copy_service().await?;
        let response = client
            .pull_snapshot(node::PullSnapshotRequest {
                address: address.to_string(),
                port: u32::from(port),
                export_id: export_id.to_string(),
                files,
                snapshot_url: snapshot_url.to_string(),
            })
            .await
            .map_err(NodeError)
            .context("Failed to copy the snapshot on qarax-node")?
            .into_inner();
        Ok(response.bytes)
    }

    /// Remove a snapshot directory previously written by `snapshot_vm`.
    #[instrument(skip(self))]
    pub async fn delete_snapshot(&self, snapshot_url: &str) -> Result<()> {
        let mut client = self.connect_vm_service().await?;
        client
            .delete_snapshot(DeleteSnapshotRequest {
                snapshot_url: snapshot_url.to_string(),
            })
            .await
            .map_err(NodeError)
            .context("Failed to delete snapshot on qarax-node")?;
        Ok(())
    }

    /// Restore a VM on the qarax-node from a snapshot
    #[instrument(skip(self))]
    pub async fn restore_vm(
        &self,
        vm_id: Uuid,
        source_url: &str,
        hypervisor: &crate::model::vms::Hypervisor,
    ) -> Result<()> {
        let mut client = self.connect_vm_service().await?;
        client
            .restore_vm(RestoreVmRequest {
                vm_id: vm_id.to_string(),
                source_url: source_url.to_string(),
                hypervisor: hypervisor_type(hypervisor) as i32,
            })
            .await
            .map_err(NodeError)
            .context("Failed to restore VM on qarax-node")?;
        Ok(())
    }

    /// Start `forks` on the node, new VMs that continue from `source_id`'s
    /// current state. Either all of them start or none does.
    #[instrument(skip(self, forks))]
    pub async fn fork_vm(&self, source_id: Uuid, forks: Vec<Fork>) -> Result<()> {
        let mut client = self.connect_vm_service().await?;
        client
            .fork_vm(ForkVmRequest {
                source_vm_id: source_id.to_string(),
                forks,
            })
            .await
            .map_err(|status| refusal_error(status, "Failed to fork VM on qarax-node"))?;
        Ok(())
    }

    /// Start `forks` of `seed_id`, a pool's seed, on the node: new VMs that
    /// continue from the snapshot of the seed the node keeps, which the seed's
    /// first fork takes. Either all of them start or none does.
    #[instrument(skip(self, forks))]
    pub async fn fork_seed(&self, seed_id: Uuid, forks: Vec<Fork>) -> Result<()> {
        let mut client = self.connect_vm_service().await?;
        client
            .fork_seed(ForkVmRequest {
                source_vm_id: seed_id.to_string(),
                forks,
            })
            .await
            .map_err(|status| refusal_error(status, "Failed to fork seed on qarax-node"))?;
        Ok(())
    }

    /// Start `forks` of `source_id`, a `hypervisor` VM, on the node: new VMs
    /// that continue from the snapshot of it at `snapshot_url`. Either all of
    /// them start or none does.
    #[instrument(skip(self, forks))]
    pub async fn fork_snapshot(
        &self,
        source_id: Uuid,
        hypervisor: &crate::model::vms::Hypervisor,
        snapshot_url: &str,
        forks: Vec<Fork>,
    ) -> Result<()> {
        let mut client = self.connect_vm_service().await?;
        client
            .fork_snapshot(ForkSnapshotRequest {
                source_vm_id: source_id.to_string(),
                hypervisor: hypervisor_type(hypervisor) as i32,
                snapshot_url: snapshot_url.to_string(),
                forks,
            })
            .await
            .map_err(|status| {
                refusal_error(status, "Failed to fork VM from a snapshot on qarax-node")
            })?;
        Ok(())
    }

    /// Get live VM info from the qarax-node.
    /// Returns `Error::NotFound` (typed) when the node reports the VM is gone,
    /// so callers can match on it without string parsing.
    #[instrument(skip(self))]
    pub async fn get_vm_info(&self, vm_id: Uuid) -> Result<VmState> {
        debug!("Getting VM info {} from node {}", vm_id, self.address);

        let mut client = self.connect_vm_service().await?;

        let response = client
            .get_vm_info(VmId {
                id: vm_id.to_string(),
            })
            .await
            .map_err(|s| match s.code() {
                tonic::Code::NotFound => crate::errors::Error::NotFound.into(),
                _ => anyhow::Error::new(NodeError(s))
                    .context("Failed to get VM info from qarax-node"),
            })?;

        Ok(response.into_inner())
    }

    /// The live status of each VM that the node has, by its ID.
    #[instrument(skip(self))]
    pub async fn list_vm_statuses(&self) -> Result<HashMap<String, i32>> {
        let mut client = self.connect_vm_service().await?;

        let response = client
            .list_vm_statuses(())
            .await
            .map_err(NodeError)
            .context("Failed to list the statuses of the VMs on qarax-node")?;

        Ok(response.into_inner().statuses)
    }

    /// Get live VM counters from the qarax-node
    #[instrument(skip(self))]
    pub async fn get_vm_counters(&self, vm_id: Uuid) -> Result<VmCounters> {
        debug!("Getting VM counters {} from node {}", vm_id, self.address);

        let mut client = self.connect_vm_service().await?;

        let response = client
            .get_vm_counters(VmId {
                id: vm_id.to_string(),
            })
            .await
            .map_err(NodeError)
            .context("Failed to get VM counters from qarax-node")?;

        Ok(response.into_inner())
    }

    /// Download a file on the node from a URL to a destination path
    #[instrument(skip(self))]
    pub async fn download_file(
        &self,
        transfer_id: &str,
        source_url: &str,
        destination_path: &str,
    ) -> Result<i64> {
        debug!(
            "Requesting file download on node {}: {} -> {}",
            self.address, source_url, destination_path
        );

        let mut client = self.connect_file_transfer_service().await?;

        let response = client
            .download_file(DownloadFileRequest {
                transfer_id: transfer_id.to_string(),
                source_url: source_url.to_string(),
                destination_path: destination_path.to_string(),
            })
            .await
            .map_err(|s| {
                anyhow::anyhow!(
                    "gRPC download_file failed: code={:?} message={}",
                    s.code(),
                    s.message()
                )
            })?
            .into_inner();

        if response.success {
            Ok(response.bytes_written)
        } else {
            anyhow::bail!("Download failed: {}", response.error)
        }
    }

    /// Copy a file locally on the node from source to destination
    #[instrument(skip(self))]
    pub async fn copy_file(
        &self,
        transfer_id: &str,
        source_path: &str,
        destination_path: &str,
    ) -> Result<i64> {
        debug!(
            "Requesting file copy on node {}: {} -> {}",
            self.address, source_path, destination_path
        );

        let mut client = self.connect_file_transfer_service().await?;

        let response = client
            .copy_file(CopyFileRequest {
                transfer_id: transfer_id.to_string(),
                source_path: source_path.to_string(),
                destination_path: destination_path.to_string(),
            })
            .await
            .map_err(|s| {
                anyhow::anyhow!(
                    "gRPC copy_file failed: code={:?} message={}",
                    s.code(),
                    s.message()
                )
            })?
            .into_inner();

        if response.success {
            Ok(response.bytes_written)
        } else {
            anyhow::bail!("Copy failed: {}", response.error)
        }
    }

    /// Create a disk file on the node: blank (sparse or preallocated) or populated from source_url.
    #[instrument(skip(self))]
    pub async fn create_disk(
        &self,
        path: &str,
        size_bytes: i64,
        source_url: Option<&str>,
        preallocate: bool,
    ) -> Result<i64> {
        debug!(
            "Creating disk on node {}: path={path} size={size_bytes}",
            self.address
        );

        let source = match source_url {
            Some(url) => Some(node::create_disk_request::Source::Url(UrlDiskSource {
                url: url.to_string(),
            })),
            None => Some(node::create_disk_request::Source::Blank(BlankDiskSource {
                preallocate,
                format_ext4: false,
            })),
        };

        let mut stream = self
            .send_create_disk_request(
                CreateDiskRequest {
                    path: path.to_string(),
                    size_bytes,
                    source,
                },
                "create_disk",
            )
            .await?;

        consume_create_disk_stream(&mut stream, "create_disk", |_| async {}).await
    }

    /// Create a blank raw disk file and format it as ext4 in userspace on the node
    /// (used for persistent EROFS overlayfs upper disks).
    #[instrument(skip(self))]
    pub async fn create_disk_ext4(
        &self,
        path: &str,
        size_bytes: i64,
        preallocate: bool,
    ) -> Result<i64> {
        debug!(
            "Creating ext4 disk on node {}: path={path} size={size_bytes}",
            self.address
        );

        let mut stream = self
            .send_create_disk_request(
                CreateDiskRequest {
                    path: path.to_string(),
                    size_bytes,
                    source: Some(node::create_disk_request::Source::Blank(BlankDiskSource {
                        preallocate,
                        format_ext4: true,
                    })),
                },
                "create_disk (ext4)",
            )
            .await?;

        consume_create_disk_stream(&mut stream, "create_disk (ext4)", |_| async {}).await
    }

    /// Materialize an EROFS OCI image (and optional persistent ext4 upper disk)
    /// into a standalone raw ext4 disk completely in userspace on the node.
    #[instrument(skip(self, on_progress))]
    pub async fn create_disk_from_erofs<F, Fut>(
        &self,
        path: &str,
        size_bytes: i64,
        source: node::ErofsDiskSource,
        mut on_progress: F,
    ) -> Result<i64>
    where
        F: FnMut(i64) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        debug!(
            "Creating disk from EROFS on node {}: path={path} image_ref={}",
            self.address, source.image_ref
        );

        let mut stream = self
            .send_create_disk_request(
                CreateDiskRequest {
                    path: path.to_string(),
                    size_bytes,
                    source: Some(node::create_disk_request::Source::Erofs(source)),
                },
                "create_disk (erofs)",
            )
            .await?;

        consume_create_disk_stream(&mut stream, "create_disk (erofs)", &mut on_progress).await
    }

    async fn send_create_disk_request(
        &self,
        request: CreateDiskRequest,
        label: &str,
    ) -> Result<tonic::Streaming<TransferResponse>> {
        let mut client = self.connect_file_transfer_service().await?;
        Ok(client
            .create_disk(request)
            .await
            .map_err(|s| {
                anyhow::anyhow!(
                    "gRPC {label} failed: code={:?} message={}",
                    s.code(),
                    s.message()
                )
            })?
            .into_inner())
    }

    /// Make the EROFS image of an OCI image on the node, which a VM boots
    /// through `VmConfig.image`, pulling it from its own registry, or
    /// downloading it from `cache_registry`, which keeps the EROFS images
    /// nodes build.
    #[instrument(skip(self))]
    pub async fn import_erofs_image(
        &self,
        image_ref: &str,
        cache_registry: Option<&str>,
    ) -> Result<ImportErofsImageResponse> {
        debug!(
            "Importing EROFS image {} on node {}",
            image_ref, self.address
        );

        let mut client = self.connect_vm_service().await?;

        let response = client
            .import_erofs_image(ImportErofsImageRequest {
                image_ref: image_ref.to_string(),
                cache_registry: cache_registry.map(str::to_string),
            })
            .await
            .map_err(|s| {
                anyhow::anyhow!(
                    "gRPC import_erofs_image failed: code={:?} message={}",
                    s.code(),
                    s.message()
                )
            })?;

        Ok(response.into_inner())
    }

    #[instrument(skip(self))]
    pub async fn preflight_image(
        &self,
        image_ref: &str,
        architecture: &str,
        boot_mode: &str,
        cache_registry: Option<&str>,
    ) -> Result<PreflightImageResponse> {
        debug!("Preflighting image {} on node {}", image_ref, self.address);

        let mut client = self.connect_vm_service().await?;

        let response = client
            .preflight_image(PreflightImageRequest {
                image_ref: image_ref.to_string(),
                architecture: architecture.to_string(),
                boot_mode: boot_mode.to_string(),
                cache_registry: cache_registry.map(str::to_string),
            })
            .await
            .map_err(|s| {
                anyhow::anyhow!("Failed to preflight image on qarax-node: {}", s.message())
            })?;

        Ok(response.into_inner())
    }

    /// Delete a VM on the qarax-node. `Error::NotFound` when the node doesn't
    /// have the VM, as after a restart that found its hypervisor dead.
    #[instrument(skip(self))]
    pub async fn delete_vm(&self, vm_id: Uuid) -> Result<()> {
        debug!("Deleting VM {} on node {}", vm_id, self.address);

        let mut client = self.connect_vm_service().await?;

        client
            .delete_vm(VmId {
                id: vm_id.to_string(),
            })
            .await
            .map_err(|s| stop_or_delete_error(s, "Failed to delete VM on qarax-node"))?;

        debug!("VM {} deleted successfully", vm_id);
        Ok(())
    }

    /// Leave the node with nothing of a VM, whether or not it runs or has it.
    pub async fn remove_vm(&self, vm_id: Uuid) -> Result<()> {
        match self.delete_vm(vm_id).await {
            Err(e) if is_not_found(&e) => Ok(()),
            result => result,
        }
    }

    pub async fn delete_storage_files(
        &self,
        pool: &crate::model::storage_pools::StoragePool,
        object_id: Uuid,
    ) -> Result<()> {
        use crate::model::storage_pools::StoragePoolType;
        let pool_kind = match pool.pool_type {
            StoragePoolType::Local => StoragePoolKind::Local,
            StoragePoolType::Nfs => StoragePoolKind::Nfs,
            _ => anyhow::bail!("File cleanup requires a Local or NFS pool"),
        };
        self.connect_file_transfer_service()
            .await?
            .delete_storage_files(node::DeleteStorageFilesRequest {
                pool_id: pool.id.to_string(),
                pool_kind: pool_kind as i32,
                config_json: pool.config.to_string(),
                object_id: object_id.to_string(),
            })
            .await?;
        Ok(())
    }

    /// Attach a storage pool on the node (mount NFS, connect to an iSCSI or NVMe/TCP target, create a local dir).
    /// Returns an error if the pool kind is unrecognised or the underlying operation fails.
    #[instrument(skip(self))]
    pub async fn attach_storage_pool(
        &self,
        pool: &crate::model::storage_pools::StoragePool,
    ) -> Result<()> {
        use crate::model::storage_pools::StoragePoolType;

        debug!(
            "Attaching storage pool {} ({}) on node {}",
            pool.id, pool.pool_type, self.address
        );

        let pool_kind = match pool.pool_type {
            StoragePoolType::Local => StoragePoolKind::Local,
            StoragePoolType::Nfs => StoragePoolKind::Nfs,
            StoragePoolType::Block => StoragePoolKind::Block,
        };

        let config_json = pool.config.to_string();

        let mut client = self.connect_vm_service().await?;

        let response = client
            .attach_storage_pool(AttachStoragePoolRequest {
                pool_id: pool.id.to_string(),
                pool_kind: pool_kind as i32,
                config_json,
            })
            .await
            .map_err(|s| {
                anyhow::anyhow!(
                    "gRPC attach_storage_pool failed: code={:?} message={}",
                    s.code(),
                    s.message()
                )
            })?
            .into_inner();

        if response.success {
            debug!("Storage pool {} attached: {}", pool.id, response.message);
            Ok(())
        } else {
            anyhow::bail!("attach_storage_pool failed: {}", response.message)
        }
    }

    /// Detach a storage pool from the node (unmount NFS, no-op for others).
    #[instrument(skip(self))]
    pub async fn detach_storage_pool(
        &self,
        pool: &crate::model::storage_pools::StoragePool,
    ) -> Result<()> {
        use crate::model::storage_pools::StoragePoolType;

        debug!(
            "Detaching storage pool {} ({}) on node {}",
            pool.id, pool.pool_type, self.address
        );

        let pool_kind = match pool.pool_type {
            StoragePoolType::Local => StoragePoolKind::Local,
            StoragePoolType::Nfs => StoragePoolKind::Nfs,
            StoragePoolType::Block => StoragePoolKind::Block,
        };

        let mut client = self.connect_vm_service().await?;

        client
            .detach_storage_pool(DetachStoragePoolRequest {
                pool_id: pool.id.to_string(),
                pool_kind: pool_kind as i32,
                config_json: pool.config.to_string(),
            })
            .await
            .map_err(|s| {
                anyhow::anyhow!(
                    "gRPC detach_storage_pool failed: code={:?} message={}",
                    s.code(),
                    s.message()
                )
            })?;

        debug!("Storage pool {} detached", pool.id);
        Ok(())
    }

    /// Attach a network (create bridge, start DHCP server, setup NAT) on the node.
    /// If `parent_interface` is non-empty, bridges that NIC instead of creating
    /// an isolated bridge (skips NAT).
    #[instrument(skip(self))]
    pub async fn attach_network(
        &self,
        bridge_name: &str,
        subnet: &str,
        gateway: &str,
        dns: &str,
        parent_interface: &str,
    ) -> Result<()> {
        debug!(
            "Attaching network bridge {} on node {}",
            bridge_name, self.address
        );

        let mut client = self.connect_vm_service().await?;

        client
            .attach_network(AttachNetworkRequest {
                bridge_name: bridge_name.to_string(),
                subnet: subnet.to_string(),
                gateway: gateway.to_string(),
                dns: dns.to_string(),
                parent_interface: parent_interface.to_string(),
            })
            .await
            .map_err(|s| {
                anyhow::anyhow!(
                    "gRPC attach_network failed: code={:?} message={}",
                    s.code(),
                    s.message()
                )
            })?;

        debug!("Network bridge {} attached", bridge_name);
        Ok(())
    }

    /// Detach a network (stop DHCP server, teardown NAT, delete bridge) on the node.
    #[instrument(skip(self))]
    pub async fn detach_network(&self, bridge_name: &str, subnet: &str) -> Result<()> {
        debug!(
            "Detaching network bridge {} on node {}",
            bridge_name, self.address
        );

        let mut client = self.connect_vm_service().await?;

        client
            .detach_network(DetachNetworkRequest {
                bridge_name: bridge_name.to_string(),
                subnet: subnet.to_string(),
            })
            .await
            .map_err(|s| {
                anyhow::anyhow!(
                    "gRPC detach_network failed: code={:?} message={}",
                    s.code(),
                    s.message()
                )
            })?;

        debug!("Network bridge {} detached", bridge_name);
        Ok(())
    }

    #[instrument(skip(self))]
    pub async fn sync_network_isolation(
        &self,
        bridge_name: &str,
        local_subnet: &str,
        blocked_subnets: &[String],
        nat_exempt_subnets: &[String],
    ) -> Result<()> {
        let mut client = self.connect_vm_service().await?;
        client
            .sync_network_isolation(SyncNetworkIsolationRequest {
                bridge_name: bridge_name.to_string(),
                blocked_subnets: blocked_subnets.to_vec(),
                local_subnet: local_subnet.to_string(),
                nat_exempt_subnets: nat_exempt_subnets.to_vec(),
            })
            .await
            .map_err(|s| {
                anyhow::anyhow!(
                    "gRPC sync_network_isolation failed: code={:?} message={}",
                    s.code(),
                    s.message()
                )
            })?;
        Ok(())
    }

    #[instrument(skip(self, overlays))]
    pub async fn sync_vpc_overlays(&self, overlays: &[VpcOverlayConfig]) -> Result<()> {
        let mut client = self.connect_vm_service().await?;
        client
            .sync_vpc_overlays(SyncVpcOverlaysRequest {
                overlays: overlays.to_vec(),
            })
            .await
            .map_err(|s| {
                anyhow::anyhow!(
                    "gRPC sync_vpc_overlays failed: code={:?} message={}",
                    s.code(),
                    s.message()
                )
            })?;
        Ok(())
    }

    #[instrument(skip(self, policy))]
    pub async fn sync_vm_policy(&self, vm_id: Uuid, policy: VmNetworkPolicy) -> Result<()> {
        let mut client = self.connect_vm_service().await?;
        client
            .sync_vm_policy(SyncVmPolicyRequest {
                vm_id: vm_id.to_string(),
                policy: Some(policy),
            })
            .await
            .map_err(|s| {
                anyhow::anyhow!(
                    "gRPC sync_vm_policy failed: code={:?} message={}",
                    s.code(),
                    s.message()
                )
            })?;
        Ok(())
    }

    /// Read the console log for a VM on the qarax-node
    #[instrument(skip(self))]
    pub async fn read_console_log(&self, vm_id: Uuid) -> Result<ConsoleLogResponse> {
        debug!(
            "Reading console log for VM {} from node {}",
            vm_id, self.address
        );

        let mut client = self.connect_vm_service().await?;

        let response = client
            .read_console_log(VmId {
                id: vm_id.to_string(),
            })
            .await
            .map_err(NodeError)
            .context("Failed to read console log from qarax-node")?;

        Ok(response.into_inner())
    }

    /// Open a call to the guest agent of `vm_id` and send it `input`: the
    /// request line, and for some calls more (see [`crate::guest`]). The node
    /// ends the call once no bytes pass for `idle`, and fails it, before any
    /// bytes flow, if it doesn't run the VM or the agent doesn't answer.
    #[instrument(skip(self, input))]
    pub async fn guest_call(
        &self,
        vm_id: Uuid,
        input: impl futures::Stream<Item = Vec<u8>> + Send + 'static,
        idle: Duration,
    ) -> std::result::Result<tonic::Streaming<GuestCallOutput>, Box<tonic::Status>> {
        let mut client = self
            .connect_vm_service()
            .await
            .map_err(|e| tonic::Status::unavailable(format!("{e:#}")))?;
        let open = GuestCallOpen {
            vm_id: vm_id.to_string(),
            idle_timeout_secs: u32::try_from(idle.as_secs()).unwrap_or(u32::MAX).max(1),
        };
        let open = GuestCallInput {
            input: Some(guest_call_input::Input::Open(open)),
        };
        let input = futures::stream::once(async { open }).chain(input.map(|data| GuestCallInput {
            input: Some(guest_call_input::Input::Data(data)),
        }));
        Ok(client.guest_call(input).await?.into_inner())
    }

    /// Wait until the guest agent of a VM answers, and with `fork_point`
    /// until its workload waits at its fork point too, at most `timeout`.
    #[instrument(skip(self))]
    pub async fn wait_for_guest_agent(
        &self,
        vm_id: Uuid,
        timeout: Duration,
        fork_point: bool,
    ) -> Result<()> {
        let mut client = self.connect_vm_service().await?;
        client
            .wait_for_guest_agent(WaitForGuestAgentRequest {
                vm_id: vm_id.to_string(),
                timeout_secs: timeout.as_secs().max(1),
                fork_point,
            })
            .await
            .map_err(|status| anyhow::anyhow!("{}", status.message()))?;
        Ok(())
    }

    /// Get node information (versions, hostname) from the qarax-node
    #[instrument(skip(self))]
    pub async fn get_node_info(&self) -> Result<NodeInfo> {
        debug!("Getting node info from {}", self.address);

        let mut client = self.connect_vm_service().await?;

        let response = client
            .get_node_info(())
            .await
            .map_err(NodeError)
            .context("Failed to get node info from qarax-node")?;

        Ok(response.into_inner())
    }

    /// Whether the node answers within `limit`.
    pub async fn answers(&self, limit: Duration) -> bool {
        tokio::time::timeout(limit, self.get_node_info())
            .await
            .is_ok_and(|info| info.is_ok())
    }

    /// Attach to VM console for interactive bidirectional I/O
    /// Returns (input_sender, output_receiver) channels for WebSocket proxying
    #[instrument(skip(self))]
    pub async fn attach_console(&self, vm_id: Uuid) -> Result<ConsoleChannel> {
        debug!("Attaching to console for VM {} via {}", vm_id, self.address);

        let mut client = self.connect_vm_service().await?;

        // Create channels for bidirectional communication
        let (input_tx, mut input_rx) = mpsc::channel::<Vec<u8>>(128);
        let (output_tx, output_rx) = mpsc::channel::<Result<Vec<u8>>>(128);

        // Create gRPC input stream
        let input_stream = async_stream::stream! {
            // Send initial message with VM ID
            yield ConsoleInput {
                vm_id: vm_id.to_string(),
                data: vec![],
                resize: false,
                rows: 0,
                cols: 0,
            };

            // Forward data from input channel to gRPC
            while let Some(data) = input_rx.recv().await {
                yield ConsoleInput {
                    vm_id: String::new(), // Only needed in first message
                    data,
                    resize: false,
                    rows: 0,
                    cols: 0,
                };
            }
        };

        // Call the streaming RPC
        let response = client
            .attach_console(input_stream)
            .await
            .map_err(NodeError)
            .context("Failed to attach to console")?;

        let mut output_stream = response.into_inner();

        // Spawn task to forward gRPC output to our channel
        tokio::spawn(async move {
            while let Ok(Some(msg)) = output_stream.message().await {
                let result = if msg.error {
                    Err(anyhow::anyhow!(msg.error_message))
                } else {
                    Ok(msg.data)
                };

                if output_tx.send(result).await.is_err() {
                    break;
                }
            }
        });

        Ok((input_tx, output_rx))
    }

    /// Hotplug a disk device into a running VM
    #[instrument(skip(self))]
    pub async fn add_disk_device(&self, vm_id: Uuid, config: DiskConfig) -> Result<()> {
        debug!(
            "Hotplugging disk {} to VM {} on node {}",
            config.id, vm_id, self.address
        );
        let mut client = self.connect_vm_service().await?;
        client
            .add_disk_device(AddDiskDeviceRequest {
                vm_id: vm_id.to_string(),
                config: Some(config),
            })
            .await
            .map_err(NodeError)
            .context("Failed to hotplug disk device on qarax-node")?;
        Ok(())
    }

    /// Hotunplug a disk device from a running VM
    #[instrument(skip(self))]
    pub async fn remove_disk_device(&self, vm_id: Uuid, device_id: &str) -> Result<()> {
        debug!(
            "Hotunplugging disk {} from VM {} on node {}",
            device_id, vm_id, self.address
        );
        let mut client = self.connect_vm_service().await?;
        client
            .remove_disk_device(RemoveDeviceRequest {
                vm_id: vm_id.to_string(),
                device_id: device_id.to_string(),
            })
            .await
            .map_err(NodeError)
            .context("Failed to hotunplug disk device on qarax-node")?;
        Ok(())
    }

    /// Hotplug a network device into a running VM
    #[instrument(skip(self))]
    pub async fn add_network_device(&self, vm_id: Uuid, config: NetConfig) -> Result<()> {
        debug!(
            "Hotplugging NIC {} to VM {} on node {}",
            config.id, vm_id, self.address
        );
        let mut client = self.connect_vm_service().await?;
        client
            .add_network_device(AddNetworkDeviceRequest {
                vm_id: vm_id.to_string(),
                config: Some(config),
            })
            .await
            .map_err(NodeError)
            .context("Failed to hotplug network device on qarax-node")?;
        Ok(())
    }

    /// Hotunplug a network device from a running VM
    #[instrument(skip(self))]
    pub async fn remove_network_device(&self, vm_id: Uuid, device_id: &str) -> Result<()> {
        debug!(
            "Hotunplugging NIC {} from VM {} on node {}",
            device_id, vm_id, self.address
        );
        let mut client = self.connect_vm_service().await?;
        client
            .remove_network_device(RemoveDeviceRequest {
                vm_id: vm_id.to_string(),
                device_id: device_id.to_string(),
            })
            .await
            .map_err(NodeError)
            .context("Failed to hotunplug network device on qarax-node")?;
        Ok(())
    }

    /// Resize vCPUs and/or memory of a running VM
    #[instrument(skip(self))]
    pub async fn resize_vm(
        &self,
        vm_id: Uuid,
        desired_vcpus: Option<i32>,
        desired_ram: Option<i64>,
    ) -> Result<()> {
        debug!(
            "Resizing VM {} on node {}: vcpus={:?} ram={:?}",
            vm_id, self.address, desired_vcpus, desired_ram
        );
        let mut client = self.connect_vm_service().await?;
        client
            .resize_vm(ResizeVmRequest {
                vm_id: vm_id.to_string(),
                desired_vcpus,
                desired_ram,
            })
            .await
            .map_err(NodeError)
            .context("Failed to resize VM on qarax-node")?;
        Ok(())
    }

    /// Resize the backing file for a disk on the node (VM must be stopped).
    #[instrument(skip(self))]
    pub async fn resize_disk(
        &self,
        vm_id: Uuid,
        disk_id: &str,
        path: &str,
        new_size: i64,
        image_format: node::ImageFormat,
    ) -> Result<()> {
        debug!(
            "Resizing disk {} for VM {} on node {}: path={} new_size={}",
            disk_id, vm_id, self.address, path, new_size
        );
        let mut client = self.connect_vm_service().await?;
        client
            .resize_disk(ResizeDiskRequest {
                vm_id: vm_id.to_string(),
                disk_id: disk_id.to_string(),
                path: path.to_string(),
                new_size,
                image_format: image_format as i32,
            })
            .await
            .map_err(NodeError)
            .context("Failed to resize disk on qarax-node")?;
        Ok(())
    }

    /// Read the format of the disk image at `path` from its header.
    #[instrument(skip(self))]
    pub async fn probe_image_format(&self, path: &str) -> Result<node::ImageFormat> {
        let mut client = self.connect_vm_service().await?;
        let response = client
            .probe_image_format(node::ProbeImageFormatRequest {
                path: path.to_string(),
            })
            .await
            .map_err(NodeError)
            .context("Failed to read the disk image's format on qarax-node")?;
        Ok(response.into_inner().image_format())
    }

    /// Whether a disk image is locked, by a hypervisor on any host for one on
    /// an NFS pool.
    pub async fn is_disk_locked(&self, path: &str) -> Result<bool> {
        let mut client = self.connect_vm_service().await?;
        let response = client
            .is_disk_locked(node::IsDiskLockedRequest {
                path: path.to_string(),
            })
            .await
            .map_err(NodeError)
            .context("Failed to look for locks on a disk image on qarax-node")?;
        Ok(response.into_inner().locked)
    }

    /// Prepare the destination node to receive a live migration.
    ///
    /// Returns the `receiver_url` that Cloud Hypervisor is listening on
    /// (e.g. `"tcp://0.0.0.0:49152"`).  Callers must replace `0.0.0.0` with
    /// the destination host's real IP before passing it to `send_migration`.
    #[instrument(skip(self, config))]
    pub async fn receive_migration(
        &self,
        vm_id: Uuid,
        config: VmConfig,
        migration_port: u16,
    ) -> Result<String> {
        let mut client = self.connect_vm_service().await?;

        let response = client
            .receive_migration(ReceiveMigrationRequest {
                vm_id: vm_id.to_string(),
                config: Some(config),
                migration_port: migration_port as i32,
            })
            .await
            .map_err(NodeError)
            .context("receive_migration RPC failed")?;

        Ok(response.into_inner().receiver_url)
    }

    /// Initiate an outbound live migration on the source node.
    ///
    /// `destination_url` must point to the real IP and port returned by
    /// `receive_migration` (e.g. `"tcp://192.168.1.20:49152"`).
    ///
    /// This call blocks until Cloud Hypervisor finishes transferring all dirty
    /// pages and the VM is running on the destination.
    #[instrument(skip(self))]
    pub async fn send_migration(
        &self,
        vm_id: Uuid,
        destination_url: &str,
        options: &MigrationOptions,
    ) -> Result<()> {
        let mut client = self.connect_vm_service().await?;

        client
            .send_migration(SendMigrationRequest {
                vm_id: vm_id.to_string(),
                destination_url: destination_url.to_string(),
                max_downtime_ms: options.max_downtime_ms,
                timeout_secs: options.timeout_secs,
                on_timeout: match options.on_timeout {
                    MigrationTimeoutAction::Cancel => node::MigrationTimeoutAction::Cancel,
                    MigrationTimeoutAction::Finish => node::MigrationTimeoutAction::Finish,
                } as i32,
                connections: options.connections,
                memory_mode: match options.memory_mode {
                    MigrationMemoryMode::Precopy => node::MigrationMemoryMode::Precopy,
                    MigrationMemoryMode::Postcopy => node::MigrationMemoryMode::Postcopy,
                } as i32,
            })
            .await
            .map_err(NodeError)
            .context("send_migration RPC failed")?;

        Ok(())
    }
}

/// Consume a streaming CreateDisk response, calling `on_progress` for each
/// intermediate update (awaited inline to avoid fire-and-forget races).
/// Returns the final `bytes_written` or an error.
async fn consume_create_disk_stream<F, Fut>(
    stream: &mut tonic::Streaming<TransferResponse>,
    label: &str,
    mut on_progress: F,
) -> Result<i64>
where
    F: FnMut(i64) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut final_response: Option<TransferResponse> = None;
    while let Some(msg) = stream.message().await.map_err(|s| {
        anyhow::anyhow!(
            "gRPC {label} stream error: code={:?} message={}",
            s.code(),
            s.message()
        )
    })? {
        if msg.is_final {
            final_response = Some(msg);
            break;
        }
        on_progress(msg.bytes_written).await;
    }

    match final_response {
        Some(r) if r.success => Ok(r.bytes_written),
        Some(r) => anyhow::bail!("{label} failed: {}", r.error),
        None => anyhow::bail!("gRPC {label} stream ended without final response"),
    }
}

/// Type alias for console channel used in attach_console
pub type ConsoleChannel = (mpsc::Sender<Vec<u8>>, mpsc::Receiver<Result<Vec<u8>>>);

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn connecting_to_an_unreachable_node_fails_fast() {
        let certs = tempfile::tempdir().unwrap();
        let status = std::process::Command::new("sh")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../scripts/gen-node-tls.sh"
            ))
            .arg(certs.path())
            .status()
            .unwrap();
        assert!(status.success(), "gen-node-tls.sh failed");
        init_node_tls(NodeTls::load(&certs.path().join("control-plane")).unwrap());

        // 192.0.2.0/24 (TEST-NET-1) is never routed, so a connect there gets
        // no answer at all: only the connect timeout ends it early.
        let client = NodeClient::new("192.0.2.1", 50051);
        let started = std::time::Instant::now();
        let (vm_service, file_transfer_service) = tokio::join!(
            client.connect_vm_service(),
            client.connect_file_transfer_service()
        );
        assert!(vm_service.is_err());
        assert!(file_transfer_service.is_err());
        // Each connect gives up at the timeout instead of the kernel's ~2 min SYN budget.
        assert!(started.elapsed() < NODE_CONNECT_TIMEOUT + Duration::from_secs(5));
    }

    #[test]
    fn a_node_error_reads_as_its_message_or_else_its_code() {
        let refusal = tonic::Status::internal(
            "nft failed: Could not process rule\nadd rule bridge qarax prerouting iifname vmap @nic_out",
        );
        let error =
            anyhow::Error::new(NodeError(refusal)).context("Failed to create VM on qarax-node");
        assert_eq!(
            format!("{error:#}"),
            "Failed to create VM on qarax-node: nft failed: Could not process rule\n\
             add rule bridge qarax prerouting iifname vmap @nic_out"
        );

        let silent = NodeError(tonic::Status::new(tonic::Code::Unavailable, ""));
        assert_eq!(silent.to_string(), "The service is currently unavailable");
    }

    #[test]
    fn a_kernel_console_on_hvc0_alone_turns_the_serial_port_off() {
        let modes = |cmdline: Option<&str>| {
            let (serial, console) = guest_consoles(cmdline);
            (serial.map(|c| c.mode), console.map(|c| c.mode))
        };
        let pty = node::ConsoleMode::Pty as i32;
        let off = node::ConsoleMode::Off as i32;

        assert_eq!(
            modes(Some("console=hvc0 root=/dev/pmem0")),
            (Some(off), Some(pty))
        );
        // The serial port stays while the kernel writes to it at all.
        assert_eq!(modes(Some("console=ttyS0 quiet")), (Some(pty), None));
        assert_eq!(modes(Some("console=hvc0 console=ttyS0")), (Some(pty), None));
        assert_eq!(modes(Some("root=/dev/vda")), (Some(pty), None));
        assert_eq!(modes(None), (Some(pty), None));
    }
}
