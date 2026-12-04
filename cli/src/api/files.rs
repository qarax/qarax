//! The files in a guest, under the path of its VM or its sandbox (`base`:
//! `/vms/{id}` or `/sandboxes/{id}`).

use crate::client::Client;

use super::models::FileInfo;

/// The regular file at `path`, as raw bytes to read as they come.
pub async fn read(client: &Client, base: &str, path: &str) -> anyhow::Result<reqwest::Response> {
    client
        .get_response_query(&format!("{base}/files"), &[("path", path)])
        .await
}

/// Write `body` to the file at `path`, with the permission bits `mode`, or
/// else those of the file it replaces.
pub async fn write(
    client: &Client,
    base: &str,
    path: &str,
    mode: Option<u32>,
    body: reqwest::Body,
) -> anyhow::Result<FileInfo> {
    let mode = mode.map(|mode| format!("{mode:o}"));
    let mut query = vec![("path", path)];
    if let Some(mode) = &mode {
        query.push(("mode", mode));
    }
    client
        .put_body(&format!("{base}/files"), &query, body)
        .await
}
