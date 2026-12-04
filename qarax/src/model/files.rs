//! Files in a VM's guest, which its guest agent reads and writes (see
//! [`crate::guest`]).

use chrono::{DateTime, Utc};
use guest_protocol as proto;
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use crate::errors::Error;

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

impl From<proto::FileInfo> for FileInfo {
    fn from(info: proto::FileInfo) -> Self {
        FileInfo {
            kind: match info.kind {
                proto::FileKind::File => FileKind::File,
                proto::FileKind::Directory => FileKind::Directory,
                proto::FileKind::Other => FileKind::Other,
            },
            size: info.size,
            mode: format!("{:04o}", info.mode),
            modified: DateTime::from_timestamp_millis(info.modified_ms as i64).unwrap_or_default(),
        }
    }
}

/// A file's raw bytes, as a request body.
#[derive(ToSchema)]
#[schema(value_type = String, format = Binary)]
pub struct FileBytes(pub Vec<u8>);

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct FileQuery {
    /// The file's absolute path in the guest. A symlink is followed.
    pub path: String,
}

impl FileQuery {
    /// The path, once the guest agent would take it.
    pub fn into_path(self) -> Result<String, Error> {
        proto::check_path(&self.path).map_err(Error::UnprocessableEntity)?;
        Ok(self.path)
    }
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct WriteFileQuery {
    /// The file's absolute path in the guest. A symlink is followed, and
    /// missing parent directories are made.
    pub path: String,
    /// Its permission bits in octal, as chmod takes them, such as 755. By
    /// default those of the file it replaces, and 644 for a new file.
    pub mode: Option<String>,
}

impl TryFrom<WriteFileQuery> for proto::WriteFile {
    type Error = Error;

    fn try_from(query: WriteFileQuery) -> Result<Self, Error> {
        proto::check_path(&query.path).map_err(Error::UnprocessableEntity)?;
        let mode = query.mode.as_deref().map(parse_mode).transpose()?;
        Ok(proto::WriteFile {
            path: query.path,
            mode,
        })
    }
}

fn parse_mode(mode: &str) -> Result<u32, Error> {
    let invalid = || {
        Error::UnprocessableEntity(format!(
            "mode {mode:?} is not permission bits in octal, such as 644"
        ))
    };
    let bits = u32::from_str_radix(mode, 8).map_err(|_| invalid())?;
    proto::check_mode(bits).map_err(|_| invalid())?;
    Ok(bits)
}
