use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use strum_macros::{Display, EnumString};
use utoipa::ToSchema;
use uuid::Uuid;

#[derive(Deserialize, Serialize, Debug, Clone, Eq, PartialEq, EnumString, Display, ToSchema)]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type))]
#[cfg_attr(feature = "sqlx", sqlx(rename_all = "SCREAMING_SNAKE_CASE"))]
#[cfg_attr(feature = "sqlx", sqlx(type_name = "snapshot_status"))]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum SnapshotStatus {
    Creating,
    Ready,
    Failed,
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct Snapshot {
    pub id: Uuid,
    pub vm_id: Uuid,
    pub storage_object_id: Uuid,
    pub name: String,
    pub status: SnapshotStatus,
    /// The last step of the VM's journal that had returned when the snapshot
    /// was taken: the snapshot holds what the steps up to it did.
    pub journal_step: i64,
    pub created_at: DateTime<Utc>,
}
