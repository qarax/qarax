//! A qarax-node that forks VMs and does little else, for what the control
//! plane does around a fork: it answers ForkVM and ForkSeed, keeping each
//! request, pauses and resumes VMs, refuses to snapshot them for
//! [`SNAPSHOT_REFUSAL`], and refuses every other call. It also answers
//! ImportErofsImage with [`EROFS_PINNED_REF`], and keeps each CreateVM
//! request it refuses, for what the control plane asks a node to boot. It
//! counts the connections it takes, and restarts, or stops answering without
//! closing them, when told to.

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use qarax::grpc_client::node::{
    self,
    vm_service_server::{VmService, VmServiceServer},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tonic::transport::server::{Connected, TcpConnectInfo};
use tonic::{Request, Response, Status};
use uuid::Uuid;

use super::{TestApp, node_server_tls};

/// Why the node refuses every snapshot, as a node refuses a VM with a disk it
/// can't capture.
pub const SNAPSHOT_REFUSAL: &str = "can't snapshot the VM with its disk vda: it is qcow2, whose metadata the hypervisor keeps in memory";

/// The pinned ref the node answers every ImportErofsImage with.
pub const EROFS_PINNED_REF: &str =
    "registry.invalid/img@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[derive(Clone)]
pub struct ForkingNode {
    port: u16,
    created: Arc<Mutex<Vec<node::VmConfig>>>,
    forks: Arc<Mutex<Vec<node::ForkVmRequest>>>,
    seed_forks: Arc<Mutex<Vec<node::ForkVmRequest>>>,
    connections: Arc<AtomicUsize>,
    frozen: Arc<AtomicBool>,
    server: Arc<Mutex<Option<Running>>>,
}

/// The node's server, running, and what stops it.
struct Running {
    stop: oneshot::Sender<()>,
    server: JoinHandle<()>,
}

impl ForkingNode {
    /// The CreateVM requests it has refused, oldest first.
    pub fn created(&self) -> Vec<node::VmConfig> {
        self.created.lock().unwrap().clone()
    }

    /// The ForkVM requests it has answered, oldest first.
    pub fn forks(&self) -> Vec<node::ForkVmRequest> {
        self.forks.lock().unwrap().clone()
    }

    /// The ForkSeed requests it has answered, oldest first.
    pub fn seed_forks(&self) -> Vec<node::ForkVmRequest> {
        self.seed_forks.lock().unwrap().clone()
    }

    /// The connections it has taken.
    pub fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    /// Stop, closing its connections, as a node does when it restarts, and
    /// serve again on the same port a moment later.
    pub async fn restart(&self) {
        let Running { stop, server } = self.server.lock().unwrap().take().unwrap();
        stop.send(()).unwrap();
        server.await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        self.serve(TcpListener::bind(("127.0.0.1", self.port)).await.unwrap());
    }

    /// Stop reading and writing on its connections without closing them, as
    /// a host that is powered off or cut off the network.
    pub fn freeze(&self) {
        self.frozen.store(true, Ordering::SeqCst);
    }

    fn serve(&self, listener: TcpListener) {
        let (connections, frozen) = (self.connections.clone(), self.frozen.clone());
        let incoming = async_stream::stream! {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        connections.fetch_add(1, Ordering::SeqCst);
                        yield Ok(Freezable { stream, frozen: frozen.clone() });
                    }
                    Err(e) => yield Err::<Freezable, io::Error>(e),
                }
            }
        };
        let (stop, stopped) = oneshot::channel::<()>();
        let service = VmServiceServer::new(self.clone());
        let server = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .tls_config(node_server_tls())
                .unwrap()
                .add_service(service)
                .serve_with_incoming_shutdown(incoming, async {
                    let _ = stopped.await;
                })
                .await
                .unwrap()
        });
        *self.server.lock().unwrap() = Some(Running { stop, server });
    }
}

/// A connection of the node's, which stalls once the node is frozen.
struct Freezable {
    stream: TcpStream,
    frozen: Arc<AtomicBool>,
}

impl Freezable {
    fn frozen(&self) -> bool {
        self.frozen.load(Ordering::SeqCst)
    }
}

impl Connected for Freezable {
    type ConnectInfo = TcpConnectInfo;

    fn connect_info(&self) -> Self::ConnectInfo {
        self.stream.connect_info()
    }
}

impl AsyncRead for Freezable {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.frozen() {
            return Poll::Pending;
        }
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Freezable {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.frozen() {
            return Poll::Pending;
        }
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.frozen() {
            return Poll::Pending;
        }
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// Serves a [`ForkingNode`] on 127.0.0.1, the address its certificate names,
/// and registers it as an UP host named `name`.
pub async fn add_forking_node(app: &TestApp, name: &str) -> (Uuid, ForkingNode) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let node = ForkingNode {
        port,
        created: Default::default(),
        forks: Default::default(),
        seed_forks: Default::default(),
        connections: Default::default(),
        frozen: Default::default(),
        server: Default::default(),
    };
    node.serve(listener);
    let host_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO hosts (id, name, address, port, host_user, status) \
         VALUES ($1, $2, '127.0.0.1', $3, 'root', 'UP')",
    )
    .bind(host_id)
    .bind(name)
    .bind(i32::from(port))
    .execute(&app.pool)
    .await
    .unwrap();
    (host_id, node)
}

/// `impl VmService` with `body`, and an `unimplemented` answer for each
/// method listed after it.
macro_rules! vm_service {
    ($node:ty { $($body:tt)* } $($method:ident($request:ty) -> $response:ty;)*) => {
        #[tonic::async_trait]
        impl VmService for $node {
            $($body)*
            $(
                async fn $method(
                    &self,
                    _: Request<$request>,
                ) -> Result<Response<$response>, Status> {
                    Err(Status::unimplemented(stringify!($method)))
                }
            )*
        }
    };
}

vm_service! {
    ForkingNode {
        type AttachConsoleStream =
            futures::stream::Empty<Result<node::ConsoleOutput, Status>>;

        async fn fork_vm(
            &self,
            request: Request<node::ForkVmRequest>,
        ) -> Result<Response<()>, Status> {
            self.forks.lock().unwrap().push(request.into_inner());
            Ok(Response::new(()))
        }

        async fn fork_seed(
            &self,
            request: Request<node::ForkVmRequest>,
        ) -> Result<Response<()>, Status> {
            self.seed_forks.lock().unwrap().push(request.into_inner());
            Ok(Response::new(()))
        }

        async fn create_vm(
            &self,
            request: Request<node::VmConfig>,
        ) -> Result<Response<node::VmState>, Status> {
            self.created.lock().unwrap().push(request.into_inner());
            Err(Status::unimplemented("create_vm"))
        }

        async fn import_erofs_image(
            &self,
            _: Request<node::ImportErofsImageRequest>,
        ) -> Result<Response<node::ImportErofsImageResponse>, Status> {
            Ok(Response::new(node::ImportErofsImageResponse {
                image_ref: EROFS_PINNED_REF.to_string(),
                digest: EROFS_PINNED_REF.split_once('@').unwrap().1.to_string(),
                size_bytes: 1 << 20,
            }))
        }

        async fn pause_vm(&self, _: Request<node::VmId>) -> Result<Response<()>, Status> {
            Ok(Response::new(()))
        }

        async fn resume_vm(&self, _: Request<node::VmId>) -> Result<Response<()>, Status> {
            Ok(Response::new(()))
        }

        async fn snapshot_vm(
            &self,
            _: Request<node::SnapshotVmRequest>,
        ) -> Result<Response<()>, Status> {
            Err(Status::invalid_argument(SNAPSHOT_REFUSAL))
        }
    }
    get_node_info(()) -> node::NodeInfo;
    start_vm(node::VmId) -> ();
    stop_vm(node::VmId) -> ();
    force_stop_vm(node::VmId) -> ();
    restore_vm(node::RestoreVmRequest) -> ();
    delete_snapshot(node::DeleteSnapshotRequest) -> ();
    delete_vm(node::VmId) -> ();
    receive_migration(node::ReceiveMigrationRequest) -> node::ReceiveMigrationResponse;
    send_migration(node::SendMigrationRequest) -> ();
    get_vm_info(node::VmId) -> node::VmState;
    list_vms(()) -> node::VmList;
    get_vm_counters(node::VmId) -> node::VmCounters;
    read_console_log(node::VmId) -> node::ConsoleLogResponse;
    exec_vm(node::ExecVmRequest) -> node::ExecVmResponse;
    wait_for_guest_agent(node::WaitForGuestAgentRequest) -> ();
    attach_console(tonic::Streaming<node::ConsoleInput>) -> Self::AttachConsoleStream;
    get_console_pty_path(node::VmId) -> node::ConsolePtyPathResponse;
    add_network_device(node::AddNetworkDeviceRequest) -> ();
    remove_network_device(node::RemoveDeviceRequest) -> ();
    add_disk_device(node::AddDiskDeviceRequest) -> ();
    remove_disk_device(node::RemoveDeviceRequest) -> ();
    add_device(node::AddDeviceRequest) -> ();
    remove_vfio_device(node::RemoveDeviceRequest) -> ();
    resize_vm(node::ResizeVmRequest) -> ();
    resize_disk(node::ResizeDiskRequest) -> ();
    probe_image_format(node::ProbeImageFormatRequest) -> node::ProbeImageFormatResponse;
    preflight_image(node::PreflightImageRequest) -> node::PreflightImageResponse;
    import_overlay_bd_image(node::ImportOverlayBdRequest) -> node::ImportOverlayBdResponse;
    attach_storage_pool(node::AttachStoragePoolRequest) -> node::AttachStoragePoolResponse;
    detach_storage_pool(node::DetachStoragePoolRequest) -> ();
    attach_network(node::AttachNetworkRequest) -> node::AttachNetworkResponse;
    detach_network(node::DetachNetworkRequest) -> node::DetachNetworkResponse;
    sync_network_isolation(node::SyncNetworkIsolationRequest) -> ();
    sync_vpc_overlays(node::SyncVpcOverlaysRequest) -> ();
    sync_vm_firewall(node::SyncVmFirewallRequest) -> ();
}
