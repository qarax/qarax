use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use strum_macros::{Display, EnumString};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::vms::VmStatus;

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct Sandbox {
    pub id: Uuid,
    pub vm_id: Uuid,
    pub vm_template_id: Option<Uuid>,
    pub name: String,
    pub status: SandboxStatus,
    pub idle_timeout_secs: i32,
    pub last_activity_at: DateTime<Utc>,
    pub error_message: Option<String>,
    pub created_at: DateTime<Utc>,
    // Enriched fields joined from vms table
    pub ip_address: Option<String>,
    pub vm_status: Option<VmStatus>,
}

/// `provisioning` until its VM runs and its guest agent answers, then
/// `ready`, when `exec` works; `error` (see `error_message`) if it
/// doesn't get there, and `destroying` while it is deleted.
#[derive(Deserialize, Serialize, Debug, Clone, Eq, PartialEq, EnumString, Display, ToSchema)]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type))]
#[cfg_attr(feature = "sqlx", sqlx(rename_all = "SCREAMING_SNAKE_CASE"))]
#[cfg_attr(feature = "sqlx", sqlx(type_name = "sandbox_status"))]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum SandboxStatus {
    Provisioning,
    Ready,
    Error,
    Destroying,
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct NewSandbox {
    pub name: String,
    pub vm_template_id: Uuid,
    pub idle_timeout_secs: Option<i32>,
    pub instance_type_id: Option<Uuid>,
    pub network_id: Option<Uuid>,
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct CreateSandboxResponse {
    pub id: Uuid,
    pub vm_id: Uuid,
    pub job_id: Uuid,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, ToSchema)]
pub struct ForkSandboxRequest {
    /// How many forks to make, from 1 to 16 (default 1).
    pub count: Option<u32>,
}
