use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::processes::ProcessSignal;

/// A step of a VM's journal: a call that changed its guest.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, ToSchema)]
pub struct JournalStep {
    /// Its number, from 1, in the order the calls were made.
    pub step: i64,
    pub call: JournalCall,
    pub outcome: JournalOutcome,
    /// When the call was made, by the control plane's clock.
    pub started_at: DateTime<Utc>,
}

/// What was asked of the guest.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum JournalCall {
    /// A command was run. The values of its environment variables and its
    /// standard input are not kept, as they may be secrets; `argv` is kept as
    /// it was given.
    Exec {
        /// The program and its arguments; `/bin/sh -c` and the command line
        /// for a `command`.
        argv: Vec<String>,
        cwd: Option<String>,
        user: Option<String>,
        /// The names of the environment variables given.
        env: Vec<String>,
        /// The size of the standard input given, if any was.
        stdin_bytes: Option<u64>,
        kill_after_secs: Option<u32>,
    },
    /// A file was written, whole.
    WriteFile {
        path: String,
        /// The permission bits asked for, in octal, if any were.
        mode: Option<String>,
    },
    /// A process, and what it started, was sent a signal.
    Signal {
        process_id: u64,
        signal: ProcessSignal,
    },
    /// The VM went back to a snapshot: the steps after `journal_step` and
    /// before this one are undone.
    Restore {
        snapshot_id: Uuid,
        /// The snapshot's.
        journal_step: i64,
    },
}

/// What came of a call.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum JournalOutcome {
    /// The call has not returned. It never will if the control plane stopped
    /// during it, nor in the journal of a fork made during it.
    Pending,
    /// The process an exec started ran on when it was last looked at.
    Running { process_id: u64 },
    /// The process an exec started has exited; see `Process`.
    Exited {
        process_id: u64,
        exit_code: i32,
        signal: Option<String>,
        timed_out: bool,
    },
    /// The file was written.
    Written {
        size: u64,
        /// The SHA-256 of its content, in hex.
        sha256: String,
    },
    /// The signal was sent, or the snapshot restored.
    Done,
    /// The call failed. The guest may have acted on it all the same, as when
    /// its answer was lost.
    Failed { error: String },
}
