//! Processes in a VM's guest, which its guest agent starts and keeps the
//! output of (see [`crate::guest`]).

use chrono::DateTime;
use guest_protocol as proto;
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use crate::errors::Error;
pub use qarax_api::processes::{
    ExecRequest, Process, ProcessOutput, ProcessSignal, ProcessState, SignalProcessRequest,
};

const DEFAULT_WAIT_SECS: u32 = 30;

/// The guest agent's command for `req`.
pub fn exec_command(req: ExecRequest) -> Result<proto::Exec, Error> {
    {
        let command = match (req.command, req.argv) {
            (Some(command), None) => proto::Command::Shell(command),
            (None, Some(argv)) => proto::Command::Argv(argv),
            _ => {
                return Err(Error::UnprocessableEntity(
                    "give one of command and argv".into(),
                ));
            }
        };
        let exec = proto::Exec {
            command,
            cwd: req.cwd,
            user: req.user,
            env: req.env,
            stdin: req.stdin,
            wait_secs: req.wait_secs.unwrap_or(DEFAULT_WAIT_SECS),
            kill_after_secs: req.kill_after_secs,
            max_output_bytes: req.max_output_bytes.unwrap_or(proto::DEFAULT_OUTPUT_BYTES),
        };
        exec.check().map_err(Error::UnprocessableEntity)?;
        Ok(exec)
    }
}

/// The API's view of a process the guest agent reports.
pub fn process(process: proto::Process) -> Process {
    {
        let (state, exit_code, signal, timed_out) = match process.state {
            proto::State::Running => (ProcessState::Running, None, None, false),
            proto::State::Exited {
                exit_code,
                signal,
                timed_out,
            } => (
                ProcessState::Exited,
                Some(exit_code),
                signal.map(proto::signal_name),
                timed_out,
            ),
        };
        Process {
            id: process.id,
            argv: process.argv,
            cwd: process.cwd,
            state,
            exit_code,
            signal,
            timed_out,
            started_at: DateTime::from_timestamp_millis(process.started_at_ms as i64)
                .unwrap_or_default(),
            duration_ms: process.duration_ms,
            output: process.output.map(|output| ProcessOutput {
                text: output.text,
                from: output.from,
                next_offset: output.next_offset,
                omitted_bytes: output.omitted_bytes,
                log_path: output.log_path,
            }),
        }
    }
}

/// One page of a guest's processes, newest first. Pass `next_cursor` as
/// `cursor` to get the next page; it is null on the last one.
#[derive(Serialize, Deserialize, Debug, ToSchema)]
pub struct ProcessPage {
    pub items: Vec<Process>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ListProcessesQuery {
    /// Only processes still running.
    #[serde(default)]
    pub running: bool,
    /// Maximum number of processes to return, 1 to 1000 (default 100)
    pub limit: Option<u32>,
    /// The `next_cursor` of the previous page; omit it for the first page
    pub cursor: Option<String>,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct GetProcessQuery {
    /// Wait up to this many seconds, 0 to 300 (default 0), for the process
    /// to exit.
    #[serde(default)]
    pub wait_secs: u32,
    /// Quote the output from this offset: the `next_offset` of an earlier
    /// reply, for only what came after it (default 0).
    #[serde(default)]
    pub since: u64,
    /// The most output the reply quotes, 1 KiB to 1 MiB (default 16 KiB).
    pub max_output_bytes: Option<u32>,
}

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ProcessOutputQuery {
    /// Where to start; negative counts back from the end (default 0).
    #[serde(default)]
    pub offset: i64,
    /// The most bytes to send.
    pub limit: Option<u64>,
    /// Keep sending output as the process writes it, until it exits.
    #[serde(default)]
    pub follow: bool,
}

pub fn signal(signal: ProcessSignal) -> proto::Signal {
    {
        match signal {
            ProcessSignal::Sighup => proto::Signal::Sighup,
            ProcessSignal::Sigint => proto::Signal::Sigint,
            ProcessSignal::Sigquit => proto::Signal::Sigquit,
            ProcessSignal::Sigkill => proto::Signal::Sigkill,
            ProcessSignal::Sigusr1 => proto::Signal::Sigusr1,
            ProcessSignal::Sigusr2 => proto::Signal::Sigusr2,
            ProcessSignal::Sigterm => proto::Signal::Sigterm,
            ProcessSignal::Sigcont => proto::Signal::Sigcont,
            ProcessSignal::Sigstop => proto::Signal::Sigstop,
        }
    }
}
