use std::{future::IntoFuture, net::SocketAddr, path::PathBuf};

use axum::serve::ListenerExt;
use tokio::net::{TcpListener, TcpStream};

use sqlx::PgPool;

use crate::{
    App,
    configuration::{
        AuthSettings, DatabaseSettings, HaSettings, ImageSettings, SchedulingSettings,
        SuspendSettings, VmDefaultsSettings, VmRunSettings,
    },
    handlers::{app, ingress},
};

/// Serve the API on `listener` and, with `ingress_at`, the ingress on another
/// listener for a domain's hostnames.
#[allow(clippy::too_many_arguments)]
pub async fn run(
    listener: TcpListener,
    ingress_at: Option<(TcpListener, String)>,
    db_pool: PgPool,
    database: DatabaseSettings,
    vm_defaults: VmDefaultsSettings,
    scheduling: SchedulingSettings,
    vm_run: VmRunSettings,
    images: ImageSettings,
    suspend: SuspendSettings,
    auth: AuthSettings,
    ha: HaSettings,
    control_plane_architecture: String,
    node_tls: crate::grpc_client::NodeTls,
    ui_dir: PathBuf,
) -> Result<
    impl IntoFuture<Output = std::io::Result<()>> + Send,
    Box<dyn std::error::Error + Send + Sync>,
> {
    crate::model::events::init_event_bus();
    crate::grpc_client::init_node_tls(node_tls);

    let a = App::new(
        db_pool,
        database,
        vm_defaults,
        scheduling,
        vm_run,
        images,
        auth,
        control_plane_architecture,
    );

    // Spawn background task to reconcile VM status with the live node state
    tokio::spawn(crate::vm_monitor::start_vm_monitor(a.clone()));
    tokio::spawn(crate::storage_cleanup::start(a.clone()));

    // Spawn background task to remove what VMs left on hosts that they are no longer on
    tokio::spawn(crate::stale_vm_copies::start(a.clone()));

    // Spawn background task to poll host resource metrics
    tokio::spawn(crate::resource_monitor::start_resource_monitor(a.clone()));

    // Spawn background task to fail over HA-enabled VMs from dead hosts
    tokio::spawn(crate::ha_monitor::start_ha_monitor(a.clone(), ha));

    // Spawn background task to deliver lifecycle hook webhooks
    tokio::spawn(crate::hook_executor::start_hook_executor(a.clone()));

    // Spawn background task to delete idle VMs
    tokio::spawn(crate::idle_reaper::start_idle_reaper(a.clone()));

    // Spawn background task to copy suspended VMs where other hosts can wake them
    if let Some(pool) = suspend.copy_pool {
        tokio::spawn(crate::suspended_copies::start(a.clone(), pool));
    }

    // Spawn background task to keep the templates' pools filled
    tokio::spawn(crate::template_pool_manager::start_template_pool_manager(
        a.clone(),
    ));

    if let Some((listener, domain)) = ingress_at {
        let ingress =
            ingress::router(a.clone(), &domain).into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(axum::serve(listener.tap_io(send_at_once), ingress).into_future());
    }

    let app = app(a, &ui_dir);
    let server = axum::serve(listener.tap_io(send_at_once), app);
    Ok(server)
}

/// Have what is streamed over a connection, a command's output or a WebSocket's
/// frames, go out as it comes.
fn send_at_once(connection: &mut TcpStream) {
    if let Err(e) = connection.set_nodelay(true) {
        tracing::warn!(error = %e, "Failed to set TCP_NODELAY on a connection");
    }
}
