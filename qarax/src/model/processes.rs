//! Processes in a VM's guest, which its guest agent starts and keeps the
//! output of (see [`crate::guest`]).

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use guest_protocol as proto;
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use crate::errors::Error;

/// A command to run in the guest. Give `command` or `argv`.
#[derive(Serialize, Deserialize, Debug, Clone, Default, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ExecRequest {
    /// A command line for `/bin/sh -c`.
    pub command: Option<String>,
    /// A program and its arguments, run without a shell.
    pub argv: Option<Vec<String>>,
    /// The working directory: the image's working directory when unset.
    pub cwd: Option<String>,
    /// Environment variables, on top of the image's.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// The process's standard input, up to 1 MiB; none when unset.
    pub stdin: Option<String>,
    /// How long to wait for the process to finish, 0 to 300 seconds
    /// (default 30). One that runs longer goes on in the background, and the
    /// reply has it running: follow it with `GET .../processes/{process_id}`.
    pub wait_secs: Option<u32>,
    /// Stop the process, and what it started, if it runs this long: SIGTERM,
    /// then SIGKILL 3 seconds later.
    pub kill_after_secs: Option<u32>,
    /// The most output the reply quotes, 1 KiB to 1 MiB (default 16 KiB).
    /// Longer output is quoted by its start and its end; the process's log
    /// in the guest has all of it.
    pub max_output_bytes: Option<u32>,
}

const DEFAULT_WAIT_SECS: u32 = 30;

impl TryFrom<ExecRequest> for proto::Exec {
    type Error = Error;

    fn try_from(req: ExecRequest) -> Result<Self, Error> {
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

/// A process the guest agent started.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, ToSchema)]
pub struct Process {
    /// The process's id among the guest's processes, not its pid.
    pub id: u64,
    pub argv: Vec<String>,
    pub cwd: String,
    pub state: ProcessState,
    /// Once it has exited: its exit status, or 128 plus the number of the
    /// signal that ended it, as a shell reports it. 127 when it couldn't be
    /// started, with why in its output.
    pub exit_code: Option<i32>,
    /// The signal that ended it, such as SIGKILL, if one did.
    pub signal: Option<String>,
    /// Whether it ran past its `kill_after_secs`.
    pub timed_out: bool,
    /// By the guest's clock.
    pub started_at: DateTime<Utc>,
    /// How long it has run, or ran.
    pub duration_ms: u64,
    /// Its output, stdout and stderr together; in the replies that quote it.
    pub output: Option<ProcessOutput>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProcessState {
    Running,
    Exited,
}

/// What a reply quotes of a process's output.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, ToSchema)]
pub struct ProcessOutput {
    /// The output from `from` to `next_offset`: whole, or its start and its
    /// end, with a line between them that says how much is left out and
    /// where the rest is.
    pub text: String,
    /// The offset `text` starts at: past the one asked for when the output
    /// there was dropped to make room for newer output.
    pub from: u64,
    /// The end of the output when it was read: ask `since` it for only what
    /// comes after.
    pub next_offset: u64,
    /// How many bytes between `from` and `next_offset` `text` leaves out.
    pub omitted_bytes: u64,
    /// Where all of the output is in the guest, for commands that search it.
    /// Null once it was deleted to make room for newer output.
    pub log_path: Option<String>,
}

impl From<proto::Process> for Process {
    fn from(process: proto::Process) -> Self {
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

/// A signal to send a process, and what it started.
#[derive(Serialize, Deserialize, Debug, Clone, Default, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SignalProcessRequest {
    /// Default SIGTERM.
    #[serde(default)]
    pub signal: ProcessSignal,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "UPPERCASE")]
pub enum ProcessSignal {
    Sighup,
    Sigint,
    Sigquit,
    Sigkill,
    Sigusr1,
    Sigusr2,
    #[default]
    Sigterm,
    Sigcont,
    Sigstop,
}

impl From<ProcessSignal> for proto::Signal {
    fn from(signal: ProcessSignal) -> Self {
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
