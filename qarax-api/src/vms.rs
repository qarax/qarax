use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use strum_macros::{Display, EnumString};
use utoipa::ToSchema;
use uuid::Uuid;
use validator::Validate;

use crate::network_interfaces::{InterfaceType, RateLimiterConfig, VhostMode};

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

/// How a VM's vCPUs appear to its guest: as `packages` sockets, each of
/// `dies_per_package` dies, each of `cores_per_die` cores, each of
/// `threads_per_core` threads. The four multiply to the VM's `max_vcpus`.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, ToSchema)]
pub struct CpuTopology {
    pub threads_per_core: u8,
    pub cores_per_die: u8,
    pub dies_per_package: u8,
    pub packages: u8,
}

impl CpuTopology {
    /// The vCPUs the topology describes.
    pub fn vcpus(&self) -> u32 {
        [
            self.threads_per_core,
            self.cores_per_die,
            self.dies_per_package,
            self.packages,
        ]
        .into_iter()
        .map(u32::from)
        .product()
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
    pub cpu_topology: Option<CpuTopology>,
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

    /// Seconds without a call to its guest after which the running VM is
    /// deleted. Without one it is kept.
    pub idle_timeout_secs: Option<i32>,
    /// When its guest was last called, or else when the VM was made.
    pub last_activity_at: DateTime<Utc>,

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

#[derive(Deserialize, Serialize, Debug, Clone, Eq, PartialEq, EnumString, Display, ToSchema)]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type))]
#[cfg_attr(feature = "sqlx", sqlx(rename_all = "SCREAMING_SNAKE_CASE"))]
#[cfg_attr(feature = "sqlx", sqlx(type_name = "hypervisor"))]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
#[cfg_attr(
    feature = "clap",
    derive(clap::ValueEnum),
    value(rename_all = "snake_case")
)]
pub enum Hypervisor {
    CloudHv,
    Firecracker,
}

#[derive(Deserialize, Serialize, Debug, Clone, Eq, PartialEq, EnumString, Display, ToSchema)]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type))]
#[cfg_attr(feature = "sqlx", sqlx(rename_all = "SCREAMING_SNAKE_CASE"))]
#[cfg_attr(feature = "sqlx", sqlx(type_name = "boot_mode"))]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
#[cfg_attr(
    feature = "clap",
    derive(clap::ValueEnum),
    value(rename_all = "snake_case")
)]
pub enum BootMode {
    Kernel,
    Firmware,
}

/// How a VM made from an OCI image boots it.
#[derive(
    Deserialize, Serialize, Debug, Clone, Copy, Eq, PartialEq, EnumString, Display, ToSchema,
)]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type))]
#[cfg_attr(feature = "sqlx", sqlx(rename_all = "SCREAMING_SNAKE_CASE"))]
#[cfg_attr(feature = "sqlx", sqlx(type_name = "image_boot"))]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
#[cfg_attr(
    feature = "clap",
    derive(clap::ValueEnum),
    value(rename_all = "snake_case")
)]
pub enum ImageBoot {
    /// The image as a block device, loaded lazily from the registry of an
    /// OverlayBD pool attached to the VM's host. The root's writes go to a
    /// writable layer on the host, which a persistent upper keeps.
    Overlaybd,
    /// The image flattened into a read-only EROFS image on the VM's host and
    /// mounted under an overlay. Ephemeral writes live in guest memory (tmpfs)
    /// unless `image_upper_size_bytes` is set; persistent writes go to an
    /// ext4 disk in `persistent_upper_pool_id`.
    Erofs,
}

/// How an EROFS image is attached to a VM.
#[derive(
    Deserialize,
    Serialize,
    Debug,
    Clone,
    Copy,
    Default,
    Eq,
    PartialEq,
    EnumString,
    Display,
    ToSchema,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
#[cfg_attr(
    feature = "clap",
    derive(clap::ValueEnum),
    value(rename_all = "snake_case")
)]
pub enum ErofsTransport {
    /// Use `virtio-pmem` with DAX when supported, falling back to read-only
    /// `virtio-blk` otherwise (e.g. Firecracker on `<40`-bit physical address
    /// hosts or Firecracker booting a lazy ublk image).
    #[default]
    Auto,
    /// Require `virtio-pmem` with DAX.
    Pmem,
    /// Attach the EROFS image read-only over `virtio-blk` (no shared host
    /// page cache across VMs; clean guest I/O errors on lazy timeouts).
    VirtioBlk,
}

/// How a live migration moves guest memory.
#[derive(Deserialize, Serialize, Debug, Clone, Copy, Default, Eq, PartialEq, ToSchema)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(
    feature = "clap",
    derive(clap::ValueEnum),
    value(rename_all = "snake_case")
)]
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
#[cfg_attr(
    feature = "clap",
    derive(clap::ValueEnum),
    value(rename_all = "snake_case")
)]
pub enum MigrationTimeoutAction {
    /// Abort; the VM keeps running on the source host.
    #[default]
    Cancel,
    /// Switch over anyway, pausing the guest for longer than `max_downtime_ms`.
    Finish,
}

/// Live migration tuning. Cloud Hypervisor's defaults apply to whatever is
/// left out.
#[derive(Serialize, Deserialize, Debug, Clone, Default, ToSchema, Validate)]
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
    Deserialize, Serialize, Debug, Clone, Copy, Eq, PartialEq, EnumString, Display, ToSchema,
)]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type))]
#[cfg_attr(feature = "sqlx", sqlx(rename_all = "SCREAMING_SNAKE_CASE"))]
#[cfg_attr(feature = "sqlx", sqlx(type_name = "vm_status"))]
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

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema, Default)]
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
    /// Cloud Hypervisor only, as are `kvm_hyperv`, `memory_mergeable`,
    /// `memory_hugepage_size`, `memory_prefault` and `memory_thp`.
    pub cpu_topology: Option<CpuTopology>,
    /// Hyper-V enlightenments, for Windows guests.
    pub kvm_hyperv: Option<bool>,

    // Memory
    pub memory_size: Option<i64>,
    pub memory_hotplug_size: Option<i64>,
    /// Let the host merge the VM's identical memory pages with other VMs' (KSM).
    pub memory_mergeable: Option<bool>,
    pub memory_shared: Option<bool>,
    pub memory_hugepages: Option<bool>,
    /// The size of the huge pages, in bytes: a power of two, and only with
    /// `memory_hugepages`. The host's default huge page size when unset.
    pub memory_hugepage_size: Option<i64>,
    /// Allocate all of the VM's memory before it boots.
    pub memory_prefault: Option<bool>,
    /// Back the VM's memory with transparent huge pages. On by default.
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

    /// When set alongside `image_ref`, the VM's writable upper layer is stored
    /// persistently on this pool (Local or NFS, attached to the host running
    /// the VM) instead of being ephemeral. Works with both `overlaybd`
    /// (`OverlaybdUpper`) and `erofs` (sparse ext4 `Disk` mounted as overlayfs
    /// `upperdir`).
    pub persistent_upper_pool_id: Option<Uuid>,

    /// How to boot `image_ref` (the request's or its template's):
    /// `overlaybd` (the default) or `erofs`, which needs neither an
    /// OverlayBD pool nor a registry of qarax's. Needs `image_ref`, and boot
    /// mode `kernel`.
    pub image_boot: Option<ImageBoot>,

    /// Logical size in bytes of the writable ext4 upper disk for an `erofs`
    /// VM. When `persistent_upper_pool_id` is set, sizes that persistent disk
    /// (default 64 GiB sparse). When `persistent_upper_pool_id` is unset,
    /// creates a host-local ephemeral sparse ext4 upper disk of this size
    /// instead of keeping writes in guest RAM (`tmpfs`). `erofs` only.
    #[serde(default)]
    pub image_upper_size_bytes: Option<i64>,

    /// How to attach the read-only EROFS image to the VM: `auto` (default:
    /// `virtio-pmem` with DAX where supported, `virtio-blk` fallback
    /// otherwise), `pmem`, or `virtio_blk`. `erofs` only.
    #[serde(default)]
    pub image_transport: Option<ErofsTransport>,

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

    #[serde(
        default = "default_vm_config",
        skip_serializing_if = "serde_json::Value::is_null"
    )]
    pub config: serde_json::Value,
}

pub fn default_vm_config() -> serde_json::Value {
    serde_json::json!({})
}

#[derive(Deserialize, Serialize, ToSchema)]
pub struct CreateVmResponse {
    pub vm_id: Uuid,
    pub job_id: Uuid,
}

/// A VM of a template to run.
#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct RunVmRequest {
    pub name: String,
    /// Delete the VM once nothing has called its guest for this many
    /// seconds, counted from when it is ready. Unset, it is kept.
    #[schema(minimum = 1)]
    pub idle_timeout_secs: Option<i32>,
    /// Size the VM by this instead of by its template. The template's pool
    /// has no such VM to give, so the VM is booted.
    pub instance_type_id: Option<Uuid>,
    /// Attach the VM to this network instead of its template's. The
    /// template's pool has no such VM to give, so the VM is booted.
    pub network_id: Option<Uuid>,
}

#[derive(Deserialize, Serialize, ToSchema)]
pub struct VmStartResponse {
    pub job_id: Uuid,
}

#[derive(Serialize, Debug, Deserialize, ToSchema)]
pub struct VmImagePreflightRequest {
    pub image_ref: String,
    pub host_id: Option<Uuid>,
    pub architecture: Option<String>,
    pub boot_mode: Option<BootMode>,
    /// Which image boot path to preflight (`overlaybd` or `erofs`). When
    /// omitted, prefers `overlaybd` if the host has an OverlayBD pool and
    /// falls back to `erofs` if the host supports EROFS image boot.
    #[serde(default)]
    pub image_boot: Option<ImageBoot>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct VmImagePreflightCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct VmImagePreflightResponse {
    pub bootable: bool,
    pub host_id: Uuid,
    pub host_name: String,
    pub resolved_image_ref: String,
    pub architecture: String,
    pub checks: Vec<VmImagePreflightCheck>,
}

#[derive(Serialize, Debug, Deserialize, ToSchema)]
pub struct CreateSnapshotRequest {
    /// Human-readable name for the snapshot (auto-generated if omitted).
    pub name: Option<String>,
    /// Storage pool to place the snapshot in. Defaults to the pool of the
    /// VM's primary disk, or any active non-OverlayBD pool.
    pub storage_pool_id: Option<Uuid>,
}

#[derive(Serialize, Debug, Deserialize, ToSchema)]
pub struct RestoreRequest {
    pub snapshot_id: Uuid,
}

#[derive(Serialize, Debug, Deserialize, ToSchema)]
pub struct AttachDiskRequest {
    /// Storage object ID (any type: disk, oci_image, iso, etc.).
    pub storage_object_id: Uuid,
    /// Logical device name inside the VM (e.g. "vda"); auto-generated if omitted.
    pub logical_name: Option<String>,
    /// Boot priority — lower is higher priority (default: `0`).
    pub boot_order: Option<i32>,
    /// Bandwidth and operation limits for the disk.
    pub rate_limiter: Option<RateLimiterConfig>,
}

#[derive(Serialize, Debug, Deserialize, ToSchema)]
pub struct AttachSecurityGroupRequest {
    pub security_group_id: Uuid,
}

/// Request body for `POST /vms/{vm_id}/migrate`.
#[derive(Serialize, Debug, Deserialize, ToSchema)]
pub struct VmMigrateRequest {
    /// UUID of the destination host to migrate the VM to.
    pub target_host_id: Uuid,
    #[serde(flatten)]
    pub options: MigrationOptions,
}

/// Response body for `POST /vms/{vm_id}/migrate`.
#[derive(Deserialize, Serialize, ToSchema)]
pub struct VmMigrateResponse {
    pub job_id: Uuid,
}

/// Request body for `PUT /vms/{vm_id}/resize`.
///
/// At least one of `desired_vcpus` or `desired_ram` must be provided.
/// - `desired_vcpus` must be in the range `[boot_vcpus, max_vcpus]`.
/// - `desired_ram` must be in the range `[memory_size, memory_size + memory_hotplug_size]`.
/// - On x86_64, Cloud Hypervisor ACPI memory hotplug only supports 128 MiB increments.
#[derive(Serialize, Debug, Deserialize, ToSchema)]
pub struct VmResizeRequest {
    /// Target vCPU count
    pub desired_vcpus: Option<i32>,
    /// Target memory size in bytes
    pub desired_ram: Option<i64>,
}

/// Request body for `PUT /vms/{vm_id}/disks/{disk_id}/resize`.
#[derive(Serialize, Debug, Deserialize, ToSchema)]
pub struct DiskResizeRequest {
    /// New disk size in bytes. Must be larger than the current size and a multiple of 1 MiB.
    pub new_size_bytes: i64,
}

#[derive(Serialize, Debug, Deserialize, ToSchema)]
pub struct CommitVmRequest {
    /// Storage pool to create the raw disk on (must be Local or NFS, attached to the VM's host).
    pub storage_pool_id: Uuid,
    /// Size of the committed disk in bytes.
    pub size_bytes: i64,
}

#[derive(Deserialize, Serialize, ToSchema)]
pub struct CommitVmResponse {
    pub vm_id: Uuid,
    pub job_id: Uuid,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, ToSchema)]
pub struct ForkVmRequest {
    /// How many forks to make, from 1 to 16 (default 1).
    pub count: Option<u32>,
}
