use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};
use strum_macros::{Display, EnumString};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::storage_objects::StorageObjectType;

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct Transfer {
    pub id: Uuid,
    pub name: String,
    pub transfer_type: TransferType,
    pub status: TransferStatus,
    pub source: String,
    pub storage_pool_id: Uuid,
    pub object_type: StorageObjectType,
    pub storage_object_id: Option<Uuid>,
    pub total_bytes: Option<i64>,
    pub transferred_bytes: i64,
    pub error_message: Option<String>,
    pub created_at: Option<NaiveDateTime>,
    pub updated_at: Option<NaiveDateTime>,
    pub started_at: Option<NaiveDateTime>,
    pub completed_at: Option<NaiveDateTime>,
}

#[derive(Deserialize, Serialize, Debug, Clone, Eq, PartialEq, EnumString, Display, ToSchema)]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type))]
#[cfg_attr(feature = "sqlx", sqlx(rename_all = "SCREAMING_SNAKE_CASE"))]
#[cfg_attr(feature = "sqlx", sqlx(type_name = "transfer_type"))]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum TransferType {
    Download,
    LocalCopy,
}

#[derive(Deserialize, Serialize, Debug, Clone, Eq, PartialEq, EnumString, Display, ToSchema)]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type))]
#[cfg_attr(feature = "sqlx", sqlx(rename_all = "SCREAMING_SNAKE_CASE"))]
#[cfg_attr(feature = "sqlx", sqlx(type_name = "transfer_status"))]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum TransferStatus {
    Pending,
    Running,
    Completed,
    Failed,
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct NewTransfer {
    pub name: String,
    pub source: String,
    pub object_type: StorageObjectType,
}
