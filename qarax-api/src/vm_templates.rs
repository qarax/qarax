use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::vms::{BootMode, CpuTopology, Hypervisor, ImageBoot, NewVmNetwork};

fn empty_json_object() -> serde_json::Value {
    serde_json::json!({})
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct VmTemplate {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub hypervisor: Option<Hypervisor>,
    pub boot_vcpus: Option<i32>,
    pub max_vcpus: Option<i32>,
    pub cpu_topology: Option<CpuTopology>,
    pub kvm_hyperv: Option<bool>,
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
    pub image_ref: Option<String>,
    /// How its VMs boot `image_ref`, unless the request to create one says:
    /// through OverlayBD when neither does. Needs `image_ref`.
    pub image_boot: Option<ImageBoot>,
    pub cloud_init_user_data: Option<String>,
    pub cloud_init_meta_data: Option<String>,
    pub cloud_init_network_config: Option<String>,
    pub network_id: Option<Uuid>,
    pub networks: Option<Vec<NewVmNetwork>>,
    pub config: serde_json::Value,
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema, Default)]
pub struct NewVmTemplate {
    pub name: String,
    pub description: Option<String>,
    pub hypervisor: Option<Hypervisor>,
    pub boot_vcpus: Option<i32>,
    pub max_vcpus: Option<i32>,
    pub cpu_topology: Option<CpuTopology>,
    pub kvm_hyperv: Option<bool>,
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
    pub image_ref: Option<String>,
    /// How its VMs boot `image_ref`, unless the request to create one says:
    /// through OverlayBD when neither does. Needs `image_ref`.
    pub image_boot: Option<ImageBoot>,
    pub cloud_init_user_data: Option<String>,
    pub cloud_init_meta_data: Option<String>,
    pub cloud_init_network_config: Option<String>,
    pub network_id: Option<Uuid>,
    pub networks: Option<Vec<NewVmNetwork>>,
    #[serde(
        default = "empty_json_object",
        skip_serializing_if = "serde_json::Value::is_null"
    )]
    pub config: serde_json::Value,
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct CreateVmTemplateFromVmRequest {
    pub name: String,
    pub description: Option<String>,
}
