use serde::{Deserialize, Serialize};
use strum_macros::{Display, EnumString};
use utoipa::ToSchema;
use uuid::Uuid;

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct StorageObject {
    pub id: Uuid,
    pub name: String,
    pub storage_pool_id: Uuid,
    pub object_type: StorageObjectType,
    pub size_bytes: i64,
    pub config: serde_json::Value,
    pub parent_id: Option<Uuid>,
    /// The VM that made this object for itself, which it goes with: when the
    /// VM is deleted, so is the object, unless something still refers to it.
    pub owner_vm_id: Option<Uuid>,
}

#[derive(Deserialize, Serialize, Debug, Clone, Eq, PartialEq, EnumString, Display, ToSchema)]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type))]
#[cfg_attr(feature = "sqlx", sqlx(rename_all = "SCREAMING_SNAKE_CASE"))]
#[cfg_attr(feature = "sqlx", sqlx(type_name = "storage_object_type"))]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
#[cfg_attr(
    feature = "clap",
    derive(clap::ValueEnum),
    value(rename_all = "snake_case")
)]
pub enum StorageObjectType {
    Disk,
    Kernel,
    Initrd,
    Iso,
    Snapshot,
    DatabaseBackup,
    OciImage,
    /// Persistent writable upper layer (upper.data + upper.index) for a
    /// linked-persistent OverlayBD VM. Stored on a Local or NFS pool.
    /// Config JSON: {"upper_data": "/path/to/uuid.upper.data", "upper_index": "/path/to/uuid.upper.index"}
    OverlaybdUpper,
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct NewStorageObject {
    pub name: String,
    /// Storage pool to place this object in. If omitted, a random active pool is chosen.
    pub storage_pool_id: Option<Uuid>,
    pub object_type: StorageObjectType,
    pub size_bytes: i64,

    #[serde(default)]
    pub config: serde_json::Value,

    pub parent_id: Option<Uuid>,
}

/// Extract the path from a storage object's config JSONB field.
/// Expected format: {"path": "/var/lib/qarax/images/vmlinux"}
/// How a disk object's image is read, recorded in its config as `format`.
///
/// A file-backed disk's format is recorded before any guest has used the
/// image, either when it is created or the first time it is used, and never
/// probed again: a guest can write the start of its raw disk, so probing on
/// every use would let it turn the disk into a qcow2 one, claiming any size.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(
    feature = "clap",
    derive(clap::ValueEnum),
    value(rename_all = "lowercase")
)]
pub enum ImageFormat {
    Raw,
    Qcow2,
}

impl ImageFormat {
    /// The format recorded in a storage object's `config`, if any.
    pub fn recorded_in(config: &serde_json::Value) -> Result<Option<Self>, serde_json::Error> {
        config.get("format").map(Self::deserialize).transpose()
    }
}
