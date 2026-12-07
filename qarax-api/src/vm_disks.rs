use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::network_interfaces::RateLimiterConfig;

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct VmDisk {
    pub id: Uuid,
    pub vm_id: Uuid,
    pub storage_object_id: Option<Uuid>, // Optional for vhost-user
    pub logical_name: String,            // Device name for Cloud Hypervisor (e.g. "vda", "rootfs")
    pub device_path: String,             // Device path in guest
    pub boot_order: Option<i32>,
    pub read_only: bool,

    // Direct I/O
    pub direct: bool,

    // vhost-user configuration
    pub vhost_user: bool,
    pub vhost_socket: Option<String>,

    // Performance
    pub num_queues: i32,
    pub queue_size: i32,
    pub rate_limiter: Option<RateLimiterConfig>,
    pub rate_limit_group: Option<String>,

    // PCI configuration
    pub pci_segment: i32,
    pub serial_number: Option<String>,

    // Legacy config
    pub config: serde_json::Value,

    /// For OverlayBD disks: ID of the OverlaybdUpper StorageObject holding the
    /// persistent upper layer (upper.data + upper.index) on a Local or NFS pool.
    /// None = ephemeral (deleted on VM stop); Some = persistent across VM delete.
    pub upper_storage_object_id: Option<Uuid>,
}
