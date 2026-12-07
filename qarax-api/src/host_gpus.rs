use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct HostGpu {
    pub id: Uuid,
    pub host_id: Uuid,
    pub pci_address: String,
    pub model: Option<String>,
    pub vendor: Option<String>,
    pub vram_bytes: Option<i64>,
    pub iommu_group: i32,
    pub numa_node: i32,
    pub vm_id: Option<Uuid>,
    pub discovered_at: Option<chrono::DateTime<chrono::Utc>>,
    pub updated_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Typed accelerator_config from instance types / VM requests
#[derive(Serialize, Deserialize, Debug, Clone, Default, ToSchema)]
pub struct AcceleratorConfig {
    pub gpu_count: i32,
    #[serde(default)]
    pub gpu_vendor: Option<String>,
    #[serde(default)]
    pub gpu_model: Option<String>,
    #[serde(default)]
    pub min_vram_bytes: Option<i64>,
    /// When true (default), pin the VM to the NUMA node(s) local to its allocated GPU(s).
    #[serde(default = "default_true")]
    pub prefer_local_numa: bool,
}

fn default_true() -> bool {
    true
}

/// Typed numa_config from instance types / VM requests
#[derive(Serialize, Deserialize, Debug, Clone, Default, ToSchema)]
pub struct NumaConfig {
    /// Explicitly request a specific host NUMA node (0-indexed). Overrides GPU-local NUMA.
    #[serde(default)]
    pub numa_node: Option<i32>,
}

impl NumaConfig {
    pub fn from_value(value: &serde_json::Value) -> Option<Self> {
        if value.is_null() || value.as_object().map(|o| o.is_empty()).unwrap_or(true) {
            return None;
        }
        serde_json::from_value(value.clone()).ok()
    }
}

impl AcceleratorConfig {
    pub fn from_value(value: &serde_json::Value) -> Option<Self> {
        if value.is_null() || value.as_object().map(|o| o.is_empty()).unwrap_or(true) {
            return None;
        }
        serde_json::from_value(value.clone()).ok()
    }
}
