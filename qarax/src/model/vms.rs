use std::{collections::BTreeMap, num::NonZeroU16};

use chrono::{DateTime, Utc};
use serde::Deserialize;
use sqlx::{PgPool, Postgres, Transaction, types::Json};
use uuid::Uuid;

use crate::{
    errors::Error,
    model::{instance_types, vm_secrets, vm_secrets::NewVmSecret, vm_templates},
    pagination::PageRequest,
};

use crate::model::network_interfaces::RateLimiterConfig;
use qarax_api::vms::default_vm_config;
pub use qarax_api::vms::{
    BootMode, CpuTopology, ErofsTransport, ForkVmRequest, Hypervisor, MigrationMemoryMode,
    MigrationOptions, MigrationTimeoutAction, NewVm, NewVmNetwork, PlacementPolicy, RunVmRequest,
    Vm, VmStatus,
};
use validator::Validate;

pub const GUEST_AGENT_CONFIG_KEY: &str = "guest_agent";
pub const HA_ENABLED_CONFIG_KEY: &str = "ha_enabled";
pub const DISK_RATE_LIMITER_CONFIG_KEY: &str = "disk_rate_limiter";
pub const IMAGE_UPPER_SIZE_BYTES_CONFIG_KEY: &str = "image_upper_size_bytes";
pub const IMAGE_TRANSPORT_CONFIG_KEY: &str = "image_transport";

/// Logical name of the persistent ext4 upper disk attached to an EROFS VM,
/// which the node uses as the disk's id (`IMAGE_UPPER_DISK_ID` there).
pub const EROFS_UPPER_DISK_LOGICAL_NAME: &str = "image_upper";
/// Default virtual size for a persistent EROFS ext4 upper disk (64 GiB sparse).
pub const DEFAULT_EROFS_UPPER_SIZE_BYTES: i64 = 64 * 1024 * 1024 * 1024;
/// Minimum size for an ext4 upper disk (16 MiB so mke2fs can create a journal).
pub const MIN_EROFS_UPPER_SIZE_BYTES: i64 = 16 * 1024 * 1024;

pub fn image_upper_size_bytes(config: &serde_json::Value) -> Option<i64> {
    config
        .get(IMAGE_UPPER_SIZE_BYTES_CONFIG_KEY)
        .and_then(|v| v.as_i64())
}

pub fn set_image_upper_size_bytes(config: &mut serde_json::Value, size_bytes: Option<i64>) {
    if !config.is_object() {
        *config = default_vm_config();
    }
    if let Some(map) = config.as_object_mut() {
        match size_bytes {
            Some(size) => {
                map.insert(
                    IMAGE_UPPER_SIZE_BYTES_CONFIG_KEY.to_string(),
                    serde_json::json!(size),
                );
            }
            None => {
                map.remove(IMAGE_UPPER_SIZE_BYTES_CONFIG_KEY);
            }
        }
    }
}

pub fn image_transport(config: &serde_json::Value) -> Option<ErofsTransport> {
    config
        .get(IMAGE_TRANSPORT_CONFIG_KEY)
        .and_then(|v| serde_json::from_value(v.clone()).ok())
}

pub fn set_image_transport(config: &mut serde_json::Value, transport: Option<ErofsTransport>) {
    if !config.is_object() {
        *config = default_vm_config();
    }
    if let Some(map) = config.as_object_mut() {
        match transport {
            Some(t) => {
                map.insert(IMAGE_TRANSPORT_CONFIG_KEY.to_string(), serde_json::json!(t));
            }
            None => {
                map.remove(IMAGE_TRANSPORT_CONFIG_KEY);
            }
        }
    }
}

/// The VM-wide disk limit recorded in a VM's config, if any (see
/// [`NewVm::disk_rate_limiter`]).
pub fn disk_rate_limiter(
    config: &serde_json::Value,
) -> Result<Option<RateLimiterConfig>, serde_json::Error> {
    config
        .get(DISK_RATE_LIMITER_CONFIG_KEY)
        .map(RateLimiterConfig::deserialize)
        .transpose()
}

pub fn guest_agent_enabled(config: &serde_json::Value) -> bool {
    config
        .get(GUEST_AGENT_CONFIG_KEY)
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

pub fn set_guest_agent_config(config: &mut serde_json::Value, enabled: bool) {
    if !config.is_object() {
        *config = default_vm_config();
    }

    if let Some(map) = config.as_object_mut() {
        map.insert(
            GUEST_AGENT_CONFIG_KEY.to_string(),
            serde_json::Value::Bool(enabled),
        );
    }
}

pub fn ha_enabled(config: &serde_json::Value) -> bool {
    config
        .get(HA_ENABLED_CONFIG_KEY)
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

pub fn set_ha_enabled_config(config: &mut serde_json::Value, enabled: bool) {
    if !config.is_object() {
        *config = default_vm_config();
    }

    if let Some(map) = config.as_object_mut() {
        map.insert(
            HA_ENABLED_CONFIG_KEY.to_string(),
            serde_json::Value::Bool(enabled),
        );
    }
}

fn validate_placement_policy(policy: &PlacementPolicy) -> Result<(), Error> {
    {
        if let Some(class) = &policy.reservation_class
            && class.trim().is_empty()
        {
            return Err(Error::UnprocessableEntity(
                "placement_policy.reservation_class cannot be empty".into(),
            ));
        }

        validate_label_map(
            "placement_policy.required_host_labels",
            &policy.required_host_labels,
        )?;
        validate_label_map(
            "placement_policy.preferred_host_labels",
            &policy.preferred_host_labels,
        )?;
        validate_tag_list("placement_policy.affinity_tags", &policy.affinity_tags)?;
        validate_tag_list(
            "placement_policy.anti_affinity_tags",
            &policy.anti_affinity_tags,
        )?;
        validate_tag_list("placement_policy.spread_tags", &policy.spread_tags)?;
        Ok(())
    }
}

fn validate_label_map(field: &str, labels: &BTreeMap<String, String>) -> Result<(), Error> {
    for (key, value) in labels {
        if key.trim().is_empty() {
            return Err(Error::UnprocessableEntity(format!(
                "{field} keys cannot be empty"
            )));
        }
        if value.trim().is_empty() {
            return Err(Error::UnprocessableEntity(format!(
                "{field}.{key} cannot be empty"
            )));
        }
    }
    Ok(())
}

fn validate_tag_list(field: &str, tags: &[String]) -> Result<(), Error> {
    if tags.iter().any(|tag| tag.trim().is_empty()) {
        return Err(Error::UnprocessableEntity(format!(
            "{field} cannot contain empty tags"
        )));
    }
    Ok(())
}

pub fn placement_policy_from_config(config: &serde_json::Value) -> Option<PlacementPolicy> {
    config
        .get("placement_policy")
        .and_then(|value| serde_json::from_value(value.clone()).ok())
}

pub fn persist_placement_policy(
    config: &mut serde_json::Value,
    placement_policy: Option<&PlacementPolicy>,
) {
    if let serde_json::Value::Object(map) = config {
        match placement_policy {
            Some(policy) => {
                map.insert("placement_policy".to_string(), serde_json::json!(policy));
            }
            None => {
                map.remove("placement_policy");
            }
        }
    }
}

pub struct VmRow {
    pub id: Uuid,
    pub name: String,
    pub tags: Vec<String>,
    pub host_id: Option<Uuid>,
    pub status: VmStatus,
    pub hypervisor: Hypervisor,
    pub boot_source_id: Option<Uuid>,
    pub boot_mode: BootMode,
    pub description: Option<String>,
    pub forked_from: Option<Uuid>,
    pub forked_at_step: Option<i64>,

    // CPU configuration
    pub boot_vcpus: i32,
    pub max_vcpus: i32,
    pub cpu_topology: Option<Json<CpuTopology>>,
    pub kvm_hyperv: bool,

    // Memory configuration
    pub memory_size: i64,
    pub memory_hotplug_size: Option<i64>,
    pub memory_mergeable: bool,
    pub memory_shared: bool,
    pub memory_hugepages: bool,
    pub memory_hugepage_size: Option<i64>,
    pub memory_prefault: bool,
    pub memory_thp: bool,

    pub idle_timeout_secs: Option<i32>,
    pub last_activity_at: DateTime<Utc>,

    pub open_ports: Vec<i32>,

    pub image_ref: Option<String>,
    pub image_resolved_ref: Option<String>,

    pub cloud_init_user_data: Option<String>,
    pub cloud_init_meta_data: Option<String>,
    pub cloud_init_network_config: Option<String>,

    pub config: Json<serde_json::Value>,
}

impl From<VmRow> for Vm {
    fn from(row: VmRow) -> Self {
        Vm {
            id: row.id,
            name: row.name,
            tags: row.tags,
            status: row.status,
            host_id: row.host_id,
            hypervisor: row.hypervisor,
            boot_source_id: row.boot_source_id,
            boot_mode: row.boot_mode,
            description: row.description,
            forked_from: row.forked_from,
            forked_at_step: row.forked_at_step,
            placement_policy: placement_policy_from_config(&row.config.0),
            guest_agent: guest_agent_enabled(&row.config.0),
            ha_enabled: ha_enabled(&row.config.0),
            disk_rate_limiter: disk_rate_limiter(&row.config.0).ok().flatten(),

            boot_vcpus: row.boot_vcpus,
            max_vcpus: row.max_vcpus,
            cpu_topology: row.cpu_topology.map(|t| t.0),
            kvm_hyperv: row.kvm_hyperv,

            memory_size: row.memory_size,
            memory_hotplug_size: row.memory_hotplug_size,
            memory_mergeable: row.memory_mergeable,
            memory_shared: row.memory_shared,
            memory_hugepages: row.memory_hugepages,
            memory_hugepage_size: row.memory_hugepage_size,
            memory_prefault: row.memory_prefault,
            memory_thp: row.memory_thp,

            idle_timeout_secs: row.idle_timeout_secs,
            last_activity_at: row.last_activity_at,

            open_ports: row
                .open_ports
                .into_iter()
                .map(|port| u16::try_from(port).expect("the table checks its ports"))
                .collect(),

            image_ref: row.image_ref,
            image_resolved_ref: row.image_resolved_ref,

            cloud_init_user_data: row.cloud_init_user_data,
            cloud_init_meta_data: row.cloud_init_meta_data,
            cloud_init_network_config: row.cloud_init_network_config,

            config: row.config.0,
        }
    }
}

/// The operations that move a VM out of its current status: the statuses
/// each one may start from, and the status it moves the VM to.
///
/// `Pending`, `Migrating` and `Committing` belong to the job (or the suspend,
/// checkpoint or wake) that set them, and only that moves the VM out again (with
/// [`transition`] from that status). The one exception is a force-stop, the
/// way out for a VM whose job died with the control plane. A `Suspended` VM is
/// woken by a resume, which isn't a [`VmOp::Resume`] of it, or deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmOp {
    Start,
    /// qarax's own start of a VM that its host interrupted. Not from any other
    /// status: a user who stops the VM meanwhile wants it off.
    Restart,
    Stop,
    ForceStop,
    Pause,
    Resume,
    Suspend,
    Checkpoint,
    Restore,
    Migrate,
    Commit,
    Failover,
}

impl VmOp {
    pub fn allowed_from(self) -> &'static [VmStatus] {
        use VmStatus::*;
        match self {
            VmOp::Start | VmOp::Restore => &[Created, Interrupted, Shutdown, Unknown],
            VmOp::Restart => &[Interrupted],
            VmOp::Stop => &[Unknown, Created, Running, Paused, Interrupted, Shutdown],
            VmOp::Pause | VmOp::Resume => &[Unknown, Created, Running, Paused, Shutdown],
            VmOp::ForceStop => &[
                Unknown,
                Pending,
                Created,
                Running,
                Paused,
                Interrupted,
                Shutdown,
                Migrating,
                Committing,
            ],
            VmOp::Suspend | VmOp::Checkpoint => &[Running],
            VmOp::Migrate => &[Running, Paused],
            VmOp::Commit => &[Created, Shutdown],
            VmOp::Failover => &[Running, Paused, Interrupted, Unknown],
        }
    }

    /// The status the VM takes: for a job (start, restore, migrate, commit)
    /// or a suspend or checkpoint the one it holds while that runs, otherwise
    /// the final one.
    pub fn target(self) -> VmStatus {
        match self {
            VmOp::Start | VmOp::Restart | VmOp::Restore | VmOp::Suspend | VmOp::Checkpoint => {
                VmStatus::Pending
            }
            VmOp::Stop | VmOp::ForceStop => VmStatus::Shutdown,
            VmOp::Pause => VmStatus::Paused,
            VmOp::Resume => VmStatus::Running,
            VmOp::Migrate => VmStatus::Migrating,
            VmOp::Commit => VmStatus::Committing,
            VmOp::Failover => VmStatus::Created,
        }
    }

    pub fn allows(self, status: VmStatus) -> bool {
        self.allowed_from().contains(&status)
    }

    /// Reject a VM in a status this operation can't start from, with a 422
    /// saying why.
    pub fn check(self, status: VmStatus) -> Result<(), Error> {
        if self.allows(status) {
            return Ok(());
        }
        let reason = match (self, status) {
            (_, VmStatus::Pending) => {
                "VM is pending job completion; wait for the job to finish".to_string()
            }
            (_, VmStatus::Migrating) => "VM is being migrated; wait for migration to finish".into(),
            (_, VmStatus::Committing) => "VM is being committed; wait for commit to finish".into(),
            (VmOp::Start, VmStatus::Paused) => {
                "VM is paused; use POST /vms/{vm_id}/resume instead".into()
            }
            (VmOp::Start, VmStatus::Suspended) => {
                "VM is suspended; use POST /vms/{vm_id}/resume instead".into()
            }
            (VmOp::Suspend, _) => {
                format!("VM must be running to suspend (current status: {status})")
            }
            (VmOp::Checkpoint, _) => {
                format!("VM must be running to checkpoint (current status: {status})")
            }
            (VmOp::Start, _) => "VM is already running".into(),
            (VmOp::Restore, _) => "VM must be stopped before restoring".into(),
            (VmOp::Migrate, _) => {
                format!("VM must be running or paused to migrate (current status: {status})")
            }
            (VmOp::Commit, _) => "VM must be stopped (Created or Shutdown) to commit".into(),
            (op, _) => format!("{op:?} is not allowed for a VM in status {status}"),
        };
        Err(Error::UnprocessableEntity(reason))
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedNewVm {
    pub name: String,
    pub tags: Vec<String>,
    pub hypervisor: Hypervisor,
    pub architecture: Option<String>,
    pub boot_vcpus: i32,
    pub max_vcpus: i32,
    pub cpu_topology: Option<CpuTopology>,
    pub kvm_hyperv: Option<bool>,
    pub memory_size: i64,
    pub memory_hotplug_size: Option<i64>,
    pub memory_mergeable: Option<bool>,
    pub memory_shared: Option<bool>,
    pub memory_hugepages: Option<bool>,
    pub memory_hugepage_size: Option<i64>,
    pub memory_prefault: Option<bool>,
    pub memory_thp: Option<bool>,
    pub boot_source_id: Option<Uuid>,
    pub root_disk_object_id: Option<Uuid>,
    pub boot_mode: Option<BootMode>,
    pub description: Option<String>,
    pub image_ref: Option<String>,
    pub cloud_init_user_data: Option<String>,
    pub cloud_init_meta_data: Option<String>,
    pub cloud_init_network_config: Option<String>,
    pub network_id: Option<Uuid>,
    pub networks: Option<Vec<NewVmNetwork>>,
    pub security_group_ids: Option<Vec<Uuid>>,
    pub secrets: Vec<NewVmSecret>,
    pub accelerator_config: Option<serde_json::Value>,
    pub numa_config: Option<serde_json::Value>,
    pub persistent_upper_pool_id: Option<Uuid>,
    pub placement_policy: Option<PlacementPolicy>,
    /// Hosts the VM can't go on: a pool's seed is kept off those of the
    /// pool's other seeds. No request sets it.
    pub excluded_host_ids: Vec<Uuid>,
    pub config: serde_json::Value,
}

fn merge_config(
    template_config: serde_json::Value,
    request_config: serde_json::Value,
) -> serde_json::Value {
    match (template_config, request_config) {
        (serde_json::Value::Object(mut template), serde_json::Value::Object(request)) => {
            template.extend(request);
            serde_json::Value::Object(template)
        }
        (serde_json::Value::Null, serde_json::Value::Null) => default_vm_config(),
        (_, serde_json::Value::Null) => default_vm_config(),
        (serde_json::Value::Null, request) => request,
        (_, request) => request,
    }
}

pub async fn resolve_create_request(pool: &PgPool, request: NewVm) -> Result<ResolvedNewVm, Error> {
    let NewVm {
        name,
        tags,
        vm_template_id,
        instance_type_id,
        hypervisor,
        architecture,
        boot_vcpus,
        max_vcpus,
        cpu_topology,
        kvm_hyperv,
        memory_size,
        memory_hotplug_size,
        memory_mergeable,
        memory_shared,
        memory_hugepages,
        memory_hugepage_size,
        memory_prefault,
        memory_thp,
        boot_source_id,
        root_disk_object_id,
        boot_mode,
        description,
        image_ref,
        cloud_init_user_data,
        cloud_init_meta_data,
        cloud_init_network_config,
        network_id,
        networks,
        security_group_ids,
        secrets,
        accelerator_config,
        numa_config,
        persistent_upper_pool_id,
        image_upper_size_bytes,
        image_transport,
        placement_policy,
        guest_agent,
        ha_enabled,
        disk_rate_limiter,
        config,
    } = request;

    let vm_template = match vm_template_id {
        Some(id) => Some(vm_templates::get(pool, id).await?),
        None => None,
    };
    let instance_type = match instance_type_id {
        Some(id) => Some(instance_types::get(pool, id).await?),
        None => None,
    };

    let architecture = architecture
        .or(instance_type
            .as_ref()
            .and_then(|it| it.architecture.clone()))
        .and_then(|arch| common::architecture::normalize_architecture(&arch));

    let boot_vcpus = boot_vcpus
        .or(instance_type.as_ref().map(|it| it.boot_vcpus))
        .or(vm_template.as_ref().and_then(|template| template.boot_vcpus))
        .ok_or_else(|| {
            Error::UnprocessableEntity(
                "boot_vcpus is required unless provided by the selected instance type or VM template"
                    .into(),
            )
        })?;

    let direct_max_vcpus = max_vcpus;
    let mut max_vcpus = direct_max_vcpus
        .or(instance_type.as_ref().map(|it| it.max_vcpus))
        .or(vm_template.as_ref().and_then(|template| template.max_vcpus))
        .unwrap_or(boot_vcpus);
    if let Some(direct_max_vcpus) = direct_max_vcpus {
        if direct_max_vcpus < boot_vcpus {
            return Err(Error::UnprocessableEntity(
                "max_vcpus must be greater than or equal to boot_vcpus".into(),
            ));
        }
    } else if max_vcpus < boot_vcpus {
        max_vcpus = boot_vcpus;
    }

    let hypervisor = hypervisor
        .or(vm_template
            .as_ref()
            .and_then(|template| template.hypervisor.clone()))
        .unwrap_or(Hypervisor::CloudHv);

    let memory_size = memory_size
        .or(instance_type.as_ref().map(|it| it.memory_size))
        .or(vm_template.as_ref().and_then(|template| template.memory_size))
        .ok_or_else(|| {
            Error::UnprocessableEntity(
                "memory_size is required unless provided by the selected instance type or VM template"
                    .into(),
            )
        })?;

    let placement_policy = placement_policy
        .map(|policy| -> Result<PlacementPolicy, Error> {
            validate_placement_policy(&policy)?;
            Ok(policy)
        })
        .transpose()?;
    let mut config = config;
    if let Some(enabled) = guest_agent {
        set_guest_agent_config(&mut config, enabled);
    }
    if let Some(enabled) = ha_enabled {
        set_ha_enabled_config(&mut config, enabled);
    }
    if let Some(limiter) = disk_rate_limiter {
        limiter.validate()?;
        if hypervisor == Hypervisor::Firecracker {
            return Err(Error::UnprocessableEntity(
                "disk_rate_limiter isn't supported for firecracker VMs, which can't share a \
                 limit between disks; set rate_limiter on each disk instead"
                    .into(),
            ));
        }
        if !config.is_object() {
            config = default_vm_config();
        }
        config[DISK_RATE_LIMITER_CONFIG_KEY] = serde_json::json!(limiter);
    }

    let image_ref = image_ref.or_else(|| {
        vm_template
            .as_ref()
            .and_then(|template| template.image_ref.clone())
    });
    let boot_mode = boot_mode.or_else(|| {
        vm_template
            .as_ref()
            .and_then(|template| template.boot_mode.clone())
    });
    check_image_boot_mode(image_ref.as_deref(), boot_mode.as_ref())?;

    if let Some(size) = image_upper_size_bytes {
        if image_ref.is_none() {
            return Err(Error::UnprocessableEntity(
                "image_upper_size_bytes needs an image_ref".into(),
            ));
        }
        if size < MIN_EROFS_UPPER_SIZE_BYTES {
            return Err(Error::UnprocessableEntity(format!(
                "image_upper_size_bytes must be at least {MIN_EROFS_UPPER_SIZE_BYTES} bytes (16 MiB)"
            )));
        }
        set_image_upper_size_bytes(&mut config, Some(size));
    }
    if let Some(transport) = image_transport {
        if image_ref.is_none() {
            return Err(Error::UnprocessableEntity(
                "image_transport needs an image_ref".into(),
            ));
        }
        set_image_transport(&mut config, Some(transport));
    }
    let secrets = match (secrets, vm_template_id) {
        (Some(secrets), _) => vm_secrets::validate(secrets)?,
        (None, Some(template)) => vm_templates::secrets(pool, template).await?,
        (None, None) => Vec::new(),
    };
    if !secrets.is_empty() && image_ref.is_none() {
        return Err(Error::UnprocessableEntity(
            "secrets need an image_ref: qarax's init in the guest sets them up".into(),
        ));
    }

    let vm = ResolvedNewVm {
        name,
        tags: tags.unwrap_or_default(),
        hypervisor,
        architecture,
        boot_vcpus,
        max_vcpus,
        cpu_topology: cpu_topology
            .or_else(|| instance_type.as_ref().and_then(|it| it.cpu_topology))
            .or_else(|| {
                vm_template
                    .as_ref()
                    .and_then(|template| template.cpu_topology)
            }),
        kvm_hyperv: kvm_hyperv
            .or_else(|| instance_type.as_ref().and_then(|it| it.kvm_hyperv))
            .or_else(|| {
                vm_template
                    .as_ref()
                    .and_then(|template| template.kvm_hyperv)
            }),
        memory_size,
        memory_hotplug_size: memory_hotplug_size
            .or_else(|| instance_type.as_ref().and_then(|it| it.memory_hotplug_size))
            .or_else(|| {
                vm_template
                    .as_ref()
                    .and_then(|template| template.memory_hotplug_size)
            }),
        memory_mergeable: memory_mergeable
            .or_else(|| instance_type.as_ref().and_then(|it| it.memory_mergeable))
            .or_else(|| {
                vm_template
                    .as_ref()
                    .and_then(|template| template.memory_mergeable)
            }),
        memory_shared: memory_shared
            .or_else(|| instance_type.as_ref().and_then(|it| it.memory_shared))
            .or_else(|| {
                vm_template
                    .as_ref()
                    .and_then(|template| template.memory_shared)
            }),
        memory_hugepages: memory_hugepages
            .or_else(|| instance_type.as_ref().and_then(|it| it.memory_hugepages))
            .or_else(|| {
                vm_template
                    .as_ref()
                    .and_then(|template| template.memory_hugepages)
            }),
        memory_hugepage_size: memory_hugepage_size
            .or_else(|| {
                instance_type
                    .as_ref()
                    .and_then(|it| it.memory_hugepage_size)
            })
            .or_else(|| {
                vm_template
                    .as_ref()
                    .and_then(|template| template.memory_hugepage_size)
            }),
        memory_prefault: memory_prefault
            .or_else(|| instance_type.as_ref().and_then(|it| it.memory_prefault))
            .or_else(|| {
                vm_template
                    .as_ref()
                    .and_then(|template| template.memory_prefault)
            }),
        memory_thp: memory_thp
            .or_else(|| instance_type.as_ref().and_then(|it| it.memory_thp))
            .or_else(|| {
                vm_template
                    .as_ref()
                    .and_then(|template| template.memory_thp)
            }),
        boot_source_id: boot_source_id.or_else(|| {
            vm_template
                .as_ref()
                .and_then(|template| template.boot_source_id)
        }),
        root_disk_object_id: root_disk_object_id.or_else(|| {
            vm_template
                .as_ref()
                .and_then(|template| template.root_disk_object_id)
        }),
        boot_mode,
        description: description.or_else(|| {
            vm_template
                .as_ref()
                .and_then(|template| template.description.clone())
        }),
        image_ref,
        cloud_init_user_data: cloud_init_user_data.or_else(|| {
            vm_template
                .as_ref()
                .and_then(|template| template.cloud_init_user_data.clone())
        }),
        cloud_init_meta_data: cloud_init_meta_data.or_else(|| {
            vm_template
                .as_ref()
                .and_then(|template| template.cloud_init_meta_data.clone())
        }),
        cloud_init_network_config: cloud_init_network_config.or_else(|| {
            vm_template
                .as_ref()
                .and_then(|template| template.cloud_init_network_config.clone())
        }),
        network_id: network_id.or_else(|| {
            vm_template
                .as_ref()
                .and_then(|template| template.network_id)
        }),
        networks: networks.or_else(|| {
            vm_template
                .as_ref()
                .and_then(|template| template.networks.clone())
        }),
        security_group_ids,
        secrets,
        accelerator_config: accelerator_config.or_else(|| {
            instance_type.as_ref().and_then(|it| {
                let v = &it.accelerator_config;
                if v.is_null() || v.as_object().map(|o| o.is_empty()).unwrap_or(true) {
                    None
                } else {
                    Some(v.clone())
                }
            })
        }),
        numa_config: numa_config.or_else(|| {
            instance_type
                .as_ref()
                .and_then(|it| it.numa_config.clone())
                .filter(|v| !v.is_null())
        }),
        persistent_upper_pool_id,
        placement_policy,
        excluded_host_ids: vec![],
        // NOTE: numa_config is intentionally not merged into `config` here;
        // the handler merges it in create_vm_internal before persisting.
        config: merge_config(
            vm_template
                .as_ref()
                .map(|template| template.config.clone())
                .unwrap_or_else(default_vm_config),
            config,
        ),
    };
    check_tuning(&vm)?;
    Ok(vm)
}

/// A VM's CPU and memory tuning is something its hypervisor can boot.
fn check_tuning(vm: &ResolvedNewVm) -> Result<(), Error> {
    if let Some(topology) = vm.cpu_topology
        && i64::from(topology.vcpus()) != i64::from(vm.max_vcpus)
    {
        return Err(Error::UnprocessableEntity(format!(
            "cpu_topology describes {} vCPUs, and the VM's max_vcpus is {}",
            topology.vcpus(),
            vm.max_vcpus
        )));
    }
    if let Some(size) = vm.memory_hugepage_size {
        if vm.memory_hugepages != Some(true) {
            return Err(Error::UnprocessableEntity(
                "memory_hugepage_size needs memory_hugepages".into(),
            ));
        }
        if size <= 0 || size & (size - 1) != 0 {
            return Err(Error::UnprocessableEntity(
                "memory_hugepage_size must be a power of two".into(),
            ));
        }
    }
    if vm.hypervisor == Hypervisor::Firecracker {
        let set = [
            ("cpu_topology", vm.cpu_topology.is_some()),
            ("kvm_hyperv", vm.kvm_hyperv == Some(true)),
            ("memory_mergeable", vm.memory_mergeable == Some(true)),
            ("memory_hugepage_size", vm.memory_hugepage_size.is_some()),
            ("memory_prefault", vm.memory_prefault == Some(true)),
            ("memory_thp", vm.memory_thp == Some(false)),
        ];
        if let Some((field, _)) = set.into_iter().find(|(_, set)| *set) {
            return Err(Error::UnprocessableEntity(format!(
                "{field} isn't supported for firecracker VMs"
            )));
        }
    }
    Ok(())
}

/// Refuse an image for a VM that boots firmware: the image's EROFS root is
/// mounted by an initramfs the VM's kernel boots.
pub(crate) fn check_image_boot_mode(
    image_ref: Option<&str>,
    boot_mode: Option<&BootMode>,
) -> Result<(), Error> {
    if image_ref.is_some() && boot_mode == Some(&BootMode::Firmware) {
        return Err(Error::UnprocessableEntity(
            "an image_ref is booted with the VM's kernel: it needs boot_mode kernel".into(),
        ));
    }
    Ok(())
}

/// Ordered by name.
pub async fn list(
    pool: &PgPool,
    name_filter: Option<&str>,
    tags_filter: &[String],
    page: &PageRequest,
) -> Result<Vec<Vm>, sqlx::Error> {
    let vms: Vec<VmRow> = sqlx::query_as!(
        VmRow,
        r#"
SELECT id,
        name,
        tags as "tags!",
        status as "status: _",
        host_id as "host_id?",
        hypervisor as "hypervisor: _",
        boot_source_id as "boot_source_id?",
        boot_mode as "boot_mode: _",
        description as "description?",
        forked_from as "forked_from?",
        forked_at_step as "forked_at_step?",
        boot_vcpus,
        max_vcpus,
        cpu_topology as "cpu_topology: _",
        kvm_hyperv as "kvm_hyperv!",
        memory_size,
        memory_hotplug_size as "memory_hotplug_size?",
        memory_mergeable as "memory_mergeable!",
        memory_shared as "memory_shared!",
        memory_hugepages as "memory_hugepages!",
        memory_hugepage_size as "memory_hugepage_size?",
        memory_prefault as "memory_prefault!",
        memory_thp as "memory_thp!",
        idle_timeout_secs as "idle_timeout_secs?",
        last_activity_at,
        open_ports,
        image_ref as "image_ref?",
        image_resolved_ref as "image_resolved_ref?",
        cloud_init_user_data as "cloud_init_user_data?",
        cloud_init_meta_data as "cloud_init_meta_data?",
        cloud_init_network_config as "cloud_init_network_config?",
        config as "config: _"
FROM vms
WHERE ($1::text IS NULL OR name = $1)
  AND (cardinality($2::text[]) = 0 OR tags @> $2)
  AND ($3::text IS NULL OR (name, id) > ($3, $4::uuid))
ORDER BY name, id
LIMIT $5
        "#,
        name_filter,
        tags_filter,
        page.after_key(),
        page.after_id(),
        page.fetch_limit()
    )
    .fetch_all(pool)
    .await?;

    let vms: Vec<Vm> = vms.into_iter().map(|vm: VmRow| vm.into()).collect();
    Ok(vms)
}

pub async fn list_by_host(pool: &PgPool, host_id: Uuid) -> Result<Vec<Vm>, sqlx::Error> {
    let vms: Vec<VmRow> = sqlx::query_as!(
        VmRow,
        r#"
SELECT id,
        name,
        tags as "tags!",
        status as "status: _",
        host_id as "host_id?",
        hypervisor as "hypervisor: _",
        boot_source_id as "boot_source_id?",
        boot_mode as "boot_mode: _",
        description as "description?",
        forked_from as "forked_from?",
        forked_at_step as "forked_at_step?",
        boot_vcpus,
        max_vcpus,
        cpu_topology as "cpu_topology: _",
        kvm_hyperv as "kvm_hyperv!",
        memory_size,
        memory_hotplug_size as "memory_hotplug_size?",
        memory_mergeable as "memory_mergeable!",
        memory_shared as "memory_shared!",
        memory_hugepages as "memory_hugepages!",
        memory_hugepage_size as "memory_hugepage_size?",
        memory_prefault as "memory_prefault!",
        memory_thp as "memory_thp!",
        idle_timeout_secs as "idle_timeout_secs?",
        last_activity_at,
        open_ports,
        image_ref as "image_ref?",
        image_resolved_ref as "image_resolved_ref?",
        cloud_init_user_data as "cloud_init_user_data?",
        cloud_init_meta_data as "cloud_init_meta_data?",
        cloud_init_network_config as "cloud_init_network_config?",
        config as "config: _"
FROM vms
WHERE host_id = $1
ORDER BY name
        "#,
        host_id
    )
    .fetch_all(pool)
    .await?;

    Ok(vms.into_iter().map(Into::into).collect())
}

pub async fn get<'e>(executor: impl sqlx::PgExecutor<'e>, vm_id: Uuid) -> Result<Vm, sqlx::Error> {
    let vm: VmRow = sqlx::query_as!(
        VmRow,
        r#"
SELECT id,
        name,
        tags as "tags!",
        status as "status: _",
        host_id as "host_id?",
        hypervisor as "hypervisor: _",
        boot_source_id as "boot_source_id?",
        boot_mode as "boot_mode: _",
        description as "description?",
        forked_from as "forked_from?",
        forked_at_step as "forked_at_step?",
        boot_vcpus,
        max_vcpus,
        cpu_topology as "cpu_topology: _",
        kvm_hyperv as "kvm_hyperv!",
        memory_size,
        memory_hotplug_size as "memory_hotplug_size?",
        memory_mergeable as "memory_mergeable!",
        memory_shared as "memory_shared!",
        memory_hugepages as "memory_hugepages!",
        memory_hugepage_size as "memory_hugepage_size?",
        memory_prefault as "memory_prefault!",
        memory_thp as "memory_thp!",
        idle_timeout_secs as "idle_timeout_secs?",
        last_activity_at,
        open_ports,
        image_ref as "image_ref?",
        image_resolved_ref as "image_resolved_ref?",
        cloud_init_user_data as "cloud_init_user_data?",
        cloud_init_meta_data as "cloud_init_meta_data?",
        cloud_init_network_config as "cloud_init_network_config?",
        config as "config: _"
FROM vms
WHERE id = $1
        "#,
        vm_id
    )
    .fetch_one(executor)
    .await?;

    Ok(vm.into())
}

/// A VM that a request to the ingress is for.
pub struct CalledVm {
    pub id: Uuid,
    pub open_ports: Vec<i32>,
}

/// The VM that `vm` is the ID of or, if it isn't an ID, the name of.
pub async fn called(pool: &PgPool, vm: &str) -> Result<Option<CalledVm>, sqlx::Error> {
    sqlx::query_as!(
        CalledVm,
        "SELECT id, open_ports FROM vms WHERE id = $1 OR ($1 IS NULL AND name = $2)",
        vm.parse::<Uuid>().ok(),
        vm
    )
    .fetch_optional(pool)
    .await
}

/// Have the ingress take requests to `port` of a VM without an API token.
/// Returns the VM's name.
pub async fn open_port(
    pool: &PgPool,
    vm_id: Uuid,
    port: NonZeroU16,
) -> Result<String, sqlx::Error> {
    sqlx::query_scalar!(
        r#"
UPDATE vms
SET open_ports = ARRAY(SELECT DISTINCT unnest(open_ports || $2::INT) ORDER BY 1)
WHERE id = $1
RETURNING name
        "#,
        vm_id,
        i32::from(port.get())
    )
    .fetch_one(pool)
    .await
}

/// Undo [`open_port`]. Returns the VM's name.
pub async fn close_port(
    pool: &PgPool,
    vm_id: Uuid,
    port: NonZeroU16,
) -> Result<String, sqlx::Error> {
    sqlx::query_scalar!(
        "UPDATE vms SET open_ports = array_remove(open_ports, $2) WHERE id = $1 RETURNING name",
        vm_id,
        i32::from(port.get())
    )
    .fetch_one(pool)
    .await
}

/// Creates a VM row inside the given transaction. Used by the handler to roll back on node failure.
pub async fn create_tx(
    tx: &mut Transaction<'_, Postgres>,
    vm: &ResolvedNewVm,
    host_id: Option<Uuid>,
) -> Result<Uuid, sqlx::Error> {
    create_tx_with_status(tx, vm, host_id, VmStatus::Created).await
}

/// Set a VM's idle timeout, which counts from now, or take it away.
pub async fn set_idle_timeout<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    vm_id: Uuid,
    idle_timeout_secs: Option<i32>,
) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "UPDATE vms SET idle_timeout_secs = $2, last_activity_at = NOW() WHERE id = $1",
        vm_id,
        idle_timeout_secs
    )
    .execute(executor)
    .await?;
    Ok(())
}

/// The running VMs nothing has called the guest of for longer than their
/// idle timeout.
pub async fn list_idle(pool: &PgPool) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar!(
        r#"
SELECT id
FROM vms
WHERE status = 'RUNNING'
  AND last_activity_at + make_interval(secs => idle_timeout_secs) < NOW()
        "#
    )
    .fetch_all(pool)
    .await
}

/// Count now as the VM's last activity.
///
/// Doesn't wait for the touch to reach the disk, nor hold the VM's row until it
/// does (`synchronous_commit`, for this statement's transaction): others see it
/// at once, and a database that crashes within a second of it loses a second of
/// idle time.
pub async fn touch_activity(pool: &PgPool, vm_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query!(
        r#"
UPDATE vms SET last_activity_at = NOW()
WHERE id = $1 AND set_config('synchronous_commit', 'off', TRUE) = 'off'
        "#,
        vm_id
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// A running VM, as a call to its guest needs it.
pub struct RunningVm {
    pub id: Uuid,
    pub guest_agent: bool,
    pub idle_timeout_secs: Option<i32>,
    /// Where its host's node answers.
    pub node_address: String,
    pub node_port: i32,
}

/// Count now as the VM's last activity, as [`touch_activity`] does, if it is
/// running on a host, and return it. This and the idle reaper's [`claim_idle`]
/// take turns on the VM's row: a touch after the claim finds the VM no longer
/// running, and a claim after the touch finds it no longer idle.
pub async fn touch_running(pool: &PgPool, vm_id: Uuid) -> Result<Option<RunningVm>, sqlx::Error> {
    sqlx::query_as!(
        RunningVm,
        r#"
UPDATE vms SET last_activity_at = NOW()
FROM hosts
WHERE vms.id = $1 AND vms.status = 'RUNNING' AND hosts.id = vms.host_id
  AND set_config('synchronous_commit', 'off', TRUE) = 'off'
RETURNING vms.id, vms.config @> '{"guest_agent": true}' AS "guest_agent!", vms.idle_timeout_secs,
          hosts.address AS node_address, hosts.port AS node_port
        "#,
        vm_id
    )
    .fetch_optional(pool)
    .await
}

/// Move VM `vm_id` from `RUNNING` to `PENDING`, for the idle reaper to
/// suspend it, if it is still idle past its timeout, and say whether it did:
/// a call to its guest may have touched it ([`touch_running`]) since the
/// reaper listed it.
pub async fn claim_idle(pool: &PgPool, vm_id: Uuid) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let idle = sqlx::query_scalar!(
        r#"
SELECT id
FROM vms
WHERE id = $1
  AND status = 'RUNNING'
  AND last_activity_at + make_interval(secs => idle_timeout_secs) < NOW()
FOR UPDATE
        "#,
        vm_id
    )
    .fetch_optional(tx.as_mut())
    .await?;
    if idle.is_none() {
        return Ok(false);
    }
    let previous = transition_tx(&mut tx, vm_id, &[VmStatus::Running], VmStatus::Pending).await?;
    tx.commit().await?;
    if let Some(previous) = previous {
        announce_transition(pool, vm_id, previous, VmStatus::Pending).await;
    }
    Ok(previous.is_some())
}

/// Creates a VM row with a specific initial status inside the given transaction.
pub async fn create_tx_with_status(
    tx: &mut Transaction<'_, Postgres>,
    vm: &ResolvedNewVm,
    host_id: Option<Uuid>,
    status: VmStatus,
) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::new_v4();

    sqlx::query!(
        r#"
INSERT INTO vms (
    id, name, tags, status, host_id, hypervisor,
    boot_vcpus, max_vcpus, cpu_topology, kvm_hyperv,
    memory_size, memory_hotplug_size, memory_mergeable, memory_shared,
    memory_hugepages, memory_hugepage_size, memory_prefault, memory_thp,
    boot_source_id, boot_mode, description, image_ref,
    cloud_init_user_data, cloud_init_meta_data, cloud_init_network_config,
    config
)
VALUES (
    $1, $2, $3, $4, $5, $6,
    $7, $8, $9, $10,
    $11, $12, $13, $14,
    $15, $16, $17, $18,
    $19, $20, $21, $22,
    $23, $24, $25,
    $26
)
        "#,
        id,
        &vm.name,
        &vm.tags,
        status as VmStatus,
        host_id,
        vm.hypervisor.clone() as Hypervisor,
        vm.boot_vcpus,
        vm.max_vcpus,
        vm.cpu_topology.map(Json) as Option<Json<CpuTopology>>,
        vm.kvm_hyperv.unwrap_or(false),
        vm.memory_size,
        vm.memory_hotplug_size,
        vm.memory_mergeable.unwrap_or(false),
        vm.memory_shared.unwrap_or(false),
        vm.memory_hugepages.unwrap_or(false),
        vm.memory_hugepage_size,
        vm.memory_prefault.unwrap_or(false),
        // Cloud Hypervisor's default.
        vm.memory_thp.unwrap_or(true),
        vm.boot_source_id,
        vm.boot_mode.clone().unwrap_or(BootMode::Kernel) as BootMode,
        vm.description.as_deref(),
        vm.image_ref.as_deref(),
        vm.cloud_init_user_data.as_deref(),
        vm.cloud_init_meta_data.as_deref(),
        vm.cloud_init_network_config.as_deref(),
        &vm.config
    )
    .execute(tx.as_mut())
    .await?;

    Ok(id)
}

/// A row for a VM forked from `source_id`: the source's host,
/// configuration and idle timeout, its image included, under a new name,
/// `PENDING` until its node has started it. Its `forked_from` is
/// `source_id`.
/// `at_step`: the last step of the source's journal the fork continues from,
/// which its own steps go on from.
/// `memory_copy_on_write`: the fork's memory maps its source's memory image
/// (see [`transition_tx`]).
pub async fn create_fork_tx(
    tx: &mut Transaction<'_, Postgres>,
    source_id: Uuid,
    name: &str,
    at_step: i64,
    memory_copy_on_write: bool,
) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::new_v4();
    let inserted = sqlx::query!(
        r#"
INSERT INTO vms (
    id, name, tags, status, host_id, hypervisor,
    boot_vcpus, max_vcpus, cpu_topology, kvm_hyperv,
    memory_size, memory_hotplug_size, memory_mergeable, memory_shared,
    memory_hugepages, memory_hugepage_size, memory_prefault, memory_thp,
    idle_timeout_secs, memory_copy_on_write,
    boot_source_id, boot_mode, description, forked_from, forked_at_step, journal_step,
    image_ref, image_resolved_ref,
    cloud_init_user_data, cloud_init_meta_data, cloud_init_network_config,
    config
)
SELECT
    $1, $2, tags, 'PENDING', host_id, hypervisor,
    boot_vcpus, max_vcpus, cpu_topology, kvm_hyperv,
    memory_size, memory_hotplug_size, memory_mergeable, memory_shared,
    memory_hugepages, memory_hugepage_size, memory_prefault, memory_thp,
    idle_timeout_secs, $4,
    boot_source_id, boot_mode, description, id, $5, $5,
    image_ref, image_resolved_ref,
    cloud_init_user_data, cloud_init_meta_data, cloud_init_network_config,
    config
FROM vms
WHERE id = $3
        "#,
        id,
        name,
        source_id,
        memory_copy_on_write,
        at_step
    )
    .execute(tx.as_mut())
    .await?
    .rows_affected();
    if inserted == 0 {
        return Err(sqlx::Error::RowNotFound);
    }
    Ok(id)
}

/// What the VM monitor reads of a VM: reading whole VMs would move every
/// VM's config and cloud-init data on each tick.
pub struct ActiveVm {
    pub id: Uuid,
    pub status: VmStatus,
    pub host_id: Uuid,
}

/// VMs the VM monitor reconciles against their node: not those held by a job
/// (`Pending`, `Migrating`, `Committing`), which are left to that job, nor
/// those of which their node has nothing running.
pub async fn list_active(pool: &PgPool) -> Result<Vec<ActiveVm>, sqlx::Error> {
    sqlx::query_as!(
        ActiveVm,
        r#"
SELECT id, status AS "status: _", host_id AS "host_id!"
FROM vms
WHERE status IN ('CREATED', 'RUNNING', 'PAUSED')
  AND host_id IS NOT NULL
        "#
    )
    .fetch_all(pool)
    .await
}

/// Move `vm` to `to`, which its host's node said of it, and return whether it
/// did. Not if the VM's status changed since `vm` was read, which is newer, or
/// its host, whose node then knows better.
pub async fn record_reported(
    pool: &PgPool,
    vm: &ActiveVm,
    to: VmStatus,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let still_there = sqlx::query_scalar!(
        "SELECT id FROM vms WHERE id = $1 AND host_id = $2 FOR UPDATE",
        vm.id,
        vm.host_id
    )
    .fetch_optional(tx.as_mut())
    .await?;
    if still_there.is_none() {
        return Ok(false);
    }
    let previous = transition_tx(&mut tx, vm.id, &[vm.status], to).await?;
    tx.commit().await?;
    if let Some(previous) = previous {
        announce_transition(pool, vm.id, previous, to).await;
    }
    Ok(previous.is_some())
}

/// The VMs that `host_id` interrupted and that are to start again there, but
/// for those that failed to within the last `retry_after_secs`. A template
/// pool's VMs aren't: the pool replaces them.
pub async fn list_to_restart(
    pool: &PgPool,
    host_id: Uuid,
    retry_after_secs: f64,
) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar!(
        r#"
SELECT id
FROM vms
WHERE host_id = $1
  AND status = 'INTERRUPTED'
  AND NOT EXISTS (SELECT 1 FROM template_pool_members m WHERE m.vm_id = vms.id)
  AND NOT EXISTS (
      SELECT 1
      FROM jobs
      WHERE jobs.resource_id = vms.id
        AND jobs.job_type = 'VM_START'
        AND jobs.status = 'FAILED'
        AND jobs.completed_at > NOW() - make_interval(secs => $2)
  )
ORDER BY name
        "#,
        host_id,
        retry_after_secs
    )
    .fetch_all(pool)
    .await
}

/// Start `op` on a VM: move it to `op.target()` if its current status is one
/// `op` may start from, and return the status it left. A VM in any other
/// status gets `op`'s 422, also when another writer changed it after the
/// caller's own read.
pub async fn apply(pool: &PgPool, vm_id: Uuid, op: VmOp) -> Result<VmStatus, Error> {
    if let Some(previous) = transition(pool, vm_id, op.allowed_from(), op.target()).await? {
        return Ok(previous);
    }
    let current = get(pool, vm_id).await?.status;
    op.check(current)?;
    // The status left `op`'s set and came back between the update and the read.
    Err(Error::Conflict(format!(
        "VM status changed while starting {op:?}; retry"
    )))
}

/// Move a VM to `to` if its status is one of `from`, and return the status it
/// left, or `None` (nothing written) when it is in none of them. Every VM
/// status write goes through here, so a writer acting on an earlier read, or a
/// job finishing after someone else took the VM over, can't overwrite a newer
/// status.
pub async fn transition(
    pool: &PgPool,
    vm_id: Uuid,
    from: &[VmStatus],
    to: VmStatus,
) -> Result<Option<VmStatus>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let previous = transition_tx(&mut tx, vm_id, from, to).await?;
    tx.commit().await?;
    if let Some(previous) = previous {
        announce_transition(pool, vm_id, previous, to).await;
    }
    Ok(previous)
}

/// [`transition`] inside the caller's transaction. It doesn't announce the
/// change: call [`announce_transition`] after the transaction commits.
///
/// A VM whose memory is copy-on-write (a fork's) stops being so when it moves
/// on to a hypervisor process of its own: when it is started or restored
/// (`PENDING`), migrated (`MIGRATING`) or failed over (`CREATED`). A fork
/// is created `PENDING`, without a transition. The memory its node last
/// measured it to hold was of the process before, and goes too.
pub async fn transition_tx(
    tx: &mut Transaction<'_, Postgres>,
    vm_id: Uuid,
    from: &[VmStatus],
    to: VmStatus,
) -> Result<Option<VmStatus>, sqlx::Error> {
    sqlx::query_scalar!(
        r#"
WITH previous AS (
    SELECT id, status FROM vms WHERE id = $1 AND status = ANY($2) FOR UPDATE
)
UPDATE vms
SET status = $3,
    memory_copy_on_write = memory_copy_on_write
        AND $3::vm_status NOT IN ('PENDING', 'MIGRATING', 'CREATED'),
    memory_private_bytes = CASE
        WHEN $3::vm_status IN ('PENDING', 'MIGRATING', 'CREATED') THEN NULL
        ELSE memory_private_bytes
    END
FROM previous
WHERE vms.id = previous.id
RETURNING previous.status AS "status: VmStatus"
        "#,
        vm_id,
        from as &[VmStatus],
        to as VmStatus
    )
    .fetch_optional(tx.as_mut())
    .await
}

/// Record the memory the VMs on `host_id` hold of their own, as its node
/// measured it (`(vm id, bytes)`). A VM that has left the host since keeps
/// what it had.
///
/// Only for VMs charged by use (`vm_charged_by_use`), the ones charged by it:
/// the node reports every VM on every probe, and writing each would rewrite
/// the row of every VM there is twice a minute.
pub async fn record_private_memory(
    pool: &PgPool,
    host_id: Uuid,
    usage: &[(Uuid, i64)],
) -> Result<(), sqlx::Error> {
    let (ids, bytes): (Vec<Uuid>, Vec<i64>) = usage.iter().copied().unzip();
    sqlx::query!(
        r#"
UPDATE vms SET memory_private_bytes = usage.bytes
FROM UNNEST($2::uuid[], $3::bigint[]) AS usage(id, bytes)
WHERE vms.id = usage.id AND vms.host_id = $1
  AND vm_charged_by_use(vms)
  AND vms.memory_private_bytes IS DISTINCT FROM usage.bytes
        "#,
        host_id,
        &ids,
        &bytes
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Whether the VM is charged by use (`hosts::Charge::ByUse`): a fork that
/// shares its source's memory, or a VM with an idle timeout.
pub async fn charged_by_use(pool: &PgPool, vm_id: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar!(
        r#"SELECT vm_charged_by_use(vms) AS "charged_by_use!" FROM vms WHERE id = $1"#,
        vm_id
    )
    .fetch_one(pool)
    .await
}

/// Emit the SSE event and enqueue lifecycle hooks for a committed status
/// change. Best-effort: a failure here doesn't undo the change.
pub async fn announce_transition(pool: &PgPool, vm_id: Uuid, previous: VmStatus, to: VmStatus) {
    if previous == to {
        return;
    }
    let vm = match get(pool, vm_id).await {
        Ok(vm) => vm,
        Err(e) => {
            tracing::warn!("failed to load VM {vm_id} to announce its status change: {e}");
            return;
        }
    };

    let new_status_str = to.to_string();
    let prev_status_str = previous.to_string();

    super::events::emit(
        vm.id,
        &vm.name,
        &prev_status_str,
        &new_status_str,
        vm.host_id,
        &vm.tags,
    );

    if let Err(e) =
        super::lifecycle_hooks::enqueue_matching(pool, &vm, &prev_status_str, &new_status_str).await
    {
        tracing::warn!("failed to enqueue lifecycle hooks for VM {}: {}", vm.id, e);
    }
}

/// Make the VM one that boots no image (its disks hold what it boots).
pub async fn clear_image_ref<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    vm_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "UPDATE vms SET image_ref = NULL, image_resolved_ref = NULL WHERE id = $1",
        vm_id
    )
    .execute(executor)
    .await?;
    Ok(())
}

/// Record the pinned ref an EROFS VM's import resolved its image to, which
/// the VM boots from then on.
pub async fn set_image_resolved_ref(
    pool: &PgPool,
    vm_id: Uuid,
    image_resolved_ref: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "UPDATE vms SET image_resolved_ref = $1 WHERE id = $2",
        image_resolved_ref,
        vm_id
    )
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn update_config<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    vm_id: Uuid,
    config: &serde_json::Value,
) -> Result<(), sqlx::Error> {
    sqlx::query!("UPDATE vms SET config = $1 WHERE id = $2", config, vm_id)
        .execute(executor)
        .await?;

    Ok(())
}

pub async fn update_host_id<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    vm_id: Uuid,
    host_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query!("UPDATE vms SET host_id = $1 WHERE id = $2", host_id, vm_id)
        .execute(executor)
        .await?;

    Ok(())
}

pub async fn update_name_tx(
    tx: &mut Transaction<'_, Postgres>,
    vm_id: Uuid,
    name: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query!("UPDATE vms SET name = $1 WHERE id = $2", name, vm_id)
        .execute(tx.as_mut())
        .await?;
    Ok(())
}

/// Update boot_vcpus and/or memory_size in a single query.
/// At least one of the two options must be `Some`.
pub async fn update_resize(
    pool: &PgPool,
    vm_id: Uuid,
    boot_vcpus: Option<i32>,
    memory_size: Option<i64>,
) -> Result<(), sqlx::Error> {
    match (boot_vcpus, memory_size) {
        (Some(vcpus), Some(mem)) => {
            sqlx::query!(
                "UPDATE vms SET boot_vcpus = $1, memory_size = $2 WHERE id = $3",
                vcpus,
                mem,
                vm_id
            )
            .execute(pool)
            .await?;
        }
        (Some(vcpus), None) => {
            sqlx::query!("UPDATE vms SET boot_vcpus = $1 WHERE id = $2", vcpus, vm_id)
                .execute(pool)
                .await?;
        }
        (None, Some(mem)) => {
            sqlx::query!("UPDATE vms SET memory_size = $1 WHERE id = $2", mem, vm_id)
                .execute(pool)
                .await?;
        }
        (None, None) => {}
    }
    Ok(())
}

/// Delete a VM, with the storage objects it owns that nothing else uses, and
/// return those: the files of the ones qarax manages are in the cleanup queue
/// (see [`crate::storage_cleanup::process_now`]). An owned object something
/// still refers to outlives the VM, unowned.
pub async fn delete(pool: &PgPool, vm_id: Uuid) -> Result<Vec<Uuid>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let deleted = delete_tx(&mut tx, vm_id).await?;
    tx.commit().await?;
    Ok(deleted)
}

/// [`delete`], once `tx` commits.
pub async fn delete_tx(
    tx: &mut Transaction<'_, Postgres>,
    vm_id: Uuid,
) -> Result<Vec<Uuid>, sqlx::Error> {
    let owned = sqlx::query_scalar!(
        "SELECT id FROM storage_objects WHERE owner_vm_id = $1",
        vm_id
    )
    .fetch_all(tx.as_mut())
    .await?;
    sqlx::query!("DELETE FROM vms WHERE id = $1", vm_id)
        .execute(tx.as_mut())
        .await?;
    sqlx::query_scalar!(
        "DELETE FROM storage_objects WHERE id = ANY($1) AND NOT storage_object_in_use(id) \
         RETURNING id",
        &owned
    )
    .fetch_all(tx.as_mut())
    .await
}

#[cfg(test)]
mod tests {
    use super::{ha_enabled, set_ha_enabled_config};

    #[test]
    fn ha_enabled_defaults_to_false() {
        assert!(!ha_enabled(&serde_json::json!({})));
        assert!(!ha_enabled(&serde_json::Value::Null));
        assert!(ha_enabled(&serde_json::json!({"ha_enabled": true})));
    }

    #[test]
    fn set_ha_enabled_config_replaces_non_object_config() {
        let mut config = serde_json::Value::Null;
        set_ha_enabled_config(&mut config, true);
        assert!(ha_enabled(&config));
        set_ha_enabled_config(&mut config, false);
        assert!(!ha_enabled(&config));
    }
}

#[cfg(test)]
mod db_tests {
    use serde_json::json;

    use super::{
        ActiveVm, VmStatus, claim_idle, create_tx, create_tx_with_status, delete, get,
        list_to_restart, record_reported, set_idle_timeout, touch_running, transition,
        update_host_id,
    };
    use crate::model::{
        hosts::HostStatus,
        jobs::{self, JobType, NewJob},
        storage_objects::{self, NewStorageObject, StorageObjectType},
        storage_pools::{self, NewStoragePool, StoragePoolType},
    };
    use crate::test_support::{TestDatabase, resolved_vm};

    #[tokio::test]
    async fn a_vm_takes_the_storage_objects_it_owns_and_nothing_uses_with_it() {
        let db = TestDatabase::new().await;
        let pool_id = storage_pools::create(
            &db.pool,
            NewStoragePool {
                name: "images".into(),
                pool_type: StoragePoolType::Local,
                config: json!({"path": "/var/lib/qarax/storage"}),
                capacity_bytes: None,
            },
        )
        .await
        .unwrap();
        let mut tx = db.pool.begin().await.unwrap();
        let vm = create_tx(&mut tx, &resolved_vm("vm"), None).await.unwrap();
        tx.commit().await.unwrap();
        let image = |name: &str| NewStorageObject {
            name: name.into(),
            storage_pool_id: Some(pool_id),
            object_type: StorageObjectType::Disk,
            size_bytes: 1,
            config: json!({}),
            parent_id: None,
        };
        let owned = storage_objects::create_owned_by_vm(&db.pool, image("owned"), vm)
            .await
            .unwrap();
        let in_use = storage_objects::create_owned_by_vm(&db.pool, image("in-use"), vm)
            .await
            .unwrap();
        let unowned = storage_objects::create(&db.pool, image("unowned"))
            .await
            .unwrap();
        // A template made from the VM boots its image.
        sqlx::query("INSERT INTO vm_templates (name, root_disk_object_id) VALUES ('t', $1)")
            .bind(in_use)
            .execute(&db.pool)
            .await
            .unwrap();

        assert_eq!(delete(&db.pool, vm).await.unwrap(), [owned]);

        assert!(matches!(
            storage_objects::get(&db.pool, owned).await,
            Err(sqlx::Error::RowNotFound)
        ));
        assert_eq!(
            storage_objects::get(&db.pool, in_use)
                .await
                .unwrap()
                .owner_vm_id,
            None
        );
        assert_eq!(
            storage_objects::get(&db.pool, unowned)
                .await
                .unwrap()
                .owner_vm_id,
            None
        );
    }

    /// A node that no longer has a VM says nothing about it once the VM is on
    /// another host: started there again, it would run twice.
    #[tokio::test]
    async fn what_a_node_says_of_a_vm_that_moved_on_is_not_recorded() {
        let db = TestDatabase::new().await;
        let old = db.add_host("old", HostStatus::Up).await;
        let new = db.add_host("new", HostStatus::Up).await;
        let mut tx = db.pool.begin().await.unwrap();
        let id = create_tx_with_status(&mut tx, &resolved_vm("vm"), Some(old), VmStatus::Running)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let seen_on = |host_id| ActiveVm {
            id,
            status: VmStatus::Running,
            host_id,
        };

        update_host_id(&db.pool, id, new).await.unwrap();
        let recorded = async |host_id| {
            record_reported(&db.pool, &seen_on(host_id), VmStatus::Interrupted)
                .await
                .unwrap()
        };
        assert!(!recorded(old).await);
        assert_eq!(get(&db.pool, id).await.unwrap().status, VmStatus::Running);

        assert!(recorded(new).await);
        let status = get(&db.pool, id).await.unwrap().status;
        assert_eq!(status, VmStatus::Interrupted);
    }

    /// The VMs a host interrupted start again there, but for one that just
    /// failed to, which waits, and a template pool's, which the pool replaces.
    #[tokio::test]
    async fn a_host_restarts_the_vms_it_interrupted() {
        let db = TestDatabase::new().await;
        let host = db.add_host("host", HostStatus::Up).await;
        let other = db.add_host("other", HostStatus::Up).await;
        let add = async |name: &str, host_id, status| {
            let mut tx = db.pool.begin().await.unwrap();
            let id = create_tx_with_status(&mut tx, &resolved_vm(name), Some(host_id), status)
                .await
                .unwrap();
            tx.commit().await.unwrap();
            id
        };
        let fail_start = async |vm_id, ago: &str| {
            let job = jobs::create(
                &db.pool,
                NewJob {
                    job_type: JobType::VmStart,
                    description: None,
                    resource_id: Some(vm_id),
                    resource_type: Some(jobs::resource_types::VM.to_string()),
                },
            )
            .await
            .unwrap();
            jobs::mark_failed(&db.pool, job.id, "no").await.unwrap();
            sqlx::query("UPDATE jobs SET completed_at = NOW() - $1::interval WHERE id = $2")
                .bind(ago)
                .bind(job.id)
                .execute(&db.pool)
                .await
                .unwrap();
        };
        let interrupted = add("a-interrupted", host, VmStatus::Interrupted).await;
        let failed_before = add("b-failed-before", host, VmStatus::Interrupted).await;
        fail_start(failed_before, "3 minutes").await;
        let just_failed = add("just-failed", host, VmStatus::Interrupted).await;
        fail_start(just_failed, "1 minute").await;
        let pooled = add("pooled", host, VmStatus::Interrupted).await;
        sqlx::query(
            "WITH template AS (INSERT INTO vm_templates (name) VALUES ('t') RETURNING id),
                  pool AS (INSERT INTO template_pools (vm_template_id, min_ready)
                           SELECT id, 1 FROM template RETURNING id)
             INSERT INTO template_pool_members (template_pool_id, vm_id, status)
             SELECT id, $1, 'READY' FROM pool",
        )
        .bind(pooled)
        .execute(&db.pool)
        .await
        .unwrap();
        add("stopped", host, VmStatus::Shutdown).await;
        add("elsewhere", other, VmStatus::Interrupted).await;

        assert_eq!(
            list_to_restart(&db.pool, host, 120.0).await.unwrap(),
            [interrupted, failed_before]
        );
    }

    /// The idle reaper claims a VM idle past its timeout once, and not one a
    /// call to its guest touched after the reaper listed it; a touch after
    /// the claim finds the VM no longer running.
    #[tokio::test]
    async fn an_idle_vm_is_claimed_once_and_one_touched_since_is_not() {
        let db = TestDatabase::new().await;
        let host = Some(db.add_host("host", HostStatus::Up).await);
        let mut tx = db.pool.begin().await.unwrap();
        let idle = create_tx(&mut tx, &resolved_vm("idle"), host)
            .await
            .unwrap();
        let used = create_tx(&mut tx, &resolved_vm("used"), host)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        for vm in [idle, used] {
            set_idle_timeout(&db.pool, vm, Some(1)).await.unwrap();
            transition(&db.pool, vm, &[VmStatus::Created], VmStatus::Running)
                .await
                .unwrap();
        }
        sqlx::query("UPDATE vms SET last_activity_at = NOW() - INTERVAL '1 minute'")
            .execute(&db.pool)
            .await
            .unwrap();

        assert!(touch_running(&db.pool, used).await.unwrap().is_some());
        assert!(!claim_idle(&db.pool, used).await.unwrap());
        assert!(claim_idle(&db.pool, idle).await.unwrap());
        assert!(!claim_idle(&db.pool, idle).await.unwrap());
        assert!(touch_running(&db.pool, idle).await.unwrap().is_none());

        assert_eq!(get(&db.pool, idle).await.unwrap().status, VmStatus::Pending);
        assert_eq!(get(&db.pool, used).await.unwrap().status, VmStatus::Running);
    }
}
