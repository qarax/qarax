//! The files in a VM's guest, read and written through its guest agent, for
//! sandboxes and VMs alike.

use std::time::Duration;

use axum::{
    Extension,
    body::Body,
    extract::{Path, Query},
    response::Response,
};
use futures::StreamExt;
use guest_protocol as proto;
use http::{StatusCode, header, response::Builder};
use tracing::instrument;
use uuid::Uuid;

use super::guest::{Activity, sandbox_guest, vm_guest};
use crate::{
    App,
    errors::Error,
    guest::Guest,
    handlers::{ApiResponse, Result},
    model::files::{self, FileBytes, FileInfo, FileQuery, WriteFileQuery},
};

/// The file's bytes; with `activity`, which lasts until they are sent.
async fn read(guest: &Guest, query: FileQuery, activity: Option<Activity>) -> Result<Response> {
    let (info, bytes) = guest.read_file(query.into_path()?).await?;
    let body = bytes.map(move |chunk| {
        let _activity = &activity;
        chunk
    });
    described(Response::builder(), &info)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body(Body::from_stream(body))
        .map_err(response_error)
}

async fn stat(guest: &Guest, query: FileQuery) -> Result<Response> {
    let stat = proto::Op::Stat(proto::FilePath {
        path: query.into_path()?,
    });
    let info: proto::FileInfo = guest.call(stat, Duration::ZERO).await?;
    described(Response::builder(), &info)
        .header(header::CONTENT_LENGTH, info.size)
        .body(Body::empty())
        .map_err(response_error)
}

async fn write(guest: &Guest, query: WriteFileQuery, body: Body) -> Result<ApiResponse<FileInfo>> {
    let write = proto::WriteFile::try_from(query)?;
    let info = guest.write_file(write, body.into_data_stream()).await?;
    Ok(ApiResponse {
        data: files::file_info(info),
        code: StatusCode::OK,
    })
}

/// `response` with the headers that say what a file is.
fn described(response: Builder, info: &proto::FileInfo) -> Builder {
    let file = files::file_info(info.clone());
    response
        .status(StatusCode::OK)
        .header("x-qarax-file-kind", file.kind.as_str())
        .header("x-qarax-file-size", file.size)
        .header("x-qarax-file-mode", file.mode)
        .header(
            header::LAST_MODIFIED,
            file.modified
                .format("%a, %d %b %Y %H:%M:%S GMT")
                .to_string(),
        )
}

fn response_error(e: http::Error) -> Error {
    tracing::error!(error = %e, "building a file response");
    Error::InternalServerError
}

/// Read a file
///
/// The regular file at `path` in the sandbox's guest, raw, to its end as it is
/// read. The headers say what it was when the read began: its size
/// (`x-qarax-file-size`), kind (`x-qarax-file-kind`), mode
/// (`x-qarax-file-mode`) and when it last changed (`last-modified`).
#[utoipa::path(
    get,
    path = "/v1/sandboxes/{sandbox_id}/files",
    operation_id = "read_file",
    params(("sandbox_id" = uuid::Uuid, Path, description = "Sandbox unique identifier"), FileQuery),
    responses(
        (status = 200, description = "The file's bytes", content_type = "application/octet-stream", body = String),
        (status = 404, description = "Sandbox not found, or nothing is at the path"),
        (status = 409, description = "The sandbox is not ready, the guest can't do it (a directory, a read-only filesystem, a full disk), or its guest agent is older than this qarax"),
        (status = 422, description = "The path is not absolute"),
        (status = 502, description = "The guest agent failed, or its node did"),
        (status = 503, description = "The guest agent doesn't answer yet, as while its VM boots: try again"),
        (status = 504, description = "The guest agent did not answer in time")
    ),
    tag = "sandboxes"
)]
#[instrument(skip(env))]
pub async fn sandbox_read_file(
    Extension(env): Extension<App>,
    Path(sandbox_id): Path<Uuid>,
    Query(query): Query<FileQuery>,
) -> Result<Response> {
    let (guest, activity) = sandbox_guest(&env, sandbox_id).await?;
    read(&guest, query, Some(activity)).await
}

/// Describe a file
///
/// What is at `path` in the sandbox's guest, following symlinks, in the
/// headers a read of it would have, with its size as `content-length`.
#[utoipa::path(
    head,
    path = "/v1/sandboxes/{sandbox_id}/files",
    operation_id = "stat_file",
    params(("sandbox_id" = uuid::Uuid, Path, description = "Sandbox unique identifier"), FileQuery),
    responses(
        (status = 200, description = "What is at the path, in the headers"),
        (status = 404, description = "Sandbox not found, or nothing is at the path"),
        (status = 409, description = "The sandbox is not ready, the guest can't do it (a directory, a read-only filesystem, a full disk), or its guest agent is older than this qarax"),
        (status = 422, description = "The path is not absolute"),
        (status = 502, description = "The guest agent failed, or its node did"),
        (status = 503, description = "The guest agent doesn't answer yet, as while its VM boots: try again"),
        (status = 504, description = "The guest agent did not answer in time")
    ),
    tag = "sandboxes"
)]
#[instrument(skip(env))]
pub async fn sandbox_stat_file(
    Extension(env): Extension<App>,
    Path(sandbox_id): Path<Uuid>,
    Query(query): Query<FileQuery>,
) -> Result<Response> {
    let (guest, _activity) = sandbox_guest(&env, sandbox_id).await?;
    stat(&guest, query).await
}

/// Write a file
///
/// Replaces the file at `path` in the sandbox's guest with the request's body,
/// or creates it and its missing parent directories. The new file takes the
/// path's place at once, and only once the whole body has arrived: a
/// request that fails midway leaves the path as it was.
#[utoipa::path(
    put,
    path = "/v1/sandboxes/{sandbox_id}/files",
    operation_id = "write_file",
    params(("sandbox_id" = uuid::Uuid, Path, description = "Sandbox unique identifier"), WriteFileQuery),
    request_body(content = inline(FileBytes), content_type = "application/octet-stream", description = "The file's bytes"),
    responses(
        (status = 200, description = "The file written", body = FileInfo),
        (status = 404, description = "Sandbox not found, or nothing is at the path"),
        (status = 409, description = "The sandbox is not ready, the guest can't do it (a directory, a read-only filesystem, a full disk), or its guest agent is older than this qarax"),
        (status = 422, description = "The path is not absolute"),
        (status = 502, description = "The guest agent failed, or its node did"),
        (status = 503, description = "The guest agent doesn't answer yet, as while its VM boots: try again"),
        (status = 504, description = "The guest agent did not answer in time")
    ),
    tag = "sandboxes"
)]
#[instrument(skip(env, body))]
pub async fn sandbox_write_file(
    Extension(env): Extension<App>,
    Path(sandbox_id): Path<Uuid>,
    Query(query): Query<WriteFileQuery>,
    body: Body,
) -> Result<ApiResponse<FileInfo>> {
    let (guest, _activity) = sandbox_guest(&env, sandbox_id).await?;
    write(&guest, query, body).await
}

/// Read a file
///
/// The regular file at `path` in the VM's guest, raw, to its end as it is
/// read. The headers say what it was when the read began: its size
/// (`x-qarax-file-size`), kind (`x-qarax-file-kind`), mode
/// (`x-qarax-file-mode`) and when it last changed (`last-modified`).
#[utoipa::path(
    get,
    path = "/v1/vms/{vm_id}/files",
    operation_id = "read_file",
    params(("vm_id" = uuid::Uuid, Path, description = "VM unique identifier"), FileQuery),
    responses(
        (status = 200, description = "The file's bytes", content_type = "application/octet-stream", body = String),
        (status = 404, description = "VM not found, or nothing is at the path"),
        (status = 409, description = "The VM is not running, the guest can't do it (a directory, a read-only filesystem, a full disk), or its guest agent is older than this qarax"),
        (status = 422, description = "The path is not absolute, or the VM has no guest agent"),
        (status = 502, description = "The guest agent failed, or its node did"),
        (status = 503, description = "The guest agent doesn't answer yet, as while its VM boots: try again"),
        (status = 504, description = "The guest agent did not answer in time")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn vm_read_file(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
    Query(query): Query<FileQuery>,
) -> Result<Response> {
    let guest = vm_guest(&env, vm_id).await?;
    read(&guest, query, None).await
}

/// Describe a file
///
/// What is at `path` in the VM's guest, following symlinks, in the
/// headers a read of it would have, with its size as `content-length`.
#[utoipa::path(
    head,
    path = "/v1/vms/{vm_id}/files",
    operation_id = "stat_file",
    params(("vm_id" = uuid::Uuid, Path, description = "VM unique identifier"), FileQuery),
    responses(
        (status = 200, description = "What is at the path, in the headers"),
        (status = 404, description = "VM not found, or nothing is at the path"),
        (status = 409, description = "The VM is not running, the guest can't do it (a directory, a read-only filesystem, a full disk), or its guest agent is older than this qarax"),
        (status = 422, description = "The path is not absolute, or the VM has no guest agent"),
        (status = 502, description = "The guest agent failed, or its node did"),
        (status = 503, description = "The guest agent doesn't answer yet, as while its VM boots: try again"),
        (status = 504, description = "The guest agent did not answer in time")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn vm_stat_file(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
    Query(query): Query<FileQuery>,
) -> Result<Response> {
    let guest = vm_guest(&env, vm_id).await?;
    stat(&guest, query).await
}

/// Write a file
///
/// Replaces the file at `path` in the VM's guest with the request's body,
/// or creates it and its missing parent directories. The new file takes the
/// path's place at once, and only once the whole body has arrived: a
/// request that fails midway leaves the path as it was.
#[utoipa::path(
    put,
    path = "/v1/vms/{vm_id}/files",
    operation_id = "write_file",
    params(("vm_id" = uuid::Uuid, Path, description = "VM unique identifier"), WriteFileQuery),
    request_body(content = inline(FileBytes), content_type = "application/octet-stream", description = "The file's bytes"),
    responses(
        (status = 200, description = "The file written", body = FileInfo),
        (status = 404, description = "VM not found, or nothing is at the path"),
        (status = 409, description = "The VM is not running, the guest can't do it (a directory, a read-only filesystem, a full disk), or its guest agent is older than this qarax"),
        (status = 422, description = "The path is not absolute, or the VM has no guest agent"),
        (status = 502, description = "The guest agent failed, or its node did"),
        (status = 503, description = "The guest agent doesn't answer yet, as while its VM boots: try again"),
        (status = 504, description = "The guest agent did not answer in time")
    ),
    tag = "vms"
)]
#[instrument(skip(env, body))]
pub async fn vm_write_file(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
    Query(query): Query<WriteFileQuery>,
    body: Body,
) -> Result<ApiResponse<FileInfo>> {
    let guest = vm_guest(&env, vm_id).await?;
    write(&guest, query, body).await
}
