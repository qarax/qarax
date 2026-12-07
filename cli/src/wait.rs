//! Following what the API does in the background: jobs, VMs changing state,
//! sandboxes starting and transfers, polled until they end.

use std::future::Future;
use std::io::{IsTerminal as _, Write as _};
use std::time::Instant;

use crossterm::{
    cursor,
    terminal::{self, ClearType},
};
use qarax_api::{
    jobs::{Job, JobStatus},
    sandboxes::{Sandbox, SandboxStatus},
    transfers::{Transfer, TransferStatus},
    vms::{Vm, VmStatus},
};
use serde::Serialize;
use tokio::time::{Duration, sleep};
use uuid::Uuid;

use crate::{
    client::{Call, Client, get},
    output::{OutputFormat, emit},
};

/// Where a polled thing is: done, failed (and why), or still going (and how
/// far, for the status line).
pub enum Poll<T> {
    Done(T),
    Failed(String),
    Pending(String),
}

/// `fetch` until `classify` says it is done (and with what) or failed, with a status line on
/// stderr meanwhile. Polls often at first, so quick operations return
/// promptly, and backs off to every 2 s for long ones.
pub async fn poll<T, U, F: Future<Output = anyhow::Result<T>>>(
    mut fetch: impl FnMut() -> F,
    classify: impl Fn(T) -> Poll<U>,
) -> anyhow::Result<U> {
    let line = StatusLine::new();
    let mut interval = Duration::from_millis(250);
    loop {
        match classify(fetch().await?) {
            Poll::Done(value) => {
                line.clear();
                return Ok(value);
            }
            Poll::Failed(why) => {
                line.clear();
                anyhow::bail!(why);
            }
            Poll::Pending(status) => {
                line.update(&status);
                sleep(interval).await;
                interval = (interval * 2).min(Duration::from_secs(2));
            }
        }
    }
}

pub async fn job(client: &Client, id: Uuid) -> anyhow::Result<Job> {
    let started = Instant::now();
    let job = poll(
        || client.get(&format!("/jobs/{id}")).fetch::<Job>(),
        |job| match job.status {
            JobStatus::Completed => Poll::Done(job),
            JobStatus::Failed => Poll::Failed(format!(
                "job {id} failed: {}",
                job.error.as_deref().unwrap_or("no error recorded")
            )),
            JobStatus::Pending | JobStatus::Running => {
                let pct = job.progress.unwrap_or(0).clamp(0, 99) as usize;
                let what = job.description.unwrap_or_else(|| job.status.to_string());
                Poll::Pending(format!(
                    "  {} {pct:>3}%  {what}  {}s",
                    progress_bar(pct),
                    started.elapsed().as_secs()
                ))
            }
        },
    )
    .await?;
    eprintln!("  done in {}s", started.elapsed().as_secs());
    Ok(job)
}

/// An accepted job: followed to its end in table mode, after `what` it does;
/// the API's `response` otherwise.
pub async fn follow<T: Serialize>(
    client: &Client,
    what: &str,
    job_id: Uuid,
    response: &T,
    output: OutputFormat,
) -> anyhow::Result<()> {
    match output {
        OutputFormat::Table => {
            println!("{what}\nJob: {job_id}");
            job(client, job_id).await.map(drop)
        }
        OutputFormat::Json | OutputFormat::Yaml => emit(response, output),
    }
}

/// Until the VM is `target`; an error if it turns up in the unknown state,
/// which a crash leaves it in.
pub async fn vm(client: &Client, id: Uuid, target: VmStatus) -> anyhow::Result<()> {
    poll(
        || get::<Vm>(client, id),
        |vm| match vm.status {
            status if status == target => Poll::Done(()),
            VmStatus::Unknown => Poll::Failed(format!("VM {id} entered the unknown state")),
            status @ (VmStatus::Pending
            | VmStatus::Created
            | VmStatus::Running
            | VmStatus::Paused
            | VmStatus::Shutdown
            | VmStatus::Migrating
            | VmStatus::Committing) => Poll::Pending(format!("[{status}]")),
        },
    )
    .await
}

pub async fn sandbox(client: &Client, id: Uuid) -> anyhow::Result<()> {
    poll(
        || get::<Sandbox>(client, id),
        |sandbox| match sandbox.status {
            SandboxStatus::Ready => Poll::Done(()),
            SandboxStatus::Error => Poll::Failed(format!(
                "sandbox {id} failed: {}",
                sandbox
                    .error_message
                    .as_deref()
                    .unwrap_or("no error recorded")
            )),
            SandboxStatus::Destroying => Poll::Failed(format!("sandbox {id} is being destroyed")),
            SandboxStatus::Provisioning => Poll::Pending("[provisioning]".to_string()),
        },
    )
    .await
}

pub async fn transfer(client: &Client, pool_id: Uuid, id: Uuid) -> anyhow::Result<Transfer> {
    let path = format!("/storage-pools/{pool_id}/transfers/{id}");
    poll(
        || client.get(&path).fetch::<Transfer>(),
        |transfer| match transfer.status {
            TransferStatus::Completed => Poll::Done(transfer),
            TransferStatus::Failed => Poll::Failed(format!(
                "transfer {id} failed: {}",
                transfer
                    .error_message
                    .as_deref()
                    .unwrap_or("no error recorded")
            )),
            TransferStatus::Pending | TransferStatus::Running => {
                let pct = match transfer.total_bytes {
                    Some(total) if total > 0 => {
                        format!(
                            "{:.0}%",
                            transfer.transferred_bytes as f64 / total as f64 * 100.0
                        )
                    }
                    _ => "--%".to_string(),
                };
                Poll::Pending(format!("[{}] {pct}", transfer.status))
            }
        },
    )
    .await
}

/// A single stderr line overwritten on each poll. Draws nothing when stderr is
/// not a terminal, so scripts and logs don't collect carriage-return noise.
struct StatusLine {
    tty: bool,
}

impl StatusLine {
    fn new() -> Self {
        Self {
            tty: std::io::stderr().is_terminal(),
        }
    }

    fn update(&self, text: &str) {
        if self.tty {
            self.clear();
            let mut stderr = std::io::stderr();
            let _ = write!(stderr, "{text}");
            let _ = stderr.flush();
        }
    }

    fn clear(&self) {
        if self.tty {
            let _ = crossterm::execute!(
                std::io::stderr(),
                cursor::MoveToColumn(0),
                terminal::Clear(ClearType::CurrentLine),
            );
        }
    }
}

fn progress_bar(pct: usize) -> String {
    const WIDTH: usize = 30;
    let filled = WIDTH * pct / 100;
    format!("[{}{}]", "█".repeat(filled), "░".repeat(WIDTH - filled))
}
