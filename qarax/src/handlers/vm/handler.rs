use std::collections::HashMap;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::{Extension, Json, extract::Path};
use futures::{SinkExt, StreamExt};
use http::StatusCode;
#[cfg(feature = "otel")]
use opentelemetry::KeyValue;
pub use qarax_api::vms::{
    AttachDiskRequest, AttachSecurityGroupRequest, CommitVmRequest, CommitVmResponse,
    CreateSnapshotRequest, CreateVmResponse, DiskResizeRequest, RestoreRequest,
    VmImagePreflightCheck, VmImagePreflightRequest, VmImagePreflightResponse, VmMigrateRequest,
    VmMigrateResponse, VmResizeRequest, VmStartResponse,
};
use serde::Serialize;
use sqlx::PgPool;
#[cfg(feature = "otel")]
use std::time::Instant;
use tracing::{error, info, instrument, warn};
use utoipa::ToSchema;
use uuid::Uuid;
use validator::Validate;

use common::cpu_list::expand_cpu_list;

use crate::{
    App,
    grpc_client::{
        CreateVmRequest, NodeClient, net_configs_from_db,
        node::{
            CpuPinning, DiskConfig, ErofsDiskSource, ErofsTransport as ProtoErofsTransport,
            ImageBoot as ProtoImageBoot, ImageFormat as ProtoImageFormat, NetConfig, NumaPlacement,
            VhostMode, VsockConfig,
        },
    },
    handlers::audit::{AuditEvent, AuditEventExt},
    model::{
        audit_log::{AuditAction, AuditResourceType},
        backups,
        backups::{Backup, BackupType, NewBackup},
        boot_sources, host_gpus, host_numa, hosts,
        hosts::{Host, HostStatus},
        jobs::{self, JobType, NewJob},
        lifecycle_hooks,
        network_interfaces::{self, NetworkInterface},
        networks, security_groups, snapshots,
        snapshots::{NewSnapshot, Snapshot, SnapshotStatus},
        storage_objects::{self, NewStorageObject, StorageObject, StorageObjectType},
        storage_pools::{self, OverlayBdPoolConfig},
        vm_disks::{self, NewVmDisk},
        vm_templates::{self, CreateVmTemplateFromVmRequest},
        vms::{
            self, BootMode, ErofsTransport, Hypervisor, ImageBoot, MigrationMemoryMode,
            MigrationOptions, NewVm, NewVmNetwork, ResolvedNewVm, Vm, VmOp, VmStatus,
        },
    },
    network_policy,
    pagination::{PageQuery, PageRequest},
};

use super::{ApiResponse, Result};

#[derive(Serialize, ToSchema)]
pub struct VmMetrics {
    pub vm_id: Uuid,
    pub status: VmStatus,
    pub memory_actual_size: Option<i64>,
    pub counters: HashMap<String, HashMap<String, i64>>,
}

fn resolved_vm_architecture(env: &App, architecture: Option<&str>) -> String {
    architecture
        .and_then(common::architecture::normalize_architecture)
        .unwrap_or_else(|| env.control_plane_architecture().to_string())
}

fn gpu_request(accel: Option<&host_gpus::AcceleratorConfig>) -> Option<hosts::GpuRequest> {
    accel.map(|accel| hosts::GpuRequest {
        count: accel.gpu_count,
        vendor: accel.gpu_vendor.clone(),
        model: accel.gpu_model.clone(),
        min_vram_bytes: accel.min_vram_bytes,
    })
}

fn persisted_vm_architecture(vm: &Vm) -> Option<String> {
    vm.config
        .get("architecture")
        .and_then(|value| value.as_str())
        .and_then(common::architecture::normalize_architecture)
}

fn ensure_host_matches_architecture(host: &Host, architecture: &str) -> Result<()> {
    if let Some(host_architecture) = host.architecture.as_deref()
        && host_architecture != architecture
    {
        return Err(crate::errors::Error::UnprocessableEntity(format!(
            "selected host architecture {} does not match VM architecture {}",
            host_architecture, architecture
        )));
    }

    Ok(())
}

async fn root_disk_scheduling_requirements(
    env: &App,
    root_disk_object_id: Option<Uuid>,
) -> Result<(i64, Option<Uuid>)> {
    let Some(object_id) = root_disk_object_id else {
        return Ok((0, None));
    };

    let object = storage_objects::get(env.pool(), object_id).await?;
    match object.object_type {
        StorageObjectType::Disk | StorageObjectType::Snapshot | StorageObjectType::OciImage => {}
        _ => {
            return Err(crate::errors::Error::UnprocessableEntity(
                "root_disk_object_id must reference a disk-like storage object".into(),
            ));
        }
    }

    // Every pool type needs the host attached, OverlayBD included: a node
    // without overlaybd-tcmu refuses an OverlayBD pool.
    Ok((object.size_bytes.max(0), Some(object.storage_pool_id)))
}

async fn validate_root_disk_for_host(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    host_id: Uuid,
    object_id: Uuid,
    maybe_pool_id: Option<Uuid>,
) -> Result<()> {
    let Some(pool_id) = maybe_pool_id else {
        return Ok(());
    };

    if !storage_pools::host_has_pool(tx.as_mut(), host_id, pool_id).await? {
        return Err(crate::errors::Error::UnprocessableEntity(format!(
            "selected host is not attached to the storage pool backing root_disk_object_id {}",
            object_id
        )));
    }

    Ok(())
}

/// Return the storage pool (and whether it is Local) that should constrain host
/// scheduling for the boot source.  Checks both kernel and initrd images.
/// Local pools are the most restrictive — returned immediately on first match.
/// OverlayBD is skipped (globally accessible).
async fn boot_source_pool_constraint(
    env: &App,
    boot_source_id: Option<Uuid>,
) -> Result<(Option<Uuid>, bool)> {
    let Some(id) = boot_source_id else {
        return Ok((None, false));
    };
    let boot_source = boot_sources::get(env.pool(), id).await.map_err(|e| {
        crate::errors::Error::UnprocessableEntity(format!("invalid boot_source_id: {e}"))
    })?;
    let mut constraint: Option<Uuid> = None;
    for image_id in [
        Some(boot_source.kernel_image_id),
        boot_source.initrd_image_id,
    ]
    .into_iter()
    .flatten()
    {
        let obj = storage_objects::get(env.pool(), image_id).await?;
        let pool = storage_pools::get(env.pool(), obj.storage_pool_id).await?;
        match pool.pool_type {
            // Local requires the exact node — strongest constraint, return immediately.
            storage_pools::StoragePoolType::Local => return Ok((Some(pool.id), true)),
            // OverlayBD is globally accessible; no scheduling constraint needed.
            storage_pools::StoragePoolType::OverlayBd => {}
            // NFS / Block require host attachment but may be shared across nodes.
            _ => {
                if constraint.is_none() {
                    constraint = Some(pool.id);
                }
            }
        }
    }
    Ok((constraint, false))
}

async fn scheduling_request_for_vm(
    env: &App,
    vm: &ResolvedNewVm,
    accel: Option<&host_gpus::AcceleratorConfig>,
) -> Result<hosts::SchedulingRequest> {
    let (disk_bytes, root_pool_id) =
        root_disk_scheduling_requirements(env, vm.root_disk_object_id).await?;
    let (boot_pool_id, boot_is_local) = boot_source_pool_constraint(env, vm.boot_source_id).await?;
    // Merge root-disk and boot-source pool constraints, preferring Local over shared:
    //   - Local boot source beats everything (files must be on that exact node).
    //   - Otherwise, keep the root-disk constraint if it exists.
    //   - Fall back to a shared boot-source pool when there is no root-disk constraint.
    let mut storage_pool_id = match (root_pool_id, boot_pool_id) {
        (_, Some(bp)) if boot_is_local => Some(bp),
        (Some(rp), _) => Some(rp),
        (None, bp) => bp,
    };
    // When no stronger pool constraint is present and persistent_upper_pool_id
    // refers to a valid active Local/NFS pool, steer scheduling to a host that
    // actually has that upper pool attached.
    if storage_pool_id.is_none()
        && let Some(upper_pool_id) = vm.persistent_upper_pool_id
        && let Ok(pool) = storage_pools::get(env.pool(), upper_pool_id).await
        && pool.status == storage_pools::StoragePoolStatus::Active
        && matches!(
            pool.pool_type,
            storage_pools::StoragePoolType::Local | storage_pools::StoragePoolType::Nfs
        )
    {
        storage_pool_id = Some(upper_pool_id);
    }
    let required_network_ids = vm
        .network_id
        .into_iter()
        .chain(
            vm.networks
                .iter()
                .flatten()
                .filter_map(|network| network.network_id),
        )
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    Ok(hosts::SchedulingRequest {
        memory_bytes: vm.memory_size,
        vcpus: vm.boot_vcpus,
        disk_bytes,
        architecture: Some(resolved_vm_architecture(env, vm.architecture.as_deref())),
        storage_pool_id,
        required_network_ids,
        image_boot: vm.image_boot,
        gpu: gpu_request(accel),
        placement_policy: vm.placement_policy.clone(),
        excluded_host_ids: vm.excluded_host_ids.clone(),
        required_host_id: None,
    })
}

async fn pick_host(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    env: &App,
    request: &hosts::SchedulingRequest,
) -> Result<Host> {
    let host = hosts::pick_host_tx(tx, request, env.scheduling()).await?;

    host.inspect(|host| {
        info!(
            host_id = %host.id,
            host_name = %host.name,
            requested_memory_bytes = request.memory_bytes,
            requested_vcpus = request.vcpus,
            requested_disk_bytes = request.disk_bytes,
            architecture = ?request.architecture,
            has_gpu_request = request.gpu.is_some(),
            "scheduler selected host"
        );
    })
    .ok_or_else(|| {
        warn!(
            requested_memory_bytes = request.memory_bytes,
            requested_vcpus = request.vcpus,
            requested_disk_bytes = request.disk_bytes,
            architecture = ?request.architecture,
            has_gpu_request = request.gpu.is_some(),
            "scheduler found no eligible host"
        );
        crate::errors::Error::UnprocessableEntity(
            "no hosts in UP state with sufficient resources available for scheduling".into(),
        )
    })
}

async fn select_preflight_host(
    env: &App,
    host_id: Option<Uuid>,
    architecture: &str,
    image_boot: Option<ImageBoot>,
) -> Result<Host> {
    match host_id {
        Some(host_id) => {
            let host = hosts::require_by_id(env.pool(), host_id).await?;
            if host.status != hosts::HostStatus::Up {
                return Err(crate::errors::Error::UnprocessableEntity(format!(
                    "selected host {} is not in up state",
                    host.name
                )));
            }
            ensure_host_matches_architecture(&host, architecture)?;
            Ok(host)
        }
        None => {
            let preferred = match image_boot {
                Some(boot) => vec![boot],
                None => vec![ImageBoot::Overlaybd, ImageBoot::Erofs],
            };
            let mut last_err = None;
            for boot in preferred {
                let mut tx = env.pool().begin().await?;
                match pick_host(
                    &mut tx,
                    env,
                    &hosts::SchedulingRequest {
                        memory_bytes: 0,
                        vcpus: 0,
                        disk_bytes: 0,
                        architecture: Some(architecture.to_string()),
                        storage_pool_id: None,
                        required_network_ids: vec![],
                        image_boot: Some(boot),
                        gpu: None,
                        placement_policy: None,
                        excluded_host_ids: vec![],
                        required_host_id: None,
                    },
                )
                .await
                {
                    Ok(host) => return Ok(host),
                    Err(e) => last_err = Some(e),
                }
            }
            Err(last_err.unwrap_or_else(|| {
                crate::errors::Error::UnprocessableEntity(
                    "no hosts in UP state with sufficient resources available for scheduling"
                        .into(),
                )
            }))
        }
    }
}

fn persist_vm_scheduling_metadata(vm: &mut ResolvedNewVm, architecture: &str) {
    vms::persist_placement_policy(&mut vm.config, vm.placement_policy.as_ref());
    if let serde_json::Value::Object(map) = &mut vm.config {
        map.insert(
            "architecture".to_string(),
            serde_json::Value::String(architecture.to_string()),
        );
        if let Some(nc) = vm.numa_config.clone() {
            map.insert("numa_config".to_string(), nc);
        }
    }
}

/// Allocate GPUs for a VM inside an existing transaction. Returns an error if
/// fewer GPUs were allocated than requested.
async fn allocate_vm_gpus(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    host_id: Uuid,
    vm_id: Uuid,
    accel: &host_gpus::AcceleratorConfig,
) -> Result<()> {
    let allocated = host_gpus::allocate_gpus(
        tx,
        host_id,
        vm_id,
        accel.gpu_count,
        accel.gpu_vendor.as_deref(),
        accel.gpu_model.as_deref(),
        accel.min_vram_bytes,
    )
    .await?;
    if (allocated.len() as i32) < accel.gpu_count {
        return Err(crate::errors::Error::UnprocessableEntity(format!(
            "requested {} GPUs but only {} available on selected host",
            accel.gpu_count,
            allocated.len()
        )));
    }
    Ok(())
}

async fn create_root_disk_record(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    vm_id: Uuid,
    root_disk_object_id: Uuid,
) -> Result<()> {
    let disk = NewVmDisk {
        vm_id,
        storage_object_id: Some(root_disk_object_id),
        logical_name: "rootfs".to_string(),
        device_path: "/dev/vda".to_string(),
        boot_order: Some(0),
        read_only: Some(false),
        config: serde_json::json!({}),
        ..Default::default()
    };
    vm_disks::create_tx(tx, &disk).await?;
    Ok(())
}

fn storage_object_requires_exclusive_attachment(
    object: &StorageObject,
    storage_pool: &storage_pools::StoragePool,
) -> bool {
    matches!(
        storage_pool.pool_type,
        storage_pools::StoragePoolType::Local
            | storage_pools::StoragePoolType::Nfs
            | storage_pools::StoragePoolType::Block
    ) && matches!(
        object.object_type,
        StorageObjectType::Disk | StorageObjectType::Snapshot
    )
}

async fn ensure_storage_object_can_be_attached(
    pool: &sqlx::PgPool,
    object: &StorageObject,
    storage_pool: &storage_pools::StoragePool,
    current_vm_id: Option<Uuid>,
) -> Result<()> {
    if !storage_object_requires_exclusive_attachment(object, storage_pool) {
        return Ok(());
    }

    let attachments = vm_disks::list_by_storage_object(pool, object.id).await?;
    if let Some(conflict) = attachments
        .into_iter()
        .find(|disk| Some(disk.vm_id) != current_vm_id)
    {
        let conflicting_vm = vms::get(pool, conflict.vm_id).await?;
        return Err(crate::errors::Error::Conflict(format!(
            "Storage object '{}' is already attached to VM '{}'. Clone the disk or create a snapshot before reusing it.",
            object.name, conflicting_vm.name
        )));
    }

    Ok(())
}

async fn ensure_storage_object_can_be_attached_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    object: &StorageObject,
    storage_pool: &storage_pools::StoragePool,
    current_vm_id: Option<Uuid>,
) -> Result<()> {
    let attachments = vm_disks::list_by_storage_object_tx(tx, object.id).await?;
    if current_vm_id.is_some()
        && attachments
            .iter()
            .any(|disk| Some(disk.vm_id) == current_vm_id)
    {
        return Err(crate::errors::Error::Conflict(format!(
            "Storage object {} is already attached to this VM",
            object.id
        )));
    }

    if !storage_object_requires_exclusive_attachment(object, storage_pool) {
        return Ok(());
    }

    if let Some(conflict) = attachments
        .into_iter()
        .find(|disk| Some(disk.vm_id) != current_vm_id)
    {
        let conflicting_vm = vms::get(tx.as_mut(), conflict.vm_id).await?;
        return Err(crate::errors::Error::Conflict(format!(
            "Storage object '{}' is already attached to VM '{}'. Clone the disk or create a snapshot before reusing it.",
            object.name, conflicting_vm.name
        )));
    }

    Ok(())
}

async fn ensure_vm_disk_attachments_can_start(pool: &sqlx::PgPool, vm_id: Uuid) -> Result<()> {
    let vm = vms::get(pool, vm_id).await?;
    let host_id = vm.host_id;
    let mut has_image_disk = false;
    for disk in vm_disks::list_by_vm(pool, vm_id).await? {
        let Some(storage_object_id) = disk.storage_object_id else {
            continue;
        };
        let object = storage_objects::get(pool, storage_object_id).await?;
        has_image_disk |= object.object_type == storage_objects::StorageObjectType::OciImage;
        let storage_pool = storage_pools::get(pool, object.storage_pool_id).await?;
        ensure_storage_object_can_be_attached(pool, &object, &storage_pool, Some(vm_id)).await?;
        // Disks added to a Created VM were only recorded; the node can only
        // serve them from a pool its host is attached to. Say so here rather
        // than fail later in the node's mount.
        if let Some(host_id) = host_id
            && !storage_pools::host_has_pool(pool, host_id, storage_pool.id).await?
        {
            return Err(crate::errors::Error::UnprocessableEntity(format!(
                "Disk {} is in storage pool {}, which the VM's host isn't attached to",
                disk.logical_name, storage_pool.name
            )));
        }
    }

    // Without the disk of its image, a VM made from one would boot the
    // default kernel and initramfs, and look as if it ran its image.
    if let (Some(image_ref), Some(ImageBoot::Overlaybd)) = (&vm.image_ref, vm.image_boot)
        && !has_image_disk
    {
        return Err(crate::errors::Error::UnprocessableEntity(format!(
            "VM has no disk of its image {image_ref}: the image's import failed or the disk was removed. Create the VM again"
        )));
    }
    erofs_boot_ref(&vm)?;

    Ok(())
}

/// The image an EROFS-booted VM boots, which it has once the import on its
/// host has pinned it; none for other VMs.
fn erofs_boot_ref(vm: &Vm) -> Result<Option<&str>> {
    match vm.image_boot {
        Some(ImageBoot::Erofs) => vm.image_resolved_ref.as_deref().map(Some).ok_or_else(|| {
            crate::errors::Error::UnprocessableEntity(
                "VM's EROFS image isn't on its host: its import is still running or failed (see \
                 the VM's image pull job). If it failed, create the VM again"
                    .into(),
            )
        }),
        Some(ImageBoot::Overlaybd) | None => Ok(None),
    }
}

async fn ensure_ip_address_is_available(
    pool: &sqlx::PgPool,
    network_id: Uuid,
    ip_address: &str,
) -> Result<()> {
    if networks::get_allocation(pool, network_id, ip_address)
        .await?
        .is_some()
    {
        return Err(crate::errors::Error::Conflict(format!(
            "IP address {ip_address} is already allocated on network {network_id}"
        )));
    }

    Ok(())
}

/// Reject a malformed static IP before it reaches an `inet` cast in SQL, where
/// it would surface as a 500, and a rate limiter the hypervisor would ignore
/// (a zero bucket) or refuse when the VM starts (a negative one).
fn ensure_nic_request_is_valid(net: &NewVmNetwork) -> Result<()> {
    if let Some(ip) = net.ip.as_deref()
        && ip.parse::<std::net::IpAddr>().is_err()
    {
        return Err(crate::errors::Error::UnprocessableEntity(format!(
            "Invalid IP address {ip:?} for network interface '{}'",
            net.id
        )));
    }
    if let Some(rate_limiter) = &net.rate_limiter {
        rate_limiter.validate()?;
    }
    Ok(())
}

async fn validate_requested_networks(
    pool: &sqlx::PgPool,
    networks: Option<&[crate::model::vms::NewVmNetwork]>,
) -> Result<()> {
    for net in networks.unwrap_or(&[]) {
        ensure_nic_request_is_valid(net)?;
        if let (Some(network_id), Some(ip_address)) = (net.network_id, net.ip.as_deref()) {
            ensure_ip_address_is_available(pool, network_id, ip_address).await?;
        }
    }

    Ok(())
}

async fn ensure_security_groups_exist(
    pool: &sqlx::PgPool,
    security_group_ids: Option<&[Uuid]>,
) -> Result<()> {
    for security_group_id in security_group_ids.unwrap_or(&[]) {
        security_groups::get(pool, *security_group_id).await?;
    }
    Ok(())
}

async fn allocate_network_ip_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    vm_id: Uuid,
    network_id: Uuid,
    requested_ip: Option<&str>,
) -> Result<String> {
    match networks::allocate_ip_tx(tx, network_id, requested_ip, vm_id).await? {
        Some(allocation) => Ok(allocation.ip_address),
        None => Err(match requested_ip {
            Some(ip_address) => crate::errors::Error::Conflict(format!(
                "IP address {ip_address} is already allocated on network {network_id}"
            )),
            None => crate::errors::Error::UnprocessableEntity("No available IPs in network".into()),
        }),
    }
}

async fn delete_nic_and_release_ip(pool: &sqlx::PgPool, nic: &NetworkInterface) -> Result<()> {
    let mut tx = pool.begin().await?;
    network_interfaces::delete_tx(&mut tx, nic.id).await?;

    if let (Some(network_id), Some(ip_address)) = (nic.network_id, nic.ip_address.as_deref()) {
        networks::release_ip_by_network_and_address_tx(&mut tx, network_id, ip_address).await?;
    }

    tx.commit().await?;
    Ok(())
}

/// Resolve the host that a VM is assigned to, for routing subsequent operations.
async fn host_for_vm(env: &App, vm_id: Uuid) -> Result<Host> {
    let vm = vms::get(env.pool(), vm_id).await?;
    let host_id = vm.host_id.ok_or_else(|| {
        crate::errors::Error::UnprocessableEntity("VM has no assigned host".into())
    })?;
    hosts::get_by_id(env.pool(), host_id)
        .await?
        .ok_or_else(|| crate::errors::Error::UnprocessableEntity("assigned host not found".into()))
}

async fn ensure_resize_capacity(
    env: &App,
    vm: &Vm,
    host: &Host,
    desired_vcpus: Option<i32>,
    desired_ram: Option<i64>,
) -> Result<()> {
    let Some(capacity) =
        hosts::get_resource_capacity(env.pool(), host.id, env.scheduling()).await?
    else {
        return Err(crate::errors::Error::NotFound);
    };

    let target_vcpus = desired_vcpus.unwrap_or(vm.boot_vcpus) as i64;
    if let Some(total_cpus) = capacity.total_cpus {
        let allocated_vcpus = capacity.allocated_vcpus - i64::from(vm.boot_vcpus) + target_vcpus;
        let max_vcpus =
            (f64::from(total_cpus) * env.scheduling().cpu_oversubscription_ratio).floor();
        if (allocated_vcpus as f64) > max_vcpus {
            return Err(crate::errors::Error::UnprocessableEntity(format!(
                "resizing to {} vCPUs would exceed host CPU capacity on {}",
                target_vcpus, host.name
            )));
        }
    }

    let target_memory = desired_ram.unwrap_or(vm.memory_size);
    if let Some(total_memory_bytes) = capacity.total_memory_bytes {
        let allocated_memory = capacity.allocated_memory_bytes - vm.memory_size + target_memory;
        let max_memory =
            (total_memory_bytes as f64 * env.scheduling().memory_oversubscription_ratio).floor();
        if (allocated_memory as f64) > max_memory {
            return Err(crate::errors::Error::UnprocessableEntity(format!(
                "resizing to {} bytes would exceed host memory capacity on {}",
                target_memory, host.name
            )));
        }
    }

    if desired_ram.is_some_and(|ram| ram > vm.memory_size)
        && let Some(available_memory_bytes) = capacity.available_memory_bytes
        && available_memory_bytes <= env.scheduling().memory_health_floor_bytes
    {
        return Err(crate::errors::Error::UnprocessableEntity(format!(
            "host {} is below the configured memory health floor",
            host.name
        )));
    }

    Ok(())
}

#[utoipa::path(
    post,
    path = "/v1/vms/preflight",
    request_body = VmImagePreflightRequest,
    responses(
        (status = 200, description = "OCI image preflight completed", body = VmImagePreflightResponse),
        (status = 422, description = "Image or host is not preflightable"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn preflight_image(
    Extension(env): Extension<App>,
    Json(body): Json<VmImagePreflightRequest>,
) -> Result<ApiResponse<VmImagePreflightResponse>> {
    if body.image_ref.trim().is_empty() {
        return Err(crate::errors::Error::UnprocessableEntity(
            "image_ref is required".into(),
        ));
    }

    let architecture = resolved_vm_architecture(&env, body.architecture.as_deref());
    let boot_mode = body.boot_mode.unwrap_or(BootMode::Kernel);
    let host = select_preflight_host(&env, body.host_id, &architecture, body.image_boot).await?;

    let overlaybd_pool = storage_pools::find_overlaybd_for_host(env.pool(), host.id)
        .await
        .map_err(|e| {
            tracing::error!("Failed to query OverlayBD pool for host {}: {}", host.id, e);
            crate::errors::Error::InternalServerError
        })?;

    let (use_erofs, registry_url, cache_registry) = match body.image_boot {
        Some(ImageBoot::Erofs) => {
            if !host.erofs_image_boot {
                return Err(crate::errors::Error::UnprocessableEntity(format!(
                    "selected host {} does not support EROFS image boot",
                    host.name
                )));
            }
            (true, None, env.images().registry_url.clone())
        }
        Some(ImageBoot::Overlaybd) => match overlaybd_pool {
            Some(pool) => {
                let url = OverlayBdPoolConfig::from_value(&pool.config)
                    .ok_or(crate::errors::Error::InternalServerError)?
                    .url;
                (false, Some(url), None)
            }
            None => {
                return Err(crate::errors::Error::UnprocessableEntity(
                    "no OverlayBD storage pool attached to the selected host".into(),
                ));
            }
        },
        None => match overlaybd_pool {
            Some(pool) => {
                let url = OverlayBdPoolConfig::from_value(&pool.config)
                    .ok_or(crate::errors::Error::InternalServerError)?
                    .url;
                (false, Some(url), None)
            }
            None if host.erofs_image_boot => (true, None, env.images().registry_url.clone()),
            None => {
                return Err(crate::errors::Error::UnprocessableEntity(
                    "selected host has neither an OverlayBD storage pool nor EROFS image boot"
                        .into(),
                ));
            }
        },
    };

    let node_client = NodeClient::new(&host.address, host.port as u16);
    let response = node_client
        .preflight_image(
            &body.image_ref,
            registry_url.as_deref(),
            &architecture,
            &boot_mode.to_string(),
            use_erofs,
            cache_registry.as_deref(),
        )
        .await
        .map_err(|e| {
            tracing::error!(
                host_id = %host.id,
                image_ref = %body.image_ref,
                error = %e,
                "Failed to preflight OCI image on qarax-node"
            );
            crate::errors::Error::InternalServerError
        })?;

    Ok(ApiResponse {
        data: VmImagePreflightResponse {
            bootable: response.bootable,
            host_id: host.id,
            host_name: host.name,
            resolved_image_ref: response.resolved_image_ref,
            architecture: response.architecture,
            checks: response
                .checks
                .into_iter()
                .map(|check| VmImagePreflightCheck {
                    name: check.name,
                    ok: check.ok,
                    detail: check.detail,
                })
                .collect(),
        },
        code: StatusCode::OK,
    })
}

#[utoipa::path(
    get,
    path = "/v1/vms",
    params(crate::handlers::VmListQuery, PageQuery),
    responses(
        (status = 200, description = "VMs, by name", body = crate::pagination::VmPage),
        (status = 422, description = "Invalid limit or cursor"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn list(
    Extension(env): Extension<App>,
    axum::extract::Query(query): axum::extract::Query<crate::handlers::VmListQuery>,
    axum::extract::Query(page): axum::extract::Query<PageQuery>,
) -> Result<ApiResponse<crate::pagination::VmPage>> {
    let page = PageRequest::try_from(page)?;
    let tags: Vec<String> = query
        .tags
        .as_deref()
        .unwrap_or("")
        .split(',')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    let vms = vms::list(env.pool(), query.name.as_deref(), &tags, &page).await?;
    Ok(ApiResponse {
        data: crate::pagination::VmPage::new(vms, &page, |vm| (vm.name.clone(), vm.id)),
        code: StatusCode::OK,
    })
}

#[utoipa::path(
    get,
    path = "/v1/vms/{vm_id}",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier")
    ),
    responses(
        (status = 200, description = "VM details", body = Vm),
        (status = 404, description = "VM not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn get(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
) -> Result<ApiResponse<Vm>> {
    let vm = vms::get(env.pool(), vm_id).await?;
    Ok(ApiResponse {
        data: vm,
        code: StatusCode::OK,
    })
}

#[utoipa::path(
    post,
    path = "/v1/vms",
    request_body = NewVm,
    responses(
        (status = 201, description = "VM created successfully (synchronous)", body = String, content_type = "application/json"),
        (status = 202, description = "VM creation started asynchronously", body = CreateVmResponse),
        (status = 422, description = "Invalid input"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn create(
    Extension(env): Extension<App>,
    Json(vm): Json<NewVm>,
) -> Result<axum::response::Response> {
    let vm = vms::resolve_create_request(env.pool(), vm).await?;

    // If an OCI image_ref is provided, use the async job path
    if vm.image_ref.is_some() {
        return create_with_image(env, vm).await;
    }

    let vm_name = vm.name.clone();
    let id = create_vm_internal(&env, vm).await?;

    Ok(ApiResponse {
        data: id.to_string(),
        code: StatusCode::CREATED,
    }
    .with_audit_event(AuditEvent {
        action: AuditAction::Create,
        resource_type: AuditResourceType::Vm,
        resource_id: id,
        resource_name: Some(vm_name),
        metadata: None,
    }))
}

/// Create a VM from a resolved config: pick host, write DB records, allocate network.
/// Does NOT contact the node. Node provisioning is deferred to VM start.
pub(crate) async fn create_vm_internal(env: &App, vm: ResolvedNewVm) -> Result<Uuid> {
    let accel_config = vm
        .accelerator_config
        .as_ref()
        .and_then(host_gpus::AcceleratorConfig::from_value);
    let mut vm = vm;
    let scheduling_request = scheduling_request_for_vm(env, &vm, accel_config.as_ref()).await?;
    let target_architecture = scheduling_request
        .architecture
        .clone()
        .unwrap_or_else(|| env.control_plane_architecture().to_string());
    persist_vm_scheduling_metadata(&mut vm, &target_architecture);
    validate_requested_networks(env.pool(), vm.networks.as_deref()).await?;
    ensure_security_groups_exist(env.pool(), vm.security_group_ids.as_deref()).await?;

    let mut tx = env.pool().begin().await?;
    let host = pick_host(&mut tx, env, &scheduling_request).await?;
    ensure_host_matches_architecture(&host, &target_architecture)?;
    if let Some(root_disk_object_id) = vm.root_disk_object_id {
        validate_root_disk_for_host(
            &mut tx,
            host.id,
            root_disk_object_id,
            scheduling_request.storage_pool_id,
        )
        .await?;
        let object = storage_objects::get_for_update(&mut tx, root_disk_object_id).await?;
        let storage_pool = storage_pools::get(tx.as_mut(), object.storage_pool_id).await?;
        ensure_storage_object_can_be_attached_tx(&mut tx, &object, &storage_pool, None).await?;
    }

    let id = vms::create_tx(&mut tx, &vm, Some(host.id)).await?;
    register_static_ips_tx(&mut tx, id, vm.networks.as_deref()).await?;
    if let Some(root_disk_object_id) = vm.root_disk_object_id {
        create_root_disk_record(&mut tx, id, root_disk_object_id).await?;
    }

    for net in vm.networks.as_deref().unwrap_or(&[]) {
        network_interfaces::create(&mut tx, id, net).await?;
    }
    if let Some(network_id) = vm.network_id {
        create_managed_network_interface_tx(&mut tx, id, network_id).await?;
    }
    for security_group_id in vm.security_group_ids.as_deref().unwrap_or(&[]) {
        security_groups::add_to_vm(&mut tx, id, *security_group_id).await?;
    }

    if let Some(ref accel) = accel_config {
        allocate_vm_gpus(&mut tx, host.id, id, accel).await?;
    }

    tx.commit().await?;

    Ok(id)
}

/// Async path: pull OCI image and create VM in a background job, return 202 immediately.
async fn create_with_image(env: App, vm: ResolvedNewVm) -> Result<axum::response::Response> {
    let vm_name = vm.name.clone();
    let (vm_id, job_id) = create_vm_with_image_internal(&env, vm).await?;

    Ok(ApiResponse {
        data: CreateVmResponse { vm_id, job_id },
        code: StatusCode::ACCEPTED,
    }
    .with_audit_event(AuditEvent {
        action: AuditAction::Create,
        resource_type: AuditResourceType::Vm,
        resource_id: vm_id,
        resource_name: Some(vm_name),
        metadata: None,
    }))
}

/// Resolve, schedule, persist, and kick off the OCI image-pull background task.
/// Returns (vm_id, image_pull_job_id). VM is left in `Created` once the pull completes.
pub(crate) async fn create_vm_with_image_internal(
    env: &App,
    vm: ResolvedNewVm,
) -> Result<(Uuid, Uuid)> {
    let image_ref = vm
        .image_ref
        .clone()
        .expect("image_ref must be set when calling create_vm_with_image_internal");
    let image_boot = vm
        .image_boot
        .expect("resolve_create_request sets image_boot with image_ref");

    // Pick host eagerly so we return 422 immediately if none are UP
    let accel_config = vm
        .accelerator_config
        .as_ref()
        .and_then(host_gpus::AcceleratorConfig::from_value);
    let mut vm = vm;
    let scheduling_request = scheduling_request_for_vm(env, &vm, accel_config.as_ref()).await?;
    let target_architecture = scheduling_request
        .architecture
        .clone()
        .unwrap_or_else(|| env.control_plane_architecture().to_string());
    persist_vm_scheduling_metadata(&mut vm, &target_architecture);
    validate_requested_networks(env.pool(), vm.networks.as_deref()).await?;
    ensure_security_groups_exist(env.pool(), vm.security_group_ids.as_deref()).await?;

    let mut tx = env.pool().begin().await?;
    let host = pick_host(&mut tx, env, &scheduling_request).await?;
    ensure_host_matches_architecture(&host, &target_architecture)?;
    if let Some(root_disk_object_id) = vm.root_disk_object_id {
        validate_root_disk_for_host(
            &mut tx,
            host.id,
            root_disk_object_id,
            scheduling_request.storage_pool_id,
        )
        .await?;
        let object = storage_objects::get_for_update(&mut tx, root_disk_object_id).await?;
        let storage_pool = storage_pools::get(tx.as_mut(), object.storage_pool_id).await?;
        ensure_storage_object_can_be_attached_tx(&mut tx, &object, &storage_pool, None).await?;
    }

    // An OverlayBD image comes from the host's OverlayBD storage pool; an
    // EROFS one is made on the host itself, or downloaded from the image
    // registry another host pushed it to.
    let import = match image_boot {
        ImageBoot::Overlaybd => ImageImport::Overlaybd(
            storage_pools::find_overlaybd_for_host(tx.as_mut(), host.id)
                .await
                .map_err(|e| {
                    tracing::error!("Failed to query OverlayBD pool for host {}: {}", host.id, e);
                    crate::errors::Error::InternalServerError
                })?
                .ok_or_else(|| {
                    crate::errors::Error::UnprocessableEntity(
                        "no OverlayBD storage pool attached to the selected host".into(),
                    )
                })?,
        ),
        ImageBoot::Erofs => ImageImport::Erofs {
            registry_url: env.images().registry_url.clone(),
        },
    };

    // Resolve boot info based on boot_mode (stored for use at start time)
    let boot_mode = vm.boot_mode.clone().unwrap_or(BootMode::Kernel);
    match boot_mode {
        BootMode::Kernel => {
            let (_kernel, _initramfs, _cmdline) = if let Some(boot_source_id) = vm.boot_source_id {
                let resolved = boot_sources::resolve(tx.as_mut(), boot_source_id)
                    .await
                    .map_err(|e| {
                        tracing::error!(
                            "Failed to resolve boot_source_id {}: {}",
                            boot_source_id,
                            e
                        );
                        crate::errors::Error::UnprocessableEntity(format!(
                            "Invalid boot_source_id: {}",
                            boot_source_id
                        ))
                    })?;
                (
                    resolved.kernel_path,
                    resolved.initramfs_path,
                    resolved.kernel_params,
                )
            } else {
                let d = env.vm_defaults();
                (
                    d.kernel.as_ref().to_string(),
                    d.initramfs
                        .as_ref()
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string()),
                    d.cmdline.as_ref().to_string(),
                )
            };
        }
        BootMode::Firmware => {
            let d = env.vm_defaults();
            let firmware = d
                .firmware
                .as_ref()
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            if firmware.is_none() {
                return Err(crate::errors::Error::UnprocessableEntity(
                    "firmware boot mode requires a firmware path (set vm_defaults.firmware or VM_FIRMWARE env var)".into(),
                ));
            }
        }
    }

    // Validate persistent_upper_pool_id if provided: must be Local/NFS, Active,
    // and already attached to the selected host.
    let persistent_upper_pool_id = vm.persistent_upper_pool_id;
    if let Some(upper_pool_id) = persistent_upper_pool_id {
        let upper_pool = storage_pools::get(tx.as_mut(), upper_pool_id)
            .await
            .map_err(|e| match e {
                sqlx::Error::RowNotFound => crate::errors::Error::UnprocessableEntity(format!(
                    "persistent_upper_pool_id {} not found",
                    upper_pool_id
                )),
                _ => {
                    tracing::error!("Failed to get storage pool {}: {}", upper_pool_id, e);
                    crate::errors::Error::InternalServerError
                }
            })?;

        if upper_pool.status != storage_pools::StoragePoolStatus::Active {
            return Err(crate::errors::Error::UnprocessableEntity(format!(
                "persistent_upper_pool_id {} is not active",
                upper_pool_id
            )));
        }

        match upper_pool.pool_type {
            storage_pools::StoragePoolType::Local | storage_pools::StoragePoolType::Nfs => {}
            _ => {
                return Err(crate::errors::Error::UnprocessableEntity(
                    "persistent_upper_pool_id must be a Local or NFS pool".into(),
                ));
            }
        }

        let attached = storage_pools::host_has_pool(tx.as_mut(), host.id, upper_pool_id)
            .await
            .map_err(|e| {
                tracing::error!("Failed to check pool attachment: {}", e);
                crate::errors::Error::InternalServerError
            })?;
        if !attached {
            return Err(crate::errors::Error::UnprocessableEntity(format!(
                "persistent_upper_pool_id {} is not attached to the selected host",
                upper_pool_id
            )));
        }
    }

    // Create VM row with PENDING status
    let vm_id = vms::create_tx_with_status(&mut tx, &vm, Some(host.id), VmStatus::Pending).await?;
    register_static_ips_tx(&mut tx, vm_id, vm.networks.as_deref()).await?;

    // Store network interfaces in the transaction
    for net in vm.networks.as_deref().unwrap_or(&[]) {
        network_interfaces::create(&mut tx, vm_id, net).await?;
    }
    if let Some(network_id) = vm.network_id {
        create_managed_network_interface_tx(&mut tx, vm_id, network_id).await?;
    }
    for security_group_id in vm.security_group_ids.as_deref().unwrap_or(&[]) {
        security_groups::add_to_vm(&mut tx, vm_id, *security_group_id).await?;
    }
    if let Some(root_disk_object_id) = vm.root_disk_object_id {
        create_root_disk_record(&mut tx, vm_id, root_disk_object_id).await?;
    }

    // Allocate GPUs atomically inside the transaction
    if let Some(ref accel) = accel_config {
        allocate_vm_gpus(&mut tx, host.id, vm_id, accel).await?;
    }

    tx.commit().await?;

    // Create job record
    let job = jobs::create(
        env.pool(),
        NewJob {
            job_type: JobType::ImagePull,
            description: Some(format!("Pulling image {}", image_ref)),
            resource_id: Some(vm_id),
            resource_type: Some(jobs::resource_types::VM.to_string()),
        },
    )
    .await?;
    let job_id = job.id;

    let image_upper_size_bytes = vms::image_upper_size_bytes(&vm.config);

    // Spawn background task
    let db_pool = env.pool_arc();

    tokio::spawn(async move {
        tracing::info!(vm_id = %vm_id, job_id = %job_id, image_ref = %image_ref, "Starting async OCI image pull");

        if let Err(e) = jobs::mark_running(&db_pool, job_id).await {
            fail_image_pull(
                &db_pool,
                vm_id,
                job_id,
                format!("failed to mark job as running: {e}"),
            )
            .await;
            return;
        }

        let node_client = NodeClient::new(&host.address, host.port as u16);

        match import {
            ImageImport::Overlaybd(overlaybd_pool) => {
                run_overlaybd_create(
                    &node_client,
                    &db_pool,
                    vm_id,
                    job_id,
                    &image_ref,
                    &overlaybd_pool.config,
                    overlaybd_pool.id,
                    persistent_upper_pool_id,
                )
                .await
            }
            ImageImport::Erofs { registry_url } => {
                run_erofs_import(
                    &node_client,
                    &db_pool,
                    host.id,
                    vm_id,
                    job_id,
                    &image_ref,
                    registry_url.as_deref(),
                    persistent_upper_pool_id,
                    image_upper_size_bytes,
                )
                .await
            }
        }
    });

    Ok((vm_id, job_id))
}

/// Where a VM's image-pull job gets its image.
enum ImageImport {
    /// From the OverlayBD pool attached to the VM's host, into whose registry
    /// the host converts it.
    Overlaybd(storage_pools::StoragePool),
    /// The VM's host makes the image's EROFS image, or downloads it from
    /// `registry_url` (`images.registry_url`) when another host has pushed
    /// it there.
    Erofs { registry_url: Option<String> },
}

/// Allocate an IP from the given network and create the default network interface record for a VM.
async fn create_managed_network_interface_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    vm_id: uuid::Uuid,
    network_id: uuid::Uuid,
) -> Result<(), crate::errors::Error> {
    let ip = allocate_network_ip_tx(tx, vm_id, network_id, None).await?;
    let net = crate::model::vms::NewVmNetwork {
        id: "net0".to_string(),
        network_id: Some(network_id),
        ip: Some(ip),
        ..Default::default()
    };
    network_interfaces::create(tx, vm_id, &net).await?;

    Ok(())
}

/// Helper to register explicitly provided static IPs in IPAM during VM creation.
async fn register_static_ips_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    vm_id: Uuid,
    networks: Option<&[crate::model::vms::NewVmNetwork]>,
) -> Result<()> {
    for net in networks.unwrap_or(&[]) {
        if let (Some(net_id), Some(ip)) = (net.network_id, &net.ip) {
            allocate_network_ip_tx(tx, vm_id, net_id, Some(ip)).await?;
        }
    }
    Ok(())
}

/// Fail an image-pull job. The VM it was creating never reached a node, so it
/// leaves `Pending` for `Unknown`.
async fn fail_image_pull(db_pool: &sqlx::PgPool, vm_id: Uuid, job_id: Uuid, msg: String) {
    tracing::error!(vm_id = %vm_id, job_id = %job_id, error = %msg, "VM image pull failed");
    // The VM first: whoever waited for the job reads the VM next.
    let _ = vms::transition(db_pool, vm_id, &[VmStatus::Pending], VmStatus::Unknown).await;
    let _ = jobs::mark_failed(db_pool, job_id, &msg).await;
}

/// Background task for an EROFS VM: its host makes the EROFS image of the
/// VM's image (or downloads it from `registry_url`, which it pushes the
/// image it makes to), and the VM records the ref the host pinned the image
/// to, which it boots from then on. When `persistent_upper_pool_id` is set,
/// also creates and formats a persistent ext4 raw disk on that pool and
/// attaches it as `image_upper`.
#[allow(clippy::too_many_arguments)]
async fn run_erofs_import(
    node_client: &NodeClient,
    db_pool: &sqlx::PgPool,
    host_id: Uuid,
    vm_id: Uuid,
    job_id: Uuid,
    image_ref: &str,
    registry_url: Option<&str>,
    persistent_upper_pool_id: Option<Uuid>,
    image_upper_size_bytes: Option<i64>,
) {
    let import = match node_client
        .import_erofs_image(image_ref, registry_url)
        .await
    {
        Ok(import) => import,
        Err(e) => {
            let msg = format!("Failed to import EROFS image: {e:#}");
            fail_image_pull(db_pool, vm_id, job_id, msg).await;
            return;
        }
    };

    let _ = jobs::update_progress(db_pool, job_id, 50).await;

    let mut created_upper_so: Option<Uuid> = None;
    if let Some(upper_pool_id) = persistent_upper_pool_id {
        let size_bytes = image_upper_size_bytes.unwrap_or(vms::DEFAULT_EROFS_UPPER_SIZE_BYTES);
        let upper_so = match storage_objects::create_managed_owned_by_vm_returning(
            db_pool,
            NewStorageObject {
                name: format!("erofs-upper-{vm_id}"),
                storage_pool_id: Some(upper_pool_id),
                object_type: StorageObjectType::Disk,
                size_bytes,
                config: serde_json::json!({ "format": storage_objects::ImageFormat::Raw }),
                parent_id: None,
            },
            host_id,
            vm_id,
        )
        .await
        {
            Ok(so) => so,
            Err(e) => {
                let msg = format!("Failed to create persistent EROFS upper storage object: {e}");
                fail_image_pull(db_pool, vm_id, job_id, msg).await;
                return;
            }
        };
        created_upper_so = Some(upper_so.id);

        let Some(upper_path) = storage_objects::get_path_from_config(&upper_so.config) else {
            let _ = storage_objects::delete(db_pool, upper_so.id).await;
            let msg = "Persistent EROFS upper storage object has no path in config".to_string();
            fail_image_pull(db_pool, vm_id, job_id, msg).await;
            return;
        };

        if let Err(e) = node_client
            .create_disk_ext4(&upper_path, size_bytes, false)
            .await
        {
            let _ = storage_objects::delete(db_pool, upper_so.id).await;
            let msg = format!("Failed to format persistent EROFS upper ext4 disk: {e:#}");
            fail_image_pull(db_pool, vm_id, job_id, msg).await;
            return;
        }

        let upper_disk = NewVmDisk {
            vm_id,
            storage_object_id: Some(upper_so.id),
            logical_name: vms::EROFS_UPPER_DISK_LOGICAL_NAME.to_string(),
            device_path: "/dev/vda".to_string(),
            boot_order: None,
            read_only: Some(false),
            ..Default::default()
        };
        if let Err(e) = vm_disks::create(db_pool, &upper_disk).await {
            let _ = storage_objects::delete(db_pool, upper_so.id).await;
            let msg = format!("Failed to attach persistent EROFS upper disk: {e}");
            fail_image_pull(db_pool, vm_id, job_id, msg).await;
            return;
        }
    }

    if let Err(e) = vms::set_image_resolved_ref(db_pool, vm_id, &import.image_ref).await {
        if let Some(so_id) = created_upper_so {
            let _ = storage_objects::delete(db_pool, so_id).await;
        }
        let msg = format!("Failed to record the VM's imported image: {e}");
        fail_image_pull(db_pool, vm_id, job_id, msg).await;
        return;
    }

    let _ = vms::transition(db_pool, vm_id, &[VmStatus::Pending], VmStatus::Created).await;
    let result = serde_json::json!({ "image_ref": import.image_ref, "digest": import.digest });
    let _ = jobs::mark_completed(db_pool, job_id, Some(result)).await;

    tracing::info!(vm_id = %vm_id, job_id = %job_id, "VM creation job completed (erofs)");
}

/// Background task for the OverlayBD lazy block loading path.
#[allow(clippy::too_many_arguments)]
async fn run_overlaybd_create(
    node_client: &NodeClient,
    db_pool: &sqlx::PgPool,
    vm_id: uuid::Uuid,
    job_id: uuid::Uuid,
    image_ref: &str,
    pool_config: &serde_json::Value,
    storage_pool_id: uuid::Uuid,
    persistent_upper_pool_id: Option<uuid::Uuid>,
) {
    // Extract registry URL from pool config
    let registry_url = match OverlayBdPoolConfig::from_value(pool_config) {
        Some(cfg) => cfg.url,
        None => {
            let msg = "OverlayBD pool config missing 'url' field".to_string();
            fail_image_pull(db_pool, vm_id, job_id, msg).await;
            return;
        }
    };

    // Step 1: Import (convert + push) image to local registry
    let import_result = match node_client
        .import_overlaybd_image(image_ref, &registry_url)
        .await
    {
        Ok(r) => r,
        Err(e) => {
            let msg = format!("Failed to import OverlayBD image: {}", e);
            fail_image_pull(db_pool, vm_id, job_id, msg).await;
            return;
        }
    };

    let _ = jobs::update_progress(db_pool, job_id, 50).await;

    // Step 2: Create a storage object for the imported image, then persist a vm_disk record
    let so_config = serde_json::json!({
        "image_ref": import_result.image_ref,
        "registry_url": registry_url,
        "digest": if import_result.digest.is_empty() { None } else { Some(&import_result.digest) },
    });
    // The VM's own: it goes with the VM.
    let so_id = match storage_objects::create_owned_by_vm(
        db_pool,
        storage_objects::NewStorageObject {
            name: format!("overlaybd-{}", vm_id),
            storage_pool_id: Some(storage_pool_id),
            object_type: storage_objects::StorageObjectType::OciImage,
            size_bytes: import_result.size_bytes,
            config: so_config,
            parent_id: None,
        },
        vm_id,
    )
    .await
    {
        Ok(id) => id,
        Err(e) => {
            let msg = format!("Failed to create storage object for OverlayBD disk: {}", e);
            fail_image_pull(db_pool, vm_id, job_id, msg).await;
            return;
        }
    };

    // Pick the next available vd* disk ID (vda, vdb, vdc, ...)
    let existing_disks = match vm_disks::list_by_vm(db_pool, vm_id).await {
        Ok(d) => d,
        Err(e) => {
            let msg = format!("Failed to list existing disks: {}", e);
            fail_image_pull(db_pool, vm_id, job_id, msg).await;
            return;
        }
    };
    let logical_name = next_disk_id(&existing_disks);

    // Optionally create a persistent OverlaybdUpper StorageObject on the
    // caller-supplied pool so that writes survive VM deletion.
    let upper_so_id = if let Some(upper_pool_id) = persistent_upper_pool_id {
        match async {
            let host_id = vms::get(db_pool, vm_id)
                .await?
                .host_id
                .ok_or(sqlx::Error::RowNotFound)?;
            storage_objects::create_managed(
                db_pool,
                storage_objects::NewStorageObject {
                    name: format!("overlaybd-upper-{}", vm_id),
                    storage_pool_id: Some(upper_pool_id),
                    object_type: storage_objects::StorageObjectType::OverlaybdUpper,
                    size_bytes: 0,
                    config: serde_json::Value::Object(serde_json::Map::new()),
                    parent_id: None,
                },
                host_id,
            )
            .await
        }
        .await
        {
            Ok(id) => Some(id),
            Err(e) => {
                let msg = format!("Failed to create OverlaybdUpper storage object: {}", e);
                if let Err(cleanup_err) = storage_objects::delete(db_pool, so_id).await {
                    tracing::warn!(vm_id = %vm_id, storage_object_id = %so_id, error = %cleanup_err, "Failed to clean up orphaned OciImage storage object");
                }
                fail_image_pull(db_pool, vm_id, job_id, msg).await;
                return;
            }
        }
    } else {
        None
    };

    let disk_record = NewVmDisk {
        vm_id,
        storage_object_id: Some(so_id),
        logical_name: logical_name.clone(),
        device_path: format!("/dev/{}", logical_name),
        boot_order: Some(0),
        read_only: Some(false),
        upper_storage_object_id: upper_so_id,
        ..Default::default()
    };
    if let Err(e) = vm_disks::create(db_pool, &disk_record).await {
        let msg = format!("Failed to persist OverlayBD disk record: {}", e);
        if let Err(cleanup_err) = storage_objects::delete(db_pool, so_id).await {
            tracing::warn!(vm_id = %vm_id, storage_object_id = %so_id, error = %cleanup_err, "Failed to clean up orphaned storage object");
        }
        if let Some(upper_id) = upper_so_id
            && let Err(cleanup_err) = storage_objects::delete(db_pool, upper_id).await
        {
            tracing::warn!(vm_id = %vm_id, storage_object_id = %upper_id, error = %cleanup_err, "Failed to clean up orphaned OverlaybdUpper storage object");
        }
        fail_image_pull(db_pool, vm_id, job_id, msg).await;
        return;
    }

    // Mark VM as created (node provisioning is deferred to vm start)
    let _ = vms::transition(db_pool, vm_id, &[VmStatus::Pending], VmStatus::Created).await;
    let result = serde_json::json!({ "digest": import_result.digest });
    let _ = jobs::mark_completed(db_pool, job_id, Some(result)).await;

    tracing::info!(vm_id = %vm_id, job_id = %job_id, "VM creation job completed (overlaybd)");
}

#[utoipa::path(
    post,
    path = "/v1/vms/{vm_id}/start",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier")
    ),
    responses(
        (status = 202, description = "VM start accepted", body = VmStartResponse),
        (status = 404, description = "VM not found"),
        (status = 422, description = "VM not in a startable state"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn start(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
) -> Result<axum::response::Response> {
    let job_id = start_vm_internal(&env, vm_id).await?;

    Ok(ApiResponse {
        data: VmStartResponse { job_id },
        code: StatusCode::ACCEPTED,
    }
    .with_audit_event(AuditEvent {
        action: AuditAction::Start,
        resource_type: AuditResourceType::Vm,
        resource_id: vm_id,
        resource_name: None,
        metadata: None,
    }))
}

/// Count now as the VM's last activity
///
/// Restarts the VM's idle timeout, as a call to its guest does: for a VM
/// that is used in a way qarax doesn't see, over its network, say.
#[utoipa::path(
    post,
    path = "/v1/vms/{vm_id}/keepalive",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier")
    ),
    responses(
        (status = 204, description = "The VM's idle timeout counts from now"),
        (status = 404, description = "VM not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn keepalive(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
) -> Result<ApiResponse<()>> {
    vms::get(env.pool(), vm_id).await?;
    vms::touch_activity(env.pool(), vm_id).await?;

    Ok(ApiResponse {
        data: (),
        code: StatusCode::NO_CONTENT,
    })
}

/// Kick off an async VM start: validate state, build CreateVmRequest, spawn background task.
/// Returns the job ID.
pub(crate) async fn start_vm_internal(env: &App, vm_id: Uuid) -> Result<Uuid> {
    let vm = vms::get(env.pool(), vm_id).await?;
    VmOp::Start.check(vm.status)?;

    let host = host_for_vm(env, vm_id).await?;
    if let Some(architecture) = persisted_vm_architecture(&vm) {
        ensure_host_matches_architecture(&host, &architecture)?;
    }
    ensure_vm_disk_attachments_can_start(env.pool(), vm_id).await?;

    // Holding the VM in Pending keeps a second start (or any other
    // operation) out until this job moves it on.
    let original_status = vms::apply(env.pool(), vm_id, VmOp::Start).await?;
    #[cfg(feature = "otel")]
    let metrics = env.metrics_arc();
    #[cfg(feature = "otel")]
    let initial_status_label = original_status.to_string();

    let start_setup: Result<(Option<CreateVmRequest>, Uuid)> = async {
        let create_req = if original_status == VmStatus::Created {
            Some(build_create_vm_request(env, &vm).await.map_err(|e| {
                tracing::error!("Failed to build CreateVmRequest for {}: {}", vm_id, e);
                e
            })?)
        } else {
            None
        };

        let job = jobs::create(
            env.pool(),
            NewJob {
                job_type: JobType::VmStart,
                description: Some(format!("Starting VM {}", vm.name)),
                resource_id: Some(vm_id),
                resource_type: Some(jobs::resource_types::VM.to_string()),
            },
        )
        .await?;

        Ok((create_req, job.id))
    }
    .await;

    let (create_req, job_id) = match start_setup {
        Ok(values) => values,
        Err(err) => {
            if let Err(revert_err) =
                vms::transition(env.pool(), vm_id, &[VmStatus::Pending], original_status).await
            {
                error!(
                    vm_id = %vm_id,
                    error = %revert_err,
                    "Failed to restore VM status after start preflight failure"
                );
            }
            return Err(err);
        }
    };

    let db_pool = env.pool_arc();
    let env_for_start = env.clone();

    tokio::spawn(async move {
        tracing::info!(vm_id = %vm_id, job_id = %job_id, "Starting async VM start");
        #[cfg(feature = "otel")]
        let start_time = Instant::now();
        #[cfg(feature = "otel")]
        let record_vm_start_metric = |result: &str| {
            let duration = start_time.elapsed().as_secs_f64();
            let attrs = [
                KeyValue::new("result", result.to_string()),
                KeyValue::new("initial_status", initial_status_label.clone()),
            ];
            metrics
                .vm_start_job_duration_seconds
                .record(duration, &attrs);
            metrics.vm_start_jobs_total.add(1, &attrs);
        };

        // Every failure hands the VM back in the status it was started
        // from, and then fails the job: whoever waited for the job reads the
        // VM next.
        let fail = |msg: String| {
            let db_pool = &db_pool;
            #[cfg(feature = "otel")]
            let record_vm_start_metric = &record_vm_start_metric;
            async move {
                tracing::error!(vm_id = %vm_id, job_id = %job_id, error = %msg, "VM start failed");
                let _ =
                    vms::transition(db_pool, vm_id, &[VmStatus::Pending], original_status).await;
                let _ = jobs::mark_failed(db_pool, job_id, &msg).await;
                #[cfg(feature = "otel")]
                record_vm_start_metric("failed");
            }
        };

        if let Err(e) = jobs::mark_running(&db_pool, job_id).await {
            fail(format!("failed to mark job as running: {e}")).await;
            return;
        }

        let node_client = NodeClient::new(&host.address, host.port as u16);

        if let Err(msg) = ensure_vm_start_allowed(&db_pool, vm_id).await {
            fail(msg).await;
            return;
        }

        // A VM is defined on its node when it first starts (`Created`). A node
        // that restarted has forgotten the VMs it didn't find running (a host
        // reboot takes them all), so one it no longer has is defined there
        // again from its record, as failover does on another host.
        let create_req = match create_req {
            Some(req) => Some(req),
            None if node_lost_vm(&node_client, vm_id).await => {
                match build_create_vm_request(&env_for_start, &vm).await {
                    Ok(req) => Some(req),
                    Err(e) => {
                        fail(format!("defining the VM on its node again failed: {e:#}")).await;
                        return;
                    }
                }
            }
            None => None,
        };
        if let Some(req) = create_req {
            if let Err(e) = node_client.create_vm(req).await {
                fail(format!("create_vm failed: {:#}", e)).await;
                return;
            }

            if let Err(msg) = ensure_vm_start_allowed(&db_pool, vm_id).await {
                let _ = node_client.delete_vm(vm_id).await;
                fail(msg).await;
                return;
            }

            let _ = jobs::update_progress(&db_pool, job_id, 50).await;
        }

        if let Err(msg) = ensure_vm_start_allowed(&db_pool, vm_id).await {
            fail(msg).await;
            return;
        }

        // Before boot, so the guest never runs without its security groups.
        if let Err(e) =
            network_policy::sync_vm_firewall_on_host(env_for_start.pool(), vm_id, host.id).await
        {
            fail(format!("sync_vm_firewall failed: {e}")).await;
            return;
        }

        if let Err(e) = node_client.start_vm(vm_id).await {
            fail(format!("start_vm failed: {:#}", e)).await;
            return;
        }

        let _ = vms::transition(&db_pool, vm_id, &[VmStatus::Pending], VmStatus::Running).await;
        let _ = jobs::mark_completed(&db_pool, job_id, None).await;
        #[cfg(feature = "otel")]
        record_vm_start_metric("success");

        tracing::info!(vm_id = %vm_id, job_id = %job_id, "VM start job completed");
    });

    Ok(job_id)
}

/// Whether the VM's node answers that it doesn't have the VM. Any other error
/// (the node unreachable, say) is left to the start request to report.
async fn node_lost_vm(client: &NodeClient, vm_id: Uuid) -> bool {
    match client.get_vm_info(vm_id).await {
        Ok(_) => false,
        Err(e) => matches!(
            e.downcast_ref::<crate::errors::Error>(),
            Some(crate::errors::Error::NotFound)
        ),
    }
}

async fn ensure_vm_start_allowed(
    pool: &sqlx::PgPool,
    vm_id: Uuid,
) -> std::result::Result<(), String> {
    match vms::get(pool, vm_id).await {
        Ok(_) => {}
        Err(sqlx::Error::RowNotFound) => return Err("VM was deleted before start".to_string()),
        Err(e) => return Err(format!("failed to reload VM before start: {e}")),
    }

    ensure_vm_disk_attachments_can_start(pool, vm_id)
        .await
        .map_err(|e| e.to_string())
}

/// Stop a VM, letting the guest shut down first.
///
/// A Cloud Hypervisor guest gets its ACPI power button and the node's graceful
/// stop timeout (`qarax-node --graceful-stop-timeout-secs`, 30 s by default) to
/// power off before it is forced off. A Firecracker guest with the guest agent
/// is asked to shut down through it, with the same timeout; one without the
/// agent is killed. Use force-stop to power a VM off immediately.
#[utoipa::path(
    post,
    path = "/v1/vms/{vm_id}/stop",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier")
    ),
    responses(
        (status = 200, description = "VM stopped successfully"),
        (status = 404, description = "VM not found"),
        (status = 422, description = "VM is held by a running start, migrate or commit job"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn stop(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
) -> Result<axum::response::Response> {
    VmOp::Stop.check(vms::get(env.pool(), vm_id).await?.status)?;
    let host = host_for_vm(&env, vm_id).await?;
    let node_client = NodeClient::new(&host.address, host.port as u16);
    match node_client.stop_vm(vm_id).await {
        Ok(()) => {}
        Err(e)
            if e.downcast_ref::<crate::errors::Error>()
                .map(|e| matches!(e, crate::errors::Error::NotFound))
                .unwrap_or(false) =>
        {
            // VM process already gone on the node — treat as already stopped
            tracing::warn!(vm_id = %vm_id, "VM not found on node during stop, treating as already stopped");
        }
        Err(e) => {
            tracing::error!("Failed to stop VM on qarax-node: {}", e);
            return Err(crate::errors::Error::InternalServerError);
        }
    }

    vms::apply(env.pool(), vm_id, VmOp::Stop).await?;

    // Release any allocated GPUs
    if let Err(e) = host_gpus::deallocate_by_vm(env.pool(), vm_id).await {
        warn!("Failed to deallocate GPUs for VM {}: {}", vm_id, e);
    }

    Ok(ApiResponse {
        data: (),
        code: StatusCode::OK,
    }
    .with_audit_event(AuditEvent {
        action: AuditAction::Stop,
        resource_type: AuditResourceType::Vm,
        resource_id: vm_id,
        resource_name: None,
        metadata: None,
    }))
}

#[utoipa::path(
    post,
    path = "/v1/vms/{vm_id}/force-stop",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier")
    ),
    responses(
        (status = 200, description = "VM force stopped successfully"),
        (status = 404, description = "VM not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn force_stop(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
) -> Result<axum::response::Response> {
    let host = host_for_vm(&env, vm_id).await?;
    let node_client = NodeClient::new(&host.address, host.port as u16);
    match node_client.force_stop_vm(vm_id).await {
        Ok(()) => {}
        Err(e)
            if e.downcast_ref::<crate::errors::Error>()
                .map(|e| matches!(e, crate::errors::Error::NotFound))
                .unwrap_or(false) =>
        {
            tracing::warn!(vm_id = %vm_id, "VM not found on node during force stop, treating as already stopped");
        }
        Err(e) => {
            tracing::error!("Failed to force stop VM on qarax-node: {}", e);
            return Err(crate::errors::Error::InternalServerError);
        }
    }

    vms::apply(env.pool(), vm_id, VmOp::ForceStop).await?;

    // Release any allocated GPUs
    if let Err(e) = host_gpus::deallocate_by_vm(env.pool(), vm_id).await {
        warn!("Failed to deallocate GPUs for VM {}: {}", vm_id, e);
    }

    Ok(ApiResponse {
        data: (),
        code: StatusCode::OK,
    }
    .with_audit_event(AuditEvent {
        action: AuditAction::ForceStop,
        resource_type: AuditResourceType::Vm,
        resource_id: vm_id,
        resource_name: None,
        metadata: None,
    }))
}

#[utoipa::path(
    post,
    path = "/v1/vms/{vm_id}/pause",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier")
    ),
    responses(
        (status = 200, description = "VM paused successfully"),
        (status = 404, description = "VM not found"),
        (status = 422, description = "VM is held by a running start, migrate or commit job"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn pause(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
) -> Result<axum::response::Response> {
    VmOp::Pause.check(vms::get(env.pool(), vm_id).await?.status)?;
    let host = host_for_vm(&env, vm_id).await?;
    let node_client = NodeClient::new(&host.address, host.port as u16);
    node_client.pause_vm(vm_id).await.map_err(|e| {
        tracing::error!("Failed to pause VM on qarax-node: {}", e);
        crate::errors::Error::InternalServerError
    })?;

    vms::apply(env.pool(), vm_id, VmOp::Pause).await?;

    Ok(ApiResponse {
        data: (),
        code: StatusCode::OK,
    }
    .with_audit_event(AuditEvent {
        action: AuditAction::Pause,
        resource_type: AuditResourceType::Vm,
        resource_id: vm_id,
        resource_name: None,
        metadata: None,
    }))
}

#[utoipa::path(
    post,
    path = "/v1/vms/{vm_id}/resume",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier")
    ),
    responses(
        (status = 200, description = "VM resumed successfully"),
        (status = 404, description = "VM not found"),
        (status = 422, description = "VM is held by a running start, migrate or commit job"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn resume(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
) -> Result<axum::response::Response> {
    VmOp::Resume.check(vms::get(env.pool(), vm_id).await?.status)?;
    let host = host_for_vm(&env, vm_id).await?;
    let node_client = NodeClient::new(&host.address, host.port as u16);
    node_client.resume_vm(vm_id).await.map_err(|e| {
        tracing::error!("Failed to resume VM on qarax-node: {}", e);
        crate::errors::Error::InternalServerError
    })?;

    vms::apply(env.pool(), vm_id, VmOp::Resume).await?;

    Ok(ApiResponse {
        data: (),
        code: StatusCode::OK,
    }
    .with_audit_event(AuditEvent {
        action: AuditAction::Resume,
        resource_type: AuditResourceType::Vm,
        resource_id: vm_id,
        resource_name: None,
        metadata: None,
    }))
}

#[utoipa::path(
    get,
    path = "/v1/vms/{vm_id}/snapshots",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier"),
        crate::handlers::NameQuery
    ),
    responses(
        (status = 200, description = "List snapshots for a VM", body = Vec<Snapshot>),
        (status = 404, description = "VM not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn list_snapshots(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
    axum::extract::Query(query): axum::extract::Query<crate::handlers::NameQuery>,
) -> Result<ApiResponse<Vec<Snapshot>>> {
    // Return 404 if VM doesn't exist
    let _vm = vms::get(env.pool(), vm_id).await?;

    let list = snapshots::list_for_vm(env.pool(), vm_id, query.name.as_deref()).await?;

    Ok(ApiResponse {
        data: list,
        code: StatusCode::OK,
    })
}

async fn record_ready_vm_backup(pool: &PgPool, snapshot: &Snapshot) -> Result<Backup> {
    backups::create(
        pool,
        &NewBackup {
            name: snapshot.name.clone(),
            backup_type: BackupType::Vm,
            vm_id: Some(snapshot.vm_id),
            snapshot_id: Some(snapshot.id),
            storage_object_id: snapshot.storage_object_id,
        },
    )
    .await
    .map_err(Into::into)
}

pub(crate) async fn create_vm_snapshot(
    env: &App,
    vm_id: Uuid,
    body: &CreateSnapshotRequest,
) -> Result<Snapshot> {
    let host = host_for_vm(env, vm_id).await?;

    // Resolve the storage pool: explicit → VM's primary disk's pool → any active non-OverlayBD.
    let preferred_pool_id = if body.storage_pool_id.is_some() {
        body.storage_pool_id
    } else {
        let disks = vm_disks::list_by_vm(env.pool(), vm_id).await?;
        let mut found = None;
        for disk in &disks {
            if let Some(so_id) = disk.storage_object_id
                && let Ok(so) = storage_objects::get(env.pool(), so_id).await
            {
                let pool_row = storage_pools::get(env.pool(), so.storage_pool_id).await;
                if let Ok(sp) = pool_row
                    && sp.pool_type != storage_pools::StoragePoolType::OverlayBd
                {
                    found = Some(sp.id);
                    break;
                }
            }
        }
        found
    };

    let pool_id = storage_pools::pick_active_non_overlaybd(env.pool(), preferred_pool_id)
        .await?
        .ok_or_else(|| {
            crate::errors::Error::UnprocessableEntity(
                "no suitable storage pool available for snapshot".into(),
            )
        })?;

    let name = body
        .name
        .clone()
        .unwrap_or_else(|| format!("snapshot-{}", &Uuid::new_v4().to_string()[..8]));

    // Create the storage object — path is derived from the pool config.
    let so_id = storage_objects::create(
        env.pool(),
        NewStorageObject {
            name: name.clone(),
            storage_pool_id: Some(pool_id),
            object_type: StorageObjectType::Snapshot,
            size_bytes: 0,
            config: serde_json::Value::Null,
            parent_id: None,
        },
    )
    .await?;

    let so = storage_objects::get(env.pool(), so_id).await?;

    let dir_path = storage_objects::get_path_from_config(&so.config)
        .ok_or(crate::errors::Error::InternalServerError)?;
    let snapshot_url = format!("file://{}", dir_path);

    let id = snapshots::create(
        env.pool(),
        &NewSnapshot {
            vm_id,
            storage_object_id: so_id,
            name,
        },
    )
    .await?;

    let node_client = NodeClient::new(&host.address, host.port as u16);

    // Pause the VM before snapshotting
    if let Err(e) = node_client.pause_vm(vm_id).await {
        error!("Failed to pause VM before snapshot: {}", e);
        let _ = snapshots::update_status(env.pool(), id, SnapshotStatus::Failed).await;
        return Err(crate::errors::Error::InternalServerError);
    }

    // Take the snapshot
    let snap_result = node_client.snapshot_vm(vm_id, &snapshot_url).await;

    // Always attempt to resume, but capture the result — a failed resume means
    // the VM is stuck Paused and the client must be informed even if the
    // snapshot data itself is valid.
    let resume_result = node_client.resume_vm(vm_id).await;
    if let Err(e) = &resume_result {
        error!("Failed to resume VM after snapshot: {}", e);
        // The VM monitor takes a running VM's pause on its node for a
        // snapshot's, so the pause that stays is recorded here.
        let _ = vms::transition(env.pool(), vm_id, &[VmStatus::Running], VmStatus::Paused).await;
    }

    match snap_result {
        Ok(()) => {
            snapshots::update_status(env.pool(), id, SnapshotStatus::Ready).await?;

            // Snapshot succeeded but VM is stuck Paused — return an error so
            // the client knows manual intervention is needed.
            if resume_result.is_err() {
                return Err(crate::errors::Error::InternalServerError);
            }
        }
        Err(e) => {
            error!("Failed to snapshot VM: {:#}", e);
            let _ = snapshots::update_status(env.pool(), id, SnapshotStatus::Failed).await;
            // A VM the node refuses to snapshot, such as one with a disk it
            // can't capture, is the request's to fix.
            return Err(match e.downcast::<crate::errors::Error>() {
                Ok(e) => e,
                Err(_) => crate::errors::Error::InternalServerError,
            });
        }
    }

    snapshots::get(env.pool(), id).await.map_err(Into::into)
}

/// Snapshot a running VM: its memory, its devices and its writable disks, so
/// that a restore brings back the disks as they were too. The VM is paused
/// while its disks are copied (a reflink where their filesystem has them).
/// Refused for a VM with a writable disk that can't be copied whole while it
/// runs: a qcow2 disk, an OCI image's, or one on an iSCSI pool.
#[utoipa::path(
    post,
    path = "/v1/vms/{vm_id}/snapshots",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier")
    ),
    request_body = CreateSnapshotRequest,
    responses(
        (status = 201, description = "Snapshot created", body = Snapshot),
        (status = 404, description = "VM not found"),
        (status = 422, description = "The VM has a writable disk a snapshot can't capture"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn create_snapshot(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
    Json(body): Json<CreateSnapshotRequest>,
) -> Result<ApiResponse<Snapshot>> {
    let snapshot = create_vm_snapshot(&env, vm_id, &body).await?;
    let _backup = record_ready_vm_backup(env.pool(), &snapshot).await?;

    Ok(ApiResponse {
        data: snapshot,
        code: StatusCode::CREATED,
    })
}

pub(crate) async fn restore_vm_from_snapshot(
    env: &App,
    vm_id: Uuid,
    snapshot_id: Uuid,
) -> Result<Vm> {
    let vm = vms::get(env.pool(), vm_id).await?;
    VmOp::Restore.check(vm.status)?;

    let snapshot = snapshots::get(env.pool(), snapshot_id)
        .await
        .map_err(|e| match e {
            sqlx::Error::RowNotFound => crate::errors::Error::NotFound,
            _ => crate::errors::Error::Sqlx(e),
        })?;

    if snapshot.vm_id != vm_id {
        return Err(crate::errors::Error::NotFound);
    }

    if snapshot.status != SnapshotStatus::Ready {
        return Err(crate::errors::Error::UnprocessableEntity(
            "snapshot is not in ready state".into(),
        ));
    }

    let host = host_for_vm(env, vm_id).await?;
    let node_client = NodeClient::new(&host.address, host.port as u16);

    let so = storage_objects::get(env.pool(), snapshot.storage_object_id).await?;
    let dir_path = storage_objects::get_path_from_config(&so.config)
        .ok_or(crate::errors::Error::InternalServerError)?;
    let snapshot_url = format!("file://{}", dir_path);

    vms::apply(env.pool(), vm_id, VmOp::Restore).await?;

    // The node handles the full restore flow: kills any existing CH process,
    // spawns a fresh one, and calls vm.restore directly (no vm.create needed).
    if let Err(e) = node_client
        .restore_vm(vm_id, &snapshot_url, &vm.hypervisor)
        .await
    {
        let msg = format!("restore_vm failed: {:#}", e);
        tracing::error!(vm_id = %vm_id, error = %msg);
        let _ = vms::transition(env.pool(), vm_id, &[VmStatus::Pending], VmStatus::Unknown).await;
        return Err(crate::errors::Error::InternalServerError);
    }

    vms::transition(env.pool(), vm_id, &[VmStatus::Pending], VmStatus::Running).await?;

    vms::get(env.pool(), vm_id).await.map_err(Into::into)
}

/// Restore a stopped VM from one of its snapshots: its memory, its devices and
/// the disks the snapshot captured, which go back to what they held when it
/// was taken.
#[utoipa::path(
    post,
    path = "/v1/vms/{vm_id}/restore",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier")
    ),
    request_body = RestoreRequest,
    responses(
        (status = 200, description = "VM restored from snapshot", body = Vm),
        (status = 404, description = "VM or snapshot not found"),
        (status = 422, description = "VM not in a restoreable state or snapshot not ready"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn restore(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
    Json(body): Json<RestoreRequest>,
) -> Result<ApiResponse<Vm>> {
    let updated_vm = restore_vm_from_snapshot(&env, vm_id, body.snapshot_id).await?;
    Ok(ApiResponse {
        data: updated_vm,
        code: StatusCode::OK,
    })
}

/// Removes a VM snapshot's directory (`object`) from the nodes. A snapshot is
/// written by the node running the VM, which is not necessarily one the
/// (local) pool is attached to, and the VM may have moved since. DeleteSnapshot
/// treats a missing directory as success, so this asks every candidate that is
/// UP: the VM's current host and all hosts attached to the pool. Returns false
/// when none is UP, so the files may still be on a host that is down.
pub(crate) async fn delete_snapshot_files(
    env: &App,
    object: &StorageObject,
    vm_host_id: Option<Uuid>,
) -> Result<bool> {
    let Some(path) = storage_objects::get_path_from_config(&object.config) else {
        return Ok(true);
    };
    let mut host_ids = storage_pools::list_host_ids(env.pool(), object.storage_pool_id).await?;
    host_ids.extend(vm_host_id);
    host_ids.sort();
    host_ids.dedup();

    let mut reached = false;
    for host_id in host_ids {
        let host = hosts::require_by_id(env.pool(), host_id).await?;
        if host.status != HostStatus::Up {
            continue;
        }
        NodeClient::new(&host.address, host.port as u16)
            .delete_snapshot(&format!("file://{path}"))
            .await
            .map_err(|e| {
                error!(error = %e, storage_object_id = %object.id, host_id = %host.id, "failed to delete VM snapshot");
                crate::errors::Error::InternalServerError
            })?;
        reached = true;
    }
    Ok(reached)
}

#[utoipa::path(
    delete,
    path = "/v1/vms/{vm_id}/snapshots/{snapshot_id}",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier"),
        ("snapshot_id" = uuid::Uuid, Path, description = "Snapshot unique identifier")
    ),
    responses(
        (status = 204, description = "Snapshot, its backup record and its stored data deleted"),
        (status = 404, description = "VM or snapshot not found"),
        (status = 409, description = "Snapshot is still being created"),
        (status = 422, description = "No UP host can reach the snapshot's data"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn delete_snapshot(
    Extension(env): Extension<App>,
    Path((vm_id, snapshot_id)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode> {
    let vm = vms::get(env.pool(), vm_id).await?;
    let snapshot = snapshots::get(env.pool(), snapshot_id)
        .await
        .map_err(|e| match e {
            sqlx::Error::RowNotFound => crate::errors::Error::NotFound,
            _ => crate::errors::Error::Sqlx(e),
        })?;
    if snapshot.vm_id != vm_id {
        return Err(crate::errors::Error::NotFound);
    }
    if snapshot.status == SnapshotStatus::Creating {
        return Err(crate::errors::Error::Conflict(
            "snapshot is still being created".into(),
        ));
    }

    // Remove the stored data first, so a failure leaves the records in place
    // and the delete can be retried.
    let object = storage_objects::get(env.pool(), snapshot.storage_object_id).await?;
    if !delete_snapshot_files(&env, &object, vm.host_id).await? {
        return Err(crate::errors::Error::UnprocessableEntity(
            "no UP host can reach the snapshot's data".into(),
        ));
    }
    // Cascades to the snapshot row and the backup it is recorded as.
    storage_objects::delete(env.pool(), object.id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    get,
    path = "/v1/vms/{vm_id}/metrics",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier")
    ),
    responses(
        (status = 200, description = "VM live metrics and counters", body = VmMetrics),
        (status = 404, description = "VM not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn metrics(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
) -> Result<ApiResponse<VmMetrics>> {
    // Verify VM exists in DB and resolve its host
    let vm = vms::get(env.pool(), vm_id).await?;

    let host = host_for_vm(&env, vm_id).await?;
    let node_client = NodeClient::new(&host.address, host.port as u16);

    // Get live status and memory info from node
    let (status, memory_actual_size) = match node_client.get_vm_info(vm_id).await {
        Ok(state) => {
            let live_status = match state.status {
                1 => VmStatus::Created,
                2 => VmStatus::Running,
                3 => VmStatus::Paused,
                4 => VmStatus::Shutdown,
                _ => VmStatus::Unknown,
            };
            (live_status, state.memory_actual_size)
        }
        Err(_) => {
            // Node unreachable or VM not found on node — return DB status
            (vm.status, None)
        }
    };

    // Get live counters from node
    let counters = match node_client.get_vm_counters(vm_id).await {
        Ok(c) => c
            .counters
            .into_iter()
            .map(|(device, device_counters)| (device, device_counters.values))
            .collect(),
        Err(_) => HashMap::new(),
    };

    Ok(ApiResponse {
        data: VmMetrics {
            vm_id,
            status,
            memory_actual_size,
            counters,
        },
        code: StatusCode::OK,
    })
}

#[utoipa::path(
    delete,
    path = "/v1/vms/{vm_id}",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier")
    ),
    responses(
        (status = 204, description = "VM deleted, with its snapshots, its VM backups and the storage objects it made for itself that nothing else uses"),
        (status = 404, description = "VM not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn delete(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
) -> Result<axum::response::Response> {
    let vm = vms::get(env.pool(), vm_id).await?;

    // Its snapshots, and the VM backups they are recorded as, can't be
    // restored without the VM. Remove their data first, so a node that fails
    // to leaves the VM in place and the delete can be retried. Files on a host
    // that is down stay there, as the VM's own do.
    for snapshot in snapshots::list_for_vm(env.pool(), vm_id, None).await? {
        let object = storage_objects::get(env.pool(), snapshot.storage_object_id).await?;
        if !delete_snapshot_files(&env, &object, vm.host_id).await? {
            warn!(
                vm_id = %vm_id,
                snapshot_id = %snapshot.id,
                path = ?storage_objects::get_path_from_config(&object.config),
                "no UP host can reach the deleted VM's snapshot; leaving its files"
            );
        }
        // Cascades to the snapshot row and its backup.
        storage_objects::delete(env.pool(), object.id).await?;
    }

    // Release any allocated GPUs before deleting
    if let Err(e) = host_gpus::deallocate_by_vm(env.pool(), vm_id).await {
        warn!("Failed to deallocate GPUs for VM {}: {}", vm_id, e);
    }

    // A VM that was never started isn't on its node. One that is starting
    // may be already.
    if vm.status != VmStatus::Created
        && let Ok(host) = host_for_vm(&env, vm_id).await
    {
        let node_client = NodeClient::new(&host.address, host.port as u16);
        // Tolerate node errors on delete (VM may already be gone)
        if let Err(e) = node_client.delete_vm(vm_id).await {
            tracing::warn!("delete_vm on node failed (ignoring): {}", e);
        }
    }

    // Fire lifecycle hooks before deleting the row
    let prev_status_str = vm.status.to_string();
    if let Err(e) =
        lifecycle_hooks::enqueue_matching(env.pool(), &vm, &prev_status_str, "deleted").await
    {
        tracing::warn!("failed to enqueue delete hooks for VM {}: {}", vm_id, e);
    }

    let vm_name = vm.name.clone();
    let deleted = vms::delete(env.pool(), vm_id).await?;
    crate::storage_cleanup::process_now(env.pool(), &deleted).await;

    Ok(ApiResponse {
        data: (),
        code: StatusCode::NO_CONTENT,
    }
    .with_audit_event(AuditEvent {
        action: AuditAction::Delete,
        resource_type: AuditResourceType::Vm,
        resource_id: vm_id,
        resource_name: Some(vm_name),
        metadata: None,
    }))
}

#[utoipa::path(
    get,
    path = "/v1/vms/{vm_id}/console",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier")
    ),
    responses(
        (status = 200, description = "Console log content", body = String, content_type = "text/plain"),
        (status = 404, description = "Console logging not available for this VM"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn console_log(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
) -> Result<axum::response::Response> {
    let host = host_for_vm(&env, vm_id).await?;
    let node_client = NodeClient::new(&host.address, host.port as u16);

    let response = node_client.read_console_log(vm_id).await.map_err(|e| {
        tracing::error!("Failed to read console log: {}", e);
        crate::errors::Error::InternalServerError
    })?;

    if !response.available {
        // VMs that boot directly from a block device (overlaybd) use a PTY for their
        // serial console; there is no persistent log file.  Tell the user to use
        // `vm attach` for interactive access instead.
        return Ok(axum::response::Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "text/plain; charset=utf-8")
            .body(axum::body::Body::from(
                "(No console log file available — this VM's console is a PTY.\n\
                 Use `vm attach` for interactive access.)\n",
            ))
            .unwrap());
    }

    Ok(axum::response::Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "text/plain; charset=utf-8")
        .body(axum::body::Body::from(response.content))
        .unwrap())
}

/// The WebSocket subprotocol of the console: raw terminal bytes both ways.
pub const CONSOLE_PROTOCOL: &str = "qarax.console";

/// WebSocket console attachment for interactive terminal access
///
/// Authenticate with the Authorization header or, where it can't be set (in a
/// browser), with the subprotocol `qarax.bearer.<the token, hex-encoded>`,
/// offered along with `qarax.console`, which the server then selects.
#[utoipa::path(
    get,
    path = "/v1/vms/{vm_id}/console/attach",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier")
    ),
    responses(
        (status = 101, description = "Switching Protocols - WebSocket connection established"),
        (status = 404, description = "VM not found"),
        (status = 422, description = "VM console not available or not in PTY mode"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env, ws))]
pub async fn console_attach(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
    ws: WebSocketUpgrade,
) -> Result<axum::response::Response> {
    info!("WebSocket console attachment requested for VM: {}", vm_id);

    // Verify VM exists and get host
    let host = host_for_vm(&env, vm_id).await?;

    // A browser that offers subprotocols drops the connection unless the
    // server selects one of them.
    Ok(ws
        .protocols([CONSOLE_PROTOCOL])
        .on_upgrade(move |socket| handle_console_websocket(socket, vm_id, host)))
}

async fn handle_console_websocket(ws: WebSocket, vm_id: Uuid, host: crate::model::hosts::Host) {
    info!("WebSocket connection established for VM: {}", vm_id);

    let (mut ws_sender, mut ws_receiver) = ws.split();

    // Connect to qarax-node gRPC console stream
    let node_client = NodeClient::new(&host.address, host.port as u16);

    match node_client.attach_console(vm_id).await {
        Ok((grpc_input_tx, mut grpc_output_rx)) => {
            // Spawn task to forward WebSocket -> gRPC
            let ws_to_grpc = tokio::spawn(async move {
                #[allow(clippy::collapsible_match)]
                while let Some(msg) = ws_receiver.next().await {
                    match msg {
                        Ok(Message::Text(text)) => {
                            if grpc_input_tx.send(text.as_bytes().to_vec()).await.is_err() {
                                break;
                            }
                        }
                        Ok(Message::Binary(data)) => {
                            if grpc_input_tx.send(data.to_vec()).await.is_err() {
                                break;
                            }
                        }
                        Ok(Message::Close(_)) => {
                            info!("WebSocket client closed connection for VM {}", vm_id);
                            break;
                        }
                        Err(e) => {
                            warn!("WebSocket error for VM {}: {}", vm_id, e);
                            break;
                        }
                        _ => {}
                    }
                }
            });

            // Spawn task to forward gRPC -> WebSocket
            let grpc_to_ws = tokio::spawn(async move {
                while let Some(result) = grpc_output_rx.recv().await {
                    match result {
                        Ok(data) => {
                            if ws_sender.send(Message::Binary(data.into())).await.is_err() {
                                break;
                            }
                        }
                        Err(error_msg) => {
                            error!("gRPC console error for VM {}: {}", vm_id, error_msg);
                            let _ = ws_sender
                                .send(Message::Text(format!("Error: {}", error_msg).into()))
                                .await;
                            break;
                        }
                    }
                }
            });

            // Wait for either task to complete
            tokio::select! {
                _ = ws_to_grpc => {
                    info!("WebSocket to gRPC task completed for VM {}", vm_id);
                }
                _ = grpc_to_ws => {
                    info!("gRPC to WebSocket task completed for VM {}", vm_id);
                }
            }
        }
        Err(e) => {
            error!("Failed to attach to console for VM {}: {:#}", vm_id, e);
            let _ = ws_sender
                .send(Message::Text(
                    format!("Failed to attach to console: {:#}", e).into(),
                ))
                .await;
        }
    }

    info!("WebSocket console session ended for VM: {}", vm_id);
}

fn subnet_mask_from_cidr(subnet: &str) -> Option<String> {
    networks::Ipv4Subnet::parse(subnet).map(|subnet| subnet.netmask().to_string())
}

/// A guest NIC the kernel sets up from an `ip=` parameter.
pub(crate) struct KernelIp {
    ip: String,
    gateway: String,
    mask: String,
    /// The NIC's position, which makes it eth<index> in the guest.
    index: usize,
    dns: String,
}

/// The kernel `ip=` parameters that set up `nics` in a guest named
/// `hostname`. Without a hostname the kernel names the guest after its
/// address, and resolvers take what follows its first dot (142.0.2 of
/// 10.142.0.2) for the guest's domain, which they append to single-label
/// names.
fn kernel_ip_params(nics: &[KernelIp], hostname: &str) -> String {
    nics.iter()
        .map(|nic| {
            format!(
                " ip={}::{}:{}:{}:eth{}:off:{}",
                nic.ip, nic.gateway, nic.mask, hostname, nic.index, nic.dns
            )
        })
        .collect()
}

/// `vm_name` as a hostname: one DNS label of at most 63 characters. What a
/// label can't have becomes '-': a ':' would end the hostname's `ip=` field,
/// and a dot would make the rest of the name the guest's domain.
fn guest_hostname(vm_name: &str) -> String {
    let label: String = vm_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let label: String = label.trim_start_matches('-').chars().take(63).collect();
    match label.trim_end_matches('-') {
        // A name with nothing a label can have, such as one in another script.
        "" => "vm".to_string(),
        label => label.to_string(),
    }
}

/// The node's config for a VM's NICs, `db_networks`, on `host_id` (bridges,
/// masks, passt), and the NICs the kernel sets up from `ip=` parameters in a
/// guest booted from a kernel ([`kernel_ip_params`]).
pub(crate) async fn net_configs_on_host(
    env: &App,
    db_networks: &[NetworkInterface],
    host_id: Option<Uuid>,
) -> Result<(Vec<NetConfig>, Vec<KernelIp>)> {
    let mut networks = net_configs_from_db(db_networks);

    let mut kernel_ips = Vec::new();

    // Managed networking stores IPs in DB as inet (often /32); provide mask from network CIDR.
    // For passt networks, switch to vhost-user passt backend and let guest networking be dynamic.
    for (i, db_net) in db_networks.iter().enumerate() {
        if let Some(net_id) = db_net.network_id
            && let Some(net_config) = networks.get_mut(i)
            && let Ok(network) = networks::get(env.pool(), net_id).await
        {
            if network.network_type.as_deref() == Some("passt") {
                net_config.vhost_user = Some(true);
                net_config.vhost_socket = Some("passt".to_string());
                net_config.vhost_mode = Some(VhostMode::Client as i32);
                net_config.tap = None;
                net_config.bridge = None;
                net_config.ip = None;
                net_config.mask = None;
            } else if net_config.ip.is_some() {
                if net_config.mask.is_none() {
                    net_config.mask = subnet_mask_from_cidr(&network.subnet);
                }

                let ty = network.network_type.as_deref();
                if ty == Some("bridge") || ty == Some("isolated") {
                    let ip = net_config.ip.as_ref().unwrap();
                    let mask = net_config.mask.as_deref().unwrap_or("");
                    let gw = network.gateway.as_deref().unwrap_or("");
                    // The gateway, like DHCP's default: on an isolated
                    // network the node forwards DNS there.
                    let dns = network.dns.as_deref().unwrap_or(gw);
                    kernel_ips.push(KernelIp {
                        ip: ip.clone(),
                        gateway: gw.to_string(),
                        mask: mask.to_string(),
                        index: i,
                        dns: dns.to_string(),
                    });
                }
            }
        }
    }

    // Populate bridge field from host_networks if the VM has a host and network interfaces.
    // Return an error if a managed network is not attached to the scheduled host.
    if let Some(host_id) = host_id {
        for (i, db_net) in db_networks.iter().enumerate() {
            if let Some(net_id) = db_net.network_id {
                match networks::get_host_bridge(env.pool(), host_id, net_id).await {
                    Ok(Some(bridge_name)) => {
                        if let Some(net_config) = networks.get_mut(i) {
                            net_config.bridge = Some(bridge_name);
                        }
                    }
                    Ok(None) => {
                        return Err(crate::errors::Error::UnprocessableEntity(format!(
                            "Network {} is not attached to host {}. Run 'network attach-host' first.",
                            net_id, host_id
                        )));
                    }
                    Err(e) => return Err(crate::errors::Error::Sqlx(e)),
                }
            }
        }
    }

    Ok((networks, kernel_ips))
}

/// The kernel console of a VM booting an image. The kernel's log on the
/// emulated serial port costs a VM exit per byte, several hundred
/// milliseconds of a boot, so Cloud Hypervisor puts it on the virtio console,
/// where it costs nothing, and Firecracker, which has no virtio console,
/// keeps it to warnings and errors.
fn image_boot_console(hypervisor: &Hypervisor) -> &'static str {
    match hypervisor {
        Hypervisor::CloudHv => "console=hvc0",
        Hypervisor::Firecracker => "console=ttyS0 quiet",
    }
}

/// Build a `CreateVmRequest` from DB state — called at `vm start` for lazily-provisioned VMs.
async fn build_create_vm_request(env: &App, vm: &Vm) -> Result<CreateVmRequest> {
    let vm_id = vm.id;

    // Resolve boot payload based on boot_mode
    let (kernel, firmware, initramfs, default_cmdline) = match vm.boot_mode {
        BootMode::Firmware => {
            let d = env.vm_defaults();
            let fw = d.firmware.as_ref().filter(|s| !s.is_empty()).map(|s| s.to_string()).ok_or_else(|| {
                crate::errors::Error::UnprocessableEntity(
                    "firmware boot mode requires a firmware path (set vm_defaults.firmware or VM_FIRMWARE env var)".into(),
                )
            })?;
            (None, Some(fw), None, None)
        }
        BootMode::Kernel => {
            let (k, i, c) = if let Some(boot_source_id) = vm.boot_source_id {
                let resolved =
                    boot_sources::resolve(&mut *env.pool().acquire().await?, boot_source_id)
                        .await
                        .map_err(|e| {
                            crate::errors::Error::UnprocessableEntity(format!(
                                "Invalid boot_source_id: {}",
                                e
                            ))
                        })?;
                (
                    resolved.kernel_path,
                    resolved.initramfs_path,
                    resolved.kernel_params,
                )
            } else {
                let d = env.vm_defaults();
                (
                    d.kernel.as_ref().to_string(),
                    d.initramfs
                        .as_ref()
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string()),
                    d.cmdline.as_ref().to_string(),
                )
            };
            (Some(k), None, i, Some(c))
        }
    };

    // Load disks and networks
    let db_disks = vm_disks::list_by_vm(env.pool(), vm_id).await?;
    let db_networks = network_interfaces::list_by_vm(env.pool(), vm_id).await?;

    let (networks, kernel_ips) = net_configs_on_host(env, &db_networks, vm.host_id).await?;
    let mut ip_params = kernel_ip_params(&kernel_ips, &guest_hostname(&vm.name));

    // Batch-fetch storage objects and pools to avoid N+1 queries.
    // Include both primary (storage_object_id) and upper layer (upper_storage_object_id) SOs.
    let so_ids: Vec<Uuid> = db_disks
        .iter()
        .flat_map(|d| {
            [d.storage_object_id, d.upper_storage_object_id]
                .into_iter()
                .flatten()
        })
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();

    let objects = storage_objects::get_batch(env.pool(), &so_ids).await?;
    let objects_map: std::collections::HashMap<Uuid, _> =
        objects.into_iter().map(|o| (o.id, o)).collect();

    let pool_ids: Vec<Uuid> = objects_map
        .values()
        .map(|o| o.storage_pool_id)
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    let pools = storage_pools::get_batch(env.pool(), &pool_ids).await?;
    let pools_map: std::collections::HashMap<Uuid, _> =
        pools.into_iter().map(|p| (p.id, p)).collect();

    // Verify that the VM's host has access to all LOCAL storage pools
    if let Some(host_id) = vm.host_id {
        for pool in pools_map.values() {
            if pool.pool_type == storage_pools::StoragePoolType::Local {
                let has_pool = storage_pools::host_has_pool(env.pool(), host_id, pool.id).await?;
                if !has_pool {
                    return Err(crate::errors::Error::UnprocessableEntity(format!(
                        "Host {} is not attached to local storage pool {}",
                        host_id, pool.id
                    )));
                }
            }
        }
    }

    // Resolve each vm_disk to a DiskConfig using the pre-fetched maps
    let mut resolved_disks: Vec<DiskConfig> = Vec::new();
    let mut has_overlaybd_boot = false;
    // Looked up for the first file disk whose format isn't recorded yet.
    let mut disk_host: Option<Host> = None;

    for disk in &db_disks {
        if let Some(so_id) = disk.storage_object_id {
            let obj = objects_map
                .get(&so_id)
                .ok_or(crate::errors::Error::NotFound)?;
            let pool = pools_map
                .get(&obj.storage_pool_id)
                .ok_or(crate::errors::Error::NotFound)?;

            match pool.pool_type {
                storage_pools::StoragePoolType::OverlayBd => {
                    let image_ref = obj
                        .config
                        .get("image_ref")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let registry_url = obj
                        .config
                        .get("registry_url")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();

                    let upper_object = disk
                        .upper_storage_object_id
                        .and_then(|uid| objects_map.get(&uid));
                    let (upper_data_path, upper_index_path) = overlaybd_upper_paths(upper_object);

                    resolved_disks.push(disk_to_disk_config(
                        disk,
                        None,
                        ProtoImageFormat::Raw,
                        Some(image_ref),
                        Some(registry_url),
                        upper_data_path,
                        upper_index_path,
                    ));
                    has_overlaybd_boot = true;
                }
                storage_pools::StoragePoolType::Local | storage_pools::StoragePoolType::Nfs => {
                    let path =
                        storage_objects::get_path_from_config(&obj.config).ok_or_else(|| {
                            crate::errors::Error::UnprocessableEntity(format!(
                                "Storage object {} has no path",
                                obj.id
                            ))
                        })?;
                    let host = match disk_host.take() {
                        Some(host) => host,
                        None => {
                            let host_id = vm.host_id.ok_or_else(|| {
                                crate::errors::Error::UnprocessableEntity(
                                    "VM has no assigned host".into(),
                                )
                            })?;
                            hosts::require_by_id(env.pool(), host_id).await?
                        }
                    };
                    let image_format =
                        file_disk_image_format(env.pool(), &host, obj, &path).await?;
                    disk_host = Some(host);
                    resolved_disks.push(disk_to_disk_config(
                        disk,
                        Some(path),
                        image_format,
                        None,
                        None,
                        None,
                        None,
                    ));
                }
                storage_pools::StoragePoolType::Block => {
                    let path = iscsi_by_path(&obj.config).ok_or_else(|| {
                        crate::errors::Error::UnprocessableEntity(format!(
                            "Storage object {} has invalid iSCSI config (needs an IP:port portal, an iqn and a lun)",
                            obj.id
                        ))
                    })?;
                    resolved_disks.push(disk_to_disk_config(
                        disk,
                        Some(path),
                        ProtoImageFormat::Raw,
                        None,
                        None,
                        None,
                        None,
                    ));
                }
            }
        }
    }

    // Suppress kernel ip= params if cloud-init will configure networking instead.
    if vm.cloud_init_network_config.is_some() {
        ip_params.clear();
    }

    let has_vhost_user_network = networks.iter().any(|n| n.vhost_user.unwrap_or(false));

    let upper_disk_id = db_disks
        .iter()
        .find(|d| d.logical_name == vms::EROFS_UPPER_DISK_LOGICAL_NAME)
        .map(|d| d.logical_name.clone());
    let transport = match vms::image_transport(&vm.config).unwrap_or(ErofsTransport::Auto) {
        ErofsTransport::Auto => ProtoErofsTransport::Auto as i32,
        ErofsTransport::Pmem => ProtoErofsTransport::Pmem as i32,
        ErofsTransport::VirtioBlk => ProtoErofsTransport::VirtioBlk as i32,
    };
    let ephemeral_upper_size_bytes = if upper_disk_id.is_none() {
        vms::image_upper_size_bytes(&vm.config)
    } else {
        None
    };

    let image = erofs_boot_ref(vm)?.map(|image_ref| ProtoImageBoot {
        image_ref: image_ref.to_string(),
        transport,
        upper_disk_id,
        ephemeral_upper_size_bytes,
        cache_registry: env.images().registry_url.clone(),
    });

    // Choose cmdline based on what's attached. A VM booting an image gets no
    // initramfs of ours: an OverlayBD one's kernel mounts /dev/vda (ext4)
    // directly (the test initramfs contains /.qarax-config.json, which
    // prevents switch_root), and an EROFS one's node makes the VM an
    // initramfs of its own, whose qarax-init mounts /dev/pmem0 under an
    // overlay.
    // net.ifnames=0: keep eth0 naming (prevents udev renaming to ens*/enp*)
    let console = image_boot_console(&vm.hypervisor);
    let (cmdline, memory_shared, initramfs) = if image.is_some() {
        (
            // dax=always: the guest reads the image's pages from the host's
            // page cache instead of copying them into its own.
            Some(format!(
                "{console} root=/dev/pmem0 rootfstype=erofs rootflags=dax=always net.ifnames=0 biosdevname=0{}",
                ip_params
            )),
            false,
            None,
        )
    } else if has_overlaybd_boot {
        (
            // init=/.qarax-init: use our injected init binary instead of the OCI image's /sbin/init
            Some(format!(
                "{console} root=/dev/vda rw net.ifnames=0 biosdevname=0 init=/.qarax-init{}",
                ip_params
            )),
            false,
            None,
        )
    } else {
        // Plain boot with kernel/initramfs only (or firmware — cmdline stays None)
        let c = default_cmdline.map(|s| format!("{}{}", s, ip_params));
        (c, vm.memory_shared, initramfs)
    };

    // Auto-generate meta-data if not provided by the caller.
    let cloud_init_meta_data = vm.cloud_init_meta_data.clone().or_else(|| {
        vm.cloud_init_user_data.as_ref()?;
        Some(format!(
            "instance-id: {}\nlocal-hostname: {}\n",
            vm.id, vm.name
        ))
    });

    // Build VFIO device configs from allocated GPUs
    let allocated_gpus = host_gpus::list_by_vm(env.pool(), vm_id).await?;
    let devices: Vec<_> = allocated_gpus
        .iter()
        .enumerate()
        .map(|(i, gpu)| crate::grpc_client::node::VfioDeviceConfig {
            id: format!("gpu{}", i),
            path: format!("/sys/bus/pci/devices/{}", gpu.pci_address),
            iommu: Some(true),
            pci_segment: None,
        })
        .collect();

    // Compute NUMA placement if applicable
    let numa_placement = compute_numa_placement(env, vm, &allocated_gpus).await;

    let vm_disk_group = vm_disk_rate_limit_group(vm)?;
    for disk in &mut resolved_disks {
        join_vm_disk_group(disk, vm_disk_group.is_some());
    }

    Ok(CreateVmRequest {
        vm_id,
        boot_vcpus: vm.boot_vcpus,
        max_vcpus: vm.max_vcpus,
        cpu_topology: vm.cpu_topology,
        kvm_hyperv: vm.kvm_hyperv,
        memory_size: vm.memory_size,
        memory_mergeable: vm.memory_mergeable,
        memory_hugepage_size: vm.memory_hugepage_size,
        memory_prefault: vm.memory_prefault,
        memory_thp: vm.memory_thp,
        networks,
        kernel,
        firmware,
        initramfs,
        cmdline,
        memory_shared: memory_shared || has_vhost_user_network,
        memory_hotplug_size: vm.memory_hotplug_size,
        memory_hugepages: vm.memory_hugepages,
        disks: resolved_disks,
        cloud_init_user_data: vm.cloud_init_user_data.clone(),
        cloud_init_meta_data,
        cloud_init_network_config: vm.cloud_init_network_config.clone(),
        devices,
        vsock: vms::guest_agent_enabled(&vm.config).then_some(VsockConfig {
            cid: None,
            socket: None,
            iommu: None,
            pci_segment: None,
            id: Some("sandbox-exec".to_string()),
        }),
        numa_placement,
        hypervisor: vm.hypervisor.clone(),
        rate_limit_groups: vm_disk_group.into_iter().collect(),
        image,
    })
}

/// Compute NUMA placement for a VM at start time.
///
/// Priority:
/// 1. GPU-local NUMA: if the VM has allocated GPUs with known NUMA nodes, pin to those nodes.
/// 2. Explicit NUMA: if `numa_config.numa_node` is set in `vm.config`, pin to that node.
/// 3. None: no NUMA pinning.
async fn compute_numa_placement(
    env: &App,
    vm: &Vm,
    allocated_gpus: &[host_gpus::HostGpu],
) -> Option<NumaPlacement> {
    let host_id = vm.host_id?;

    // Determine which NUMA node(s) to target
    let target_node_ids: Vec<i32> = if !allocated_gpus.is_empty() {
        // Collect distinct NUMA nodes from the allocated GPUs (excluding -1 = unknown)
        let mut node_ids: Vec<i32> = allocated_gpus
            .iter()
            .map(|g| g.numa_node)
            .filter(|&n| n >= 0)
            .collect();
        node_ids.sort_unstable();
        node_ids.dedup();
        node_ids
    } else {
        // Check for explicit numa_config stored in vm.config at creation time
        let numa_cfg = vm
            .config
            .get("numa_config")
            .and_then(host_gpus::NumaConfig::from_value);
        if let Some(cfg) = numa_cfg {
            cfg.numa_node.map(|n| vec![n]).unwrap_or_default()
        } else {
            vec![]
        }
    };

    if target_node_ids.is_empty() {
        return None;
    }

    // Load the NUMA nodes for this host from DB
    let host_nodes = match host_numa::list_by_host(env.pool(), host_id).await {
        Ok(nodes) => nodes,
        Err(e) => {
            warn!(
                vm_id = %vm.id,
                "Failed to load NUMA topology for host {}: {}",
                host_id, e
            );
            return None;
        }
    };

    if host_nodes.is_empty() {
        return None;
    }

    // Collect all host CPUs belonging to the target NUMA nodes
    let host_cpus: Vec<i32> = host_nodes
        .iter()
        .filter(|n| target_node_ids.contains(&n.node_id))
        .flat_map(|n| expand_cpu_list(&n.cpu_list))
        .collect();

    if host_cpus.is_empty() {
        return None;
    }

    // Build per-vCPU pinning: all vCPUs share the same host CPU set
    let cpu_pinning: Vec<CpuPinning> = (0..vm.boot_vcpus)
        .map(|vcpu| CpuPinning {
            vcpu,
            host_cpus: host_cpus.clone(),
        })
        .collect();

    // Memory zone IDs — one per NUMA node
    let memory_zone_ids: Vec<String> = target_node_ids
        .iter()
        .enumerate()
        .map(|(i, _)| format!("zone{}", i))
        .collect();

    Some(NumaPlacement {
        host_numa_node_ids: target_node_ids,
        cpu_pinning,
        memory_zone_ids,
    })
}

/// Pick a unique disk ID for a new disk given the existing disks on a VM.
/// Uses the format `disk{N}` where N is the next available index.
fn next_disk_id(existing: &[vm_disks::VmDisk]) -> String {
    let used: std::collections::HashSet<&str> =
        existing.iter().map(|d| d.logical_name.as_str()).collect();
    for i in 0u32.. {
        let id = format!("disk{}", i);
        if !used.contains(id.as_str()) {
            return id;
        }
    }
    unreachable!()
}

/// A VM's disks, in boot order, then by device path.
#[utoipa::path(
    get,
    path = "/v1/vms/{vm_id}/disks",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier")
    ),
    responses(
        (status = 200, description = "The disks attached to the VM", body = Vec<crate::model::vm_disks::VmDisk>),
        (status = 404, description = "VM not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn list_disks(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
) -> Result<ApiResponse<Vec<vm_disks::VmDisk>>> {
    vms::get(env.pool(), vm_id).await?; // 404 if VM not found
    let disks = vm_disks::list_by_vm(env.pool(), vm_id).await?;
    Ok(ApiResponse {
        data: disks,
        code: StatusCode::OK,
    })
}

/// Attach a storage object to a VM as a disk.
/// For VMs in `Created` state the disk is only recorded in the database and will be
/// passed to Cloud Hypervisor when the VM starts.  For VMs in `Running` or `Shutdown`
/// state the disk is recorded **and** immediately applied via the Cloud Hypervisor API
/// (CH keeps the VM definition after shutdown, so disk changes are accepted).
#[utoipa::path(
    post,
    path = "/v1/vms/{vm_id}/disks",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier")
    ),
    request_body = AttachDiskRequest,
    responses(
        (status = 201, description = "Disk attached (and applied to CH if VM is running or shutdown)", body = crate::model::vm_disks::VmDisk),
        (status = 404, description = "VM or storage object not found"),
        (status = 422, description = "VM not in Created, Running, or Shutdown state"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn attach_disk(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
    Json(req): Json<AttachDiskRequest>,
) -> Result<axum::response::Response> {
    use axum::response::IntoResponse as _;

    if let Some(rate_limiter) = &req.rate_limiter {
        rate_limiter.validate()?;
    }
    let vm = vms::get(env.pool(), vm_id).await?;
    match vm.status {
        VmStatus::Created | VmStatus::Running | VmStatus::Shutdown => {}
        _ => {
            return Err(crate::errors::Error::UnprocessableEntity(
                "Disks can only be attached to VMs in Created, Running, or Shutdown state".into(),
            ));
        }
    }

    // Verify the storage object exists and check local pool affinity.
    // For Running/Shutdown VMs the disk is applied immediately via gRPC, so the
    // VM's host must already have the pool. For Created VMs the disk is only
    // recorded in the DB and the check is deferred to VM start time.
    let existing = vm_disks::list_by_vm(env.pool(), vm_id).await?;
    let logical_name = match req.logical_name.clone() {
        Some(name) => name,
        None => next_disk_id(&existing),
    };
    let boot_order = req.boot_order.unwrap_or_else(|| {
        existing
            .iter()
            .filter_map(|d| d.boot_order)
            .max()
            .map(|m| m + 1)
            .unwrap_or(0)
    });

    let mut tx = env.pool().begin().await?;
    let obj = storage_objects::get_for_update(&mut tx, req.storage_object_id).await?;
    let pool = storage_pools::get(tx.as_mut(), obj.storage_pool_id).await?;
    if pool.pool_type == storage_pools::StoragePoolType::Local
        && matches!(vm.status, VmStatus::Running | VmStatus::Shutdown)
    {
        let host_id = vm.host_id.ok_or_else(|| {
            crate::errors::Error::UnprocessableEntity(
                "Cannot attach a local disk to a VM with no assigned host".into(),
            )
        })?;
        let has_pool = storage_pools::host_has_pool(tx.as_mut(), host_id, pool.id).await?;
        if !has_pool {
            return Err(crate::errors::Error::UnprocessableEntity(format!(
                "VM's host {} is not attached to local storage pool {}",
                host_id, pool.id
            )));
        }
    }
    ensure_storage_object_can_be_attached_tx(&mut tx, &obj, &pool, Some(vm_id)).await?;
    let disk_record = NewVmDisk {
        vm_id,
        storage_object_id: Some(req.storage_object_id),
        logical_name: logical_name.clone(),
        device_path: format!("/dev/{}", logical_name),
        boot_order: Some(boot_order),
        read_only: Some(false),
        rate_limiter: req.rate_limiter,
        ..Default::default()
    };

    let id = vm_disks::create_tx(&mut tx, &disk_record).await?;
    tx.commit().await?;
    let disk = vm_disks::get(env.pool(), id).await?;

    // If the VM is running or shutdown, apply the disk via gRPC immediately.
    // Cloud Hypervisor keeps the VM definition after shutdown (CH "Created" state),
    // so add-disk works on both running and stopped VMs.
    if matches!(vm.status, VmStatus::Running | VmStatus::Shutdown) {
        let host = host_for_vm(&env, vm_id).await?;
        let upper_object = match disk.upper_storage_object_id {
            Some(object_id) => Some(storage_objects::get(env.pool(), object_id).await?),
            None => None,
        };
        let mut disk_config =
            disk_config_for_hotplug(env.pool(), &host, &disk, &obj, &pool, upper_object.as_ref())
                .await?;
        join_vm_disk_group(&mut disk_config, vm_disk_rate_limit_group(&vm)?.is_some());
        if let Err(e) = NodeClient::new(&host.address, host.port as u16)
            .add_disk_device(vm_id, disk_config)
            .await
        {
            error!("Failed to add disk to VM {}: {}", vm_id, e);
            if let Err(delete_err) = vm_disks::delete(env.pool(), disk.id).await {
                error!(
                    "Failed to clean up vm_disk record {} after add-disk failure: {}",
                    disk.id, delete_err
                );
            }
            return Err(crate::errors::Error::InternalServerError);
        }
    }

    Ok(ApiResponse {
        data: disk,
        code: StatusCode::CREATED,
    }
    .into_response())
}

/// Build a `DiskConfig` proto from a `VmDisk` + resolved storage object/pool,
/// for the VM on `host`.
async fn disk_config_for_hotplug(
    db: &PgPool,
    host: &Host,
    disk: &vm_disks::VmDisk,
    obj: &storage_objects::StorageObject,
    pool: &storage_pools::StoragePool,
    upper_object: Option<&storage_objects::StorageObject>,
) -> Result<DiskConfig> {
    match pool.pool_type {
        storage_pools::StoragePoolType::OverlayBd => {
            let image_ref = obj
                .config
                .get("image_ref")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let registry_url = obj
                .config
                .get("registry_url")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let (upper_data_path, upper_index_path) = overlaybd_upper_paths(upper_object);
            Ok(disk_to_disk_config(
                disk,
                None,
                ProtoImageFormat::Raw,
                Some(image_ref),
                Some(registry_url),
                upper_data_path,
                upper_index_path,
            ))
        }
        storage_pools::StoragePoolType::Local | storage_pools::StoragePoolType::Nfs => {
            let path = storage_objects::get_path_from_config(&obj.config).ok_or_else(|| {
                crate::errors::Error::UnprocessableEntity(format!(
                    "Storage object {} has no path",
                    obj.id
                ))
            })?;
            let image_format = file_disk_image_format(db, host, obj, &path).await?;
            Ok(disk_to_disk_config(
                disk,
                Some(path),
                image_format,
                None,
                None,
                None,
                None,
            ))
        }
        storage_pools::StoragePoolType::Block => {
            let path = iscsi_by_path(&obj.config).ok_or_else(|| {
                crate::errors::Error::UnprocessableEntity(format!(
                    "Storage object {} has invalid iSCSI config (needs an IP:port portal, an iqn and a lun)",
                    obj.id
                ))
            })?;
            Ok(disk_to_disk_config(
                disk,
                Some(path),
                ProtoImageFormat::Raw,
                None,
                None,
                None,
                None,
            ))
        }
    }
}

/// The link udev makes for a BLOCK storage object's LUN on a node logged in
/// to its target, named as udev's path_id names it:
/// `/dev/disk/by-path/ip-<IP>:<port>-iscsi-<iqn>-lun-<N>`, with an IPv6
/// address unbracketed and a LUN from 256 up in its 64-bit hex form. Returns
/// `None` unless the config has an `IP:port` portal, an IQN and a LUN.
fn iscsi_by_path(config: &serde_json::Value) -> Option<String> {
    let portal: std::net::SocketAddr = config.get("portal")?.as_str()?.parse().ok()?;
    let iqn = config.get("iqn")?.as_str()?;
    let lun = u32::try_from(config.get("lun")?.as_u64()?).ok()?;
    let lun = if lun < 256 {
        lun.to_string()
    } else {
        format!("0x{:04x}{:04x}00000000", lun & 0xffff, lun >> 16)
    };
    Some(format!(
        "/dev/disk/by-path/ip-{}:{}-iscsi-{iqn}-lun-{lun}",
        portal.ip(),
        portal.port()
    ))
}

fn overlaybd_upper_paths(
    upper_object: Option<&storage_objects::StorageObject>,
) -> (Option<String>, Option<String>) {
    let upper_data_path = upper_object
        .and_then(|obj| obj.config.get("upper_data"))
        .and_then(|value| value.as_str())
        .map(str::to_owned);
    let upper_index_path = upper_object
        .and_then(|obj| obj.config.get("upper_index"))
        .and_then(|value| value.as_str())
        .map(str::to_owned);
    (upper_data_path, upper_index_path)
}

#[derive(Debug)]
struct DiskResizeTarget {
    storage_object_id: Uuid,
    path: String,
}

fn resolve_disk_resize_target(
    disk: &vm_disks::VmDisk,
    object: &storage_objects::StorageObject,
    pool: &storage_pools::StoragePool,
) -> Result<DiskResizeTarget> {
    match (&pool.pool_type, &object.object_type) {
        (
            storage_pools::StoragePoolType::Local | storage_pools::StoragePoolType::Nfs,
            StorageObjectType::Disk | StorageObjectType::Snapshot,
        ) => {
            let path = storage_objects::get_path_from_config(&object.config).ok_or_else(|| {
                crate::errors::Error::UnprocessableEntity("disk has no resolvable host path".into())
            })?;
            Ok(DiskResizeTarget {
                storage_object_id: object.id,
                path,
            })
        }
        (storage_pools::StoragePoolType::OverlayBd, StorageObjectType::OciImage) => {
            let reason = if disk.upper_storage_object_id.is_some() {
                "persistent OverlayBD disk resize is not supported yet"
            } else {
                "ephemeral OverlayBD disks cannot be resized"
            };
            Err(crate::errors::Error::UnprocessableEntity(reason.into()))
        }
        (storage_pools::StoragePoolType::OverlayBd, _) => {
            Err(crate::errors::Error::UnprocessableEntity(
                "disk resize is not supported for this OverlayBD storage object".into(),
            ))
        }
        (storage_pools::StoragePoolType::Local | storage_pools::StoragePoolType::Nfs, _) => {
            Err(crate::errors::Error::UnprocessableEntity(
                "disk resize is only supported for disk and snapshot storage objects".into(),
            ))
        }
        (storage_pools::StoragePoolType::Block, _) => {
            Err(crate::errors::Error::UnprocessableEntity(
                "disk resize is not supported for BLOCK storage pools (resize the LUN on the target)".into(),
            ))
        }
    }
}

/// Build a `DiskConfig` proto from a `VmDisk` plus pre-resolved path/image info.
fn disk_to_disk_config(
    disk: &vm_disks::VmDisk,
    path: Option<String>,
    image_format: ProtoImageFormat,
    oci_image_ref: Option<String>,
    registry_url: Option<String>,
    upper_data_path: Option<String>,
    upper_index_path: Option<String>,
) -> DiskConfig {
    DiskConfig {
        id: disk.logical_name.clone(),
        path,
        readonly: Some(disk.read_only),
        direct: disk.direct.then_some(true),
        vhost_user: disk.vhost_user.then_some(true),
        vhost_socket: disk.vhost_socket.clone(),
        num_queues: Some(disk.num_queues),
        queue_size: Some(disk.queue_size),
        rate_limiter: disk.rate_limiter.as_ref().map(Into::into),
        // Set by `join_vm_disk_group`; nothing records a group per disk.
        rate_limit_group: None,
        pci_segment: (disk.pci_segment != 0).then_some(disk.pci_segment),
        serial: disk.serial_number.clone(),
        oci_image_ref,
        registry_url,
        upper_data_path,
        upper_index_path,
        image_format: image_format as i32,
    }
}

/// Cloud Hypervisor's id for the rate-limit group of a VM's `disk_rate_limiter`.
const VM_DISK_RATE_LIMIT_GROUP: &str = "qarax-vm-disks";

/// The rate-limit group of the VM's `disk_rate_limiter`, if it has one.
fn vm_disk_rate_limit_group(
    vm: &Vm,
) -> Result<Option<crate::grpc_client::node::RateLimitGroupConfig>> {
    let limiter = vms::disk_rate_limiter(&vm.config).map_err(|e| {
        crate::errors::Error::UnprocessableEntity(format!(
            "VM {} has an invalid disk_rate_limiter: {e}",
            vm.id
        ))
    })?;
    Ok(
        limiter.map(|limiter| crate::grpc_client::node::RateLimitGroupConfig {
            id: VM_DISK_RATE_LIMIT_GROUP.to_string(),
            config: Some((&limiter).into()),
        }),
    )
}

/// Put `disk` in the VM's disk rate-limit group, when the VM has one, unless
/// it has a limiter of its own or a vhost-user backend: Cloud Hypervisor
/// allows neither in a group.
fn join_vm_disk_group(disk: &mut DiskConfig, vm_has_group: bool) {
    if vm_has_group && disk.rate_limiter.is_none() && disk.vhost_user != Some(true) {
        disk.rate_limit_group = Some(VM_DISK_RATE_LIMIT_GROUP.to_string());
    }
}

/// How the image of a Local or NFS disk object at `path` is read: the format
/// recorded on the object or, when it has none yet, the one `host` reads from
/// the image, recorded from then on. That is the disk's first use, before a
/// guest could have written a header to it (see [`storage_objects::ImageFormat`]).
async fn file_disk_image_format(
    pool: &PgPool,
    host: &Host,
    object: &storage_objects::StorageObject,
    path: &str,
) -> Result<ProtoImageFormat> {
    let recorded = storage_objects::ImageFormat::recorded_in(&object.config).map_err(|e| {
        crate::errors::Error::UnprocessableEntity(format!(
            "storage object {} has an invalid config.format: {e}",
            object.id
        ))
    })?;
    let format = match recorded {
        Some(format) => format,
        None => {
            let probed = NodeClient::new(&host.address, host.port as u16)
                .probe_image_format(path)
                .await
                .map_err(|e| {
                    crate::errors::Error::UnprocessableEntity(format!(
                        "could not read the format of disk image {path} on host '{}': {e:#}",
                        host.name
                    ))
                })?;
            let format = match probed {
                ProtoImageFormat::Qcow2 => storage_objects::ImageFormat::Qcow2,
                _ => storage_objects::ImageFormat::Raw,
            };
            let mut config = object.config.clone();
            config["format"] = serde_json::json!(format);
            storage_objects::update_config(pool, object.id, &config).await?;
            format
        }
    };
    Ok(match format {
        storage_objects::ImageFormat::Raw => ProtoImageFormat::Raw,
        storage_objects::ImageFormat::Qcow2 => ProtoImageFormat::Qcow2,
    })
}

/// Build a `NetConfig` proto message from a `NetworkInterface` record, resolving
/// network-type-specific settings (passt, bridge, mask) for a specific host.
async fn net_config_for_hotplug(
    env: &App,
    nic: &NetworkInterface,
    host_id: Uuid,
) -> Result<NetConfig> {
    let mut net_config = net_configs_from_db(std::slice::from_ref(nic))
        .into_iter()
        .next()
        .expect("net_configs_from_db always returns one entry per input");

    if let Some(net_id) = nic.network_id {
        let (network_result, bridge_result) = tokio::join!(
            networks::get(env.pool(), net_id),
            networks::get_host_bridge(env.pool(), host_id, net_id),
        );
        if let Ok(network) = network_result {
            if network.network_type.as_deref() == Some("passt") {
                net_config.vhost_user = Some(true);
                net_config.vhost_socket = Some("passt".to_string());
                net_config.vhost_mode = Some(VhostMode::Client as i32);
                net_config.tap = None;
                net_config.bridge = None;
                net_config.ip = None;
                net_config.mask = None;
            } else if net_config.ip.is_some() && net_config.mask.is_none() {
                net_config.mask = subnet_mask_from_cidr(&network.subnet);
            }
        }
        if let Ok(Some(bridge)) = bridge_result {
            net_config.bridge = Some(bridge);
        }
    }

    Ok(net_config)
}

/// Auto-generate the next available NIC device ID (net0, net1, …).
fn next_net_id(existing: &[NetworkInterface]) -> String {
    let used: std::collections::HashSet<&str> =
        existing.iter().map(|n| n.device_id.as_str()).collect();
    for i in 0u32.. {
        let id = format!("net{i}");
        if !used.contains(id.as_str()) {
            return id;
        }
    }
    unreachable!()
}

#[utoipa::path(
    delete,
    path = "/v1/vms/{vm_id}/disks/{device_id}",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier"),
        ("device_id" = String, Path, description = "Disk logical name (e.g. \"disk0\")")
    ),
    responses(
        (status = 204, description = "Disk removed (and removed from CH if VM was running or shutdown)"),
        (status = 404, description = "VM or disk not found"),
        (status = 422, description = "VM not in Created, Running, or Shutdown state"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn remove_disk(
    Extension(env): Extension<App>,
    Path((vm_id, device_id)): Path<(Uuid, String)>,
) -> Result<ApiResponse<()>> {
    let vm = vms::get(env.pool(), vm_id).await?;
    match vm.status {
        VmStatus::Created | VmStatus::Running | VmStatus::Shutdown => {}
        _ => {
            return Err(crate::errors::Error::UnprocessableEntity(
                "Disks can only be removed from VMs in Created, Running, or Shutdown state".into(),
            ));
        }
    }

    let disk = vm_disks::get_by_logical_name(env.pool(), vm_id, &device_id)
        .await?
        .ok_or(crate::errors::Error::NotFound)?;

    // Remove from CH if the VM has been created on the node (Running or Shutdown).
    // CH keeps the VM definition after shutdown, so remove-disk works in both states.
    if matches!(vm.status, VmStatus::Running | VmStatus::Shutdown) {
        let host = host_for_vm(&env, vm_id).await?;
        NodeClient::new(&host.address, host.port as u16)
            .remove_disk_device(vm_id, &device_id)
            .await
            .map_err(|e| {
                error!(
                    "Failed to remove disk {} from VM {}: {}",
                    device_id, vm_id, e
                );
                crate::errors::Error::InternalServerError
            })?;
    }

    vm_disks::delete(env.pool(), disk.id).await?;

    Ok(ApiResponse {
        data: (),
        code: StatusCode::NO_CONTENT,
    })
}

#[utoipa::path(
    post,
    path = "/v1/vms/{vm_id}/nics",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier")
    ),
    request_body = NewVmNetwork,
    responses(
        (status = 201, description = "NIC added (and hotplugged if VM is running)", body = NetworkInterface),
        (status = 404, description = "VM not found"),
        (status = 409, description = "Device ID already in use"),
        (status = 422, description = "VM not in Created or Running state"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn add_nic(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
    Json(mut req): Json<NewVmNetwork>,
) -> Result<axum::response::Response> {
    use axum::response::IntoResponse as _;

    let vm = vms::get(env.pool(), vm_id).await?;
    match vm.status {
        VmStatus::Created | VmStatus::Running => {}
        _ => {
            return Err(crate::errors::Error::UnprocessableEntity(
                "NICs can only be added to VMs in Created or Running state".into(),
            ));
        }
    }
    ensure_nic_request_is_valid(&req)?;

    let existing = network_interfaces::list_by_vm(env.pool(), vm_id).await?;

    // Auto-generate device ID if not provided or empty
    if req.id.is_empty() {
        req.id = next_net_id(&existing);
    }

    if existing.iter().any(|n| n.device_id == req.id) {
        return Err(crate::errors::Error::Conflict(format!(
            "NIC device ID '{}' is already in use on this VM",
            req.id
        )));
    }

    let nic_id: Uuid = {
        let mut tx = env.pool().begin().await?;
        let requested_ip = req.ip.clone();
        let req = if let Some(network_id) = req.network_id {
            let ip =
                allocate_network_ip_tx(&mut tx, vm_id, network_id, requested_ip.as_deref()).await?;
            NewVmNetwork {
                ip: Some(ip),
                ..req
            }
        } else {
            req
        };
        let nic_id = network_interfaces::create(&mut tx, vm_id, &req).await?;
        tx.commit().await?;
        nic_id
    };

    let nic = network_interfaces::get(env.pool(), nic_id).await?;

    if vm.status == VmStatus::Running {
        let host = host_for_vm(&env, vm_id).await?;
        let net_config = net_config_for_hotplug(&env, &nic, host.id).await?;
        if let Err(e) = NodeClient::new(&host.address, host.port as u16)
            .add_network_device(vm_id, net_config)
            .await
        {
            error!("Failed to hotplug NIC to running VM {}: {}", vm_id, e);
            if let Err(delete_err) = delete_nic_and_release_ip(env.pool(), &nic).await {
                error!(
                    "Failed to clean up network_interface record {} after hotplug failure: {}",
                    nic.id, delete_err
                );
            }
            return Err(crate::errors::Error::InternalServerError);
        }
    }

    network_policy::sync_vm_firewall(&env, vm_id).await?;

    Ok(ApiResponse {
        data: nic,
        code: StatusCode::CREATED,
    }
    .into_response())
}

#[utoipa::path(
    get,
    path = "/v1/vms/{vm_id}/nics",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier")
    ),
    responses(
        (status = 200, description = "List of NICs attached to the VM", body = Vec<crate::model::network_interfaces::NetworkInterface>),
        (status = 404, description = "VM not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn list_nics(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
) -> Result<ApiResponse<Vec<network_interfaces::NetworkInterface>>> {
    vms::get(env.pool(), vm_id).await?; // 404 if VM not found
    let nics = network_interfaces::list_by_vm(env.pool(), vm_id).await?;
    Ok(ApiResponse {
        data: nics,
        code: StatusCode::OK,
    })
}

#[utoipa::path(
    delete,
    path = "/v1/vms/{vm_id}/nics/{device_id}",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier"),
        ("device_id" = String, Path, description = "NIC device ID (e.g. \"net0\")")
    ),
    responses(
        (status = 204, description = "NIC removed (and hotunplugged if VM was running)"),
        (status = 404, description = "VM or NIC not found"),
        (status = 422, description = "VM not in Created or Running state"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn remove_nic(
    Extension(env): Extension<App>,
    Path((vm_id, device_id)): Path<(Uuid, String)>,
) -> Result<ApiResponse<()>> {
    let vm = vms::get(env.pool(), vm_id).await?;
    match vm.status {
        VmStatus::Created | VmStatus::Running => {}
        _ => {
            return Err(crate::errors::Error::UnprocessableEntity(
                "NICs can only be removed from VMs in Created or Running state".into(),
            ));
        }
    }

    let nic = network_interfaces::get_by_device_id(env.pool(), vm_id, &device_id)
        .await?
        .ok_or(crate::errors::Error::NotFound)?;

    if vm.status == VmStatus::Running {
        let host = host_for_vm(&env, vm_id).await?;
        NodeClient::new(&host.address, host.port as u16)
            .remove_network_device(vm_id, &device_id)
            .await
            .map_err(|e| {
                error!(
                    "Failed to hotunplug NIC {} from VM {}: {}",
                    device_id, vm_id, e
                );
                crate::errors::Error::InternalServerError
            })?;
    }

    delete_nic_and_release_ip(env.pool(), &nic).await?;
    network_policy::sync_vm_firewall(&env, vm_id).await?;

    Ok(ApiResponse {
        data: (),
        code: StatusCode::NO_CONTENT,
    })
}

#[utoipa::path(
    get,
    path = "/v1/vms/{vm_id}/security-groups",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier")
    ),
    responses(
        (status = 200, description = "List security groups bound to the VM", body = Vec<crate::model::security_groups::SecurityGroup>),
        (status = 404, description = "VM not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn list_security_groups(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
) -> Result<ApiResponse<Vec<security_groups::SecurityGroup>>> {
    vms::get(env.pool(), vm_id).await?;
    let groups = security_groups::list_by_vm(env.pool(), vm_id).await?;
    Ok(ApiResponse {
        data: groups,
        code: StatusCode::OK,
    })
}

#[utoipa::path(
    post,
    path = "/v1/vms/{vm_id}/security-groups",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier")
    ),
    request_body = AttachSecurityGroupRequest,
    responses(
        (status = 204, description = "Security group bound to VM"),
        (status = 404, description = "VM or security group not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn attach_security_group(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
    Json(body): Json<AttachSecurityGroupRequest>,
) -> Result<StatusCode> {
    vms::get(env.pool(), vm_id).await?;
    security_groups::get(env.pool(), body.security_group_id).await?;

    let mut tx = env.pool().begin().await?;
    security_groups::add_to_vm(&mut tx, vm_id, body.security_group_id).await?;
    tx.commit().await?;

    network_policy::sync_vm_firewall(&env, vm_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    delete,
    path = "/v1/vms/{vm_id}/security-groups/{security_group_id}",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier"),
        ("security_group_id" = uuid::Uuid, Path, description = "Security group unique identifier")
    ),
    responses(
        (status = 204, description = "Security group removed from VM"),
        (status = 404, description = "VM or security group not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn detach_security_group(
    Extension(env): Extension<App>,
    Path((vm_id, security_group_id)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode> {
    vms::get(env.pool(), vm_id).await?;
    security_groups::get(env.pool(), security_group_id).await?;

    let mut tx = env.pool().begin().await?;
    security_groups::remove_from_vm(&mut tx, vm_id, security_group_id).await?;
    tx.commit().await?;

    network_policy::sync_vm_firewall(&env, vm_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) struct PlannedVmMigration {
    pub vm_id: Uuid,
    pub vm_name: String,
    pub source_host: Host,
    pub target_host: Host,
    pub original_status: VmStatus,
    pub create_req: CreateVmRequest,
    pub cache_registry: Option<String>,
    pub options: MigrationOptions,
}

pub(crate) async fn plan_vm_migration(
    env: &App,
    vm_id: Uuid,
    target_host_id: Uuid,
    options: MigrationOptions,
) -> Result<PlannedVmMigration> {
    let vm = vms::get(env.pool(), vm_id).await?;
    VmOp::Migrate.check(vm.status)?;

    if vm.hypervisor != Hypervisor::CloudHv {
        return Err(crate::errors::Error::UnprocessableEntity(
            "live migration is currently only supported for cloud_hv VMs".into(),
        ));
    }

    let source_host = host_for_vm(env, vm_id).await?;
    let target_host = hosts::require_by_id(env.pool(), target_host_id).await?;

    if source_host.id == target_host.id {
        return Err(crate::errors::Error::UnprocessableEntity(
            "Source and destination hosts are the same".into(),
        ));
    }

    if vm.image_boot == Some(ImageBoot::Erofs) {
        if !target_host.erofs_image_boot {
            return Err(crate::errors::Error::UnprocessableEntity(format!(
                "destination host '{}' does not support EROFS image boot",
                target_host.name
            )));
        }
        erofs_boot_ref(&vm)?;
    }

    if let Some(architecture) = persisted_vm_architecture(&vm) {
        ensure_host_matches_architecture(&target_host, &architecture)?;
    }

    if !host_gpus::list_by_vm(env.pool(), vm_id).await?.is_empty() {
        return Err(crate::errors::Error::UnprocessableEntity(
            "live migration is not supported for VMs with attached GPUs".into(),
        ));
    }

    // Live migration requires all disks to be on shared storage pools.
    let db_disks = vm_disks::list_by_vm(env.pool(), vm_id).await?;

    if vm.image_boot == Some(ImageBoot::Erofs)
        && vms::image_upper_size_bytes(&vm.config).is_some()
        && !db_disks
            .iter()
            .any(|d| d.logical_name == vms::EROFS_UPPER_DISK_LOGICAL_NAME)
    {
        return Err(crate::errors::Error::UnprocessableEntity(
            "live migration is not supported for EROFS VMs with a host-local ephemeral upper disk; \
             use persistent_upper_pool_id on an NFS pool or tmpfs upper instead"
                .into(),
        ));
    }

    let so_ids: Vec<Uuid> = db_disks
        .iter()
        .filter_map(|d| d.storage_object_id)
        .collect();
    if !so_ids.is_empty() {
        let objects = storage_objects::get_batch(env.pool(), &so_ids).await?;
        let pool_ids: Vec<Uuid> = objects
            .iter()
            .map(|o| o.storage_pool_id)
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        let pools = storage_pools::get_batch(env.pool(), &pool_ids).await?;
        for pool in &pools {
            if !pool.pool_type.supports_live_migration() {
                return Err(crate::errors::Error::UnprocessableEntity(format!(
                    "live migration is not supported for pool '{}' (type: {:?})",
                    pool.name, pool.pool_type
                )));
            }
            let dest_has_pool =
                storage_pools::host_has_pool(env.pool(), target_host.id, pool.id).await?;
            if !dest_has_pool {
                return Err(crate::errors::Error::UnprocessableEntity(format!(
                    "destination host {} does not have pool '{}' ({:?}) attached",
                    target_host.id, pool.name, pool.pool_type
                )));
            }
        }
    }

    let upper_so_ids: Vec<Uuid> = db_disks
        .iter()
        .filter_map(|d| d.upper_storage_object_id)
        .collect();
    if !upper_so_ids.is_empty() {
        let upper_objects = storage_objects::get_batch(env.pool(), &upper_so_ids).await?;
        let upper_pool_ids: Vec<Uuid> = upper_objects
            .iter()
            .map(|o| o.storage_pool_id)
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect();
        let upper_pools = storage_pools::get_batch(env.pool(), &upper_pool_ids).await?;
        for pool in &upper_pools {
            if !pool.pool_type.supports_live_migration() {
                return Err(crate::errors::Error::UnprocessableEntity(format!(
                    "live migration is not supported: persistent upper layer is on local pool '{}'",
                    pool.name
                )));
            }
            let dest_has_pool =
                storage_pools::host_has_pool(env.pool(), target_host.id, pool.id).await?;
            if !dest_has_pool {
                return Err(crate::errors::Error::UnprocessableEntity(format!(
                    "destination host {} does not have upper layer pool '{}' attached",
                    target_host.id, pool.name
                )));
            }
        }
    }

    let mut target_vm = vm.clone();
    target_vm.host_id = Some(target_host.id);
    let create_req = build_create_vm_request(env, &target_vm).await?;

    // Cloud Hypervisor can't fault in memory behind a vhost-user backend.
    if options.memory_mode == MigrationMemoryMode::Postcopy
        && (create_req.disks.iter().any(|d| d.vhost_user == Some(true))
            || create_req
                .networks
                .iter()
                .any(|n| n.vhost_user == Some(true)))
    {
        return Err(crate::errors::Error::UnprocessableEntity(
            "postcopy migration is not supported for VMs with vhost-user disks or NICs".into(),
        ));
    }

    // A receiver with migration certificates only accepts TLS, and one
    // without them can't speak it.
    let source_tls = node_has_migration_tls(&source_host).await?;
    let target_tls = node_has_migration_tls(&target_host).await?;
    if source_tls != target_tls {
        let (with_tls, without_tls) = if source_tls {
            (&source_host, &target_host)
        } else {
            (&target_host, &source_host)
        };
        return Err(crate::errors::Error::UnprocessableEntity(format!(
            "host '{}' migrates over TLS (qarax-node --migration-tls-dir) and host '{}' \
             doesn't; migrate between hosts that both have it or both don't",
            with_tls.name, without_tls.name
        )));
    }

    Ok(PlannedVmMigration {
        vm_id,
        vm_name: vm.name,
        source_host,
        target_host,
        original_status: vm.status,
        create_req,
        cache_registry: env.images().registry_url.clone(),
        options,
    })
}

async fn node_has_migration_tls(host: &Host) -> Result<bool> {
    NodeClient::new(&host.address, host.port as u16)
        .get_node_info()
        .await
        .map(|info| info.migration_tls)
        .map_err(|e| {
            crate::errors::Error::UnprocessableEntity(format!(
                "could not reach host '{}' to plan the migration: {e:#}",
                host.name
            ))
        })
}

/// Move a VM into `Migrating`, but only from the status its migration plan
/// read: a plan made for a running VM doesn't apply to one that was paused
/// or stopped in the meantime.
pub(crate) async fn claim_for_migration(
    pool: &PgPool,
    vm_id: Uuid,
    planned_status: VmStatus,
) -> Result<()> {
    match vms::transition(pool, vm_id, &[planned_status], VmStatus::Migrating).await? {
        Some(_) => Ok(()),
        None => Err(crate::errors::Error::Conflict(format!(
            "VM {vm_id} changed status while its migration was planned; retry"
        ))),
    }
}

pub(crate) async fn execute_planned_vm_migration(
    db_pool: &PgPool,
    plan: PlannedVmMigration,
    job_id: Option<Uuid>,
) -> std::result::Result<(), String> {
    let PlannedVmMigration {
        vm_id,
        source_host,
        target_host,
        original_status,
        create_req,
        cache_registry,
        options,
        ..
    } = plan;
    let source_client = NodeClient::new(&source_host.address, source_host.port as u16);
    let dest_client = NodeClient::new(&target_host.address, target_host.port as u16);

    let vm_config = crate::grpc_client::node::VmConfig {
        // The placement is one on the host the VM leaves.
        numa_placement: None,
        ..create_req.into()
    };

    // Ensure the destination host has the pinned EROFS image imported locally
    // and that its EROFS bytes are identical to the source host's image before
    // Cloud Hypervisor opens its pmem/virtio-blk backing during receive.
    if let Some(ref image) = vm_config.image {
        let src_image = source_client
            .import_erofs_image(&image.image_ref, cache_registry.as_deref())
            .await
            .map_err(|e| format!("source EROFS image check failed: {:#}", e))?;
        let dst_image = dest_client
            .import_erofs_image(&image.image_ref, cache_registry.as_deref())
            .await
            .map_err(|e| format!("destination EROFS image import failed: {:#}", e))?;
        if src_image.image_sha256.is_empty() || dst_image.image_sha256.is_empty() {
            return Err(
                "cannot live-migrate EROFS VM: source or destination node did not report \
                 EROFS image_sha256 for byte-identity verification"
                    .into(),
            );
        }
        if src_image.size_bytes != dst_image.size_bytes
            || src_image.image_sha256 != dst_image.image_sha256
        {
            return Err(format!(
                "cannot live-migrate EROFS VM: destination built a different EROFS image than \
                 source (source {} [{} bytes] vs destination {} [{} bytes]); ensure both hosts \
                 use the same cache registry or identical erofs-utils version",
                src_image.image_sha256,
                src_image.size_bytes,
                dst_image.image_sha256,
                dst_image.size_bytes,
            ));
        }
    }

    let receiver_url = dest_client
        .receive_migration(vm_id, vm_config, 0)
        .await
        .map_err(|e| format!("receive_migration failed: {:#}", e))?;

    // From here on, a failure leaves the destination with a VM that never
    // arrived: a receiving Cloud Hypervisor, its TAPs and storage mappings,
    // and the VM's id, which would refuse the next migration there.

    // The destination filters the VM from its first packet there.
    if let Err(e) = network_policy::sync_vm_firewall_on_host(db_pool, vm_id, target_host.id).await {
        discard_incoming_vm(&dest_client, vm_id).await;
        return Err(format!("sync_vm_firewall on the destination failed: {e}"));
    }

    if let Some(job_id) = job_id {
        let _ = jobs::update_progress(db_pool, job_id, 25).await;
    }

    let actual_receiver_url = receiver_url.replace("0.0.0.0", &target_host.address);

    if let Err(e) = source_client
        .send_migration(vm_id, &actual_receiver_url, &options)
        .await
    {
        // The error may only mean the source's answer was lost (a dropped
        // connection) after the VM moved, in which case it runs on the
        // destination and removing it there would lose it.
        let arrived = dest_client
            .get_vm_info(vm_id)
            .await
            .is_ok_and(|state| state.status == crate::grpc_client::node::VmStatus::Running as i32);
        if !arrived {
            discard_incoming_vm(&dest_client, vm_id).await;
            return Err(format!("send_migration failed: {e:#}"));
        }
        tracing::warn!(
            vm_id = %vm_id,
            error = %format!("{e:#}"),
            "send_migration failed, but the VM runs on the destination; finishing the migration"
        );
    }

    if let Some(job_id) = job_id {
        let _ = jobs::update_progress(db_pool, job_id, 75).await;
    }

    if let Err(e) = vms::update_host_id(db_pool, vm_id, target_host.id).await {
        tracing::error!(
            vm_id = %vm_id,
            error = %e,
            "Failed to update host_id after migration"
        );
    }
    let _ = vms::transition(db_pool, vm_id, &[VmStatus::Migrating], original_status).await;

    if let Err(e) = source_client.delete_vm(vm_id).await {
        tracing::warn!(
            vm_id = %vm_id,
            error = %e,
            "Source cleanup (delete_vm) failed after migration — manual cleanup may be needed"
        );
    }

    Ok(())
}

/// Remove the VM a failed migration left on its destination.
async fn discard_incoming_vm(dest_client: &NodeClient, vm_id: Uuid) {
    if let Err(e) = dest_client.delete_vm(vm_id).await {
        tracing::warn!(
            vm_id = %vm_id,
            error = %e,
            "Failed to remove the VM from the destination after its migration failed; manual cleanup may be needed"
        );
    }
}

#[utoipa::path(
    post,
    path = "/v1/vms/{vm_id}/template",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier")
    ),
    request_body = CreateVmTemplateFromVmRequest,
    responses(
        (status = 201, description = "VM template created from VM", body = String),
        (status = 404, description = "VM not found"),
        (status = 409, description = "VM template with name already exists"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn create_template_from_vm(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
    Json(request): Json<CreateVmTemplateFromVmRequest>,
) -> Result<(StatusCode, String)> {
    let id = vm_templates::create_from_vm(env.pool(), vm_id, request).await?;
    Ok((StatusCode::CREATED, id.to_string()))
}

/// Live-migrate a running or paused Cloud Hypervisor VM to another host.
///
/// Its disks must be on shared storage attached to both hosts. The migration
/// runs over TLS when both hosts have migration certificates
/// (`qarax-node --migration-tls-dir`); one between a host with them and a host
/// without is refused.
#[utoipa::path(
    post,
    path = "/v1/vms/{vm_id}/migrate",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier")
    ),
    request_body = VmMigrateRequest,
    responses(
        (status = 202, description = "Migration accepted", body = VmMigrateResponse),
        (status = 404, description = "VM or host not found"),
        (status = 422, description = "The VM can't migrate to that host, or the options are invalid"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn migrate(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
    Json(req): Json<VmMigrateRequest>,
) -> Result<axum::response::Response> {
    req.options.validate()?;
    // Cloud Hypervisor would refuse it only once the destination is receiving.
    if req.options.memory_mode == MigrationMemoryMode::Postcopy
        && req
            .options
            .connections
            .is_some_and(|connections| connections > 1)
    {
        return Err(crate::errors::Error::UnprocessableEntity(
            "postcopy migration uses a single connection; leave connections unset".into(),
        ));
    }
    let plan = plan_vm_migration(&env, vm_id, req.target_host_id, req.options).await?;
    let original_status = plan.original_status;

    claim_for_migration(env.pool(), vm_id, original_status).await?;

    let job = jobs::create(
        env.pool(),
        NewJob {
            job_type: JobType::VmMigrate,
            description: Some(format!(
                "Migrating VM {} from host {} to {}",
                plan.vm_name, plan.source_host.id, plan.target_host.id
            )),
            resource_id: Some(vm_id),
            resource_type: Some(jobs::resource_types::VM.to_string()),
        },
    )
    .await;
    let job_id = match job {
        Ok(job) => job.id,
        Err(e) => {
            let _ =
                vms::transition(env.pool(), vm_id, &[VmStatus::Migrating], original_status).await;
            return Err(e.into());
        }
    };
    let db_pool = env.pool_arc();

    tokio::spawn(async move {
        tracing::info!(vm_id = %vm_id, job_id = %job_id, "Starting async VM migration");

        let result = match jobs::mark_running(&db_pool, job_id).await {
            Ok(()) => execute_planned_vm_migration(db_pool.as_ref(), plan, Some(job_id)).await,
            Err(e) => Err(format!("failed to mark job as running: {e}")),
        };
        if let Err(msg) = result {
            tracing::error!(vm_id = %vm_id, job_id = %job_id, error = %msg);
            // The VM first: whoever waited for the job reads the VM next.
            let _ = vms::transition(&db_pool, vm_id, &[VmStatus::Migrating], original_status).await;
            let _ = jobs::mark_failed(&db_pool, job_id, &msg).await;
            return;
        }

        let _ = jobs::mark_completed(&db_pool, job_id, None).await;
        tracing::info!(vm_id = %vm_id, job_id = %job_id, "VM migration completed successfully");
    });

    use axum::response::IntoResponse as _;
    Ok(ApiResponse {
        data: VmMigrateResponse { job_id },
        code: StatusCode::ACCEPTED,
    }
    .into_response())
}

#[utoipa::path(
    put,
    path = "/v1/vms/{vm_id}/resize",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier")
    ),
    request_body = VmResizeRequest,
    responses(
        (status = 200, description = "VM resized successfully", body = Vm),
        (status = 404, description = "VM not found"),
        (status = 422, description = "VM not running, or resize parameters out of range"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn resize_vm(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
    Json(req): Json<VmResizeRequest>,
) -> Result<axum::response::Response> {
    use axum::response::IntoResponse as _;
    const HOTPLUG_MEMORY_INCREMENT_BYTES: i64 = 128 * 1024 * 1024;

    if req.desired_vcpus.is_none() && req.desired_ram.is_none() {
        return Err(crate::errors::Error::UnprocessableEntity(
            "At least one of desired_vcpus or desired_ram must be provided".into(),
        ));
    }

    let vm = vms::get(env.pool(), vm_id).await?;
    if vm.status != VmStatus::Running {
        return Err(crate::errors::Error::UnprocessableEntity(
            "VM must be running to resize CPU or memory".into(),
        ));
    }

    if let Some(vcpus) = req.desired_vcpus {
        let valid_range = vm.boot_vcpus..=vm.max_vcpus;
        if !valid_range.contains(&vcpus) {
            return Err(crate::errors::Error::UnprocessableEntity(format!(
                "desired_vcpus {} is out of range [{}, {}]",
                vcpus, vm.boot_vcpus, vm.max_vcpus
            )));
        }
    }

    if let Some(ram) = req.desired_ram {
        let max_ram = vm.memory_size + vm.memory_hotplug_size.unwrap_or(0);
        let valid_range = vm.memory_size..=max_ram;
        if !valid_range.contains(&ram) {
            return Err(crate::errors::Error::UnprocessableEntity(format!(
                "desired_ram {} is out of range [{}, {}]",
                ram, vm.memory_size, max_ram
            )));
        }

        let hotplug_addition = ram - vm.memory_size;
        if hotplug_addition % HOTPLUG_MEMORY_INCREMENT_BYTES != 0 {
            return Err(crate::errors::Error::UnprocessableEntity(format!(
                "desired_ram {} requires a hotplug addition of {} bytes, which is not a multiple of {} bytes",
                ram, hotplug_addition, HOTPLUG_MEMORY_INCREMENT_BYTES
            )));
        }
    }

    let host = host_for_vm(&env, vm_id).await?;
    ensure_resize_capacity(&env, &vm, &host, req.desired_vcpus, req.desired_ram).await?;
    NodeClient::new(&host.address, host.port as u16)
        .resize_vm(vm_id, req.desired_vcpus, req.desired_ram)
        .await
        .map_err(|e| {
            error!("Failed to resize VM {}: {}", vm_id, e);
            crate::errors::Error::InternalServerError
        })?;

    vms::update_resize(env.pool(), vm_id, req.desired_vcpus, req.desired_ram).await?;

    // Update the already-fetched vm struct rather than doing another SELECT
    let mut updated_vm = vm;
    if let Some(vcpus) = req.desired_vcpus {
        updated_vm.boot_vcpus = vcpus;
    }
    if let Some(ram) = req.desired_ram {
        updated_vm.memory_size = ram;
    }
    Ok(ApiResponse {
        data: updated_vm,
        code: StatusCode::OK,
    }
    .into_response())
}

/// Grow a disk. A running VM's disk grows live and the guest sees the new size
/// right away; a stopped VM's image (raw or qcow2) grows in place.
#[utoipa::path(
    put,
    path = "/v1/vms/{vm_id}/disks/{disk_id}/resize",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier"),
        ("disk_id" = String, Path, description = "Logical disk name (e.g. \"rootfs\", \"disk0\")")
    ),
    request_body = DiskResizeRequest,
    responses(
        (status = 200, description = "Disk resized successfully", body = crate::model::storage_objects::StorageObject),
        (status = 404, description = "VM or disk not found"),
        (status = 422, description = "VM neither running nor stopped, disk not resizable, or size invalid"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn resize_disk(
    Extension(env): Extension<App>,
    Path((vm_id, disk_id)): Path<(Uuid, String)>,
    Json(req): Json<DiskResizeRequest>,
) -> Result<axum::response::Response> {
    use axum::response::IntoResponse as _;
    const MIB: i64 = 1024 * 1024;

    let vm = vms::get(env.pool(), vm_id).await?;
    match vm.status {
        VmStatus::Created | VmStatus::Shutdown | VmStatus::Running => {}
        _ => {
            return Err(crate::errors::Error::UnprocessableEntity(
                "VM must be running or stopped (Created or Shutdown) to resize a disk".into(),
            ));
        }
    }

    let disk = vm_disks::get_by_logical_name(env.pool(), vm_id, &disk_id)
        .await?
        .ok_or(crate::errors::Error::NotFound)?;

    if disk.vhost_user {
        return Err(crate::errors::Error::UnprocessableEntity(
            "vhost-user disks cannot be resized".into(),
        ));
    }

    let so_id = disk.storage_object_id.ok_or_else(|| {
        crate::errors::Error::UnprocessableEntity("disk has no backing storage object".into())
    })?;

    let host = host_for_vm(&env, vm_id).await?;
    // Settled before the transaction below locks the object: recording a
    // format writes to it.
    let image_format = {
        let obj = storage_objects::get(env.pool(), so_id).await?;
        let pool_record = storage_pools::get(env.pool(), obj.storage_pool_id).await?;
        let target = resolve_disk_resize_target(&disk, &obj, &pool_record)?;
        file_disk_image_format(env.pool(), &host, &obj, &target.path).await?
    };

    let mut tx = env.pool().begin().await?;
    let obj = storage_objects::get_for_update(&mut tx, so_id).await?;
    let pool_record = storage_pools::get(tx.as_mut(), obj.storage_pool_id).await?;
    let target = resolve_disk_resize_target(&disk, &obj, &pool_record)?;

    if req.new_size_bytes <= obj.size_bytes {
        return Err(crate::errors::Error::UnprocessableEntity(format!(
            "new_size_bytes {} must be greater than current size {}",
            req.new_size_bytes, obj.size_bytes
        )));
    }
    if req.new_size_bytes % MIB != 0 {
        return Err(crate::errors::Error::UnprocessableEntity(format!(
            "new_size_bytes {} must be a multiple of 1 MiB ({})",
            req.new_size_bytes, MIB
        )));
    }

    storage_objects::update_size_bytes_tx(&mut tx, target.storage_object_id, req.new_size_bytes)
        .await?;
    NodeClient::new(&host.address, host.port as u16)
        .resize_disk(
            vm_id,
            &disk.logical_name,
            &target.path,
            req.new_size_bytes,
            image_format,
        )
        .await
        .map_err(|e| {
            error!("Failed to resize disk {} for VM {}: {}", disk_id, vm_id, e);
            crate::errors::Error::InternalServerError
        })?;

    tx.commit().await?;
    let updated_obj = storage_objects::get(env.pool(), target.storage_object_id).await?;

    Ok(ApiResponse {
        data: updated_obj,
        code: StatusCode::OK,
    }
    .into_response())
}

// ============================================================================
// VM Commit (convert OCI image VM to raw disk)
// ============================================================================

#[utoipa::path(
    post,
    path = "/v1/vms/{vm_id}/commit",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier")
    ),
    request_body = CommitVmRequest,
    responses(
        (status = 202, description = "Commit job accepted", body = CommitVmResponse),
        (status = 404, description = "VM not found"),
        (status = 422, description = "VM not eligible for commit"),
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn commit(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
    Json(req): Json<CommitVmRequest>,
) -> Result<axum::response::Response> {
    use axum::response::IntoResponse as _;

    let vm = vms::get(env.pool(), vm_id).await?;

    // VM must have an image_ref (i.e. was created from an OCI image)
    if vm.image_ref.is_none() {
        return Err(crate::errors::Error::UnprocessableEntity(
            "VM has no image_ref — only OCI image-based VMs can be committed".into(),
        ));
    }

    VmOp::Commit.check(vm.status)?;

    // VM must have a host assigned
    let host = host_for_vm(&env, vm_id).await?;

    // Resolve the OCI source to flatten (OverlayBD or EROFS)
    let commit_source = if vm.image_boot == Some(ImageBoot::Erofs) {
        let image_ref = erofs_boot_ref(&vm)?.unwrap().to_string();
        let upper_disk =
            vm_disks::get_by_logical_name(env.pool(), vm_id, vms::EROFS_UPPER_DISK_LOGICAL_NAME)
                .await?;
        let (upper_disk_id, upper_storage_object_id, upper_disk_path) = match upper_disk {
            Some(disk) => {
                let so_id = disk.storage_object_id.ok_or_else(|| {
                    crate::errors::Error::UnprocessableEntity(
                        "EROFS upper disk has no backing storage object".into(),
                    )
                })?;
                let so = storage_objects::get(env.pool(), so_id).await?;
                let path = storage_objects::get_path_from_config(&so.config).ok_or_else(|| {
                    crate::errors::Error::UnprocessableEntity(format!(
                        "EROFS upper storage object {} has no path",
                        so.id
                    ))
                })?;
                (Some(disk.id), Some(so.id), Some(path))
            }
            None => (None, None, None),
        };
        CommitSource::Erofs(ErofsCommitInfo {
            image_ref,
            cache_registry: env.images().registry_url.clone(),
            upper_disk_id,
            upper_storage_object_id,
            upper_disk_path,
        })
    } else {
        CommitSource::Overlaybd(find_oci_disk(env.pool(), vm_id).await?)
    };

    // Validate target pool: must be Local or NFS, Active, attached to host
    let target_pool = storage_pools::get(env.pool(), req.storage_pool_id)
        .await
        .map_err(|e| match e {
            sqlx::Error::RowNotFound => crate::errors::Error::NotFound,
            _ => crate::errors::Error::InternalServerError,
        })?;
    match target_pool.pool_type {
        storage_pools::StoragePoolType::Local | storage_pools::StoragePoolType::Nfs => {}
        _ => {
            return Err(crate::errors::Error::UnprocessableEntity(
                "target storage pool must be Local or NFS".into(),
            ));
        }
    }
    if target_pool.status != storage_pools::StoragePoolStatus::Active {
        return Err(crate::errors::Error::UnprocessableEntity(
            "target storage pool is not active".into(),
        ));
    }
    let attached = storage_pools::host_has_pool(env.pool(), host.id, target_pool.id)
        .await
        .map_err(|e| {
            error!("Failed to check pool attachment: {}", e);
            crate::errors::Error::InternalServerError
        })?;
    if !attached {
        return Err(crate::errors::Error::UnprocessableEntity(format!(
            "target storage pool {} is not attached to the VM's host",
            req.storage_pool_id
        )));
    }

    // Holding the VM in Committing keeps a start or a second commit out
    // until the job hands it back in `previous_status`.
    let previous_status = vms::apply(env.pool(), vm_id, VmOp::Commit).await?;

    let job = jobs::create(
        env.pool(),
        NewJob {
            job_type: JobType::VmCommit,
            description: Some(format!("Committing VM {} to raw disk", vm.name)),
            resource_id: Some(vm_id),
            resource_type: Some(jobs::resource_types::VM.to_string()),
        },
    )
    .await;
    let job_id = match job {
        Ok(job) => job.id,
        Err(e) => {
            let _ =
                vms::transition(env.pool(), vm_id, &[VmStatus::Committing], previous_status).await;
            return Err(e.into());
        }
    };

    let db_pool = env.pool_arc();
    let commit_params = CommitParams {
        vm_id,
        job_id,
        previous_status,
        target_pool_id: target_pool.id,
        size_bytes: req.size_bytes,
    };

    tokio::spawn(async move {
        run_vm_commit(&db_pool, &commit_params, &host, &commit_source).await;
    });

    Ok(ApiResponse {
        data: CommitVmResponse { vm_id, job_id },
        code: StatusCode::ACCEPTED,
    }
    .into_response())
}

/// Source image + optional upper layer for a VM commit job.
enum CommitSource {
    Overlaybd(OciDiskInfo),
    Erofs(ErofsCommitInfo),
}

/// Information about an EROFS VM being committed to a standalone raw disk.
struct ErofsCommitInfo {
    image_ref: String,
    cache_registry: Option<String>,
    upper_disk_id: Option<Uuid>,
    upper_storage_object_id: Option<Uuid>,
    upper_disk_path: Option<String>,
}

/// Information about the OCI image disk found on a VM.
struct OciDiskInfo {
    disk_id: Uuid,
    image_ref: String,
    registry_url: String,
    upper_data: Option<String>,
    upper_index: Option<String>,
    oci_storage_object_id: Uuid,
    upper_storage_object_id: Option<Uuid>,
}

/// Find the OCI image disk on a VM using a single SQL join query.
async fn find_oci_disk(pool: &sqlx::PgPool, vm_id: Uuid) -> Result<OciDiskInfo> {
    let row = vm_disks::find_oci_disk_for_vm(pool, vm_id)
        .await
        .map_err(crate::errors::Error::Sqlx)?
        .ok_or_else(|| {
            crate::errors::Error::UnprocessableEntity("VM has no OCI image disk to commit".into())
        })?;

    let oci_config =
        storage_objects::OciImageConfig::from_value(&row.oci_config).ok_or_else(|| {
            crate::errors::Error::UnprocessableEntity(
                "OCI image storage object has invalid config".into(),
            )
        })?;

    let (upper_data, upper_index) = row
        .upper_config
        .as_ref()
        .and_then(|c| storage_objects::OverlaybdUpperConfig::from_value(c))
        .map(|c| (Some(c.upper_data), Some(c.upper_index)))
        .unwrap_or((None, None));

    Ok(OciDiskInfo {
        disk_id: row.disk_id,
        image_ref: oci_config.image_ref,
        registry_url: oci_config.registry_url,
        upper_data,
        upper_index,
        oci_storage_object_id: row.oci_storage_object_id,
        upper_storage_object_id: row.upper_storage_object_id,
    })
}

/// Grouped parameters for the VM commit background task.
struct CommitParams {
    vm_id: Uuid,
    job_id: Uuid,
    previous_status: VmStatus,
    target_pool_id: Uuid,
    size_bytes: i64,
}

/// Background task that performs the actual commit operation.
/// Restores `previous_status` when done (success or failure), since the handler
/// atomically set the VM to `Committing` before spawning this task, and then
/// ends the job: whoever waited for the job reads the VM next.
async fn run_vm_commit(
    db_pool: &sqlx::PgPool,
    params: &CommitParams,
    host: &Host,
    source: &CommitSource,
) {
    let vm_id = params.vm_id;
    let job_id = params.job_id;

    if let Err(e) = jobs::mark_running(db_pool, job_id).await {
        error!(job_id = %job_id, error = %e, "Failed to mark commit job as running");
        release_committing_vm(db_pool, params).await;
        let _ =
            jobs::mark_failed(db_pool, job_id, &format!("failed to start commit job: {e}")).await;
        return;
    }

    let node_client = NodeClient::new(&host.address, host.port as u16);

    let committed = run_vm_commit_inner(
        db_pool,
        vm_id,
        job_id,
        &node_client,
        source,
        params.target_pool_id,
        params.size_bytes,
    )
    .await;
    release_committing_vm(db_pool, params).await;

    match committed {
        Ok((disk_so_id, disk_path)) => {
            let result = serde_json::json!({
                "storage_object_id": disk_so_id,
                "path": disk_path,
            });
            let _ = jobs::mark_completed(db_pool, job_id, Some(result)).await;
            info!(vm_id = %vm_id, job_id = %job_id, "VM commit completed");
        }
        Err(e) => {
            error!(vm_id = %vm_id, job_id = %job_id, error = %e, "VM commit failed");
            let _ = jobs::mark_failed(db_pool, job_id, &e.to_string()).await;
        }
    }
}

/// Hand a VM back in the status it was committed from.
async fn release_committing_vm(db_pool: &sqlx::PgPool, params: &CommitParams) {
    let _ = vms::transition(
        db_pool,
        params.vm_id,
        &[VmStatus::Committing],
        params.previous_status,
    )
    .await;
}

async fn run_vm_commit_inner(
    db_pool: &sqlx::PgPool,
    vm_id: Uuid,
    job_id: Uuid,
    node_client: &NodeClient,
    source: &CommitSource,
    target_pool_id: Uuid,
    size_bytes: i64,
) -> anyhow::Result<(Uuid, String)> {
    use anyhow::Context;

    // Step 1: Create the target Disk storage object (this derives the on-disk path)
    let disk_so = storage_objects::create_managed_returning(
        db_pool,
        NewStorageObject {
            name: format!("committed-{}", vm_id),
            storage_pool_id: Some(target_pool_id),
            object_type: StorageObjectType::Disk,
            size_bytes,
            // Raw by construction, with the guest's own first sectors, which
            // a probe must not read as a qcow2 header.
            config: serde_json::json!({ "format": storage_objects::ImageFormat::Raw }),
            parent_id: None,
        },
        vms::get(db_pool, vm_id)
            .await?
            .host_id
            .context("VM has no host")?,
    )
    .await
    .context("Failed to create target disk storage object")?;

    let disk_so_id = disk_so.id;

    // All steps after this must clean up disk_so on failure
    let result = run_vm_commit_copy_and_swap(
        db_pool,
        vm_id,
        job_id,
        node_client,
        source,
        &disk_so,
        size_bytes,
    )
    .await;

    if result.is_err() {
        let _ = storage_objects::delete(db_pool, disk_so_id).await;
    }

    result
}

async fn run_vm_commit_copy_and_swap(
    db_pool: &sqlx::PgPool,
    vm_id: Uuid,
    job_id: Uuid,
    node_client: &NodeClient,
    source: &CommitSource,
    disk_so: &StorageObject,
    size_bytes: i64,
) -> anyhow::Result<(Uuid, String)> {
    use anyhow::Context;

    let disk_so_id = disk_so.id;
    let disk_path = storage_objects::get_path_from_config(&disk_so.config)
        .ok_or_else(|| anyhow::anyhow!("Target storage object has no path in config"))?;

    let _ = jobs::update_progress(db_pool, job_id, 10).await;

    let mut storage_tx = db_pool.begin().await?;
    storage_objects::get_for_update(&mut storage_tx, disk_so_id).await?;
    let mut last_pct = 0i32;

    match source {
        CommitSource::Overlaybd(oci_disk) => {
            info!(
                vm_id = %vm_id,
                job_id = %job_id,
                image_ref = %oci_disk.image_ref,
                dest = %disk_path,
                "Starting OverlayBD to raw disk copy"
            );

            node_client
                .create_disk_from_overlaybd(
                    &disk_path,
                    size_bytes,
                    crate::grpc_client::node::OverlayBdDiskSource {
                        image_ref: oci_disk.image_ref.clone(),
                        registry_url: oci_disk.registry_url.clone(),
                        upper_data: oci_disk.upper_data.clone(),
                        upper_index: oci_disk.upper_index.clone(),
                    },
                    |bytes_written| {
                        let pct = if size_bytes > 0 {
                            10 + ((bytes_written as f64 / size_bytes as f64) * 70.0) as i32
                        } else {
                            10
                        };
                        let should_update = pct != last_pct;
                        if should_update {
                            last_pct = pct;
                        }
                        let pool = db_pool.clone();
                        async move {
                            if should_update {
                                let _ = jobs::update_progress(&pool, job_id, pct).await;
                            }
                        }
                    },
                )
                .await
                .context("Failed to copy OverlayBD to raw disk")?;

            info!(vm_id = %vm_id, job_id = %job_id, "OverlayBD copy complete");
            let _ = jobs::update_progress(db_pool, job_id, 80).await;

            // Step 3: Swap vm_disk to the new storage object
            sqlx::query!(
                "UPDATE vm_disks SET storage_object_id = $1, upper_storage_object_id = NULL WHERE id = $2",
                disk_so_id,
                oci_disk.disk_id
            )
            .execute(storage_tx.as_mut())
            .await
            .context("Failed to update vm_disk storage object")?;
            vms::clear_image_ref(storage_tx.as_mut(), vm_id)
                .await
                .context("Failed to clear the VM's image_ref")?;
            storage_tx.commit().await?;

            // Step 4: Clean up old OCI storage objects (non-fatal)
            if let Err(e) = storage_objects::delete(db_pool, oci_disk.oci_storage_object_id).await {
                warn!(
                    vm_id = %vm_id,
                    storage_object_id = %oci_disk.oci_storage_object_id,
                    error = %e,
                    "Failed to delete old OciImage storage object"
                );
            }
            if let Some(upper_id) = oci_disk.upper_storage_object_id
                && let Err(e) = storage_objects::delete(db_pool, upper_id).await
            {
                warn!(
                    vm_id = %vm_id,
                    storage_object_id = %upper_id,
                    error = %e,
                    "Failed to delete old OverlaybdUpper storage object"
                );
            }
        }
        CommitSource::Erofs(erofs) => {
            info!(
                vm_id = %vm_id,
                job_id = %job_id,
                image_ref = %erofs.image_ref,
                upper = ?erofs.upper_disk_path,
                dest = %disk_path,
                "Starting EROFS to raw ext4 disk commit"
            );

            node_client
                .create_disk_from_erofs(
                    &disk_path,
                    size_bytes,
                    ErofsDiskSource {
                        image_ref: erofs.image_ref.clone(),
                        upper_disk_path: erofs.upper_disk_path.clone(),
                        cache_registry: erofs.cache_registry.clone(),
                    },
                    |bytes_written| {
                        let pct = if size_bytes > 0 {
                            10 + ((bytes_written as f64 / size_bytes as f64) * 70.0) as i32
                        } else {
                            10
                        };
                        let should_update = pct != last_pct;
                        if should_update {
                            last_pct = pct;
                        }
                        let pool = db_pool.clone();
                        async move {
                            if should_update {
                                let _ = jobs::update_progress(&pool, job_id, pct).await;
                            }
                        }
                    },
                )
                .await
                .context("Failed to materialize EROFS image to raw ext4 disk")?;

            info!(vm_id = %vm_id, job_id = %job_id, "EROFS commit disk ready");
            let _ = jobs::update_progress(db_pool, job_id, 80).await;

            // Step 3: Attach committed disk (replacing the persistent upper disk if present)
            if let Some(upper_disk_id) = erofs.upper_disk_id {
                sqlx::query!(
                    "UPDATE vm_disks SET storage_object_id = $1, logical_name = 'rootfs', boot_order = 0, upper_storage_object_id = NULL WHERE id = $2",
                    disk_so_id,
                    upper_disk_id
                )
                .execute(storage_tx.as_mut())
                .await
                .context("Failed to swap EROFS upper vm_disk to committed disk")?;
            } else {
                vm_disks::create_tx(
                    &mut storage_tx,
                    &NewVmDisk {
                        vm_id,
                        storage_object_id: Some(disk_so_id),
                        logical_name: "rootfs".to_string(),
                        device_path: "/dev/vda".to_string(),
                        boot_order: Some(0),
                        read_only: Some(false),
                        ..Default::default()
                    },
                )
                .await
                .context("Failed to attach committed rootfs disk")?;
            }
            vms::clear_image_ref(storage_tx.as_mut(), vm_id)
                .await
                .context("Failed to clear the VM's image_ref")?;
            let vm = vms::get(db_pool, vm_id).await?;
            let mut config = vm.config;
            vms::set_image_upper_size_bytes(&mut config, None);
            vms::set_image_transport(&mut config, None);
            vms::update_config(storage_tx.as_mut(), vm_id, &config)
                .await
                .context("Failed to clear EROFS config fields on committed VM")?;
            storage_tx.commit().await?;

            // Step 4: Clean up old persistent upper storage object (non-fatal)
            if let Some(upper_id) = erofs.upper_storage_object_id {
                match storage_objects::delete(db_pool, upper_id).await {
                    Ok(()) => crate::storage_cleanup::process_now(db_pool, &[upper_id]).await,
                    Err(e) => warn!(
                        vm_id = %vm_id,
                        storage_object_id = %upper_id,
                        error = %e,
                        "Failed to delete old EROFS upper storage object"
                    ),
                }
            }
        }
    }

    Ok((disk_so_id, disk_path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        storage_objects::StorageObject,
        storage_pools::{StoragePool, StoragePoolStatus, StoragePoolType},
        vm_disks::VmDisk,
    };
    use std::assert_matches;
    use uuid::Uuid;

    #[test]
    fn iscsi_by_path_names_luns_as_udev_does() {
        let iqn = "iqn.2024-01.io.qarax:t";
        let by_path = |rest: &str| format!("/dev/disk/by-path/ip-{rest}");
        for (portal, lun, path) in [
            (
                "10.0.0.5:3260",
                0,
                Some(by_path("10.0.0.5:3260-iscsi-iqn.2024-01.io.qarax:t-lun-0")),
            ),
            (
                "[fd00::5]:3260",
                7,
                Some(by_path("fd00::5:3260-iscsi-iqn.2024-01.io.qarax:t-lun-7")),
            ),
            (
                "10.0.0.5:3260",
                255,
                Some(by_path(
                    "10.0.0.5:3260-iscsi-iqn.2024-01.io.qarax:t-lun-255",
                )),
            ),
            (
                "10.0.0.5:3260",
                256,
                Some(by_path(
                    "10.0.0.5:3260-iscsi-iqn.2024-01.io.qarax:t-lun-0x0100000000000000",
                )),
            ),
            (
                "10.0.0.5:3260",
                65537,
                Some(by_path(
                    "10.0.0.5:3260-iscsi-iqn.2024-01.io.qarax:t-lun-0x0001000100000000",
                )),
            ),
            // A LUN registered on a pool created before portals had to be IPs.
            ("iscsi-target:3260", 0, None),
        ] {
            let config = serde_json::json!({"portal": portal, "iqn": iqn, "lun": lun});
            assert_eq!(iscsi_by_path(&config), path, "{portal} lun {lun}");
        }
    }

    fn make_disk(logical_name: &str) -> VmDisk {
        VmDisk {
            id: Uuid::new_v4(),
            vm_id: Uuid::new_v4(),
            storage_object_id: None,
            logical_name: logical_name.to_string(),
            device_path: format!("/dev/{}", logical_name),
            boot_order: None,
            read_only: false,
            direct: false,
            vhost_user: false,
            vhost_socket: None,
            num_queues: 1,
            queue_size: 128,
            rate_limiter: None,
            rate_limit_group: None,
            pci_segment: 0,
            serial_number: None,
            config: serde_json::json!({}),
            upper_storage_object_id: None,
        }
    }

    fn make_storage_object(
        object_type: StorageObjectType,
        config: serde_json::Value,
    ) -> StorageObject {
        StorageObject {
            id: Uuid::new_v4(),
            name: "obj".to_string(),
            storage_pool_id: Uuid::new_v4(),
            object_type,
            size_bytes: 1024,
            config,
            parent_id: None,
            owner_vm_id: None,
        }
    }

    fn make_storage_pool(pool_type: StoragePoolType) -> StoragePool {
        StoragePool {
            id: Uuid::new_v4(),
            name: "pool".to_string(),
            pool_type,
            status: StoragePoolStatus::Active,
            config: serde_json::json!({}),
            capacity_bytes: None,
            allocated_bytes: None,
        }
    }

    #[test]
    fn kernel_ip_params_name_the_guest_in_the_hostname_field() {
        let nic = |net: u8, index| KernelIp {
            ip: format!("10.0.{net}.5"),
            gateway: format!("10.0.{net}.1"),
            mask: "255.255.255.0".to_string(),
            index,
            dns: format!("10.0.{net}.1"),
        };
        assert_eq!(
            kernel_ip_params(&[nic(0, 0), nic(1, 1)], "web"),
            " ip=10.0.0.5::10.0.0.1:255.255.255.0:web:eth0:off:10.0.0.1 \
             ip=10.0.1.5::10.0.1.1:255.255.255.0:web:eth1:off:10.0.1.1"
        );
    }

    #[test]
    fn a_vm_name_becomes_one_dns_label() {
        assert_eq!(
            guest_hostname("e2e-guestnet-1a2b-vm0"),
            "e2e-guestnet-1a2b-vm0"
        );
        assert_eq!(guest_hostname("web.prod_1:a b"), "web-prod-1-a-b");
        // Cut to 63, without the '-' the cut leaves at the end.
        assert_eq!(guest_hostname(&("a".repeat(62) + ".b")), "a".repeat(62));
        assert_eq!(guest_hostname("日本"), "vm");
    }

    #[test]
    fn next_disk_id_fills_gap() {
        let existing = vec![make_disk("disk0"), make_disk("disk2")];
        assert_eq!(next_disk_id(&existing), "disk1");
    }

    #[test]
    fn next_disk_id_ignores_non_disk_names() {
        let existing = vec![make_disk("vda"), make_disk("rootfs")];
        assert_eq!(next_disk_id(&existing), "disk0");
    }

    #[test]
    fn overlaybd_upper_paths_reads_config() {
        let upper_object = make_storage_object(
            StorageObjectType::OverlaybdUpper,
            serde_json::json!({
                "upper_data": "/var/lib/qarax/pools/upper.data",
                "upper_index": "/var/lib/qarax/pools/upper.index"
            }),
        );

        let (upper_data_path, upper_index_path) = overlaybd_upper_paths(Some(&upper_object));

        assert_eq!(
            upper_data_path.as_deref(),
            Some("/var/lib/qarax/pools/upper.data")
        );
        assert_eq!(
            upper_index_path.as_deref(),
            Some("/var/lib/qarax/pools/upper.index")
        );
    }

    #[test]
    fn resolve_disk_resize_target_accepts_local_disk() {
        let disk = make_disk("disk0");
        let object = make_storage_object(
            StorageObjectType::Disk,
            serde_json::json!({ "path": "/var/lib/qarax/disk.raw" }),
        );
        let pool = make_storage_pool(StoragePoolType::Local);

        let target = resolve_disk_resize_target(&disk, &object, &pool).unwrap();

        assert_eq!(target.storage_object_id, object.id);
        assert_eq!(target.path, "/var/lib/qarax/disk.raw");
    }

    #[test]
    fn resolve_disk_resize_target_rejects_persistent_overlaybd() {
        let mut disk = make_disk("disk0");
        disk.upper_storage_object_id = Some(Uuid::new_v4());
        let object = make_storage_object(
            StorageObjectType::OciImage,
            serde_json::json!({
                "image_ref": "registry:5000/test/busybox:latest",
                "registry_url": "http://registry:5000"
            }),
        );
        let pool = make_storage_pool(StoragePoolType::OverlayBd);

        let err = resolve_disk_resize_target(&disk, &object, &pool).unwrap_err();

        assert_matches!(
            err,
            crate::errors::Error::UnprocessableEntity(message)
                if message == "persistent OverlayBD disk resize is not supported yet"
        );
    }
}
