use clap::Parser;
use std::path::PathBuf;
use std::sync::Arc;
use tonic::transport::Server;
#[cfg(not(feature = "otel"))]
use tracing::Level;
use tracing::{error, info};

#[cfg(feature = "dhat-heap")]
#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

use qarax_node::cloud_hypervisor::{MigrationTlsDir, VmManager};
use qarax_node::erofs::{ErofsImages, LazyImages, check_mkfs_erofs};
use qarax_node::firecracker::FirecrackerManager;
use qarax_node::image_boot::ImageBoot;
use qarax_node::overlaybd::OverlayBdManager;
use qarax_node::rpc::node::StoragePoolKind;
use qarax_node::rpc::node::file_transfer_service_server::FileTransferServiceServer;
use qarax_node::rpc::node::snapshot_copy_service_server::SnapshotCopyServiceServer;
use qarax_node::rpc::node::vm_service_server::VmServiceServer;
use qarax_node::services::file_transfer::FileTransferServiceImpl;
use qarax_node::services::snapshot_copy::SnapshotCopyServiceImpl;
use qarax_node::services::vm::VmServiceImpl;
use qarax_node::storage::StorageBackendRegistry;
use qarax_node::storage::block::BlockBackend;
use qarax_node::storage::local::LocalBackend;
use qarax_node::storage::nfs::NfsBackend;
use qarax_node::storage::overlaybd::OverlayBdBackend;
use qarax_node::vmm::VmmManager;

#[derive(Parser, Debug)]
#[clap(
    name = "qarax-node",
    about = "qarax data plane - manages VMs using Cloud Hypervisor and Firecracker",
    rename_all = "kebab-case",
    rename_all_env = "screaming-snake"
)]
pub struct Args {
    /// Port to listen on
    #[clap(short, long, default_value = "50051")]
    port: u16,

    /// Runtime directory for VM sockets and logs
    #[clap(long, default_value = "/var/lib/qarax/vms")]
    runtime_dir: PathBuf,

    /// Path to cloud-hypervisor binary
    #[clap(long, default_value = "/usr/local/bin/cloud-hypervisor")]
    cloud_hypervisor_binary: PathBuf,

    /// Path to qarax-init binary (injected into OCI VMs as the init process)
    #[clap(long, default_value = "/usr/local/bin/qarax-init")]
    qarax_init_binary: PathBuf,

    /// Path to convertor binary (OverlayBD image converter from accelerated-container-image)
    #[clap(long, default_value = "/opt/overlaybd/snapshotter/convertor")]
    convertor_binary: PathBuf,

    /// A registry (host or host:port) to pull images from over plain HTTP,
    /// such as a local test registry; repeat it for more. Registries on
    /// localhost or 127.0.0.1 always are.
    #[clap(
        long = "insecure-registry",
        env = "INSECURE_REGISTRIES",
        value_delimiter = ','
    )]
    insecure_registries: Vec<String>,

    /// Directory for OverlayBD cache and per-VM config files
    #[clap(long, default_value = "/var/lib/qarax/overlaybd")]
    overlaybd_cache_dir: PathBuf,

    /// Path to mkfs.erofs (erofs-utils), which flattens OCI images for VMs
    /// that boot them from EROFS (enables that when present, with qarax-init)
    #[clap(long, default_value = "/usr/bin/mkfs.erofs")]
    mkfs_erofs_binary: PathBuf,

    /// Directory for the EROFS images of OCI images
    #[clap(long, default_value = "/var/lib/qarax/erofs")]
    erofs_image_dir: PathBuf,

    /// Optional maximum disk budget in bytes for cached EROFS images; when set,
    /// oldest unreferenced `.erofs` images are evicted periodically to stay
    /// within budget.
    #[clap(long, env = "EROFS_CACHE_MAX_BYTES")]
    erofs_cache_max_bytes: Option<u64>,

    /// Path to firecracker binary (enables Firecracker backend when present)
    #[clap(long, default_value = "/usr/local/bin/firecracker")]
    firecracker_binary: PathBuf,

    /// Seconds a Cloud Hypervisor guest gets to power off after a stop presses
    /// its ACPI power button, before it is forced off
    #[clap(long, default_value = "30")]
    graceful_stop_timeout_secs: u64,

    /// Directory with the migration CA (ca-cert.pem), this node's server
    /// certificate (server-cert.pem, server-key.pem; valid for the address the
    /// node is registered under) and a client certificate (client-cert.pem,
    /// client-key.pem). Live migrations in and out use TLS when it is set.
    #[clap(long)]
    migration_tls_dir: Option<PathBuf>,

    /// Directory with this node's TLS files: server-cert.pem and
    /// server-key.pem (valid for the address the node is registered under),
    /// ca-cert.pem, the CA that issued the control plane's client
    /// certificate and the other nodes', and client-cert.pem and
    /// client-key.pem, which the node presents to other nodes' NBD servers.
    /// The gRPC API and the NBD server only serve clients with a certificate
    /// from that CA.
    #[clap(long, default_value = "/etc/qarax-node/tls")]
    tls_dir: PathBuf,

    /// Port of the NBD server, from which other nodes copy backups
    #[clap(long, default_value_t = qarax_node::services::snapshot_copy::DEFAULT_NBD_PORT)]
    nbd_port: u16,

    /// Enable OpenTelemetry export
    #[clap(long, default_value = "false", env = "OTEL_ENABLED")]
    otel_enabled: bool,

    /// OTLP HTTP endpoint
    #[clap(
        long,
        default_value = "http://localhost:4318",
        env = "OTEL_EXPORTER_OTLP_ENDPOINT"
    )]
    otel_endpoint: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(feature = "dhat-heap")]
    let _profiler = dhat::Profiler::new_heap();

    let args = Args::parse();

    // Optionally initialize OpenTelemetry before tracing subscriber
    #[cfg(feature = "otel")]
    let _otel_guard = if args.otel_enabled {
        let otel_config = common::otel::OtelConfig {
            service_name: "qarax-node".to_string(),
            service_version: env!("CARGO_PKG_VERSION").to_string(),
            otlp_endpoint: args.otel_endpoint.clone(),
        };
        match common::otel::init_providers(otel_config) {
            Ok(guard) => {
                eprintln!("OpenTelemetry enabled, exporting to {}", args.otel_endpoint);
                Some(guard)
            }
            Err(e) => {
                eprintln!("Failed to initialize OpenTelemetry: {e}");
                None
            }
        }
    } else {
        None
    };

    // Initialize tracing (with OTel layer when enabled)
    #[cfg(feature = "otel")]
    {
        let subscriber =
            common::telemtry::get_subscriber("qarax-node".into(), "info".into(), std::io::stdout);
        common::telemtry::init_subscriber(subscriber);
    }
    #[cfg(not(feature = "otel"))]
    {
        tracing_subscriber::fmt().with_max_level(Level::INFO).init();
    }

    // Before anything else, so a node without its certificates fails at once.
    let tls = qarax_node::tls::server_tls_config(&args.tls_dir)?;

    let addr = format!("0.0.0.0:{}", args.port).parse()?;

    info!("qarax-node starting on {}", addr);
    info!("Runtime directory: {}", args.runtime_dir.display());
    info!(
        "Cloud Hypervisor binary: {}",
        args.cloud_hypervisor_binary.display()
    );
    info!("qarax-init binary: {}", args.qarax_init_binary.display());
    info!("convertor binary: {}", args.convertor_binary.display());
    info!(
        "OverlayBD cache dir: {}",
        args.overlaybd_cache_dir.display()
    );

    // Ensure directories exist
    tokio::fs::create_dir_all(&args.runtime_dir).await?;
    tokio::fs::create_dir_all(&args.overlaybd_cache_dir).await?;
    qarax_node::vmm::seed::remove_stale_snapshots(&args.runtime_dir).await;

    // Build OverlayBdManager if convertor binary is present
    let overlaybd_manager = if args.convertor_binary.exists() {
        info!("convertor found — OverlayBD lazy image boot enabled");
        let mgr = Arc::new(OverlayBdManager::new(
            &args.convertor_binary,
            &args.overlaybd_cache_dir,
            args.insecure_registries.clone(),
        ));
        mgr.recover().await;
        Some(mgr)
    } else {
        info!(
            "convertor not found at {} — OverlayBD disabled",
            args.convertor_binary.display()
        );
        None
    };

    // Build storage backend registry
    let qarax_init_binary = if args.qarax_init_binary.exists() {
        Some(args.qarax_init_binary.clone())
    } else {
        info!(
            "qarax-init not found at {} — init injection disabled",
            args.qarax_init_binary.display()
        );
        None
    };

    // Booting OCI images from EROFS takes mkfs.erofs, to make the images, and
    // qarax-init, for the VMs' initramfs.
    let image_boot = match (
        &qarax_init_binary,
        check_mkfs_erofs(&args.mkfs_erofs_binary).await,
    ) {
        (Some(qarax_init), Ok(())) => {
            tokio::fs::create_dir_all(&args.erofs_image_dir).await?;
            info!(
                "EROFS image boot enabled with {}, images in {}",
                args.mkfs_erofs_binary.display(),
                args.erofs_image_dir.display()
            );
            let lazy = match LazyImages::detect() {
                Ok(lazy) => {
                    info!(
                        "Lazy EROFS images enabled: images from the cache registry are served over ublk while they download"
                    );
                    Some(lazy)
                }
                Err(e) => {
                    info!("Lazy EROFS images disabled: {e}");
                    None
                }
            };
            let images = Arc::new(
                ErofsImages::new(
                    args.erofs_image_dir.clone(),
                    args.mkfs_erofs_binary.clone(),
                    args.insecure_registries.clone(),
                    lazy,
                )
                .with_max_cache_bytes(args.erofs_cache_max_bytes),
            );
            images.resume_lazy().await;
            tokio::spawn(images.clone().collect_devices());
            Some(Arc::new(ImageBoot::new(images, qarax_init.clone())))
        }
        (None, _) => {
            info!("EROFS image boot disabled: it needs qarax-init");
            None
        }
        (_, Err(e)) => {
            info!("EROFS image boot disabled: {e}");
            None
        }
    };

    let mut storage_backends = StorageBackendRegistry::new();
    storage_backends.register(StoragePoolKind::Local, Arc::new(LocalBackend));
    storage_backends.register(StoragePoolKind::Nfs, Arc::new(NfsBackend));
    storage_backends.register(StoragePoolKind::Block, Arc::new(BlockBackend));
    // One OverlayBD backend, for both hypervisors' OCI disks.
    let overlaybd_backend = overlaybd_manager.as_ref().map(|obd| {
        Arc::new(OverlayBdBackend::new(
            Arc::clone(obd),
            qarax_init_binary.clone(),
        ))
    });
    if let Some(backend) = &overlaybd_backend {
        storage_backends.register(StoragePoolKind::Overlaybd, backend.clone());
    }

    let migration_tls = args
        .migration_tls_dir
        .map(MigrationTlsDir::new)
        .transpose()?;
    let image_boot_for_transfer = image_boot.clone();
    let image_boot_for_gc = image_boot.clone();
    let overlaybd_manager_for_transfer = overlaybd_manager.clone();
    let vm_manager = Arc::new(
        VmManager::with_storage(
            &args.runtime_dir,
            &args.cloud_hypervisor_binary,
            storage_backends,
            overlaybd_manager,
            qarax_init_binary,
            std::time::Duration::from_secs(args.graceful_stop_timeout_secs),
            migration_tls,
        )
        .with_image_boot(image_boot.clone()),
    );
    vm_manager.recover_vms().await;

    // Build Firecracker manager if the binary is available
    let fc_manager = if args.firecracker_binary.exists() {
        info!(
            "Firecracker binary found at {} — Firecracker backend enabled",
            args.firecracker_binary.display()
        );
        let mgr = Arc::new(FirecrackerManager::new(
            &args.runtime_dir,
            &args.firecracker_binary,
            std::time::Duration::from_secs(args.graceful_stop_timeout_secs),
            overlaybd_backend,
            image_boot,
        ));
        mgr.recover_vms().await;
        Some(mgr)
    } else {
        info!(
            "Firecracker binary not found at {} — Firecracker backend disabled",
            args.firecracker_binary.display()
        );
        None
    };

    if args.erofs_cache_max_bytes.is_some()
        && let Some(ib) = image_boot_for_gc
    {
        let ch_gc = vm_manager.clone();
        let fc_gc = fc_manager.clone();
        tokio::spawn(async move {
            const GC_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);
            loop {
                tokio::time::sleep(GC_INTERVAL).await;
                let mut protected = ch_gc.active_erofs_digests().await;
                if let Some(fc) = &fc_gc {
                    protected.extend(fc.active_erofs_digests().await);
                }
                if let Err(e) = ib.images().gc(&protected).await {
                    tracing::warn!("EROFS cache GC failed: {e}");
                }
            }
        });
    }

    // Create the VM service with all available backends
    let vm_service = VmServiceImpl::new(vm_manager, fc_manager);
    // Without it, recovered VMs run unfiltered until their next change; new
    // VMs and NICs fail to come up rather than run unfiltered.
    if let Err(e) = vm_service.init_firewall().await {
        error!("Failed to set up the VM NIC firewall: {e:#}");
    }

    info!("Starting gRPC server with available hypervisor backends");

    let file_transfer_service = FileTransferServiceImpl::with_backends(
        overlaybd_manager_for_transfer,
        image_boot_for_transfer,
    );
    let snapshot_copy_service =
        SnapshotCopyServiceImpl::serve(&args.tls_dir, args.nbd_port).await?;

    // Start the gRPC server (with trace extraction layer when otel is enabled)
    #[cfg(feature = "otel")]
    {
        Server::builder()
            .tls_config(tls)?
            .layer(trace_extraction::OtelGrpcLayer)
            .add_service(VmServiceServer::new(vm_service))
            .add_service(FileTransferServiceServer::new(file_transfer_service))
            .add_service(SnapshotCopyServiceServer::new(snapshot_copy_service))
            .serve_with_shutdown(addr, shutdown_signal())
            .await?;
    }

    #[cfg(not(feature = "otel"))]
    {
        Server::builder()
            .tls_config(tls)?
            .add_service(VmServiceServer::new(vm_service))
            .add_service(FileTransferServiceServer::new(file_transfer_service))
            .add_service(SnapshotCopyServiceServer::new(snapshot_copy_service))
            .serve_with_shutdown(addr, shutdown_signal())
            .await?;
    }

    Ok(())
}

async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut sigterm = signal(SignalKind::terminate()).expect("failed to register SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {},
        _ = sigterm.recv() => {},
    }
}

/// Tower layer that extracts W3C trace context from incoming gRPC metadata
/// and sets it as the parent context on the current tracing span.
#[cfg(feature = "otel")]
mod trace_extraction {
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use http::Request;
    use tower::Layer;
    use tower::Service;

    /// Extracts OpenTelemetry context from HTTP headers.
    pub struct HeaderExtractor<'a>(pub &'a http::HeaderMap);

    impl opentelemetry::propagation::Extractor for HeaderExtractor<'_> {
        fn get(&self, key: &str) -> Option<&str> {
            self.0.get(key).and_then(|v| v.to_str().ok())
        }

        fn keys(&self) -> Vec<&str> {
            self.0.keys().map(|k| k.as_str()).collect()
        }
    }

    #[derive(Debug, Clone, Copy)]
    pub struct OtelGrpcLayer;

    impl<S: Clone> Layer<S> for OtelGrpcLayer {
        type Service = OtelGrpcService<S>;

        fn layer(&self, inner: S) -> Self::Service {
            OtelGrpcService { inner }
        }
    }

    #[derive(Debug, Clone)]
    pub struct OtelGrpcService<S> {
        inner: S,
    }

    impl<S, B> Service<Request<B>> for OtelGrpcService<S>
    where
        S: Service<Request<B>> + Clone + Send + 'static,
        S::Future: Send + 'static,
        B: Send + 'static,
    {
        type Response = S::Response;
        type Error = S::Error;
        type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

        fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            self.inner.poll_ready(cx)
        }

        fn call(&mut self, request: Request<B>) -> Self::Future {
            use tracing::Instrument;
            use tracing_opentelemetry::OpenTelemetrySpanExt;

            // Extract trace context from HTTP/gRPC headers
            let parent_context = opentelemetry::global::get_text_map_propagator(|propagator| {
                propagator.extract(&HeaderExtractor(request.headers()))
            });

            let span = tracing::info_span!("grpc.request");
            let _ = span.set_parent(parent_context);

            Box::pin(self.inner.call(request).instrument(span))
        }
    }
}
