//! Files in a VM's guest, which its guest agent reads and writes (see
//! [`crate::guest`]).

use chrono::DateTime;
use guest_protocol as proto;
use serde::Deserialize;
use utoipa::{IntoParams, ToSchema};

use crate::errors::Error;
pub use qarax_api::files::{FileInfo, FileKind};

/// The API's view of what the guest agent reports is at a path.
pub fn file_info(info: proto::FileInfo) -> FileInfo {
    {
        FileInfo {
            kind: match info.kind {
                proto::FileKind::File => FileKind::File,
                proto::FileKind::Directory => FileKind::Directory,
                proto::FileKind::Other => FileKind::Other,
            },
            size: info.size,
            mode: mode(info.mode),
            modified: DateTime::from_timestamp_millis(info.modified_ms as i64).unwrap_or_default(),
        }
    }
}

/// Permission bits as the API gives them.
pub fn mode(bits: u32) -> String {
    format!("{bits:04o}")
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
