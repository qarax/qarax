//! The `qarax vm` commands for the processes in a guest.

use std::io::{Read, Write};

use anyhow::Context;
use clap::{Args, Subcommand};
use qarax_api::processes::{
    ExecRequest, Process, ProcessSignal, ProcessState, SignalProcessRequest,
};

use crate::{
    client::{Call, Client},
    output::{OutputFormat, emit, emit_list, row},
};

/// The longest one request waits for a process: the API's limit.
const MAX_WAIT_SECS: u32 = 300;
/// How long `exec` waits for a command before it streams its output.
const FIRST_WAIT_SECS: u32 = 2;
/// The most output a reply quotes: the API's limit.
const MAX_OUTPUT_BYTES: u32 = 1 << 20;
/// The least: for replies whose output isn't printed.
const MIN_OUTPUT_BYTES: u32 = 1024;

#[derive(Subcommand)]
pub enum ProcessCommand {
    /// Run a command in its guest, through the guest agent
    ///
    /// Prints the command's output, stdout and stderr together, as it comes,
    /// and exits with the command's exit code.
    Exec {
        /// Its name or ID
        target: String,
        #[command(flatten)]
        args: ExecArgs,
    },
    /// List the processes the guest agent started, newest first
    Ps {
        /// Its name or ID
        target: String,
        /// Only those still running
        #[arg(long)]
        running: bool,
        /// The most to list
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// Print a process's output
    Logs {
        /// Its name or ID
        target: String,
        /// The process's ID, as `exec --detach` and `ps` print it
        process: u64,
        /// Keep printing what the process writes, until it exits
        #[arg(long, short)]
        follow: bool,
        /// Only the last this many bytes
        #[arg(long, value_name = "BYTES")]
        tail: Option<u64>,
    },
    /// Send a signal to a process and to what it started
    Kill {
        /// Its name or ID
        target: String,
        /// The process's ID
        process: u64,
        /// The signal
        #[arg(long, short, value_enum, ignore_case = true, default_value_t)]
        signal: ProcessSignal,
    },
}

#[derive(Args)]
pub struct ExecArgs {
    /// Run the command line with /bin/sh -c
    #[arg(long)]
    shell: bool,
    /// The working directory (default: the image's)
    #[arg(long)]
    cwd: Option<String>,
    /// The user to run as, by name or ID, as USER or USER:GROUP (default: the
    /// image's)
    #[arg(long, short)]
    user: Option<String>,
    /// An environment variable, as NAME=VALUE
    #[arg(long = "env", value_name = "NAME=VALUE", value_parser = parse_env)]
    env: Vec<(String, String)>,
    /// A file to give the command as its standard input, - for this one's
    #[arg(long, value_name = "FILE")]
    stdin: Option<String>,
    /// Stop the command, and what it started, after this many seconds
    #[arg(long, value_name = "SECS")]
    timeout: Option<u32>,
    /// Start the command and print its process ID, without waiting for it
    #[arg(long, short)]
    detach: bool,
    /// The command and its arguments
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<String>,
}

fn parse_env(s: &str) -> Result<(String, String), String> {
    s.split_once('=')
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .ok_or_else(|| format!("{s:?} is not NAME=VALUE"))
}

impl ProcessCommand {
    /// The VM it is for.
    pub fn target(&self) -> &str {
        match self {
            ProcessCommand::Exec { target, .. }
            | ProcessCommand::Ps { target, .. }
            | ProcessCommand::Logs { target, .. }
            | ProcessCommand::Kill { target, .. } => target,
        }
    }
}

row!(Process, |process| {
    "ID": process.id,
    "State": state(process),
    "Started": process.started_at,
    "Duration": format!("{:.1}s", process.duration_ms as f64 / 1000.0),
    "Command": shorten(&process.argv.join(" "), 60),
});

/// Run `command` on the guest whose API path is `base`.
pub async fn run(
    client: &Client,
    base: &str,
    command: ProcessCommand,
    output: OutputFormat,
) -> anyhow::Result<()> {
    match command {
        ProcessCommand::Exec { args, .. } => exec(client, base, args, output).await,
        ProcessCommand::Ps { running, limit, .. } => {
            let processes: Vec<Process> = client
                .list(&format!("{base}/processes"), &[("running", running)], limit)
                .await?;
            emit_list(&processes, output)
        }
        ProcessCommand::Logs {
            process,
            follow,
            tail,
            ..
        } => {
            let offset = tail.map_or(0, |bytes| -(bytes.min(i64::MAX as u64) as i64));
            print_log(client, base, process, offset, follow).await
        }
        ProcessCommand::Kill {
            process, signal, ..
        } => {
            let process: Process = client
                .post(&format!("{base}/processes/{process}/signal"))
                .json(&SignalProcessRequest { signal })
                .fetch()
                .await?;
            match output {
                OutputFormat::Table => {
                    println!(
                        "Sent {} to process {}",
                        format!("{signal:?}").to_uppercase(),
                        process.id
                    );
                    Ok(())
                }
                OutputFormat::Json | OutputFormat::Yaml => emit(&process, output),
            }
        }
    }
}

async fn exec(
    client: &Client,
    base: &str,
    args: ExecArgs,
    output: OutputFormat,
) -> anyhow::Result<()> {
    let stdin = match args.stdin.as_deref() {
        None => None,
        Some("-") => {
            let mut stdin = String::new();
            std::io::stdin()
                .read_to_string(&mut stdin)
                .context("reading standard input")?;
            Some(stdin)
        }
        Some(path) => {
            Some(std::fs::read_to_string(path).with_context(|| format!("reading {path}"))?)
        }
    };
    let (command, argv) = match args.shell {
        true => (Some(args.command.join(" ")), None),
        false => (None, Some(args.command)),
    };
    let table = matches!(output, OutputFormat::Table);
    let request = ExecRequest {
        command,
        argv,
        cwd: args.cwd,
        user: args.user,
        env: args.env.into_iter().collect(),
        stdin,
        wait_secs: Some(match (args.detach, table) {
            (true, _) => 0,
            // Briefly, to stream the output of a command that runs on.
            (false, true) => FIRST_WAIT_SECS,
            (false, false) => MAX_WAIT_SECS,
        }),
        kill_after_secs: args.timeout,
        max_output_bytes: Some(MAX_OUTPUT_BYTES),
    };
    let process: Process = client
        .post(&format!("{base}/exec"))
        .json(&request)
        .fetch()
        .await?;
    match (args.detach, output) {
        (true, OutputFormat::Table) => {
            println!("{}", process.id);
            return Ok(());
        }
        (true, OutputFormat::Json | OutputFormat::Yaml) => return emit(&process, output),
        (false, OutputFormat::Json | OutputFormat::Yaml) => {
            return emit(
                &wait(client, base, process, MAX_OUTPUT_BYTES).await?,
                output,
            );
        }
        (false, OutputFormat::Table) => {}
    }

    let whole = process
        .output
        .as_ref()
        .filter(|quoted| quoted.from == 0 && quoted.omitted_bytes == 0);
    let process = match (process.state, whole) {
        (ProcessState::Exited, Some(quoted)) => {
            print!("{}", quoted.text);
            process
        }
        // Still running, or exited with more output than the reply quotes.
        (ProcessState::Running, _) | (ProcessState::Exited, None) => {
            print_log(client, base, process.id, 0, true).await?;
            wait(client, base, process, MIN_OUTPUT_BYTES).await?
        }
    };
    std::io::stdout().flush()?;
    if process.timed_out {
        eprintln!("qarax: the command ran past its --timeout");
    }
    match process.exit_code {
        Some(0) => Ok(()),
        Some(code) => std::process::exit(code),
        None => anyhow::bail!("process {} has no exit code", process.id),
    }
}

/// `process`, once it has exited.
async fn wait(
    client: &Client,
    base: &str,
    mut process: Process,
    max_output_bytes: u32,
) -> anyhow::Result<Process> {
    while process.state == ProcessState::Running {
        process = client
            .get(&format!("{base}/processes/{}", process.id))
            .query(&[
                ("wait_secs", MAX_WAIT_SECS),
                ("max_output_bytes", max_output_bytes),
            ])
            .fetch()
            .await?;
    }
    Ok(process)
}

/// Copy a process's output to stdout, from `offset` (from the end when
/// negative) and, with `follow`, until it exits.
async fn print_log(
    client: &Client,
    base: &str,
    process: u64,
    offset: i64,
    follow: bool,
) -> anyhow::Result<()> {
    let mut response = client
        .get(&format!("{base}/processes/{process}/output"))
        .query(&[
            ("offset", offset.to_string()),
            ("follow", follow.to_string()),
        ])
        .call()
        .await?;
    let mut stdout = std::io::stdout();
    while let Some(chunk) = response
        .chunk()
        .await
        .with_context(|| format!("reading the output of process {process}"))?
    {
        stdout.write_all(&chunk)?;
        stdout.flush()?;
    }
    Ok(())
}

fn state(process: &Process) -> String {
    match (process.state, process.exit_code, &process.signal) {
        (ProcessState::Running, ..) => "running".into(),
        (ProcessState::Exited, _, Some(signal)) if process.timed_out => {
            format!("timed out ({signal})")
        }
        (ProcessState::Exited, _, Some(signal)) => format!("killed ({signal})"),
        (ProcessState::Exited, Some(code), None) => format!("exited {code}"),
        (ProcessState::Exited, None, None) => "exited".into(),
    }
}

pub(super) fn shorten(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", &s[..at]),
        None => s.to_string(),
    }
}
