use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use strum_macros::{Display, EnumString};
use utoipa::ToSchema;
use uuid::Uuid;

#[derive(Serialize, Deserialize, Debug, Clone, Display, EnumString, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
#[cfg_attr(
    feature = "clap",
    derive(clap::ValueEnum),
    value(rename_all = "snake_case")
)]
pub enum AuditAction {
    Create,
    Update,
    Delete,
    Start,
    Stop,
    ForceStop,
    Pause,
    Resume,
    Deploy,
    Init,
    Migrate,
    Restore,
    AttachDisk,
    RemoveDisk,
    AddNic,
    RemoveNic,
    Resize,
    Commit,
    CreateSnapshot,
    RestoreSnapshot,
    CreateTemplate,
    NodeUpgrade,
    Evacuate,
}

#[derive(Serialize, Deserialize, Debug, Clone, Display, EnumString, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
#[cfg_attr(
    feature = "clap",
    derive(clap::ValueEnum),
    value(rename_all = "snake_case")
)]
pub enum AuditResourceType {
    Vm,
    Host,
    StoragePool,
    StorageObject,
    Network,
    SecurityGroup,
    BootSource,
    VmTemplate,
    InstanceType,
    LifecycleHook,
    Transfer,
    Sandbox,
    Backup,
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct AuditLog {
    pub id: Uuid,
    pub action: AuditAction,
    pub resource_type: AuditResourceType,
    pub resource_id: Uuid,
    pub resource_name: Option<String>,
    pub metadata: Option<serde_json::Value>,
    pub created_at: DateTime<Utc>,
}
