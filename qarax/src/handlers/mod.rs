use crate::{App, errors::Error};
use axum::{
    Extension, Json, Router,
    body::Body,
    middleware,
    response::{self, IntoResponse, Response},
    routing::{get, patch, post, put},
};
#[cfg(feature = "otel")]
use axum::{extract::MatchedPath, middleware::Next};
use http::{Request, StatusCode, header::HeaderName};
#[cfg(feature = "otel")]
use opentelemetry::KeyValue;
use serde::Serialize;
use serde_with::DisplayFromStr;
#[cfg(feature = "otel")]
use std::time::Instant;
use tower::ServiceBuilder;
use tower_http::{
    request_id::{MakeRequestUuid, PropagateRequestIdLayer, RequestId, SetRequestIdLayer},
    trace::TraceLayer,
};
use utoipa::{
    Modify, OpenApi,
    openapi::security::{Http, HttpAuthScheme, SecurityScheme},
};
use utoipa_swagger_ui::SwaggerUi;
use validator::ValidationErrors;

mod audit;
mod audit_log;
mod backup;
mod boot_source;
mod events;
mod files;
mod guest;
pub(crate) mod host;
mod instance_type;
mod job;
mod lifecycle_hook;
mod network;
mod processes;
pub(crate) mod sandbox;
mod scheduling;
mod security_group;
mod storage_object;
mod storage_pool;
mod transfer;
mod ui;
pub(crate) mod vm;
mod vm_template;

pub type Result<T, E = Error> = ::std::result::Result<T, E>;

#[derive(serde::Deserialize, utoipa::IntoParams, Debug)]
pub struct NameQuery {
    /// Optional name filter for list queries
    pub name: Option<String>,
}

#[derive(serde::Deserialize, utoipa::IntoParams, Debug)]
pub struct HostListQuery {
    /// Optional name filter for list queries
    pub name: Option<String>,
    /// Optional architecture filter
    pub architecture: Option<String>,
}

#[derive(serde::Deserialize, utoipa::IntoParams, Debug)]
pub struct VmListQuery {
    /// Optional name filter
    pub name: Option<String>,
    /// Comma-separated list of tags; returned VMs must have all specified tags
    pub tags: Option<String>,
}

#[derive(serde::Deserialize, utoipa::IntoParams, Debug)]
pub struct StorageObjectListQuery {
    /// Optional name filter
    pub name: Option<String>,
    /// Filter by storage pool UUID
    pub pool_id: Option<uuid::Uuid>,
    /// Filter by object type
    pub object_type: Option<crate::model::storage_objects::StorageObjectType>,
}

#[derive(serde::Deserialize, utoipa::IntoParams, Debug)]
pub struct BackupListQuery {
    /// Optional name filter
    pub name: Option<String>,
    /// Filter by backup type
    pub backup_type: Option<crate::model::backups::BackupType>,
}

#[derive(OpenApi)]
#[openapi(
    paths(
        audit_log::handler::list,
        audit_log::handler::get,
        backup::handler::list,
        backup::handler::get,
        backup::handler::create,
        backup::handler::restore,
        backup::handler::copy,
        backup::handler::delete,
        host::handler::list,
        host::handler::add,
        host::handler::update,
        host::handler::delete,
        host::handler::deploy,
        host::handler::init,
        host::handler::evacuate,
        host::handler::update_placement,
        host::handler::node_upgrade,
        host::handler::list_gpus,
        host::handler::list_numa_nodes,
        host::handler::resources,
        instance_type::handler::list,
        instance_type::handler::get,
        instance_type::handler::create,
        instance_type::handler::delete,
        vm::handler::list,
        vm::handler::get,
        vm::handler::create,
        vm::handler::preflight_image,
        vm::handler::create_template_from_vm,
        vm::handler::start,
        vm::handler::stop,
        vm::handler::force_stop,
        vm::handler::pause,
        vm::handler::resume,
        vm::handler::list_snapshots,
        vm::handler::create_snapshot,
        vm::handler::delete_snapshot,
        vm::handler::restore,
        vm::handler::migrate,
        vm::handler::delete,
        vm::handler::metrics,
        vm::handler::console_log,
        vm::handler::console_attach,
        processes::vm_exec,
        processes::vm_list_processes,
        processes::vm_get_process,
        processes::vm_process_output,
        processes::vm_signal_process,
        files::vm_read_file,
        files::vm_stat_file,
        files::vm_write_file,
        vm::handler::list_disks,
        vm::handler::attach_disk,
        vm::handler::remove_disk,
        vm::handler::list_nics,
        vm::handler::add_nic,
        vm::handler::remove_nic,
        vm::handler::list_security_groups,
        vm::handler::attach_security_group,
        vm::handler::detach_security_group,
        vm::handler::resize_vm,
        vm::handler::resize_disk,
        vm::handler::commit,
        storage_object::handler::list,
        storage_object::handler::get,
        storage_object::handler::create,
        storage_object::handler::delete,
        storage_pool::handler::list,
        storage_pool::handler::get,
        storage_pool::handler::create,
        storage_pool::handler::delete,
        storage_pool::handler::list_hosts,
        storage_pool::handler::attach_host,
        storage_pool::handler::detach_host,
        storage_pool::handler::import_to_pool,
        storage_pool::handler::create_disk,
        storage_pool::handler::register_lun,
        boot_source::handler::list,
        boot_source::handler::get,
        boot_source::handler::create,
        boot_source::handler::delete,
        vm_template::handler::list,
        vm_template::handler::get,
        vm_template::handler::create,
        vm_template::handler::delete,
        transfer::handler::create,
        transfer::handler::list,
        transfer::handler::get,
        job::handler::get,
        network::handler::list,
        network::handler::get,
        network::handler::create,
        network::handler::delete,
        network::handler::attach_host,
        network::handler::detach_host,
        network::handler::list_hosts,
        network::handler::list_ips,
        security_group::handler::list,
        security_group::handler::get,
        security_group::handler::create,
        security_group::handler::delete,
        security_group::handler::list_rules,
        security_group::handler::create_rule,
        security_group::handler::delete_rule,
        lifecycle_hook::handler::list,
        lifecycle_hook::handler::get,
        lifecycle_hook::handler::create,
        lifecycle_hook::handler::update,
        lifecycle_hook::handler::delete,
        lifecycle_hook::handler::list_executions,
        sandbox::handler::create,
        sandbox::handler::list,
        sandbox::handler::get,
        processes::sandbox_exec,
        processes::sandbox_list_processes,
        processes::sandbox_get_process,
        processes::sandbox_process_output,
        processes::sandbox_signal_process,
        files::sandbox_read_file,
        files::sandbox_stat_file,
        files::sandbox_write_file,
        sandbox::handler::fork,
        sandbox::handler::keepalive,
        sandbox::handler::delete,
        sandbox::pool_handler::list,
        sandbox::pool_handler::get,
        sandbox::pool_handler::put,
        sandbox::pool_handler::delete,
        scheduling::handler::config,
    ),
    components(
        schemas(
            crate::model::hosts::Host,
            crate::model::hosts::NewHost,
            crate::model::hosts::UpdateHostRequest,
            crate::model::hosts::UpdateHostPlacementRequest,
            crate::model::hosts::DeployHostRequest,
            crate::handlers::host::handler::HostEvacuateResponse,
            crate::model::hosts::HostStatus,
            crate::model::host_gpus::HostGpu,
            crate::model::host_gpus::AcceleratorConfig,
            crate::model::host_numa::HostNumaNode,
            crate::model::hosts::HostResourceCapacity,
            crate::model::instance_types::InstanceType,
            crate::model::instance_types::NewInstanceType,
            crate::model::vms::Vm,
            crate::model::vms::NewVm,
            crate::model::vms::PlacementPolicy,
            crate::model::vms::NewVmNetwork,
            crate::model::processes::ExecRequest,
            crate::model::processes::Process,
            crate::model::processes::ProcessState,
            crate::model::processes::ProcessOutput,
            crate::model::processes::ProcessPage,
            crate::model::processes::SignalProcessRequest,
            crate::model::processes::ProcessSignal,
            crate::model::files::FileInfo,
            crate::model::files::FileKind,
            crate::model::vms::VmStatus,
            crate::model::vms::Hypervisor,
            crate::model::vms::ImageBoot,
            crate::model::vm_templates::CreateVmTemplateFromVmRequest,
            crate::model::storage_objects::StorageObject,
            crate::model::storage_objects::NewStorageObject,
            crate::model::storage_objects::StorageObjectType,
            crate::model::storage_pools::StoragePool,
            crate::model::storage_pools::PoolHost,
            crate::model::storage_pools::NewStoragePool,
            crate::model::storage_pools::StoragePoolType,
            crate::model::storage_pools::StoragePoolStatus,
            crate::handlers::storage_pool::handler::AttachPoolHostRequest,
            crate::model::boot_sources::BootSource,
            crate::model::boot_sources::NewBootSource,
            crate::model::vm_templates::VmTemplate,
            crate::model::vm_templates::NewVmTemplate,
            crate::model::network_interfaces::NetworkInterface,
            crate::model::network_interfaces::RateLimiterConfig,
            crate::model::network_interfaces::TokenBucket,
            crate::model::network_interfaces::InterfaceType,
            crate::model::network_interfaces::VhostMode,
            crate::handlers::vm::handler::VmMetrics,
            crate::model::transfers::Transfer,
            crate::model::transfers::NewTransfer,
            crate::model::transfers::TransferType,
            crate::model::transfers::TransferStatus,
            crate::model::vm_disks::VmDisk,
            crate::model::jobs::Job,
            crate::model::jobs::JobStatus,
            crate::model::jobs::JobType,
            crate::model::backups::Backup,
            crate::model::backups::BackupStatus,
            crate::model::backups::BackupType,
            crate::model::snapshots::Snapshot,
            crate::model::snapshots::SnapshotStatus,
            crate::handlers::backup::handler::CreateBackupRequest,
            crate::handlers::backup::handler::RestoreBackupResponse,
            crate::handlers::backup::handler::CopyBackupRequest,
            crate::handlers::backup::handler::CopyBackupResponse,
            crate::handlers::vm::handler::CreateVmResponse,
            crate::handlers::vm::handler::VmImagePreflightRequest,
            crate::handlers::vm::handler::VmImagePreflightResponse,
            crate::handlers::vm::handler::VmImagePreflightCheck,
            crate::handlers::vm::handler::VmStartResponse,
            crate::handlers::vm::handler::AttachDiskRequest,
            crate::handlers::vm::handler::RestoreRequest,
            crate::handlers::vm::handler::VmMigrateRequest,
            crate::handlers::vm::handler::VmMigrateResponse,
            crate::handlers::vm::handler::VmResizeRequest,
            crate::handlers::vm::handler::DiskResizeRequest,
            crate::handlers::vm::handler::CommitVmRequest,
            crate::handlers::vm::handler::CommitVmResponse,
            crate::handlers::storage_pool::handler::ImportToPoolRequest,
            crate::handlers::storage_pool::handler::ImportToPoolResponse,
            crate::handlers::storage_pool::handler::CreateDiskRequest,
            crate::handlers::storage_pool::handler::CreateDiskResponse,
            crate::handlers::storage_pool::handler::RegisterLunRequest,
            crate::model::networks::Network,
            crate::model::networks::NewNetwork,
            crate::model::networks::NetworkStatus,
            crate::model::networks::IpAllocation,
            crate::model::networks::NetworkHost,
            crate::handlers::network::handler::AttachHostRequest,
            crate::model::security_groups::SecurityGroup,
            crate::model::security_groups::NewSecurityGroup,
            crate::model::security_groups::SecurityGroupRule,
            crate::model::security_groups::NewSecurityGroupRule,
            crate::model::security_groups::SecurityGroupDirection,
            crate::model::security_groups::SecurityGroupProtocol,
            crate::handlers::vm::handler::AttachSecurityGroupRequest,
            crate::model::lifecycle_hooks::LifecycleHook,
            crate::model::lifecycle_hooks::NewLifecycleHook,
            crate::model::lifecycle_hooks::UpdateLifecycleHook,
            crate::model::lifecycle_hooks::HookExecution,
            crate::model::lifecycle_hooks::HookScope,
            crate::model::lifecycle_hooks::HookExecutionStatus,
            crate::model::sandboxes::Sandbox,
            crate::model::sandboxes::NewSandbox,
            crate::model::sandboxes::SandboxStatus,
            crate::model::sandboxes::CreateSandboxResponse,
            crate::model::sandboxes::ForkSandboxRequest,
            crate::model::sandbox_pools::SandboxPool,
            crate::model::sandbox_pools::SandboxPoolSeed,
            crate::model::sandbox_pools::ConfigureSandboxPoolRequest,
            crate::configuration::SchedulingSettings,
        crate::model::audit_log::AuditLog,
        crate::model::audit_log::AuditAction,
        crate::model::audit_log::AuditResourceType,
        )
    ),
    tags(
        (name = "hosts", description = "Host management endpoints"),
        (name = "instance-types", description = "Instance type management endpoints"),
        (name = "vms", description = "Virtual machine management endpoints"),
        (name = "vm-templates", description = "VM template management endpoints"),
        (name = "storage-objects", description = "Storage object management endpoints"),
        (name = "storage-pools", description = "Storage pool management endpoints"),
        (name = "boot-sources", description = "Boot source management endpoints"),
        (name = "transfers", description = "File transfer management endpoints"),
        (name = "backups", description = "Backup management endpoints"),
        (name = "jobs", description = "Async job management endpoints"),
        (name = "networks", description = "Network management endpoints"),
        (name = "security-groups", description = "Security group management endpoints"),
        (name = "hooks", description = "Lifecycle hook management endpoints"),
        (name = "sandboxes", description = "Ephemeral sandbox environments for AI agents"),
        (name = "sandbox-pools", description = "Prewarmed sandbox pool management endpoints"),
        (name = "scheduling", description = "Scheduling observability endpoints"),
        (name = "audit-logs", description = "Audit log endpoints")
    ),
    info(
        title = "Qarax API",
        version = "0.1.0",
        description = "REST API for managing virtual machines and hypervisor hosts"
    ),
    modifiers(&SecurityAddon),
    security(("bearerAuth" = []))
)]
pub struct ApiDoc;

struct SecurityAddon;

impl Modify for SecurityAddon {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        let components = openapi.components.get_or_insert_default();
        components.add_security_scheme(
            "bearerAuth",
            SecurityScheme::Http(Http::new(HttpAuthScheme::Bearer)),
        );
    }
}

#[cfg(feature = "otel")]
async fn record_http_metrics(
    axum::extract::State(env): axum::extract::State<App>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let method = request.method().to_string();
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(MatchedPath::as_str)
        .unwrap_or("unmatched")
        .to_string();
    let start = Instant::now();
    let response = next.run(request).await;
    let duration = start.elapsed().as_secs_f64();
    let status_code = response.status().as_u16().to_string();

    env.metrics().http_request_duration_seconds.record(
        duration,
        &[
            KeyValue::new("method", method),
            KeyValue::new("route", route),
            KeyValue::new("status_code", status_code),
        ],
    );

    response
}

async fn reject_maintenance_requests(
    axum::extract::State(env): axum::extract::State<App>,
    request: Request<Body>,
    next: axum::middleware::Next,
) -> Response {
    let path = request.uri().path();
    if env.maintenance_mode() && path != "/" {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "database restore in progress; retry when maintenance mode clears",
        )
            .into_response();
    }

    next.run(request).await
}

pub fn app(env: App, ui_dir: &std::path::Path) -> Router {
    let x_request_id = HeaderName::from_static("x-request-id");
    // Everything but the root, the API docs and the web UI is versioned.
    let api = Router::new()
        .merge(hosts())
        .merge(backups())
        .merge(instance_types())
        .merge(vms())
        .merge(vm_templates())
        .merge(storage_objects())
        .merge(storage_pools())
        .merge(boot_sources())
        .merge(transfers())
        .merge(jobs())
        .merge(networks())
        .merge(hooks())
        .merge(sandboxes())
        .merge(scheduling())
        .merge(security_groups())
        .merge(audit_logs())
        .merge(event_stream());
    let router = Router::new()
        .route("/", get(|| async { "hello" }))
        .nest("/v1", api)
        .merge(SwaggerUi::new("/swagger-ui").url("/api-docs/openapi.json", ApiDoc::openapi()))
        .merge(ui::router(ui_dir))
        .layer(
            ServiceBuilder::new()
                .layer(PropagateRequestIdLayer::new(x_request_id.clone()))
                .layer(SetRequestIdLayer::new(x_request_id, MakeRequestUuid))
                .layer(
                    TraceLayer::new_for_http().make_span_with(|request: &Request<Body>| {
                        let request_id = request
                            .extensions()
                            .get::<RequestId>()
                            .map(|value| value.header_value().to_str().unwrap_or_default())
                            .unwrap_or_default();

                        tracing::info_span!(
                            "HTTP",
                            http.method = %request.method(),
                            http.url = %request.uri(),
                            request_id = %request_id,
                        )
                    }),
                ),
        )
        .layer(middleware::from_fn_with_state(
            env.clone(),
            reject_maintenance_requests,
        ))
        .layer(middleware::from_fn_with_state(
            env.clone(),
            crate::auth::require_api_token,
        ))
        .layer(Extension(env.clone()))
        .layer(middleware::from_fn_with_state(
            env.clone(),
            audit::record_http_audit_log,
        ));

    #[cfg(feature = "otel")]
    let router = router.layer(middleware::from_fn_with_state(env, record_http_metrics));

    router
}

fn hosts() -> Router {
    Router::new()
        .route("/hosts", get(host::handler::list).post(host::handler::add))
        .route(
            "/hosts/{host_id}",
            patch(host::handler::update).delete(host::handler::delete),
        )
        .route(
            "/hosts/{host_id}/placement",
            put(host::handler::update_placement),
        )
        .route("/hosts/{host_id}/deploy", post(host::handler::deploy))
        .route("/hosts/{host_id}/init", post(host::handler::init))
        .route("/hosts/{host_id}/evacuate", post(host::handler::evacuate))
        .route(
            "/hosts/{host_id}/upgrade",
            post(host::handler::node_upgrade),
        )
        .route("/hosts/{host_id}/gpus", get(host::handler::list_gpus))
        .route("/hosts/{host_id}/numa", get(host::handler::list_numa_nodes))
        .route("/hosts/{host_id}/resources", get(host::handler::resources))
}

fn backups() -> Router {
    Router::new()
        .route(
            "/backups",
            get(backup::handler::list).post(backup::handler::create),
        )
        .route(
            "/backups/{backup_id}",
            get(backup::handler::get).delete(backup::handler::delete),
        )
        .route(
            "/backups/{backup_id}/restore",
            post(backup::handler::restore),
        )
        .route("/backups/{backup_id}/copy", post(backup::handler::copy))
}

fn vms() -> Router {
    Router::new()
        .route("/vms", get(vm::handler::list).post(vm::handler::create))
        .route("/vms/preflight", post(vm::handler::preflight_image))
        .route(
            "/vms/{vm_id}",
            get(vm::handler::get).delete(vm::handler::delete),
        )
        .route("/vms/{vm_id}/start", post(vm::handler::start))
        .route(
            "/vms/{vm_id}/template",
            post(vm::handler::create_template_from_vm),
        )
        .route("/vms/{vm_id}/stop", post(vm::handler::stop))
        .route("/vms/{vm_id}/force-stop", post(vm::handler::force_stop))
        .route("/vms/{vm_id}/pause", post(vm::handler::pause))
        .route("/vms/{vm_id}/resume", post(vm::handler::resume))
        .route("/vms/{vm_id}/metrics", get(vm::handler::metrics))
        .route("/vms/{vm_id}/console", get(vm::handler::console_log))
        .route(
            "/vms/{vm_id}/console/attach",
            get(vm::handler::console_attach),
        )
        .route("/vms/{vm_id}/exec", post(processes::vm_exec))
        .route("/vms/{vm_id}/processes", get(processes::vm_list_processes))
        .route(
            "/vms/{vm_id}/processes/{process_id}",
            get(processes::vm_get_process),
        )
        .route(
            "/vms/{vm_id}/processes/{process_id}/output",
            get(processes::vm_process_output),
        )
        .route(
            "/vms/{vm_id}/processes/{process_id}/signal",
            post(processes::vm_signal_process),
        )
        .route(
            "/vms/{vm_id}/files",
            get(files::vm_read_file)
                .head(files::vm_stat_file)
                .put(files::vm_write_file),
        )
        .route(
            "/vms/{vm_id}/disks",
            get(vm::handler::list_disks).post(vm::handler::attach_disk),
        )
        .route(
            "/vms/{vm_id}/disks/{device_id}",
            axum::routing::delete(vm::handler::remove_disk),
        )
        .route(
            "/vms/{vm_id}/nics",
            get(vm::handler::list_nics).post(vm::handler::add_nic),
        )
        .route(
            "/vms/{vm_id}/nics/{device_id}",
            axum::routing::delete(vm::handler::remove_nic),
        )
        .route(
            "/vms/{vm_id}/security-groups",
            get(vm::handler::list_security_groups).post(vm::handler::attach_security_group),
        )
        .route(
            "/vms/{vm_id}/security-groups/{security_group_id}",
            axum::routing::delete(vm::handler::detach_security_group),
        )
        .route(
            "/vms/{vm_id}/snapshots",
            get(vm::handler::list_snapshots).post(vm::handler::create_snapshot),
        )
        .route(
            "/vms/{vm_id}/snapshots/{snapshot_id}",
            axum::routing::delete(vm::handler::delete_snapshot),
        )
        .route("/vms/{vm_id}/restore", post(vm::handler::restore))
        .route("/vms/{vm_id}/migrate", post(vm::handler::migrate))
        .route(
            "/vms/{vm_id}/resize",
            axum::routing::put(vm::handler::resize_vm),
        )
        .route(
            "/vms/{vm_id}/disks/{disk_id}/resize",
            axum::routing::put(vm::handler::resize_disk),
        )
        .route("/vms/{vm_id}/commit", post(vm::handler::commit))
}

fn instance_types() -> Router {
    Router::new()
        .route(
            "/instance-types",
            get(instance_type::handler::list).post(instance_type::handler::create),
        )
        .route(
            "/instance-types/{instance_type_id}",
            get(instance_type::handler::get).delete(instance_type::handler::delete),
        )
}

fn vm_templates() -> Router {
    Router::new()
        .route(
            "/vm-templates",
            get(vm_template::handler::list).post(vm_template::handler::create),
        )
        .route(
            "/vm-templates/{vm_template_id}",
            get(vm_template::handler::get).delete(vm_template::handler::delete),
        )
}

fn storage_objects() -> Router {
    Router::new()
        .route(
            "/storage-objects",
            get(storage_object::handler::list).post(storage_object::handler::create),
        )
        .route(
            "/storage-objects/{object_id}",
            get(storage_object::handler::get).delete(storage_object::handler::delete),
        )
}

fn storage_pools() -> Router {
    Router::new()
        .route(
            "/storage-pools",
            get(storage_pool::handler::list).post(storage_pool::handler::create),
        )
        .route(
            "/storage-pools/{pool_id}",
            get(storage_pool::handler::get).delete(storage_pool::handler::delete),
        )
        .route(
            "/storage-pools/{pool_id}/hosts",
            get(storage_pool::handler::list_hosts).post(storage_pool::handler::attach_host),
        )
        .route(
            "/storage-pools/{pool_id}/hosts/{host_id}",
            axum::routing::delete(storage_pool::handler::detach_host),
        )
        .route(
            "/storage-pools/{pool_id}/import",
            post(storage_pool::handler::import_to_pool),
        )
        .route(
            "/storage-pools/{pool_id}/disks",
            post(storage_pool::handler::create_disk),
        )
        .route(
            "/storage-pools/{pool_id}/luns",
            post(storage_pool::handler::register_lun),
        )
}

fn transfers() -> Router {
    Router::new()
        .route(
            "/storage-pools/{pool_id}/transfers",
            get(transfer::handler::list).post(transfer::handler::create),
        )
        .route(
            "/storage-pools/{pool_id}/transfers/{transfer_id}",
            get(transfer::handler::get),
        )
}

fn jobs() -> Router {
    Router::new().route("/jobs/{job_id}", get(job::handler::get))
}

fn networks() -> Router {
    Router::new()
        .route(
            "/networks",
            get(network::handler::list).post(network::handler::create),
        )
        .route(
            "/networks/{network_id}",
            get(network::handler::get).delete(network::handler::delete),
        )
        .route(
            "/networks/{network_id}/hosts",
            get(network::handler::list_hosts).post(network::handler::attach_host),
        )
        .route(
            "/networks/{network_id}/hosts/{host_id}",
            axum::routing::delete(network::handler::detach_host),
        )
        .route(
            "/networks/{network_id}/ips",
            get(network::handler::list_ips),
        )
}

fn hooks() -> Router {
    Router::new()
        .route(
            "/hooks",
            get(lifecycle_hook::handler::list).post(lifecycle_hook::handler::create),
        )
        .route(
            "/hooks/{hook_id}",
            get(lifecycle_hook::handler::get)
                .patch(lifecycle_hook::handler::update)
                .delete(lifecycle_hook::handler::delete),
        )
        .route(
            "/hooks/{hook_id}/executions",
            get(lifecycle_hook::handler::list_executions),
        )
}

fn security_groups() -> Router {
    Router::new()
        .route(
            "/security-groups",
            get(security_group::handler::list).post(security_group::handler::create),
        )
        .route(
            "/security-groups/{security_group_id}",
            get(security_group::handler::get).delete(security_group::handler::delete),
        )
        .route(
            "/security-groups/{security_group_id}/rules",
            get(security_group::handler::list_rules).post(security_group::handler::create_rule),
        )
        .route(
            "/security-groups/{security_group_id}/rules/{rule_id}",
            axum::routing::delete(security_group::handler::delete_rule),
        )
}

fn boot_sources() -> Router {
    Router::new()
        .route(
            "/boot-sources",
            get(boot_source::handler::list).post(boot_source::handler::create),
        )
        .route(
            "/boot-sources/{boot_source_id}",
            get(boot_source::handler::get).delete(boot_source::handler::delete),
        )
}

fn sandboxes() -> Router {
    Router::new()
        .route("/sandbox-pools", get(sandbox::pool_handler::list))
        .route(
            "/sandboxes",
            get(sandbox::handler::list).post(sandbox::handler::create),
        )
        .route(
            "/sandboxes/{sandbox_id}",
            get(sandbox::handler::get).delete(sandbox::handler::delete),
        )
        .route(
            "/sandboxes/{sandbox_id}/exec",
            post(processes::sandbox_exec),
        )
        .route(
            "/sandboxes/{sandbox_id}/processes",
            get(processes::sandbox_list_processes),
        )
        .route(
            "/sandboxes/{sandbox_id}/processes/{process_id}",
            get(processes::sandbox_get_process),
        )
        .route(
            "/sandboxes/{sandbox_id}/processes/{process_id}/output",
            get(processes::sandbox_process_output),
        )
        .route(
            "/sandboxes/{sandbox_id}/processes/{process_id}/signal",
            post(processes::sandbox_signal_process),
        )
        .route(
            "/sandboxes/{sandbox_id}/files",
            get(files::sandbox_read_file)
                .head(files::sandbox_stat_file)
                .put(files::sandbox_write_file),
        )
        .route("/sandboxes/{sandbox_id}/fork", post(sandbox::handler::fork))
        .route(
            "/sandboxes/{sandbox_id}/keepalive",
            post(sandbox::handler::keepalive),
        )
        .route(
            "/vm-templates/{vm_template_id}/sandbox-pool",
            get(sandbox::pool_handler::get)
                .put(sandbox::pool_handler::put)
                .delete(sandbox::pool_handler::delete),
        )
}

fn scheduling() -> Router {
    Router::new().route("/scheduling/config", get(scheduling::handler::config))
}

fn audit_logs() -> Router {
    Router::new()
        .route("/audit-logs", get(audit_log::handler::list))
        .route("/audit-logs/{audit_log_id}", get(audit_log::handler::get))
}

fn event_stream() -> Router {
    Router::new().route("/events", get(events::handler::stream))
}

pub struct ApiResponse<T> {
    data: T,
    code: StatusCode,
}

impl<T> IntoResponse for ApiResponse<T>
where
    T: Send + Sync + Serialize,
{
    fn into_response(self) -> Response {
        let mut response = response::Json(self.data).into_response();

        *response.status_mut() = self.code;
        response
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        #[serde_with::serde_as]
        #[serde_with::skip_serializing_none]
        #[derive(serde::Serialize)]
        struct ErrorResponse<'a> {
            // Serialize the `Display` output as the error message
            #[serde_as(as = "DisplayFromStr")]
            message: &'a Error,

            errors: Option<&'a ValidationErrors>,
        }

        let errors = match &self {
            Error::InvalidEntity(errors) => Some(errors),
            _ => None,
        };

        tracing::error!("API error: {:?}", self);
        (
            self.status_code(),
            Json(ErrorResponse {
                message: &self,
                errors,
            }),
        )
            .into_response()
    }
}

impl Error {
    fn status_code(&self) -> StatusCode {
        use Error::*;

        match self {
            Sqlx(_) | InternalServerError => StatusCode::INTERNAL_SERVER_ERROR,
            InvalidEntity(_) | UnprocessableEntity(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Conflict(_) => StatusCode::CONFLICT,
            NotFound => StatusCode::NOT_FOUND,
            Gone(_) => StatusCode::GONE,
            TooManyRequests(_) => StatusCode::TOO_MANY_REQUESTS,
            BadGateway(_) => StatusCode::BAD_GATEWAY,
            ServiceUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            GatewayTimeout(_) => StatusCode::GATEWAY_TIMEOUT,
            Unauthorized => StatusCode::UNAUTHORIZED,
        }
    }
}
