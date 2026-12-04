use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Postgres, Transaction, Type, types::Json};
use strum_macros::{Display, EnumString};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    errors::Error,
    model::{instance_types, vm_templates},
    pagination::PageRequest,
};

use crate::model::network_interfaces::{InterfaceType, RateLimiterConfig, VhostMode};
use validator::Validate;

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct CpuTopology {
    pub threads_per_core: Option<i32>,
    pub cores_per_die: Option<i32>,
    pub dies_per_package: Option<i32>,
    pub packages: Option<i32>,
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct PlacementPolicy {
    /// Require placement on hosts from this reservation class.
    pub reservation_class: Option<String>,
    /// Hard host-label filter. Every listed label must exist on the host.
    #[serde(default)]
    pub required_host_labels: BTreeMap<String, String>,
    /// Soft host-label preference. Hosts matching all labels sort ahead of others.
    #[serde(default)]
    pub preferred_host_labels: BTreeMap<String, String>,
    /// Prefer hosts already running active VMs that have all of these tags.
    #[serde(default)]
    pub affinity_tags: Vec<String>,
    /// Exclude hosts running active VMs that have any of these tags.
    #[serde(default)]
    pub anti_affinity_tags: Vec<String>,
    /// Prefer hosts with fewer active VMs that have all of these tags.
    #[serde(default)]
    pub spread_tags: Vec<String>,
}

pub const GUEST_AGENT_CONFIG_KEY: &str = "guest_agent";
const LEGACY_SANDBOX_EXEC_CONFIG_KEY: &str = "sandbox_exec";
pub const HA_ENABLED_CONFIG_KEY: &str = "ha_enabled";
pub const FAILED_OVER_FROM_CONFIG_KEY: &str = "failed_over_from";
pub const DISK_RATE_LIMITER_CONFIG_KEY: &str = "disk_rate_limiter";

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
        .or_else(|| {
            config
                .get(LEGACY_SANDBOX_EXEC_CONFIG_KEY)
                .and_then(|value| value.as_bool())
        })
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
        map.remove(LEGACY_SANDBOX_EXEC_CONFIG_KEY);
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

/// Records the host the VM was failed over from while the HA failover is
/// pending cleanup (the stale copy on the source host has not been confirmed
/// gone yet). `list_failed_over_from` reads it back.
pub fn set_failed_over_from(config: &mut serde_json::Value, source_host_id: Option<Uuid>) {
    if !config.is_object() {
        *config = default_vm_config();
    }

    if let Some(map) = config.as_object_mut() {
        match source_host_id {
            Some(host_id) => {
                map.insert(
                    FAILED_OVER_FROM_CONFIG_KEY.to_string(),
                    serde_json::Value::String(host_id.to_string()),
                );
            }
            None => {
                map.remove(FAILED_OVER_FROM_CONFIG_KEY);
            }
        }
    }
}

impl PlacementPolicy {
    pub fn validate(&self) -> Result<(), Error> {
        if let Some(class) = &self.reservation_class
            && class.trim().is_empty()
        {
            return Err(Error::UnprocessableEntity(
                "placement_policy.reservation_class cannot be empty".into(),
            ));
        }

        validate_label_map(
            "placement_policy.required_host_labels",
            &self.required_host_labels,
        )?;
        validate_label_map(
            "placement_policy.preferred_host_labels",
            &self.preferred_host_labels,
        )?;
        validate_tag_list("placement_policy.affinity_tags", &self.affinity_tags)?;
        validate_tag_list(
            "placement_policy.anti_affinity_tags",
            &self.anti_affinity_tags,
        )?;
        validate_tag_list("placement_policy.spread_tags", &self.spread_tags)?;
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

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct Vm {
    pub id: Uuid,
    pub name: String,
    pub tags: Vec<String>,
    pub host_id: Option<Uuid>,
    pub status: VmStatus,
    pub hypervisor: Hypervisor,
    pub boot_source_id: Option<Uuid>,
    pub boot_mode: BootMode,
    pub description: Option<String>,
    pub placement_policy: Option<PlacementPolicy>,
    pub guest_agent: bool,
    pub ha_enabled: bool,
    /// See [`NewVm::disk_rate_limiter`].
    pub disk_rate_limiter: Option<RateLimiterConfig>,

    // CPU configuration
    pub boot_vcpus: i32,
    pub max_vcpus: i32,
    pub cpu_topology: Option<serde_json::Value>,
    pub kvm_hyperv: bool,

    // Memory configuration (in bytes)
    pub memory_size: i64,
    pub memory_hotplug_size: Option<i64>,
    pub memory_mergeable: bool,
    pub memory_shared: bool,
    pub memory_hugepages: bool,
    pub memory_hugepage_size: Option<i64>,
    pub memory_prefault: bool,
    pub memory_thp: bool,

    // OCI image boot support
    pub image_ref: Option<String>,
    /// How the VM boots `image_ref`; set exactly when it is.
    pub image_boot: Option<ImageBoot>,
    /// The image an EROFS-booted VM boots: `image_ref` pinned to its
    /// manifest digest by the import on the VM's host, once that has
    /// finished.
    pub image_resolved_ref: Option<String>,

    // Cloud-init NoCloud seed data
    pub cloud_init_user_data: Option<String>,
    pub cloud_init_meta_data: Option<String>,
    pub cloud_init_network_config: Option<String>,

    // Legacy config field for flexibility
    pub config: serde_json::Value,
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

    // CPU configuration
    pub boot_vcpus: i32,
    pub max_vcpus: i32,
    pub cpu_topology: Option<Json<serde_json::Value>>,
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

    pub image_ref: Option<String>,
    pub image_boot: Option<ImageBoot>,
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

            image_ref: row.image_ref,
            image_boot: row.image_boot,
            image_resolved_ref: row.image_resolved_ref,

            cloud_init_user_data: row.cloud_init_user_data,
            cloud_init_meta_data: row.cloud_init_meta_data,
            cloud_init_network_config: row.cloud_init_network_config,

            config: row.config.0,
        }
    }
}

#[derive(
    Deserialize, Serialize, Debug, Clone, Eq, PartialEq, Type, EnumString, Display, ToSchema,
)]
#[sqlx(rename_all = "SCREAMING_SNAKE_CASE")]
#[sqlx(type_name = "hypervisor")]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum Hypervisor {
    CloudHv,
    Firecracker,
}

#[derive(
    Deserialize, Serialize, Debug, Clone, Eq, PartialEq, Type, EnumString, Display, ToSchema,
)]
#[sqlx(rename_all = "SCREAMING_SNAKE_CASE")]
#[sqlx(type_name = "boot_mode")]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum BootMode {
    Kernel,
    Firmware,
}

/// How a VM made from an OCI image boots it.
#[derive(
    Deserialize, Serialize, Debug, Clone, Copy, Eq, PartialEq, Type, EnumString, Display, ToSchema,
)]
#[sqlx(rename_all = "SCREAMING_SNAKE_CASE")]
#[sqlx(type_name = "image_boot")]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum ImageBoot {
    /// The image as a block device, loaded lazily from the registry of an
    /// OverlayBD pool attached to the VM's host. The root's writes go to a
    /// writable layer on the host, which a persistent upper keeps.
    Overlaybd,
    /// The image flattened into a read-only EROFS image on the VM's host and
    /// mapped into the guest through virtio-pmem, under an overlay. The
    /// root's writes go to guest memory and are lost when the VM stops; it
    /// can't be committed or live-migrated.
    Erofs,
}

/// How a live migration moves guest memory.
#[derive(Deserialize, Serialize, Debug, Clone, Copy, Default, Eq, PartialEq, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MigrationMemoryMode {
    /// Copy memory while the guest runs, then pause it briefly to switch over.
    #[default]
    Precopy,
    /// Switch over first, then move memory as the guest touches it. It
    /// finishes however fast the guest writes memory, but the VM is lost if
    /// the source host or the network fails before all of it has moved.
    /// Not available for VMs with vhost-user disks or NICs.
    Postcopy,
}

/// What a live migration does when it reaches its timeout.
#[derive(Deserialize, Serialize, Debug, Clone, Copy, Default, Eq, PartialEq, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MigrationTimeoutAction {
    /// Abort; the VM keeps running on the source host.
    #[default]
    Cancel,
    /// Switch over anyway, pausing the guest for longer than `max_downtime_ms`.
    Finish,
}

/// Live migration tuning. Cloud Hypervisor's defaults apply to whatever is
/// left out.
#[derive(Deserialize, Debug, Clone, Default, ToSchema, validator::Validate)]
pub struct MigrationOptions {
    /// Longest pause of the guest at switch-over to aim for (default 300 ms).
    #[validate(range(min = 1))]
    #[schema(minimum = 1)]
    pub max_downtime_ms: Option<i64>,
    /// Longest the whole migration may take (default 3600 s).
    #[validate(range(min = 1))]
    #[schema(minimum = 1)]
    pub timeout_secs: Option<i64>,
    #[serde(default)]
    pub on_timeout: MigrationTimeoutAction,
    /// Parallel TCP connections for the memory transfer (default 1). Precopy
    /// only: postcopy uses one.
    #[validate(range(min = 1, max = 128))]
    #[schema(minimum = 1, maximum = 128)]
    pub connections: Option<i32>,
    #[serde(default)]
    pub memory_mode: MigrationMemoryMode,
}

#[derive(
    Deserialize, Serialize, Debug, Clone, Copy, Eq, PartialEq, Type, EnumString, Display, ToSchema,
)]
#[sqlx(rename_all = "SCREAMING_SNAKE_CASE")]
#[sqlx(type_name = "vm_status")]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum VmStatus {
    Unknown,
    Pending,
    Created,
    Running,
    Paused,
    Shutdown,
    Migrating,
    Committing,
}

/// The operations that move a VM out of its current status: the statuses
/// each one may start from, and the status it moves the VM to.
///
/// `Pending`, `Migrating` and `Committing` belong to the job that set them,
/// and only that job moves the VM out again (with [`transition`] from that
/// status). The one exception is a force-stop, the way out for a VM whose job
/// died with the control plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmOp {
    Start,
    Stop,
    ForceStop,
    Pause,
    Resume,
    Restore,
    Migrate,
    Commit,
    Failover,
}

impl VmOp {
    pub fn allowed_from(self) -> &'static [VmStatus] {
        use VmStatus::*;
        match self {
            VmOp::Start | VmOp::Restore => &[Created, Shutdown, Unknown],
            VmOp::Stop | VmOp::Pause | VmOp::Resume => {
                &[Unknown, Created, Running, Paused, Shutdown]
            }
            VmOp::ForceStop => &[
                Unknown, Pending, Created, Running, Paused, Shutdown, Migrating, Committing,
            ],
            VmOp::Migrate => &[Running, Paused],
            VmOp::Commit => &[Created, Shutdown],
            VmOp::Failover => &[Running, Paused, Unknown],
        }
    }

    /// The status the VM takes: for a job (start, restore, migrate, commit)
    /// the one it holds while the job runs, otherwise the final one.
    pub fn target(self) -> VmStatus {
        match self {
            VmOp::Start | VmOp::Restore => VmStatus::Pending,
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

/// Network interface config for create-VM request. Passed to qarax-node; id is required.
#[derive(Serialize, Deserialize, Debug, Clone, Default, ToSchema)]
pub struct NewVmNetwork {
    /// Unique device id (e.g. "net0")
    pub id: String,
    /// Network ID for managed networking (IPAM)
    #[serde(default)]
    pub network_id: Option<Uuid>,
    /// Guest MAC address (optional)
    pub mac: Option<String>,
    /// Pre-created TAP device name (optional)
    pub tap: Option<String>,
    /// IPv4 or IPv6 address (optional)
    pub ip: Option<String>,
    /// Network mask (optional)
    pub mask: Option<String>,
    /// MTU (optional)
    pub mtu: Option<i32>,

    // Advanced fields
    /// Host-side MAC address
    pub host_mac: Option<String>,
    /// Override interface type (inferred from tap/vhost_user if not set)
    pub interface_type: Option<InterfaceType>,
    /// Enable vhost-user networking
    pub vhost_user: Option<bool>,
    /// Unix socket path for vhost-user backend
    pub vhost_socket: Option<String>,
    /// Vhost-user mode (client or server)
    pub vhost_mode: Option<VhostMode>,
    /// Number of virtio queues
    pub num_queues: Option<i32>,
    /// Size of each queue
    pub queue_size: Option<i32>,
    /// Rate limiter configuration
    pub rate_limiter: Option<RateLimiterConfig>,
    /// Enable TCP Segmentation Offload
    pub offload_tso: Option<bool>,
    /// Enable UDP Fragmentation Offload
    pub offload_ufo: Option<bool>,
    /// Enable checksum offload
    pub offload_csum: Option<bool>,
    /// PCI segment number
    pub pci_segment: Option<i32>,
    /// Enable IOMMU for the device
    pub iommu: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct NewVm {
    pub name: String,
    pub tags: Option<Vec<String>>,
    pub vm_template_id: Option<Uuid>,
    pub instance_type_id: Option<Uuid>,
    pub hypervisor: Option<Hypervisor>,
    pub architecture: Option<String>,

    // CPU
    pub boot_vcpus: Option<i32>,
    pub max_vcpus: Option<i32>,
    pub cpu_topology: Option<serde_json::Value>,
    pub kvm_hyperv: Option<bool>,

    // Memory
    pub memory_size: Option<i64>,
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

    /// OCI image reference to use as root filesystem (e.g. "docker.io/library/ubuntu:22.04").
    /// When set, the handler will check whether the selected host has an OverlayBD storage pool
    /// and the image is served via lazy block loading (virtio-blk).
    pub image_ref: Option<String>,

    /// Cloud-init user-data (raw YAML). When provided a NoCloud seed image is
    /// generated and attached as a read-only disk to the VM.
    pub cloud_init_user_data: Option<String>,
    /// Cloud-init meta-data (raw YAML). Auto-generated from vm id/name if omitted.
    pub cloud_init_meta_data: Option<String>,
    /// Cloud-init network-config (raw YAML). When provided, kernel `ip=` cmdline
    /// params are suppressed so cloud-init owns networking.
    pub cloud_init_network_config: Option<String>,

    /// Network ID to attach the VM to (triggers IPAM allocation).
    pub network_id: Option<Uuid>,

    /// Optional network interfaces to attach at create time (passed to qarax-node).
    #[serde(default)]
    pub networks: Option<Vec<NewVmNetwork>>,

    /// Security groups to bind to the VM. Rules apply to managed routed traffic
    /// on every managed NIC attached to the VM.
    #[serde(default)]
    #[schema(value_type = Option<Vec<String>>)]
    pub security_group_ids: Option<Vec<Uuid>>,

    /// Accelerator (GPU) configuration. When set, GPU-aware scheduling picks a
    /// host with available GPUs matching these filters, and VFIO passthrough
    /// devices are attached to the VM.
    pub accelerator_config: Option<serde_json::Value>,

    /// NUMA configuration. When set, the VM is pinned to the specified NUMA node.
    /// If accelerator_config has prefer_local_numa=true (the default), GPU-local NUMA
    /// is used instead and this field is ignored.
    pub numa_config: Option<serde_json::Value>,

    /// When set alongside `image_ref`, the OverlayBD upper layer (upper.data +
    /// upper.index) is stored as a persistent `OverlaybdUpper` StorageObject on
    /// this pool instead of being ephemeral. The pool must be Local or NFS and
    /// must be attached to the host running the VM. OverlayBD only.
    pub persistent_upper_pool_id: Option<Uuid>,

    /// How to boot `image_ref` (the request's or its template's):
    /// `overlaybd` (the default) or `erofs`, which needs neither an
    /// OverlayBD pool nor a registry of qarax's, but keeps the root's writes
    /// in guest memory only. Needs `image_ref`, and boot mode `kernel`.
    pub image_boot: Option<ImageBoot>,

    /// Placement policy controlling host reservation classes, labels, affinity,
    /// anti-affinity, and spread preferences during scheduling.
    pub placement_policy: Option<PlacementPolicy>,

    /// Enable the guest agent used by `vm exec`.
    pub guest_agent: Option<bool>,

    /// Enable high availability for this VM. When its host fails, the VM is
    /// automatically restarted on another eligible host. Requires all disks
    /// to live on shared storage pools.
    pub ha_enabled: Option<bool>,

    /// One bandwidth and operations limit shared by all of the VM's disks
    /// that have no limiter of their own, rather than one each. Set at
    /// creation; Cloud Hypervisor VMs only.
    pub disk_rate_limiter: Option<RateLimiterConfig>,

    #[serde(default = "default_vm_config")]
    pub config: serde_json::Value,
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct ExecVmRequest {
    pub command: Vec<String>,
    pub timeout_secs: Option<u64>,
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct ExecVmResponse {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

#[derive(Debug, Clone)]
pub struct ResolvedNewVm {
    pub name: String,
    pub tags: Vec<String>,
    pub hypervisor: Hypervisor,
    pub architecture: Option<String>,
    pub boot_vcpus: i32,
    pub max_vcpus: i32,
    pub cpu_topology: Option<serde_json::Value>,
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
    /// Set exactly when `image_ref` is.
    pub image_boot: Option<ImageBoot>,
    pub cloud_init_user_data: Option<String>,
    pub cloud_init_meta_data: Option<String>,
    pub cloud_init_network_config: Option<String>,
    pub network_id: Option<Uuid>,
    pub networks: Option<Vec<NewVmNetwork>>,
    pub security_group_ids: Option<Vec<Uuid>>,
    pub accelerator_config: Option<serde_json::Value>,
    pub numa_config: Option<serde_json::Value>,
    pub persistent_upper_pool_id: Option<Uuid>,
    pub placement_policy: Option<PlacementPolicy>,
    /// Hosts the VM can't go on: a pool's seed is kept off those of the
    /// pool's other seeds. No request sets it.
    pub excluded_host_ids: Vec<Uuid>,
    pub config: serde_json::Value,
}

fn default_vm_config() -> serde_json::Value {
    serde_json::json!({})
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
        accelerator_config,
        numa_config,
        persistent_upper_pool_id,
        image_boot,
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
        .ok_or_else(|| {
            Error::UnprocessableEntity(
                "hypervisor is required unless provided by the selected VM template".into(),
            )
        })?;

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
            policy.validate()?;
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
    let image_boot = resolve_image_boot(
        image_ref.as_deref(),
        image_boot,
        boot_mode.as_ref(),
        persistent_upper_pool_id,
    )?;

    Ok(ResolvedNewVm {
        name,
        tags: tags.unwrap_or_default(),
        hypervisor,
        architecture,
        boot_vcpus,
        max_vcpus,
        cpu_topology: cpu_topology
            .or_else(|| {
                instance_type
                    .as_ref()
                    .and_then(|it| it.cpu_topology.clone())
            })
            .or_else(|| {
                vm_template
                    .as_ref()
                    .and_then(|template| template.cpu_topology.clone())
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
        image_boot,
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
    })
}

/// How a VM boots its image: as asked, through OverlayBD by default. A VM
/// without an image has none.
fn resolve_image_boot(
    image_ref: Option<&str>,
    image_boot: Option<ImageBoot>,
    boot_mode: Option<&BootMode>,
    persistent_upper_pool_id: Option<Uuid>,
) -> Result<Option<ImageBoot>, Error> {
    match (image_ref, image_boot) {
        (None, None) => Ok(None),
        (None, Some(_)) => Err(Error::UnprocessableEntity(
            "image_boot needs an image_ref, from the request or its VM template".into(),
        )),
        (Some(_), None | Some(ImageBoot::Overlaybd)) => Ok(Some(ImageBoot::Overlaybd)),
        (Some(_), Some(ImageBoot::Erofs)) => {
            if persistent_upper_pool_id.is_some() {
                return Err(Error::UnprocessableEntity(
                    "persistent_upper_pool_id is for image_boot overlaybd: a VM booted from \
                     EROFS keeps its root's writes in guest memory"
                        .into(),
                ));
            }
            if boot_mode == Some(&BootMode::Firmware) {
                return Err(Error::UnprocessableEntity(
                    "image_boot erofs boots the image with the VM's kernel: it needs boot_mode \
                     kernel"
                        .into(),
                ));
            }
            Ok(Some(ImageBoot::Erofs))
        }
    }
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
        image_ref as "image_ref?",
        image_boot as "image_boot: _",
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
        image_ref as "image_ref?",
        image_boot as "image_boot: _",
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
        image_ref as "image_ref?",
        image_boot as "image_boot: _",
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

/// Creates a VM row inside the given transaction. Used by the handler to roll back on node failure.
pub async fn create_tx(
    tx: &mut Transaction<'_, Postgres>,
    vm: &ResolvedNewVm,
    host_id: Option<Uuid>,
) -> Result<Uuid, sqlx::Error> {
    create_tx_with_status(tx, vm, host_id, VmStatus::Created).await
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
    boot_source_id, boot_mode, description, image_ref, image_boot,
    cloud_init_user_data, cloud_init_meta_data, cloud_init_network_config,
    config
)
VALUES (
    $1, $2, $3, $4, $5, $6,
    $7, $8, $9, $10,
    $11, $12, $13, $14,
    $15, $16, $17, $18,
    $19, $20, $21, $22, $23,
    $24, $25, $26,
    $27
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
        vm.cpu_topology.as_ref(),
        vm.kvm_hyperv.unwrap_or(false),
        vm.memory_size,
        vm.memory_hotplug_size,
        vm.memory_mergeable.unwrap_or(false),
        vm.memory_shared.unwrap_or(false),
        vm.memory_hugepages.unwrap_or(false),
        vm.memory_hugepage_size,
        vm.memory_prefault.unwrap_or(false),
        vm.memory_thp.unwrap_or(false),
        vm.boot_source_id,
        vm.boot_mode.clone().unwrap_or(BootMode::Kernel) as BootMode,
        vm.description.as_deref(),
        vm.image_ref.as_deref(),
        vm.image_boot as Option<ImageBoot>,
        vm.cloud_init_user_data.as_deref(),
        vm.cloud_init_meta_data.as_deref(),
        vm.cloud_init_network_config.as_deref(),
        &vm.config
    )
    .execute(tx.as_mut())
    .await?;

    Ok(id)
}

/// A row for a VM forked from `source_id`: the source's host and
/// configuration, its image and how it boots it included, under a new name,
/// `PENDING` until its node has started it.
/// `memory_copy_on_write`: the fork's memory maps its source's memory image
/// (see [`transition_tx`]).
pub async fn create_fork_tx(
    tx: &mut Transaction<'_, Postgres>,
    source_id: Uuid,
    name: &str,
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
    memory_copy_on_write,
    boot_source_id, boot_mode, description, image_ref, image_boot, image_resolved_ref,
    cloud_init_user_data, cloud_init_meta_data, cloud_init_network_config,
    config
)
SELECT
    $1, $2, tags, 'PENDING', host_id, hypervisor,
    boot_vcpus, max_vcpus, cpu_topology, kvm_hyperv,
    memory_size, memory_hotplug_size, memory_mergeable, memory_shared,
    memory_hugepages, memory_hugepage_size, memory_prefault, memory_thp,
    $4,
    boot_source_id, boot_mode, description, image_ref, image_boot, image_resolved_ref,
    cloud_init_user_data, cloud_init_meta_data, cloud_init_network_config,
    config
FROM vms
WHERE id = $3
        "#,
        id,
        name,
        source_id,
        memory_copy_on_write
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

/// VMs the VM monitor reconciles against their node. VMs held by a job
/// (`Pending`, `Migrating`, `Committing`) are left to that job.
pub async fn list_active(pool: &PgPool) -> Result<Vec<ActiveVm>, sqlx::Error> {
    sqlx::query_as!(
        ActiveVm,
        r#"
SELECT id, status AS "status: _", host_id AS "host_id!"
FROM vms
WHERE status NOT IN ('SHUTDOWN', 'UNKNOWN', 'PENDING', 'MIGRATING', 'COMMITTING')
  AND host_id IS NOT NULL
        "#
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
/// is created `PENDING`, without a transition.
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
        AND $3::vm_status NOT IN ('PENDING', 'MIGRATING', 'CREATED')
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
/// Only for VMs whose memory is copy-on-write, the ones charged by it: the
/// node reports every VM on every probe, and writing each would rewrite the
/// row of every VM there is twice a minute.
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
  AND vms.memory_copy_on_write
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
        "UPDATE vms SET image_ref = NULL, image_boot = NULL, image_resolved_ref = NULL \
         WHERE id = $1",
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

/// VMs that were failed over from the given host and still await stale-copy
/// cleanup on it (their config carries `failed_over_from = source_host_id`).
pub async fn list_failed_over_from(
    pool: &PgPool,
    source_host_id: Uuid,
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
        image_ref as "image_ref?",
        image_boot as "image_boot: _",
        image_resolved_ref as "image_resolved_ref?",
        cloud_init_user_data as "cloud_init_user_data?",
        cloud_init_meta_data as "cloud_init_meta_data?",
        cloud_init_network_config as "cloud_init_network_config?",
        config as "config: _"
FROM vms
WHERE config->>'failed_over_from' = $1
        "#,
        source_host_id.to_string()
    )
    .fetch_all(pool)
    .await?;

    Ok(vms.into_iter().map(Into::into).collect())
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
    let owned = sqlx::query_scalar!(
        "SELECT id FROM storage_objects WHERE owner_vm_id = $1",
        vm_id
    )
    .fetch_all(tx.as_mut())
    .await?;
    sqlx::query!("DELETE FROM vms WHERE id = $1", vm_id)
        .execute(tx.as_mut())
        .await?;
    let deleted = sqlx::query_scalar!(
        "DELETE FROM storage_objects WHERE id = ANY($1) AND NOT storage_object_in_use(id) \
         RETURNING id",
        &owned
    )
    .fetch_all(tx.as_mut())
    .await?;
    tx.commit().await?;

    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{create_tx, delete, ha_enabled, set_ha_enabled_config};
    use crate::model::{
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
                pool_type: StoragePoolType::OverlayBd,
                config: json!({"url": "http://registry:5000"}),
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
            object_type: StorageObjectType::OciImage,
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
