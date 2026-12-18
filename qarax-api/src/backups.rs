use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use strum_macros::{Display, EnumString};
use utoipa::ToSchema;
use uuid::Uuid;

#[derive(Deserialize, Serialize, Debug, Clone, Eq, PartialEq, EnumString, Display, ToSchema)]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type))]
#[cfg_attr(feature = "sqlx", sqlx(rename_all = "SCREAMING_SNAKE_CASE"))]
#[cfg_attr(feature = "sqlx", sqlx(type_name = "backup_type"))]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
#[cfg_attr(
    feature = "clap",
    derive(clap::ValueEnum),
    value(rename_all = "snake_case")
)]
pub enum BackupType {
    Vm,
    Database,
}

#[derive(Deserialize, Serialize, Debug, Clone, Eq, PartialEq, EnumString, Display, ToSchema)]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type))]
#[cfg_attr(feature = "sqlx", sqlx(rename_all = "SCREAMING_SNAKE_CASE"))]
#[cfg_attr(feature = "sqlx", sqlx(type_name = "backup_status"))]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum BackupStatus {
    Creating,
    Ready,
    Failed,
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct Backup {
    pub id: Uuid,
    pub name: String,
    pub backup_type: BackupType,
    pub status: BackupStatus,
    pub vm_id: Option<Uuid>,
    pub snapshot_id: Option<Uuid>,
    pub storage_object_id: Uuid,
    pub error_message: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Serialize, Debug, Deserialize, ToSchema)]
pub struct CreateBackupRequest {
    /// Human-readable backup name. Defaults to a generated name when omitted.
    pub name: Option<String>,
    /// Preferred storage pool for the backup artifact.
    pub storage_pool_id: Option<Uuid>,
    /// Backup type to create.
    pub backup_type: BackupType,
    /// VM to back up when `backup_type=vm`.
    pub vm_id: Option<Uuid>,
}

#[derive(Deserialize, Debug, Serialize, ToSchema)]
pub struct RestoreBackupResponse {
    pub backup_id: Uuid,
    pub backup_type: BackupType,
    pub vm_id: Option<Uuid>,
    pub database_name: Option<String>,
}

#[derive(Serialize, Debug, Deserialize, ToSchema)]
pub struct CopyBackupRequest {
    /// The storage pool to copy the backup to: a Local or NFS pool other than
    /// the backup's, attached to an UP host.
    pub storage_pool_id: Uuid,
    /// The copy's name. Defaults to the backup's, with "-copy" after it.
    pub name: Option<String>,
}

#[derive(Deserialize, Debug, Serialize, ToSchema)]
pub struct CopyBackupResponse {
    /// The job that copies the backup. Once it completes, its result holds
    /// the copy's `backup_id`.
    pub job_id: Uuid,
}
