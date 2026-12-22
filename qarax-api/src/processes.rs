use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use utoipa::ToSchema;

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
    /// The user to run as: `user`, `uid`, `user:group` or `uid:gid`. The
    /// image's user when unset.
    pub user: Option<String>,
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
#[cfg_attr(
    feature = "clap",
    derive(clap::ValueEnum),
    value(rename_all = "UPPERCASE")
)]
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
