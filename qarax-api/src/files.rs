use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// What is at a path in the guest.
#[derive(Serialize, Deserialize, Debug, ToSchema)]
pub struct FileInfo {
    pub kind: FileKind,
    pub size: u64,
    /// Its permission bits in octal, as chmod takes them, such as "0644".
    pub mode: String,
    /// When it last changed, by the guest's clock.
    pub modified: DateTime<Utc>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    File,
    Directory,
    /// A device, socket or FIFO.
    Other,
}

impl FileKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FileKind::File => "file",
            FileKind::Directory => "directory",
            FileKind::Other => "other",
        }
    }
}
