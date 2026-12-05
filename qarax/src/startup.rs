use std::{future::IntoFuture, path::PathBuf};
use tokio::net::TcpListener;

use sqlx::PgPool;

use crate::{
    App,
    configuration::{
        AuthSettings, DatabaseSettings, HaSettings, ImageSettings, SandboxSettings,
        SchedulingSettings, VmDefaultsSettings,
    },
    handlers::app,
};

#[allow(clippy::too_many_arguments)]
pub async fn run(
    listener: TcpListener,
    db_pool: PgPool,
    database: DatabaseSettings,
    vm_defaults: VmDefaultsSettings,
    scheduling: SchedulingSettings,
    sandbox: SandboxSettings,
    images: ImageSettings,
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
        sandbox,
        images,
        auth,
        control_plane_architecture,
    );

    // Spawn background task to reconcile VM status with the live node state
    tokio::spawn(crate::vm_monitor::start_vm_monitor(a.clone()));
    tokio::spawn(crate::storage_cleanup::start(a.clone()));

    // Spawn background task to poll host resource metrics
    tokio::spawn(crate::resource_monitor::start_resource_monitor(a.clone()));

    // Spawn background task to fail over HA-enabled VMs from dead hosts
    tokio::spawn(crate::ha_monitor::start_ha_monitor(a.clone(), ha));

    // Spawn background task to deliver lifecycle hook webhooks
    tokio::spawn(crate::hook_executor::start_hook_executor(a.clone()));

    // Spawn background task to reap idle sandboxes
    tokio::spawn(crate::sandbox_reaper::start_sandbox_reaper(a.clone()));

    // Spawn background task to keep configured sandbox pools prewarmed
    tokio::spawn(crate::sandbox_pool_manager::start_sandbox_pool_manager(
        a.clone(),
    ));

    let app = app(a, &ui_dir);
    let server = axum::serve(listener, app);
    Ok(server)
}
