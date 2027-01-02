//! A qarax-node that forks VMs and does little else, for what the control
//! plane does around a fork: it answers ForkVM and ForkSeed, keeping each
//! request, pauses and resumes VMs, suspends and wakes them, and copies and
//! takes suspended ones, keeping each request, unless told to fail to wake
//! them, refuses to snapshot or
//! checkpoint them for [`SNAPSHOT_REFUSAL`] unless told to take snapshots,
//! restores them, and refuses every other call. It also answers
//! ImportErofsImage with [`EROFS_PINNED_REF`], and keeps each CreateVM
//! request, for what the control plane asks a node to boot, refusing it
//! unless told to define VMs, which it boots only if told to, and each
//! VM it is told to delete, which it may have forgotten. It attaches storage
//! pools and networks, keeping their names, unless told to refuse them. It says
//! that no disk is locked, unless told to. It counts the connections it takes,
//! and restarts, stops answering without closing them, or is cut off, when told
//! to. Its guest agents answer each call with the next answer a test gave it ([`ForkingNode::answer_guest_call`]), and connect
//! to the server a test runs for them ([`ForkingNode::serve_in_guests`]).

use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use futures::{Stream, StreamExt};
use guest_protocol::{FrameDecoder, FrameKind, encode_frame};
use qarax::grpc_client::node::{
    self,
    file_transfer_service_server::{FileTransferService, FileTransferServiceServer},
    guest_call_input,
    return_suspended_vm_response::Outcome,
    vm_service_server::{VmService, VmServiceServer},
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tonic::transport::server::{Connected, TcpConnectInfo};
use tonic::{Request, Response, Status};
use uuid::Uuid;

use super::{TestApp, node_server_tls_for};

/// Why the node refuses snapshots, as a node refuses a VM with a disk it
/// can't capture.
pub const SNAPSHOT_REFUSAL: &str = "can't snapshot the VM with its disk vda: it is qcow2, whose metadata the hypervisor keeps in memory";

/// The pinned ref the node answers every ImportErofsImage with.
pub const EROFS_PINNED_REF: &str =
    "registry.invalid/img@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[derive(Clone)]
pub struct ForkingNode {
    address: String,
    port: u16,
    created: Arc<Mutex<Vec<node::VmConfig>>>,
    deleted: Arc<Mutex<Vec<String>>>,
    forks: Arc<Mutex<Vec<node::ForkVmRequest>>>,
    seed_forks: Arc<Mutex<Vec<node::ForkVmRequest>>>,
    snapshot_forks: Arc<Mutex<Vec<node::ForkSnapshotRequest>>>,
    erofs_imports: Arc<Mutex<Vec<node::ImportErofsImageRequest>>>,
    erofs_image_sha256: Arc<Mutex<String>>,
    preflights: Arc<Mutex<Vec<node::PreflightImageRequest>>>,
    create_disks: Arc<Mutex<Vec<node::CreateDiskRequest>>>,
    received_migrations: Arc<Mutex<Vec<node::ReceiveMigrationRequest>>>,
    sent_migrations: Arc<Mutex<Vec<node::SendMigrationRequest>>>,
    suspended: Arc<Mutex<Vec<String>>>,
    woken: Arc<Mutex<Vec<node::WakeVmRequest>>>,
    copied: Arc<Mutex<Vec<node::CopySuspendedVmRequest>>>,
    taken: Arc<Mutex<Vec<node::TakeSuspendedVmRequest>>>,
    return_outcome: Arc<Mutex<Option<Outcome>>>,
    checkpoints: Arc<Mutex<Vec<node::SnapshotVmRequest>>>,
    policies: Arc<Mutex<Vec<node::SyncVmPolicyRequest>>>,
    attachments: Arc<Mutex<Vec<String>>>,
    refuses_attachments: Arc<AtomicBool>,
    instance_id: Arc<Mutex<Uuid>>,
    connections: Arc<AtomicUsize>,
    frozen: Arc<AtomicBool>,
    defines_vms: Arc<AtomicBool>,
    forgot_vms: Arc<AtomicBool>,
    boots_vms: Arc<AtomicBool>,
    cut_off: Arc<AtomicBool>,
    disks_locked: Arc<AtomicBool>,
    takes_snapshots: Arc<AtomicBool>,
    fails_wakes: Arc<AtomicBool>,
    server: Arc<Mutex<Option<Running>>>,
    guest: Arc<Mutex<GuestAgent>>,
}

/// What the node's guest agents answer, and the calls they took.
#[derive(Default)]
struct GuestAgent {
    /// Each with how long the agent takes to give it.
    answers: VecDeque<(Duration, Vec<u8>)>,
    calls: Vec<GuestCall>,
    /// What listens on every port of every guest.
    server: Option<std::net::SocketAddr>,
}

/// A call a guest agent took: the VM, its request, and the bytes of a file
/// sent after it.
#[derive(Debug, Clone)]
pub struct GuestCall {
    pub vm_id: String,
    pub request: serde_json::Value,
    pub upload: Vec<u8>,
    /// Whether the file's bytes came to their end frame.
    pub upload_ended: bool,
}

/// An agent's reply frame.
pub fn reply(value: serde_json::Value) -> Vec<u8> {
    encode_frame(FrameKind::Reply, &serde_json::to_vec(&value).unwrap())
}

/// An agent's error frame of `kind`.
pub fn agent_error(kind: &str) -> Vec<u8> {
    let error = serde_json::json!({ "kind": kind, "message": format!("the agent says {kind}") });
    encode_frame(FrameKind::Error, &serde_json::to_vec(&error).unwrap())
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

    /// The IDs of the VMs it was told to delete, oldest first.
    pub fn deleted(&self) -> Vec<String> {
        self.deleted.lock().unwrap().clone()
    }

    /// Wait until it was told to delete `vm_id`, and no other VM.
    pub async fn wait_until_deleted(&self, vm_id: Uuid) {
        // The control plane looks for stale copies of VMs every 5 s.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while self.deleted().is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the node still has VM {vm_id}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(self.deleted(), [vm_id.to_string()]);
    }

    /// The ForkVM requests it has answered, oldest first.
    pub fn forks(&self) -> Vec<node::ForkVmRequest> {
        self.forks.lock().unwrap().clone()
    }

    /// The ForkSeed requests it has answered, oldest first.
    pub fn seed_forks(&self) -> Vec<node::ForkVmRequest> {
        self.seed_forks.lock().unwrap().clone()
    }

    /// The ForkSnapshot requests it has answered, oldest first.
    pub fn snapshot_forks(&self) -> Vec<node::ForkSnapshotRequest> {
        self.snapshot_forks.lock().unwrap().clone()
    }

    /// The ImportErofsImage requests it has answered, oldest first.
    pub fn erofs_imports(&self) -> Vec<node::ImportErofsImageRequest> {
        self.erofs_imports.lock().unwrap().clone()
    }

    /// The PreflightImage requests it has answered, oldest first.
    pub fn preflights(&self) -> Vec<node::PreflightImageRequest> {
        self.preflights.lock().unwrap().clone()
    }

    /// The CreateDisk requests it has answered, oldest first.
    pub fn create_disks(&self) -> Vec<node::CreateDiskRequest> {
        self.create_disks.lock().unwrap().clone()
    }

    /// The ReceiveMigration requests it has answered, oldest first.
    pub fn received_migrations(&self) -> Vec<node::ReceiveMigrationRequest> {
        self.received_migrations.lock().unwrap().clone()
    }

    /// The SendMigration requests it has answered, oldest first.
    pub fn sent_migrations(&self) -> Vec<node::SendMigrationRequest> {
        self.sent_migrations.lock().unwrap().clone()
    }

    /// The IDs of the VMs it was told to suspend, oldest first.
    pub fn suspended(&self) -> Vec<String> {
        self.suspended.lock().unwrap().clone()
    }

    /// The CheckpointVM requests it has answered, oldest first.
    pub fn checkpoints(&self) -> Vec<node::SnapshotVmRequest> {
        self.checkpoints.lock().unwrap().clone()
    }

    /// The WakeVM requests it has answered, oldest first.
    pub fn woken(&self) -> Vec<node::WakeVmRequest> {
        self.woken.lock().unwrap().clone()
    }

    /// The CopySuspendedVM requests it has answered, oldest first.
    pub fn copied(&self) -> Vec<node::CopySuspendedVmRequest> {
        self.copied.lock().unwrap().clone()
    }

    /// The TakeSuspendedVM requests it has answered, oldest first.
    pub fn taken(&self) -> Vec<node::TakeSuspendedVmRequest> {
        self.taken.lock().unwrap().clone()
    }

    /// The SyncVmPolicy requests it has taken, oldest first.
    pub fn policies(&self) -> Vec<node::SyncVmPolicyRequest> {
        self.policies.lock().unwrap().clone()
    }

    /// Answer the next guest call with `bytes`, as the agent would send them.
    /// A call with no answer given fails as one to an agent that doesn't
    /// answer.
    pub fn answer_guest_call(&self, bytes: Vec<u8>) {
        self.answer_guest_call_after(Duration::ZERO, bytes);
    }

    /// [`Self::answer_guest_call`], `delay` after the call comes.
    pub fn answer_guest_call_after(&self, delay: Duration, bytes: Vec<u8>) {
        self.guest.lock().unwrap().answers.push_back((delay, bytes));
    }

    /// Have `server` listen on every port of its guests.
    pub fn serve_in_guests(&self, server: std::net::SocketAddr) {
        self.guest.lock().unwrap().server = Some(server);
    }

    /// The guest calls it has passed on, oldest first.
    pub fn guest_calls(&self) -> Vec<GuestCall> {
        self.guest.lock().unwrap().calls.clone()
    }

    /// The connections it has taken.
    pub fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    /// Stop, closing its connections, as a node does when it restarts, and
    /// serve again on the same port a moment later.
    pub async fn restart(&self) {
        self.restart_unnoticed();
        let Running { stop, server } = self.server.lock().unwrap().take().unwrap();
        stop.send(()).unwrap();
        server.await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        self.serve(
            TcpListener::bind((self.address.as_str(), self.port))
                .await
                .unwrap(),
        );
    }

    /// Be another run of the node, as after a restart so quick that it answers
    /// every probe.
    pub fn restart_unnoticed(&self) {
        *self.instance_id.lock().unwrap() = Uuid::new_v4();
    }

    /// The storage pools, by ID, and networks, by bridge, that it was asked to
    /// attach, oldest first.
    pub fn attachments(&self) -> Vec<String> {
        self.attachments.lock().unwrap().clone()
    }

    /// Fail to attach storage pools and networks, or no longer.
    pub fn refuse_attachments(&self, refuse: bool) {
        self.refuses_attachments.store(refuse, Ordering::SeqCst);
    }

    fn attach(&self, name: String) -> Result<(), Status> {
        self.attachments.lock().unwrap().push(name);
        if self.refuses_attachments.load(Ordering::SeqCst) {
            return Err(Status::internal("the node refuses it"));
        }
        Ok(())
    }

    /// Override the EROFS image byte SHA-256 returned by ImportErofsImage.
    pub fn set_erofs_image_sha256(&self, sha256: &str) {
        *self.erofs_image_sha256.lock().unwrap() = sha256.to_string();
    }

    /// Stop reading and writing on its connections without closing them, as
    /// a host that is powered off or cut off the network.
    pub fn freeze(&self) {
        self.frozen.store(true, Ordering::SeqCst);
    }

    /// Define the VMs it is asked to create, which it then fails to boot, as
    /// a node whose hypervisor can't take a disk's lock.
    pub fn define_vms(&self) {
        self.defines_vms.store(true, Ordering::SeqCst);
    }

    /// Boot the VMs it defines, and say of every VM that it runs.
    pub fn boot_vms(&self) {
        self.boots_vms.store(true, Ordering::SeqCst);
    }

    /// Have none of the VMs it is asked about or told to stop or delete, but
    /// for those it defined itself, as a node that restarted and found its
    /// VMs' hypervisors dead.
    pub fn forget_vms(&self) {
        self.forgot_vms.store(true, Ordering::SeqCst);
    }

    fn check_has(&self, vm_id: &str) -> Result<(), Status> {
        let defined = self.defines_vms.load(Ordering::SeqCst)
            && self.created().iter().any(|vm| vm.vm_id == vm_id);
        if self.forgot_vms.load(Ordering::SeqCst) && !defined {
            return Err(Status::not_found(format!("VM {vm_id} not found")));
        }
        Ok(())
    }

    /// Fail the control plane's probe of whether it is up, and what it is told
    /// to delete, as a host that the control plane can't reach.
    pub fn cut_off(&self) {
        self.cut_off.store(true, Ordering::SeqCst);
    }

    /// Answer again after [`Self::cut_off`].
    pub fn reconnect(&self) {
        self.cut_off.store(false, Ordering::SeqCst);
    }

    fn check_reachable(&self) -> Result<(), Status> {
        if self.cut_off.load(Ordering::SeqCst) {
            return Err(Status::unavailable("the node is cut off"));
        }
        Ok(())
    }

    /// Say of every disk whether it is locked, as a VM that runs on some host
    /// locks its own.
    pub fn set_disks_locked(&self, locked: bool) {
        self.disks_locked.store(locked, Ordering::SeqCst);
    }

    /// Fail to wake the VMs it is told to.
    pub fn fail_wakes(&self) {
        self.fails_wakes.store(true, Ordering::SeqCst);
    }

    /// Fail to wake the VMs it is told to, and then say with `outcome` what
    /// became of them, or not answer that either.
    pub fn fail_wakes_with(&self, outcome: Option<Outcome>) {
        self.fail_wakes();
        *self.return_outcome.lock().unwrap() = outcome;
    }

    /// Take the snapshots and checkpoints it is asked for.
    pub fn take_snapshots(&self) {
        self.takes_snapshots.store(true, Ordering::SeqCst);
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
        let transfer_service = FileTransferServiceServer::new(self.clone());
        let tls = node_server_tls_for(&self.address);
        let server = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .tls_config(tls)
                .unwrap()
                .add_service(service)
                .add_service(transfer_service)
                .serve_with_incoming_shutdown(incoming, async {
                    let _ = stopped.await;
                })
                .await
                .unwrap()
        });
        *self.server.lock().unwrap() = Some(Running { stop, server });
    }
}

/// The next bytes of a guest call from its caller; None once it has sent all.
async fn next_data(
    input: &mut tonic::Streaming<node::GuestCallInput>,
) -> Result<Option<Vec<u8>>, Status> {
    match input.message().await?.map(|message| message.input) {
        Some(Some(guest_call_input::Input::Data(data))) => Ok(Some(data)),
        Some(_) => Err(Status::invalid_argument("a call opens once")),
        None => Ok(None),
    }
}

/// A guest agent's connection to `server` for a caller that sent `early` after
/// its request, and goes on in `input`: what the agent sends the caller.
async fn connect(
    server: std::net::SocketAddr,
    early: Vec<u8>,
    mut input: tonic::Streaming<node::GuestCallInput>,
) -> Pin<Box<dyn Stream<Item = Result<node::GuestCallOutput, Status>> + Send>> {
    let (mut from_server, mut to_server) = TcpStream::connect(server).await.unwrap().into_split();
    let sending = tokio::spawn(async move {
        let mut frames = FrameDecoder::default();
        frames.push(&early);
        loop {
            while let Some(frame) = frames.next_frame().unwrap() {
                match frame.kind {
                    FrameKind::Data => to_server.write_all(&frame.payload).await.unwrap(),
                    FrameKind::End => to_server.shutdown().await.unwrap(),
                    kind => panic!("a {kind:?} frame from the caller"),
                }
            }
            match next_data(&mut input).await {
                Ok(Some(data)) => frames.push(&data),
                _ => break,
            }
        }
    });
    Box::pin(async_stream::stream! {
        let output = |data| Ok(node::GuestCallOutput { data });
        yield output(encode_frame(FrameKind::Reply, b"null"));
        let mut buf = vec![0; 4096];
        while let Ok(read @ 1..) = from_server.read(&mut buf).await {
            // With a keepalive before each, as when the server is slow.
            yield output(encode_frame(FrameKind::Data, b""));
            yield output(encode_frame(FrameKind::Data, &buf[..read]));
        }
        yield output(encode_frame(FrameKind::End, b""));
        sending.abort();
    })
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
    add_forking_node_at(app, name, "127.0.0.1").await
}

/// Serves a [`ForkingNode`] on `address` (must be in `NODE_TLS_DIR`, e.g.
/// `127.0.0.1` or `127.0.0.2`) and registers it as an UP host named `name`.
pub async fn add_forking_node_at(app: &TestApp, name: &str, address: &str) -> (Uuid, ForkingNode) {
    let listener = TcpListener::bind((address, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let node = ForkingNode {
        address: address.to_string(),
        port,
        created: Default::default(),
        deleted: Default::default(),
        forks: Default::default(),
        seed_forks: Default::default(),
        snapshot_forks: Default::default(),
        erofs_imports: Default::default(),
        erofs_image_sha256: Arc::new(Mutex::new(format!("sha256:{}", "aa".repeat(32)))),
        preflights: Default::default(),
        create_disks: Default::default(),
        received_migrations: Default::default(),
        sent_migrations: Default::default(),
        suspended: Default::default(),
        woken: Default::default(),
        copied: Default::default(),
        taken: Default::default(),
        return_outcome: Default::default(),
        checkpoints: Default::default(),
        policies: Default::default(),
        attachments: Default::default(),
        refuses_attachments: Default::default(),
        instance_id: Arc::new(Mutex::new(Uuid::new_v4())),
        connections: Default::default(),
        frozen: Default::default(),
        defines_vms: Default::default(),
        forgot_vms: Default::default(),
        boots_vms: Default::default(),
        cut_off: Default::default(),
        disks_locked: Default::default(),
        takes_snapshots: Default::default(),
        fails_wakes: Default::default(),
        server: Default::default(),
        guest: Default::default(),
    };
    node.serve(listener);
    let host_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO hosts (id, name, address, port, host_user, status) \
         VALUES ($1, $2, $3, $4, 'root', 'UP')",
    )
    .bind(host_id)
    .bind(name)
    .bind(address)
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
        type GuestCallStream =
            Pin<Box<dyn Stream<Item = Result<node::GuestCallOutput, Status>> + Send>>;

        async fn guest_call(
            &self,
            request: Request<tonic::Streaming<node::GuestCallInput>>,
        ) -> Result<Response<Self::GuestCallStream>, Status> {
            let mut input = request.into_inner();
            let Some(guest_call_input::Input::Open(open)) =
                input.message().await?.and_then(|message| message.input)
            else {
                return Err(Status::invalid_argument("a call starts with its open"));
            };
            let mut sent = Vec::new();
            let newline = loop {
                let Some(data) = next_data(&mut input).await? else {
                    return Err(Status::invalid_argument("a call's request follows its open"));
                };
                sent.extend(data);
                if let Some(newline) = sent.iter().position(|&byte| byte == b'\n') {
                    break newline;
                }
            };
            let request: serde_json::Value = serde_json::from_slice(&sent[..newline]).unwrap();
            if request["op"] == "connect" {
                let server = {
                    let mut guest = self.guest.lock().unwrap();
                    guest.calls.push(GuestCall {
                        vm_id: open.vm_id,
                        request,
                        upload: vec![],
                        upload_ended: false,
                    });
                    guest.server
                };
                let early = sent.split_off(newline + 1);
                return Ok(Response::new(match server {
                    Some(server) => connect(server, early, input).await,
                    None => {
                        let data = agent_error("refused");
                        Box::pin(futures::stream::iter([Ok(node::GuestCallOutput { data })]))
                    }
                }));
            }
            // All else the caller sends, which ends before the agent answers.
            while let Some(data) = next_data(&mut input).await? {
                sent.extend(data);
            }
            let mut frames = FrameDecoder::default();
            frames.push(&sent[newline + 1..]);
            let (mut upload, mut upload_ended) = (Vec::new(), false);
            while let Some(frame) = frames.next_frame().unwrap() {
                match frame.kind {
                    FrameKind::Data => upload.extend(frame.payload),
                    FrameKind::End => upload_ended = true,
                    kind => panic!("a {kind:?} frame from the caller"),
                }
            }
            let answer = {
                let mut guest = self.guest.lock().unwrap();
                guest.calls.push(GuestCall {
                    vm_id: open.vm_id,
                    request,
                    upload,
                    upload_ended,
                });
                guest.answers.pop_front()
            };
            let (delay, answer) =
                answer.ok_or_else(|| Status::unavailable("the guest agent did not answer"))?;
            tokio::time::sleep(delay).await;
            // A few bytes at a time, as a node passes on what it reads, which
            // splits frames anywhere.
            let chunks: Vec<_> = answer
                .chunks(5)
                .map(|chunk| node::GuestCallOutput {
                    data: chunk.to_vec(),
                })
                .collect();
            Ok(Response::new(Box::pin(futures::stream::iter(chunks).map(Ok))))
        }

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

        async fn fork_snapshot(
            &self,
            request: Request<node::ForkSnapshotRequest>,
        ) -> Result<Response<()>, Status> {
            self.snapshot_forks
                .lock()
                .unwrap()
                .push(request.into_inner());
            Ok(Response::new(()))
        }

        async fn create_vm(
            &self,
            request: Request<node::VmConfig>,
        ) -> Result<Response<node::VmState>, Status> {
            self.created.lock().unwrap().push(request.into_inner());
            if self.defines_vms.load(Ordering::SeqCst) {
                return Ok(Response::new(node::VmState::default()));
            }
            Err(Status::unimplemented("create_vm"))
        }

        async fn start_vm(&self, _: Request<node::VmId>) -> Result<Response<()>, Status> {
            if self.boots_vms.load(Ordering::SeqCst) {
                return Ok(Response::new(()));
            }
            Err(Status::unimplemented("start_vm"))
        }

        async fn get_vm_info(
            &self,
            request: Request<node::VmId>,
        ) -> Result<Response<node::VmState>, Status> {
            self.check_has(&request.into_inner().id)?;
            if self.boots_vms.load(Ordering::SeqCst) {
                return Ok(Response::new(node::VmState {
                    status: node::VmStatus::Running as i32,
                    ..Default::default()
                }));
            }
            Err(Status::unimplemented("get_vm_info"))
        }

        async fn list_vm_statuses(
            &self,
            _: Request<()>,
        ) -> Result<Response<node::VmStatuses>, Status> {
            // Until it forgets the VMs it was never asked to define, it has
            // them but can't name them.
            if !self.forgot_vms.load(Ordering::SeqCst) {
                return Err(Status::unimplemented("list_vm_statuses"));
            }
            let status = if self.boots_vms.load(Ordering::SeqCst) {
                node::VmStatus::Running
            } else {
                node::VmStatus::Created
            };
            let defined = self.created().into_iter();
            Ok(Response::new(node::VmStatuses {
                statuses: defined.map(|vm| (vm.vm_id, status as i32)).collect(),
            }))
        }

        async fn is_disk_locked(
            &self,
            _: Request<node::IsDiskLockedRequest>,
        ) -> Result<Response<node::IsDiskLockedResponse>, Status> {
            Ok(Response::new(node::IsDiskLockedResponse {
                locked: self.disks_locked.load(Ordering::SeqCst),
            }))
        }

        async fn delete_vm(&self, request: Request<node::VmId>) -> Result<Response<()>, Status> {
            self.check_reachable()?;
            let vm_id = request.into_inner().id;
            self.deleted.lock().unwrap().push(vm_id.clone());
            self.check_has(&vm_id)?;
            Ok(Response::new(()))
        }

        async fn stop_vm(&self, request: Request<node::VmId>) -> Result<Response<()>, Status> {
            self.check_has(&request.into_inner().id)?;
            Ok(Response::new(()))
        }

        async fn force_stop_vm(&self, _: Request<node::VmId>) -> Result<Response<()>, Status> {
            Ok(Response::new(()))
        }

        async fn suspend_vm(&self, request: Request<node::VmId>) -> Result<Response<()>, Status> {
            self.suspended.lock().unwrap().push(request.into_inner().id);
            Ok(Response::new(()))
        }

        async fn wake_vm(
            &self,
            request: Request<node::WakeVmRequest>,
        ) -> Result<Response<()>, Status> {
            if self.fails_wakes.load(Ordering::SeqCst) {
                return Err(Status::internal("no TAP for the VM"));
            }
            self.woken.lock().unwrap().push(request.into_inner());
            Ok(Response::new(()))
        }

        async fn copy_suspended_vm(
            &self,
            request: Request<node::CopySuspendedVmRequest>,
        ) -> Result<Response<()>, Status> {
            self.copied.lock().unwrap().push(request.into_inner());
            Ok(Response::new(()))
        }

        async fn take_suspended_vm(
            &self,
            request: Request<node::TakeSuspendedVmRequest>,
        ) -> Result<Response<()>, Status> {
            self.taken.lock().unwrap().push(request.into_inner());
            Ok(Response::new(()))
        }

        async fn return_suspended_vm(
            &self,
            _: Request<node::ReturnSuspendedVmRequest>,
        ) -> Result<Response<node::ReturnSuspendedVmResponse>, Status> {
            let outcome = *self.return_outcome.lock().unwrap();
            let outcome = outcome.ok_or_else(|| Status::unavailable("the node went away"))?;
            Ok(Response::new(node::ReturnSuspendedVmResponse {
                outcome: outcome.into(),
            }))
        }

        async fn checkpoint_vm(
            &self,
            request: Request<node::SnapshotVmRequest>,
        ) -> Result<Response<()>, Status> {
            if !self.takes_snapshots.load(Ordering::SeqCst) {
                return Err(Status::invalid_argument(SNAPSHOT_REFUSAL));
            }
            self.checkpoints.lock().unwrap().push(request.into_inner());
            Ok(Response::new(()))
        }

        async fn import_erofs_image(
            &self,
            request: Request<node::ImportErofsImageRequest>,
        ) -> Result<Response<node::ImportErofsImageResponse>, Status> {
            self.erofs_imports.lock().unwrap().push(request.into_inner());
            let image_sha256 = self.erofs_image_sha256.lock().unwrap().clone();
            Ok(Response::new(node::ImportErofsImageResponse {
                image_ref: EROFS_PINNED_REF.to_string(),
                digest: EROFS_PINNED_REF.split_once('@').unwrap().1.to_string(),
                size_bytes: 1 << 20,
                image_sha256,
            }))
        }

        async fn preflight_image(
            &self,
            request: Request<node::PreflightImageRequest>,
        ) -> Result<Response<node::PreflightImageResponse>, Status> {
            let req = request.into_inner();
            let architecture = req.architecture.clone();
            self.preflights.lock().unwrap().push(req);
            Ok(Response::new(node::PreflightImageResponse {
                bootable: true,
                resolved_image_ref: EROFS_PINNED_REF.to_string(),
                architecture,
                checks: vec![node::PreflightCheck {
                    name: "erofs_import".to_string(),
                    ok: true,
                    detail: "ok".to_string(),
                }],
            }))
        }

        async fn get_node_info(
            &self,
            _: Request<()>,
        ) -> Result<Response<node::NodeInfo>, Status> {
            self.check_reachable()?;
            Ok(Response::new(node::NodeInfo {
                hostname: "forking-node".to_string(),
                cloud_hypervisor_version: "v55.0".to_string(),
                kernel_version: "6.16".to_string(),
                architecture: "x86_64".to_string(),
                erofs_image_boot: true,
                migration_tls: false,
                instance_id: self.instance_id.lock().unwrap().to_string(),
                ..Default::default()
            }))
        }

        async fn receive_migration(
            &self,
            request: Request<node::ReceiveMigrationRequest>,
        ) -> Result<Response<node::ReceiveMigrationResponse>, Status> {
            self.received_migrations
                .lock()
                .unwrap()
                .push(request.into_inner());
            Ok(Response::new(node::ReceiveMigrationResponse {
                receiver_url: "tcp:0.0.0.0:49152".to_string(),
            }))
        }

        async fn send_migration(
            &self,
            request: Request<node::SendMigrationRequest>,
        ) -> Result<Response<()>, Status> {
            self.sent_migrations
                .lock()
                .unwrap()
                .push(request.into_inner());
            Ok(Response::new(()))
        }

        async fn sync_vm_policy(
            &self,
            request: Request<node::SyncVmPolicyRequest>,
        ) -> Result<Response<()>, Status> {
            self.policies.lock().unwrap().push(request.into_inner());
            Ok(Response::new(()))
        }

        async fn attach_storage_pool(
            &self,
            request: Request<node::AttachStoragePoolRequest>,
        ) -> Result<Response<node::AttachStoragePoolResponse>, Status> {
            self.attach(request.into_inner().pool_id)?;
            Ok(Response::new(node::AttachStoragePoolResponse {
                success: true,
                message: String::new(),
            }))
        }

        async fn attach_network(
            &self,
            request: Request<node::AttachNetworkRequest>,
        ) -> Result<Response<node::AttachNetworkResponse>, Status> {
            self.attach(request.into_inner().bridge_name)?;
            Ok(Response::new(node::AttachNetworkResponse::default()))
        }

        async fn sync_network_isolation(
            &self,
            _: Request<node::SyncNetworkIsolationRequest>,
        ) -> Result<Response<()>, Status> {
            Ok(Response::new(()))
        }

        async fn sync_vpc_overlays(
            &self,
            _: Request<node::SyncVpcOverlaysRequest>,
        ) -> Result<Response<()>, Status> {
            Ok(Response::new(()))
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
            if self.takes_snapshots.load(Ordering::SeqCst) {
                return Ok(Response::new(()));
            }
            Err(Status::invalid_argument(SNAPSHOT_REFUSAL))
        }

        async fn restore_vm(
            &self,
            _: Request<node::RestoreVmRequest>,
        ) -> Result<Response<()>, Status> {
            Ok(Response::new(()))
        }
    }
    delete_snapshot(node::DeleteSnapshotRequest) -> ();
    get_vm_counters(node::VmId) -> node::VmCounters;
    read_console_log(node::VmId) -> node::ConsoleLogResponse;
    wait_for_guest_agent(node::WaitForGuestAgentRequest) -> ();
    attach_console(tonic::Streaming<node::ConsoleInput>) -> Self::AttachConsoleStream;
    add_network_device(node::AddNetworkDeviceRequest) -> ();
    remove_network_device(node::RemoveDeviceRequest) -> ();
    add_disk_device(node::AddDiskDeviceRequest) -> ();
    remove_disk_device(node::RemoveDeviceRequest) -> ();
    resize_vm(node::ResizeVmRequest) -> ();
    resize_disk(node::ResizeDiskRequest) -> ();
    probe_image_format(node::ProbeImageFormatRequest) -> node::ProbeImageFormatResponse;
    detach_storage_pool(node::DetachStoragePoolRequest) -> ();
    detach_network(node::DetachNetworkRequest) -> node::DetachNetworkResponse;
}

#[tonic::async_trait]
impl FileTransferService for ForkingNode {
    type CreateDiskStream =
        Pin<Box<dyn Stream<Item = Result<node::TransferResponse, Status>> + Send>>;

    async fn download_file(
        &self,
        _: Request<node::DownloadFileRequest>,
    ) -> Result<Response<node::TransferResponse>, Status> {
        Err(Status::unimplemented("download_file"))
    }

    async fn copy_file(
        &self,
        _: Request<node::CopyFileRequest>,
    ) -> Result<Response<node::TransferResponse>, Status> {
        Err(Status::unimplemented("copy_file"))
    }

    async fn create_disk(
        &self,
        request: Request<node::CreateDiskRequest>,
    ) -> Result<Response<Self::CreateDiskStream>, Status> {
        let req = request.into_inner();
        let bytes_written = req.size_bytes;
        self.create_disks.lock().unwrap().push(req);
        let msg = node::TransferResponse {
            transfer_id: String::new(),
            success: true,
            bytes_written,
            error: String::new(),
            is_final: true,
        };
        Ok(Response::new(Box::pin(futures::stream::iter([Ok(msg)]))))
    }

    async fn delete_storage_files(
        &self,
        _: Request<node::DeleteStorageFilesRequest>,
    ) -> Result<Response<node::DeleteStorageFilesResponse>, Status> {
        Ok(Response::new(node::DeleteStorageFilesResponse {}))
    }
}
