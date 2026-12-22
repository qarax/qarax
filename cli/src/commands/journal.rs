//! The `qarax vm journal` command.

use clap::Args;
use qarax_api::journal::{JournalCall, JournalOutcome, JournalStep};

use super::process::shorten;
use crate::{
    client::Client,
    output::{OutputFormat, emit_list, row},
};

#[derive(Args)]
pub struct JournalArgs {
    /// VM name or ID
    pub vm: String,
    /// Only the steps after this one
    #[arg(long, value_name = "STEP", default_value_t = 0)]
    after: i64,
    /// The most to list
    #[arg(long, default_value_t = 100)]
    limit: usize,
}

row!(JournalStep, |step| {
    "Step": step.step,
    "Time": step.started_at,
    "Call": shorten(&call(&step.call), 60),
    "Outcome": outcome(&step.outcome),
});

fn call(call: &JournalCall) -> String {
    match call {
        JournalCall::Exec { argv, .. } => format!("exec {}", argv.join(" ")),
        JournalCall::WriteFile { path, .. } => format!("write {path}"),
        JournalCall::Signal { process_id, signal } => format!(
            "send {} to process {process_id}",
            format!("{signal:?}").to_uppercase()
        ),
        JournalCall::Restore { journal_step, .. } => format!("restore to step {journal_step}"),
    }
}

fn outcome(outcome: &JournalOutcome) -> String {
    match outcome {
        JournalOutcome::Pending => "pending".into(),
        JournalOutcome::Running { process_id } => format!("process {process_id} running"),
        JournalOutcome::Exited {
            process_id,
            exit_code,
            ..
        } => format!("process {process_id} exited with {exit_code}"),
        JournalOutcome::Written { size, .. } => format!("{size} bytes written"),
        JournalOutcome::Done => "done".into(),
        JournalOutcome::Failed { error } => format!("failed: {error}"),
    }
}

/// List the journal of the VM whose API path is `base`.
pub async fn run(
    client: &Client,
    base: &str,
    args: JournalArgs,
    output: OutputFormat,
) -> anyhow::Result<()> {
    let steps: Vec<JournalStep> = client
        .list(
            &format!("{base}/journal"),
            &[("after_step", args.after)],
            args.limit,
        )
        .await?;
    emit_list(&steps, output)
}
