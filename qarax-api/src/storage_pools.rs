use serde::{Deserialize, Serialize};
use strum_macros::{Display, EnumString};
use utoipa::ToSchema;
use uuid::Uuid;

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct StoragePool {
    pub id: Uuid,
    pub name: String,
    pub pool_type: StoragePoolType,
    pub status: StoragePoolStatus,
    pub config: serde_json::Value,
    pub capacity_bytes: Option<i64>,
    pub allocated_bytes: Option<i64>,
}

#[derive(Deserialize, Serialize, Debug, Clone, Eq, PartialEq, EnumString, Display, ToSchema)]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type))]
#[cfg_attr(feature = "sqlx", sqlx(rename_all = "SCREAMING_SNAKE_CASE"))]
#[cfg_attr(feature = "sqlx", sqlx(type_name = "storage_pool_type"))]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum StoragePoolType {
    Local,
    Nfs,
    #[cfg_attr(feature = "sqlx", sqlx(rename = "OVERLAYBD"))]
    #[serde(alias = "overlaybd")]
    OverlayBd,
    Block,
}

impl StoragePoolType {
    /// Whether this pool type represents shared storage accessible from multiple hosts.
    ///
    /// NFS pools are accessible from multiple hosts at the same path.
    /// OverlayBD pools are backed by a shared OCI registry.
    /// BLOCK pools are iSCSI targets, reachable from any initiator on the network.
    /// Local pools are host-specific and must be attached explicitly.
    pub fn is_shared(&self) -> bool {
        matches!(
            self,
            StoragePoolType::Nfs | StoragePoolType::OverlayBd | StoragePoolType::Block
        )
    }

    /// Whether VMs using this pool type can be live-migrated.
    pub fn supports_live_migration(&self) -> bool {
        self.is_shared()
    }
}

#[derive(Deserialize, Serialize, Debug, Clone, Eq, PartialEq, EnumString, Display, ToSchema)]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type))]
#[cfg_attr(feature = "sqlx", sqlx(rename_all = "SCREAMING_SNAKE_CASE"))]
#[cfg_attr(feature = "sqlx", sqlx(type_name = "storage_pool_status"))]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum StoragePoolStatus {
    Active,
    Inactive,
    Error,
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct NewStoragePool {
    pub name: String,
    pub pool_type: StoragePoolType,

    #[serde(default)]
    pub config: serde_json::Value,

    pub capacity_bytes: Option<i64>,
}

/// A host a storage pool is attached to.
#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct PoolHost {
    pub host_id: Uuid,
    pub host_name: String,
}

#[derive(Serialize, Debug, Deserialize, ToSchema)]
pub struct AttachPoolHostRequest {
    pub host_id: Uuid,
}

#[derive(Serialize, Debug, Deserialize, ToSchema)]
pub struct ImportToPoolRequest {
    /// Human-readable name for the resulting storage object.
    pub name: String,
    /// OCI image reference (e.g. `public.ecr.aws/docker/library/alpine:latest`).
    pub image_ref: String,
}

#[derive(Deserialize, Serialize, ToSchema)]
pub struct ImportToPoolResponse {
    pub job_id: Uuid,
    pub storage_object_id: Uuid,
}

#[derive(Serialize, Debug, Deserialize, ToSchema)]
pub struct CreateDiskRequest {
    /// Human-readable name for the resulting storage object.
    pub name: String,
    /// Logical size of the disk in bytes. Required when no source_url is given.
    /// When source_url is provided, this is optional and, if set, is used as the
    /// initial reported size until the download completes and the actual size is known.
    pub size_bytes: Option<i64>,
    /// Optional URL to populate the disk from (e.g. a cloud image). When set the
    /// operation becomes async and returns 202 with a job_id.
    pub source_url: Option<String>,
    /// If true, use fallocate to reserve blocks upfront (default: sparse).
    #[serde(default)]
    pub preallocate: bool,
}

#[derive(Deserialize, Serialize, ToSchema)]
pub struct CreateDiskResponse {
    pub storage_object_id: Uuid,
    /// Only present when source_url was supplied and the operation is async.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<Uuid>,
}

#[derive(Serialize, Debug, Deserialize, ToSchema)]
pub struct RegisterLunRequest {
    /// Human-readable name for the resulting storage object.
    pub name: String,
    /// LUN number exported by the iSCSI target for this disk.
    pub lun: u32,
    /// Logical size of the LUN in bytes. Informational (reported back to clients).
    pub size_bytes: i64,
}
