use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_with::rust::double_option;
use uuid::Uuid;

/// One page of a list endpoint; [`crate::client::Client::get_list`] follows
/// `next_cursor` to the end.
#[derive(Debug, Deserialize)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub next_cursor: Option<String>,
}

// VMs

#[derive(Debug, Serialize, Deserialize)]
pub struct Vm {
    pub id: Uuid,
    pub name: String,
    pub tags: Vec<String>,
    pub host_id: Option<Uuid>,
    pub status: String,
    pub hypervisor: String,
    pub boot_source_id: Option<Uuid>,
    pub boot_mode: String,
    pub description: Option<String>,
    pub placement_policy: Option<serde_json::Value>,
    pub guest_agent: bool,
    #[serde(default)]
    pub ha_enabled: bool,
    pub boot_vcpus: i32,
    pub max_vcpus: i32,
    pub memory_size: i64,
    pub image_ref: Option<String>,
    pub image_boot: Option<String>,
    pub image_resolved_ref: Option<String>,
}

impl Vm {
    /// The VM's image and how it boots it, e.g. `alpine:latest (erofs)`.
    pub fn image(&self) -> Option<String> {
        let image_ref = self.image_ref.as_ref()?;
        Some(match &self.image_boot {
            Some(boot) => format!("{image_ref} ({boot})"),
            None => image_ref.clone(),
        })
    }
}

#[derive(Debug, Serialize)]
pub struct NewVmNetwork {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ip: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offload_tso: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offload_ufo: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offload_csum: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct NewVm {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vm_template_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_type_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hypervisor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub architecture: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boot_vcpus: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_vcpus: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_size: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boot_source_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root_disk_object_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boot_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub networks: Option<Vec<NewVmNetwork>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub security_group_ids: Option<Vec<Uuid>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cloud_init_user_data: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cloud_init_meta_data: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cloud_init_network_config: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accelerator_config: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub numa_config: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub persistent_upper_pool_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_boot: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placement_policy: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guest_agent: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ha_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_rate_limiter: Option<RateLimiterConfig>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct InstanceType {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub architecture: Option<String>,
    pub boot_vcpus: i32,
    pub max_vcpus: i32,
    pub memory_size: i64,
}

#[derive(Debug, Serialize)]
pub struct NewInstanceType {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub architecture: Option<String>,
    pub boot_vcpus: i32,
    pub max_vcpus: i32,
    pub memory_size: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accelerator_config: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub numa_config: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct VmTemplate {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub hypervisor: Option<String>,
    pub boot_vcpus: Option<i32>,
    pub max_vcpus: Option<i32>,
    pub memory_size: Option<i64>,
    pub boot_source_id: Option<Uuid>,
    pub root_disk_object_id: Option<Uuid>,
    pub boot_mode: Option<String>,
    pub image_ref: Option<String>,
    pub image_boot: Option<String>,
    pub network_id: Option<Uuid>,
}

#[derive(Debug, Serialize)]
pub struct NewVmTemplate {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hypervisor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boot_vcpus: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_vcpus: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_size: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boot_source_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root_disk_object_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boot_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_boot: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<serde_json::Value>,
}

#[derive(Debug, Serialize)]
pub struct CreateVmTemplateFromVmRequest {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CreateVmResponse {
    pub vm_id: Uuid,
    pub job_id: Uuid,
}

pub enum CreateVmResult {
    Created(Uuid),
    Accepted { vm_id: Uuid, job_id: Uuid },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct VmStartResponse {
    pub job_id: Uuid,
}

#[derive(Debug, Serialize)]
pub struct VmImagePreflightRequest {
    pub image_ref: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub architecture: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boot_mode: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct VmImagePreflightCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct VmImagePreflightResponse {
    pub bootable: bool,
    pub host_id: Uuid,
    pub host_name: String,
    pub resolved_image_ref: String,
    pub architecture: String,
    pub checks: Vec<VmImagePreflightCheck>,
}

#[derive(Debug, Serialize)]
pub struct CommitVmRequest {
    pub storage_pool_id: Uuid,
    pub size_bytes: i64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CommitVmResponse {
    pub vm_id: Uuid,
    pub job_id: Uuid,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct VmMigrateRequest {
    pub target_host_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_downtime_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on_timeout: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connections: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_mode: Option<&'static str>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct VmMigrateResponse {
    pub job_id: Uuid,
}

// Processes

#[derive(Debug, Serialize)]
pub struct ExecRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub argv: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub env: std::collections::BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdin: Option<String>,
    pub wait_secs: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kill_after_secs: Option<u32>,
    pub max_output_bytes: u32,
}

/// What is at a path in a guest.
#[derive(Debug, Serialize, Deserialize)]
pub struct FileInfo {
    pub kind: String,
    pub size: u64,
    /// Permission bits, in octal.
    pub mode: String,
    pub modified: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Process {
    pub id: u64,
    pub argv: Vec<String>,
    pub cwd: String,
    pub state: ProcessState,
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
    pub timed_out: bool,
    pub started_at: String,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<ProcessOutput>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessState {
    Running,
    Exited,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ProcessOutput {
    pub text: String,
    pub from: u64,
    pub next_offset: u64,
    pub omitted_bytes: u64,
    pub log_path: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct SignalProcessRequest<'a> {
    pub signal: &'a str,
}

// Hosts

#[derive(Debug, Serialize, Deserialize)]
pub struct Host {
    pub id: Uuid,
    pub name: String,
    pub address: String,
    pub port: i32,
    pub status: String,
    pub host_user: String,
    pub cloud_hypervisor_version: Option<String>,
    pub firecracker_version: Option<String>,
    pub kernel_version: Option<String>,
    pub node_version: Option<String>,
    #[serde(default)]
    pub erofs_image_boot: bool,
    pub last_deployed_image: Option<String>,
    pub update_available: bool,
    pub reservation_class: Option<String>,
    #[serde(default)]
    pub placement_labels: BTreeMap<String, String>,
    pub architecture: Option<String>,
    pub total_cpus: Option<i32>,
    pub total_memory_bytes: Option<i64>,
    pub available_memory_bytes: Option<i64>,
    pub load_average: Option<f64>,
    pub disk_total_bytes: Option<i64>,
    pub disk_available_bytes: Option<i64>,
    pub resources_updated_at: Option<String>,
    /// Why the last deploy or upgrade failed (only while `installation_failed`).
    #[serde(default)]
    pub installation_error: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct HostResourceCapacity {
    pub host_id: Uuid,
    pub architecture: Option<String>,
    pub total_cpus: Option<i32>,
    pub allocated_vcpus: i64,
    pub total_memory_bytes: Option<i64>,
    pub allocated_memory_bytes: i64,
    pub available_memory_bytes: Option<i64>,
    pub disk_total_bytes: Option<i64>,
    pub disk_available_bytes: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct NewHost {
    pub name: String,
    pub address: String,
    pub port: i32,
    pub host_user: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credential_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reservation_class: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub placement_labels: BTreeMap<String, String>,
}

#[derive(Debug, Serialize, Default)]
pub struct DeployHostRequest {
    pub image: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh_user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh_password: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh_private_key_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install_bootc: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reboot: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct UpdateHostRequest {
    pub status: String,
}

#[derive(Debug, Serialize)]
pub struct UpdateHostPlacementRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reservation_class: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub placement_labels: BTreeMap<String, String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct HostEvacuateResponse {
    pub job_id: Uuid,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct HostGpu {
    pub id: Uuid,
    pub host_id: Uuid,
    pub pci_address: String,
    pub model: Option<String>,
    pub vendor: Option<String>,
    pub vram_bytes: Option<i64>,
    pub iommu_group: i32,
    pub vm_id: Option<Uuid>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StoragePool {
    pub id: Uuid,
    pub name: String,
    pub pool_type: String,
    pub status: String,
    /// Type-specific settings (path, url, portal/iqn).
    pub config: serde_json::Value,
    pub capacity_bytes: Option<i64>,
    pub allocated_bytes: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct NewStoragePool {
    pub name: String,
    pub pool_type: String,
    pub config: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capacity_bytes: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct AttachHostToPoolRequest {
    pub host_id: Uuid,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StorageObject {
    pub id: Uuid,
    pub name: String,
    pub storage_pool_id: Uuid,
    pub object_type: String,
    pub size_bytes: i64,
    /// Type-specific settings, e.g. the file path on the node.
    pub config: serde_json::Value,
    pub parent_id: Option<Uuid>,
}

#[derive(Debug, Serialize)]
pub struct NewStorageObject {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_pool_id: Option<Uuid>,
    pub object_type: String,
    pub size_bytes: i64,
    pub config: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<Uuid>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Transfer {
    pub id: Uuid,
    pub name: String,
    pub transfer_type: String,
    pub status: String,
    pub source: String,
    pub storage_pool_id: Uuid,
    pub object_type: String,
    pub storage_object_id: Option<Uuid>,
    pub total_bytes: Option<i64>,
    pub transferred_bytes: i64,
    pub error_message: Option<String>,
    pub created_at: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct NewTransfer {
    pub name: String,
    pub source: String,
    pub object_type: String,
}

// Boot sources

#[derive(Debug, Serialize, Deserialize)]
pub struct BootSource {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub kernel_image_id: Uuid,
    pub kernel_params: Option<String>,
    pub initrd_image_id: Option<Uuid>,
}

#[derive(Debug, Serialize)]
pub struct NewBootSource {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub kernel_image_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kernel_params: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initrd_image_id: Option<Uuid>,
}

// Networks

#[derive(Debug, Serialize, Deserialize)]
pub struct Network {
    pub id: Uuid,
    pub name: String,
    pub subnet: String,
    pub gateway: Option<String>,
    pub dns: Option<String>,
    pub vpc_name: Option<String>,
    #[serde(rename = "type", alias = "network_type")]
    pub network_type: Option<String>,
    pub status: String,
}

#[derive(Debug, Serialize)]
pub struct NewNetwork {
    pub name: String,
    pub subnet: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gateway: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dns: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vpc_name: Option<String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub network_type: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct AttachHostToNetworkRequest {
    pub host_id: Uuid,
    pub bridge_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_interface: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PoolHost {
    pub host_id: Uuid,
    pub host_name: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct NetworkHost {
    pub host_id: Uuid,
    pub host_name: String,
    pub bridge_name: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct IpAllocation {
    pub id: Uuid,
    pub network_id: Uuid,
    pub ip_address: String,
    pub vm_id: Option<Uuid>,
    pub allocated_at: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SecurityGroup {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct NewSecurityGroup {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SecurityGroupRule {
    pub id: Uuid,
    pub security_group_id: Uuid,
    pub direction: String,
    pub protocol: String,
    pub cidr: Option<String>,
    pub port_start: Option<i32>,
    pub port_end: Option<i32>,
    pub description: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct NewSecurityGroupRule {
    pub direction: String,
    pub protocol: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cidr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port_start: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port_end: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct AttachSecurityGroupRequest {
    pub security_group_id: Uuid,
}

// Jobs

#[derive(Debug, Serialize, Deserialize)]
pub struct Job {
    pub id: Uuid,
    pub job_type: String,
    pub status: String,
    pub description: Option<String>,
    pub resource_id: Option<Uuid>,
    pub progress: Option<i32>,
    pub result: Option<serde_json::Value>,
    pub error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

// VM resize

#[derive(Debug, Serialize, Deserialize)]
pub struct VmResizeRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desired_vcpus: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desired_ram: Option<i64>,
}

// Disk resize

#[derive(Debug, Serialize, Deserialize)]
pub struct DiskResizeRequest {
    pub new_size_bytes: i64,
}

// VM disks

#[derive(Debug, Serialize, Deserialize)]
pub struct AttachDiskRequest {
    pub storage_object_id: Uuid,
    pub logical_name: Option<String>,
    pub boot_order: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limiter: Option<RateLimiterConfig>,
}

/// I/O limits for a disk or NIC: a token bucket each for bytes and for
/// operations (disk requests or NIC packets).
#[derive(Debug, Serialize, Deserialize)]
pub struct RateLimiterConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bandwidth: Option<TokenBucket>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ops: Option<TokenBucket>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TokenBucket {
    pub size: i64,
    /// Milliseconds the bucket takes to refill from empty.
    pub refill_time: i64,
}

impl RateLimiterConfig {
    /// Limits of `bandwidth` bytes and `ops` operations per second, or `None`
    /// when neither is set.
    pub fn per_second(bandwidth: Option<i64>, ops: Option<i64>) -> Option<Self> {
        let bucket = |size| TokenBucket {
            size,
            refill_time: 1000,
        };
        (bandwidth.is_some() || ops.is_some()).then(|| RateLimiterConfig {
            bandwidth: bandwidth.map(bucket),
            ops: ops.map(bucket),
        })
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct VmDisk {
    pub id: Uuid,
    pub vm_id: Uuid,
    pub storage_object_id: Option<Uuid>,
    pub logical_name: String,
    pub device_path: String,
    pub boot_order: Option<i32>,
    pub read_only: bool,
    pub direct: bool,
    pub vhost_user: bool,
    pub vhost_socket: Option<String>,
    pub num_queues: i32,
    pub queue_size: i32,
    pub rate_limiter: Option<serde_json::Value>,
    pub rate_limit_group: Option<String>,
    pub pci_segment: i32,
    pub serial_number: Option<String>,
    pub config: serde_json::Value,
}

// Network interfaces

#[derive(Debug, Serialize, Deserialize)]
pub struct NetworkInterface {
    pub id: Uuid,
    pub vm_id: Uuid,
    pub network_id: Option<Uuid>,
    pub device_id: String,
    pub tap_name: Option<String>,
    pub mac_address: Option<String>,
    pub ip_address: Option<String>,
    pub mtu: i32,
    pub interface_type: String,
    pub num_queues: i32,
    pub queue_size: i32,
    pub offload_tso: bool,
    pub offload_ufo: bool,
    pub offload_csum: bool,
}

#[derive(Debug, Serialize)]
pub struct HotplugNicRequest {
    /// Unique device ID for the new NIC (e.g. "net1"). Auto-generated if empty.
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ip: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mac: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tap: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mtu: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offload_tso: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offload_ufo: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offload_csum: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limiter: Option<RateLimiterConfig>,
}

// Snapshots

#[derive(Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub id: Uuid,
    pub vm_id: Uuid,
    pub storage_object_id: Uuid,
    pub name: String,
    pub status: String,
    pub created_at: String,
}

#[derive(Debug, Serialize)]
pub struct CreateSnapshotRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_pool_id: Option<Uuid>,
}

#[derive(Debug, Serialize)]
pub struct RestoreRequest {
    pub snapshot_id: Uuid,
}

// Backups

#[derive(Debug, Serialize, Deserialize)]
pub struct Backup {
    pub id: Uuid,
    pub name: String,
    pub backup_type: String,
    pub status: String,
    pub vm_id: Option<Uuid>,
    pub snapshot_id: Option<Uuid>,
    pub storage_object_id: Uuid,
    pub error_message: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub database_name: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CreateBackupRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_pool_id: Option<Uuid>,
    pub backup_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vm_id: Option<Uuid>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CopyBackupRequest {
    pub storage_pool_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CopyBackupResponse {
    pub job_id: Uuid,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RestoreBackupResponse {
    pub backup_id: Uuid,
    pub backup_type: String,
    pub vm_id: Option<Uuid>,
    pub database_name: Option<String>,
}

// Storage pool import

#[derive(Debug, Serialize, Deserialize)]
pub struct ImportToPoolRequest {
    pub name: String,
    pub image_ref: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ImportToPoolResponse {
    pub job_id: Uuid,
    pub storage_object_id: Uuid,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CreateDiskRequest {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    #[serde(default)]
    pub preallocate: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CreateDiskResponse {
    pub storage_object_id: Uuid,
    pub job_id: Option<Uuid>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RegisterLunRequest {
    pub name: String,
    pub lun: u32,
    pub size_bytes: i64,
}

// Sandboxes

#[derive(Debug, Serialize, Deserialize)]
pub struct Sandbox {
    pub id: Uuid,
    pub vm_id: Uuid,
    pub vm_template_id: Option<Uuid>,
    pub name: String,
    pub status: String,
    pub idle_timeout_secs: i32,
    pub last_activity_at: String,
    pub error_message: Option<String>,
    pub created_at: String,
    pub ip_address: Option<String>,
    pub vm_status: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct NewSandbox {
    pub name: String,
    pub vm_template_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_timeout_secs: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_type_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_id: Option<Uuid>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CreateSandboxResponse {
    pub id: Uuid,
    pub vm_id: Uuid,
    pub job_id: Uuid,
}

#[derive(Debug, Serialize)]
pub struct ForkSandboxRequest {
    pub count: u32,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SandboxPool {
    pub id: Uuid,
    pub vm_template_id: Uuid,
    pub vm_template_name: String,
    pub min_ready: i32,
    pub fork: bool,
    pub seed_hosts: i32,
    pub seeds: Vec<SandboxPoolSeed>,
    pub current_ready: i64,
    pub current_provisioning: i64,
    pub current_error: i64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SandboxPoolSeed {
    pub vm_id: Uuid,
    pub host_id: Option<Uuid>,
    pub status: String,
}

#[derive(Debug, Serialize)]
pub struct ConfigureSandboxPoolRequest {
    pub min_ready: i32,
    pub fork: bool,
    pub seed_hosts: i32,
}

// Lifecycle Hooks

#[derive(Debug, Serialize, Deserialize)]
pub struct LifecycleHook {
    pub id: Uuid,
    pub name: String,
    pub url: String,
    pub secret: Option<String>,
    pub scope: String,
    pub scope_value: Option<String>,
    pub events: Vec<String>,
    pub active: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Serialize)]
pub struct NewLifecycleHook {
    pub name: String,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
    pub scope: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_value: Option<String>,
    #[serde(default)]
    pub events: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct UpdateLifecycleHook {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub secret: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(
        default,
        with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub scope_value: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub events: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active: Option<bool>,
}

// Audit Logs

#[derive(Debug, Serialize, Deserialize)]
pub struct AuditLog {
    pub id: Uuid,
    pub action: String,
    pub resource_type: String,
    pub resource_id: Uuid,
    pub resource_name: Option<String>,
    pub metadata: Option<serde_json::Value>,
    pub created_at: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct HookExecution {
    pub id: Uuid,
    pub hook_id: Uuid,
    pub vm_id: Uuid,
    pub previous_status: String,
    pub new_status: String,
    pub status: String,
    pub attempt_count: i32,
    pub max_attempts: i32,
    pub payload: serde_json::Value,
    pub response_status: Option<i32>,
    pub last_error: Option<String>,
    pub created_at: String,
    pub delivered_at: Option<String>,
}
