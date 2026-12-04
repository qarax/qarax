//! The processes in a guest, under the path of its VM or its sandbox
//! (`base`: `/vms/{id}` or `/sandboxes/{id}`).

use crate::client::Client;

use super::models::{ExecRequest, Process, SignalProcessRequest};

pub async fn exec(client: &Client, base: &str, req: &ExecRequest) -> anyhow::Result<Process> {
    client.post(&format!("{base}/exec"), req).await
}

/// The process, once it exits or `wait_secs` pass, quoting up to
/// `max_output_bytes` of its output.
pub async fn get(
    client: &Client,
    base: &str,
    id: u64,
    wait_secs: u32,
    max_output_bytes: u32,
) -> anyhow::Result<Process> {
    client
        .get(&format!(
            "{base}/processes/{id}?wait_secs={wait_secs}&max_output_bytes={max_output_bytes}"
        ))
        .await
}

/// Up to `max` processes, newest first.
pub async fn list(
    client: &Client,
    base: &str,
    running: bool,
    max: usize,
) -> anyhow::Result<Vec<Process>> {
    client
        .get_list_up_to(&format!("{base}/processes?running={running}"), max)
        .await
}

pub async fn signal(client: &Client, base: &str, id: u64, signal: &str) -> anyhow::Result<Process> {
    client
        .post(
            &format!("{base}/processes/{id}/signal"),
            &SignalProcessRequest { signal },
        )
        .await
}

/// The process's output from `offset` (negative: from the end), as raw
/// bytes to read as they come; with `follow`, until the process exits.
pub async fn output(
    client: &Client,
    base: &str,
    id: u64,
    offset: i64,
    follow: bool,
) -> anyhow::Result<reqwest::Response> {
    client
        .get_response(&format!(
            "{base}/processes/{id}/output?offset={offset}&follow={follow}"
        ))
        .await
}
