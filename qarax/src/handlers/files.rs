//! The files in a VM's guest, read and written through its guest agent.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    Extension,
    body::Body,
    extract::{Path, Query},
    response::Response,
};
use futures::{StreamExt, TryStreamExt};
use guest_protocol as proto;
use http::{StatusCode, header, response::Builder};
use sha2::{Digest, Sha256};
use tracing::instrument;
use uuid::Uuid;

use super::{
    guest::{Activity, vm_guest},
    journal::step,
};
use crate::{
    App,
    errors::Error,
    guest::Guest,
    handlers::{ApiResponse, Result},
    model::{
        files::{self, FileBytes, FileInfo, FileQuery, WriteFileQuery},
        journal::{JournalCall, JournalOutcome},
    },
};

/// The file's bytes; with `activity`, which lasts until they are sent.
async fn read(guest: &Guest, query: FileQuery, activity: Activity) -> Result<Response> {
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

async fn write(
    env: &App,
    guest: Guest,
    activity: Activity,
    query: WriteFileQuery,
    body: Body,
) -> Result<ApiResponse<FileInfo>> {
    let write = proto::WriteFile::try_from(query)?;
    let call = JournalCall::WriteFile {
        path: write.path.clone(),
        mode: write.mode.map(files::mode),
    };
    let hash = Arc::new(Mutex::new(Sha256::new()));
    let bytes = body.into_data_stream().inspect_ok({
        let hash = hash.clone();
        move |chunk| hash.lock().unwrap().update(chunk)
    });
    let info = step(
        env,
        guest.vm_id,
        call,
        async move {
            let _activity = activity;
            guest.write_file(write, bytes).await
        },
        move |info: &proto::FileInfo| JournalOutcome::Written {
            size: info.size,
            sha256: hex::encode(hash.lock().unwrap().finalize_reset()),
        },
    )
    .await?;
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
        (status = 409, description = "The VM is not running, or the guest can't do it (a directory, a read-only filesystem, a full disk)"),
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
    let (guest, activity) = vm_guest(&env, vm_id).await?;
    read(&guest, query, activity).await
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
        (status = 409, description = "The VM is not running, or the guest can't do it (a directory, a read-only filesystem, a full disk)"),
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
    let (guest, _activity) = vm_guest(&env, vm_id).await?;
    stat(&guest, query).await
}

/// Write a file
///
/// Replaces the file at `path` in the VM's guest with the request's body,
/// or creates it and its missing parent directories, which are the image's
/// user's. The new file takes the path's place at once, and only once the
/// whole body has arrived: a request that fails midway leaves the path as it
/// was.
#[utoipa::path(
    put,
    path = "/v1/vms/{vm_id}/files",
    operation_id = "write_file",
    params(("vm_id" = uuid::Uuid, Path, description = "VM unique identifier"), WriteFileQuery),
    request_body(content = inline(FileBytes), content_type = "application/octet-stream", description = "The file's bytes"),
    responses(
        (status = 200, description = "The file written", body = FileInfo),
        (status = 404, description = "VM not found, or nothing is at the path"),
        (status = 409, description = "The VM is not running, or the guest can't do it (a directory, a read-only filesystem, a full disk)"),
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
    let (guest, activity) = vm_guest(&env, vm_id).await?;
    write(&env, guest, activity, query, body).await
}
