//! The processes in a VM's guest: commands run through its guest agent, for
//! sandboxes and VMs alike.

use std::time::Duration;

use axum::{
    Extension, Json,
    body::Body,
    extract::{Path, Query},
    response::Response,
};
use futures::StreamExt;
use guest_protocol as proto;
use http::{StatusCode, header};
use tracing::instrument;
use uuid::Uuid;

use crate::{
    App,
    errors::Error,
    grpc_client::NodeClient,
    guest::Guest,
    handlers::{ApiResponse, Result},
    model::{
        hosts,
        processes::{
            ExecRequest, GetProcessQuery, ListProcessesQuery, Process, ProcessOutputQuery,
            ProcessPage, SignalProcessRequest,
        },
        sandboxes::{self, SandboxStatus},
        vms::{self, Vm, VmStatus},
    },
};

/// How often a sandbox's activity is touched while a call to it runs, so
/// that it doesn't count as idle in the middle of one.
const ACTIVITY_INTERVAL: Duration = Duration::from_secs(15);
const DEFAULT_LIST_LIMIT: u32 = 100;

/// The guest agent of `vm`, which must be running.
async fn guest_of(env: &App, vm: Vm) -> Result<Guest> {
    if !vm.guest_agent {
        return Err(Error::UnprocessableEntity(format!(
            "VM {} has no guest agent",
            vm.id
        )));
    }
    if vm.status != VmStatus::Running {
        return Err(Error::Conflict(format!("VM {} is not running", vm.id)));
    }
    let host_id = vm
        .host_id
        .ok_or_else(|| Error::Conflict(format!("VM {} has no host", vm.id)))?;
    let host = hosts::get_by_id(env.pool(), host_id)
        .await?
        .ok_or_else(|| Error::Conflict(format!("the host of VM {} is gone", vm.id)))?;
    Ok(Guest {
        vm_id: vm.id,
        node: NodeClient::new(&host.address, host.port as u16),
    })
}

async fn vm_guest(env: &App, vm_id: Uuid) -> Result<Guest> {
    let vm = vms::get(env.pool(), vm_id).await?;
    guest_of(env, vm).await
}

/// The guest agent of a ready sandbox, and the sandbox's activity for as
/// long as the call lasts.
async fn sandbox_guest(env: &App, sandbox_id: Uuid) -> Result<(Guest, Activity)> {
    let sandbox = sandboxes::get(env.pool(), sandbox_id).await?;
    if sandbox.status != SandboxStatus::Ready {
        return Err(Error::Conflict(format!(
            "sandbox {sandbox_id} is not ready"
        )));
    }
    let vm = vms::get(env.pool(), sandbox.vm_id).await?;
    let guest = guest_of(env, vm).await?;
    Ok((guest, Activity::start(env, sandbox_id).await?))
}

/// A call to a sandbox, as activity: touched when it starts, while it runs
/// and when it ends.
struct Activity {
    env: App,
    sandbox_id: Uuid,
    ticker: tokio::task::JoinHandle<()>,
}

impl Activity {
    async fn start(env: &App, sandbox_id: Uuid) -> Result<Self> {
        sandboxes::touch_activity(env.pool(), sandbox_id).await?;
        let ticker = tokio::spawn({
            let env = env.clone();
            async move {
                let mut ticks = tokio::time::interval(ACTIVITY_INTERVAL);
                // The first tick is now, and touched already.
                ticks.tick().await;
                loop {
                    ticks.tick().await;
                    touch(&env, sandbox_id).await;
                }
            }
        });
        Ok(Activity {
            env: env.clone(),
            sandbox_id,
            ticker,
        })
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        self.ticker.abort();
        let env = self.env.clone();
        let sandbox_id = self.sandbox_id;
        tokio::spawn(async move { touch(&env, sandbox_id).await });
    }
}

async fn touch(env: &App, sandbox_id: Uuid) {
    if let Err(e) = sandboxes::touch_activity(env.pool(), sandbox_id).await {
        tracing::warn!(sandbox_id = %sandbox_id, error = %e, "Failed to touch sandbox activity");
    }
}

async fn exec(guest: &Guest, req: ExecRequest) -> Result<ApiResponse<Process>> {
    let exec = proto::Exec::try_from(req)?;
    let wait = Duration::from_secs(exec.wait_secs.into());
    let process: proto::Process = guest.call(proto::Op::Exec(exec), wait).await?;
    Ok(ApiResponse {
        data: process.into(),
        code: StatusCode::OK,
    })
}

async fn get(guest: &Guest, id: u64, query: GetProcessQuery) -> Result<ApiResponse<Process>> {
    let get = proto::Get {
        id,
        wait_secs: query.wait_secs,
        since: query.since,
        max_output_bytes: query
            .max_output_bytes
            .unwrap_or(proto::DEFAULT_OUTPUT_BYTES),
    };
    proto::check_wait(get.wait_secs).map_err(Error::UnprocessableEntity)?;
    proto::check_output_bytes(get.max_output_bytes).map_err(Error::UnprocessableEntity)?;
    let wait = Duration::from_secs(get.wait_secs.into());
    let process: proto::Process = guest.call(proto::Op::Get(get), wait).await?;
    Ok(ApiResponse {
        data: process.into(),
        code: StatusCode::OK,
    })
}

async fn list(guest: &Guest, query: ListProcessesQuery) -> Result<ApiResponse<ProcessPage>> {
    let limit = query.limit.unwrap_or(DEFAULT_LIST_LIMIT);
    if !(1..=proto::MAX_LIST).contains(&limit) {
        return Err(Error::UnprocessableEntity(format!(
            "limit must be between 1 and {}",
            proto::MAX_LIST
        )));
    }
    let before = query
        .cursor
        .as_deref()
        .map(|cursor| {
            cursor
                .parse::<u64>()
                .map_err(|_| Error::UnprocessableEntity("invalid cursor".into()))
        })
        .transpose()?;
    // One more than the page holds tells whether another follows.
    let list = proto::List {
        running_only: query.running,
        before,
        limit: limit + 1,
    };
    let list: proto::ProcessList = guest.call(proto::Op::List(list), Duration::ZERO).await?;
    let mut processes = list.processes;
    let next_cursor = if processes.len() > limit as usize {
        processes.truncate(limit as usize);
        processes.last().map(|process| process.id.to_string())
    } else {
        None
    };
    Ok(ApiResponse {
        data: ProcessPage {
            items: processes.into_iter().map(Process::from).collect(),
            next_cursor,
        },
        code: StatusCode::OK,
    })
}

async fn signal(guest: &Guest, id: u64, req: SignalProcessRequest) -> Result<ApiResponse<Process>> {
    let signal = proto::SignalProcess {
        id,
        signal: req.signal.into(),
    };
    let process: proto::Process = guest
        .call(proto::Op::Signal(signal), Duration::ZERO)
        .await?;
    Ok(ApiResponse {
        data: process.into(),
        code: StatusCode::OK,
    })
}

/// The process's output as raw bytes; with `activity`, which lasts until the
/// body is sent.
async fn output(
    guest: &Guest,
    id: u64,
    query: ProcessOutputQuery,
    activity: Option<Activity>,
) -> Result<Response> {
    let read = proto::ReadOutput {
        id,
        offset: query.offset,
        limit: query.limit,
        follow: query.follow,
    };
    let (start, bytes) = guest.output(read).await?;
    let body = bytes.map(move |chunk| {
        let _activity = &activity;
        chunk
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header("x-qarax-output-from", start.from)
        .header("x-qarax-output-size", start.size)
        .header("x-qarax-process-running", start.running.to_string())
        .body(Body::from_stream(body))
        .map_err(|e| {
            tracing::error!(error = %e, "building the output response");
            Error::InternalServerError
        })
}

/// Run a command
///
/// Starts the command in the sandbox's guest and waits up to `wait_secs` for it to
/// finish. Its stdout and stderr are one output, kept in a log in the guest
/// (`output.log_path`); the reply quotes up to `max_output_bytes` of it, its start
/// and its end when there is more. A command that outlasts the wait goes on
/// in the background, and the reply has it running: follow it with
/// `GET .../processes/{process_id}`. What a command leaves running in the
/// background doesn't hold up its reply.
#[utoipa::path(
    post,
    path = "/v1/sandboxes/{sandbox_id}/exec",
    operation_id = "exec",
    params(("sandbox_id" = uuid::Uuid, Path, description = "Sandbox unique identifier")),
    request_body = ExecRequest,
    responses(
        (status = 200, description = "The process, exited or still running", body = Process),
        (status = 404, description = "Sandbox not found"),
        (status = 422, description = "Invalid command, or the sandbox has no guest agent"),
        (status = 429, description = "Too many processes run in the guest"),
        (status = 409, description = "The sandbox is not ready, or its guest agent is older than this qarax"),
        (status = 502, description = "The guest agent failed, or its node did"),
        (status = 503, description = "The guest agent doesn't answer yet, as while its VM boots: try again"),
        (status = 504, description = "The guest agent did not answer in time")
    ),
    tag = "sandboxes"
)]
#[instrument(skip(env, req))]
pub async fn sandbox_exec(
    Extension(env): Extension<App>,
    Path(sandbox_id): Path<Uuid>,
    Json(req): Json<ExecRequest>,
) -> Result<ApiResponse<Process>> {
    let (guest, _activity) = sandbox_guest(&env, sandbox_id).await?;
    exec(&guest, req).await
}

/// List processes
///
/// The processes the guest agent started, newest first.
#[utoipa::path(
    get,
    path = "/v1/sandboxes/{sandbox_id}/processes",
    operation_id = "list_processes",
    params(("sandbox_id" = uuid::Uuid, Path, description = "Sandbox unique identifier"), ListProcessesQuery),
    responses(
        (status = 200, description = "A page of processes", body = ProcessPage),
        (status = 404, description = "Sandbox not found"),
        (status = 409, description = "The sandbox is not ready, or its guest agent is older than this qarax"),
        (status = 502, description = "The guest agent failed, or its node did"),
        (status = 503, description = "The guest agent doesn't answer yet, as while its VM boots: try again"),
        (status = 504, description = "The guest agent did not answer in time")
    ),
    tag = "sandboxes"
)]
#[instrument(skip(env))]
pub async fn sandbox_list_processes(
    Extension(env): Extension<App>,
    Path(sandbox_id): Path<Uuid>,
    Query(query): Query<ListProcessesQuery>,
) -> Result<ApiResponse<ProcessPage>> {
    let (guest, _activity) = sandbox_guest(&env, sandbox_id).await?;
    list(&guest, query).await
}

/// Get a process
///
/// Waits up to `wait_secs` for the process to exit, then returns it with its
/// output from `since`.
#[utoipa::path(
    get,
    path = "/v1/sandboxes/{sandbox_id}/processes/{process_id}",
    operation_id = "get_process",
    params(
        ("sandbox_id" = uuid::Uuid, Path, description = "Sandbox unique identifier"),
        ("process_id" = u64, Path, description = "Process id"),
        GetProcessQuery
    ),
    responses(
        (status = 200, description = "The process", body = Process),
        (status = 404, description = "Sandbox or process not found"),
        (status = 409, description = "The sandbox is not ready, or its guest agent is older than this qarax"),
        (status = 502, description = "The guest agent failed, or its node did"),
        (status = 503, description = "The guest agent doesn't answer yet, as while its VM boots: try again"),
        (status = 504, description = "The guest agent did not answer in time")
    ),
    tag = "sandboxes"
)]
#[instrument(skip(env))]
pub async fn sandbox_get_process(
    Extension(env): Extension<App>,
    Path((sandbox_id, process_id)): Path<(Uuid, u64)>,
    Query(query): Query<GetProcessQuery>,
) -> Result<ApiResponse<Process>> {
    let (guest, _activity) = sandbox_guest(&env, sandbox_id).await?;
    get(&guest, process_id, query).await
}

/// Read a process's output
///
/// The output, raw, from `offset`: all of it that the guest keeps, or, with
/// `follow`, also what the process writes from then on, until it exits. The
/// headers say where it starts (`x-qarax-output-from`), how long it was when
/// the read began (`x-qarax-output-size`) and whether the process was running
/// (`x-qarax-process-running`).
#[utoipa::path(
    get,
    path = "/v1/sandboxes/{sandbox_id}/processes/{process_id}/output",
    operation_id = "process_output",
    params(
        ("sandbox_id" = uuid::Uuid, Path, description = "Sandbox unique identifier"),
        ("process_id" = u64, Path, description = "Process id"),
        ProcessOutputQuery
    ),
    responses(
        (status = 200, description = "The output", content_type = "application/octet-stream", body = String),
        (status = 404, description = "Sandbox or process not found"),
        (status = 410, description = "The output was deleted to make room for newer output"),
        (status = 409, description = "The sandbox is not ready, or its guest agent is older than this qarax"),
        (status = 502, description = "The guest agent failed, or its node did"),
        (status = 503, description = "The guest agent doesn't answer yet, as while its VM boots: try again"),
        (status = 504, description = "The guest agent did not answer in time")
    ),
    tag = "sandboxes"
)]
#[instrument(skip(env))]
pub async fn sandbox_process_output(
    Extension(env): Extension<App>,
    Path((sandbox_id, process_id)): Path<(Uuid, u64)>,
    Query(query): Query<ProcessOutputQuery>,
) -> Result<Response> {
    let (guest, activity) = sandbox_guest(&env, sandbox_id).await?;
    output(&guest, process_id, query, Some(activity)).await
}

/// Signal a process
///
/// Sends the signal to the process and to what it started, its process
/// group, including what it left running in the background after it exited.
#[utoipa::path(
    post,
    path = "/v1/sandboxes/{sandbox_id}/processes/{process_id}/signal",
    operation_id = "signal_process",
    params(
        ("sandbox_id" = uuid::Uuid, Path, description = "Sandbox unique identifier"),
        ("process_id" = u64, Path, description = "Process id")
    ),
    request_body = SignalProcessRequest,
    responses(
        (status = 200, description = "The process, as it was when signalled", body = Process),
        (status = 404, description = "Sandbox or process not found"),
        (status = 409, description = "The sandbox is not ready, or its guest agent is older than this qarax"),
        (status = 502, description = "The guest agent failed, or its node did"),
        (status = 503, description = "The guest agent doesn't answer yet, as while its VM boots: try again"),
        (status = 504, description = "The guest agent did not answer in time")
    ),
    tag = "sandboxes"
)]
#[instrument(skip(env))]
pub async fn sandbox_signal_process(
    Extension(env): Extension<App>,
    Path((sandbox_id, process_id)): Path<(Uuid, u64)>,
    Json(req): Json<SignalProcessRequest>,
) -> Result<ApiResponse<Process>> {
    let (guest, _activity) = sandbox_guest(&env, sandbox_id).await?;
    signal(&guest, process_id, req).await
}

/// Run a command
///
/// Starts the command in the vm's guest and waits up to `wait_secs` for it to
/// finish. Its stdout and stderr are one output, kept in a log in the guest
/// (`output.log_path`); the reply quotes up to `max_output_bytes` of it, its start
/// and its end when there is more. A command that outlasts the wait goes on
/// in the background, and the reply has it running: follow it with
/// `GET .../processes/{process_id}`. What a command leaves running in the
/// background doesn't hold up its reply.
#[utoipa::path(
    post,
    path = "/v1/vms/{vm_id}/exec",
    operation_id = "exec",
    params(("vm_id" = uuid::Uuid, Path, description = "VM unique identifier")),
    request_body = ExecRequest,
    responses(
        (status = 200, description = "The process, exited or still running", body = Process),
        (status = 404, description = "VM not found"),
        (status = 422, description = "Invalid command, or the vm has no guest agent"),
        (status = 429, description = "Too many processes run in the guest"),
        (status = 409, description = "The VM is not running, or its guest agent is older than this qarax"),
        (status = 502, description = "The guest agent failed, or its node did"),
        (status = 503, description = "The guest agent doesn't answer yet, as while its VM boots: try again"),
        (status = 504, description = "The guest agent did not answer in time")
    ),
    tag = "vms"
)]
#[instrument(skip(env, req))]
pub async fn vm_exec(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
    Json(req): Json<ExecRequest>,
) -> Result<ApiResponse<Process>> {
    let guest = vm_guest(&env, vm_id).await?;
    exec(&guest, req).await
}

/// List processes
///
/// The processes the guest agent started, newest first.
#[utoipa::path(
    get,
    path = "/v1/vms/{vm_id}/processes",
    operation_id = "list_processes",
    params(("vm_id" = uuid::Uuid, Path, description = "VM unique identifier"), ListProcessesQuery),
    responses(
        (status = 200, description = "A page of processes", body = ProcessPage),
        (status = 404, description = "VM not found"),
        (status = 409, description = "The VM is not running, or its guest agent is older than this qarax"),
        (status = 502, description = "The guest agent failed, or its node did"),
        (status = 503, description = "The guest agent doesn't answer yet, as while its VM boots: try again"),
        (status = 504, description = "The guest agent did not answer in time")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn vm_list_processes(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
    Query(query): Query<ListProcessesQuery>,
) -> Result<ApiResponse<ProcessPage>> {
    let guest = vm_guest(&env, vm_id).await?;
    list(&guest, query).await
}

/// Get a process
///
/// Waits up to `wait_secs` for the process to exit, then returns it with its
/// output from `since`.
#[utoipa::path(
    get,
    path = "/v1/vms/{vm_id}/processes/{process_id}",
    operation_id = "get_process",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier"),
        ("process_id" = u64, Path, description = "Process id"),
        GetProcessQuery
    ),
    responses(
        (status = 200, description = "The process", body = Process),
        (status = 404, description = "VM or process not found"),
        (status = 409, description = "The VM is not running, or its guest agent is older than this qarax"),
        (status = 502, description = "The guest agent failed, or its node did"),
        (status = 503, description = "The guest agent doesn't answer yet, as while its VM boots: try again"),
        (status = 504, description = "The guest agent did not answer in time")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn vm_get_process(
    Extension(env): Extension<App>,
    Path((vm_id, process_id)): Path<(Uuid, u64)>,
    Query(query): Query<GetProcessQuery>,
) -> Result<ApiResponse<Process>> {
    let guest = vm_guest(&env, vm_id).await?;
    get(&guest, process_id, query).await
}

/// Read a process's output
///
/// The output, raw, from `offset`: all of it that the guest keeps, or, with
/// `follow`, also what the process writes from then on, until it exits. The
/// headers say where it starts (`x-qarax-output-from`), how long it was when
/// the read began (`x-qarax-output-size`) and whether the process was running
/// (`x-qarax-process-running`).
#[utoipa::path(
    get,
    path = "/v1/vms/{vm_id}/processes/{process_id}/output",
    operation_id = "process_output",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier"),
        ("process_id" = u64, Path, description = "Process id"),
        ProcessOutputQuery
    ),
    responses(
        (status = 200, description = "The output", content_type = "application/octet-stream", body = String),
        (status = 404, description = "VM or process not found"),
        (status = 410, description = "The output was deleted to make room for newer output"),
        (status = 409, description = "The VM is not running, or its guest agent is older than this qarax"),
        (status = 502, description = "The guest agent failed, or its node did"),
        (status = 503, description = "The guest agent doesn't answer yet, as while its VM boots: try again"),
        (status = 504, description = "The guest agent did not answer in time")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn vm_process_output(
    Extension(env): Extension<App>,
    Path((vm_id, process_id)): Path<(Uuid, u64)>,
    Query(query): Query<ProcessOutputQuery>,
) -> Result<Response> {
    let guest = vm_guest(&env, vm_id).await?;
    output(&guest, process_id, query, None).await
}

/// Signal a process
///
/// Sends the signal to the process and to what it started, its process
/// group, including what it left running in the background after it exited.
#[utoipa::path(
    post,
    path = "/v1/vms/{vm_id}/processes/{process_id}/signal",
    operation_id = "signal_process",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier"),
        ("process_id" = u64, Path, description = "Process id")
    ),
    request_body = SignalProcessRequest,
    responses(
        (status = 200, description = "The process, as it was when signalled", body = Process),
        (status = 404, description = "VM or process not found"),
        (status = 409, description = "The VM is not running, or its guest agent is older than this qarax"),
        (status = 502, description = "The guest agent failed, or its node did"),
        (status = 503, description = "The guest agent doesn't answer yet, as while its VM boots: try again"),
        (status = 504, description = "The guest agent did not answer in time")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn vm_signal_process(
    Extension(env): Extension<App>,
    Path((vm_id, process_id)): Path<(Uuid, u64)>,
    Json(req): Json<SignalProcessRequest>,
) -> Result<ApiResponse<Process>> {
    let guest = vm_guest(&env, vm_id).await?;
    signal(&guest, process_id, req).await
}
