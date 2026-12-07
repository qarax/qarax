use anyhow::Result;
use clap::{Parser, Subcommand};

mod client;
mod commands;
mod config;
mod console;
mod output;
mod wait;

use commands::*;
use output::OutputFormat;

const DEFAULT_SERVER: &str = "http://127.0.0.1:8000";

#[derive(Parser)]
#[command(name = "qarax", about = "CLI for the qarax VM management API", version)]
struct Cli {
    /// Server base URL (overrides config file and QARAX_SERVER env var)
    #[arg(long, env = "QARAX_SERVER", global = true)]
    server: Option<String>,

    /// API token for authentication (overrides config file and QARAX_TOKEN env var)
    #[arg(long, env = "QARAX_TOKEN", global = true)]
    token: Option<String>,

    /// Output format: table (YAML for a single item), json or yaml
    #[arg(
        short = 'o',
        long = "output",
        global = true,
        default_value = "table",
        value_name = "FORMAT"
    )]
    output: OutputFormat,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum Command {
    /// Configure the CLI (server URL, etc.)
    Configure(configure::ConfigureArgs),
    #[command(flatten)]
    Api(ApiCommand),
}

/// The commands that talk to the API.
#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum ApiCommand {
    /// Backup operations
    Backup(backup::BackupArgs),
    /// Virtual machine operations
    Vm(vm::VmArgs),
    /// Hypervisor host operations
    Host(host::HostArgs),
    /// Storage pool operations
    StoragePool(storage::StoragePoolArgs),
    /// Storage object operations
    StorageObject(storage::StorageObjectArgs),
    /// File transfer operations
    Transfer(transfer::TransferArgs),
    /// Boot source operations
    BootSource(boot_source::BootSourceArgs),
    /// Lifecycle hook operations
    Hook(hook::HookArgs),
    /// Instance type operations
    InstanceType(instance_type::InstanceTypeArgs),
    /// VM template operations
    VmTemplate(vm_template::VmTemplateArgs),
    /// Network operations
    Network(network::NetworkArgs),
    /// Security group operations
    SecurityGroup(security_group::SecurityGroupArgs),
    /// Async job operations
    Job(job::JobArgs),
    /// Sandbox operations (ephemeral microVM environments for AI agents)
    Sandbox(sandbox::SandboxArgs),
    /// Audit log operations
    AuditLog(audit_log::AuditLogArgs),
}

#[tokio::main]
async fn main() -> Result<()> {
    // The console's WebSocket uses rustls's process-wide crypto provider. Built
    // with the rest of the workspace, rustls has both aws-lc-rs and ring (qarax
    // and qarax-node enable ring) and cannot pick one, so pick reqwest's. It
    // fails only when one is installed already, which is as good.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let cli = Cli::parse();
    let command = match cli.command {
        // It reads and writes the settings file itself.
        Command::Configure(args) => return configure::run(args),
        Command::Api(command) => command,
    };
    let cfg = config::load()?;
    let server = cli.server.or(cfg.server);
    let token = cli.token.or(cfg.token);
    let client = &client::Client::new(
        server.as_deref().unwrap_or(DEFAULT_SERVER),
        token.as_deref(),
    )?;
    let output = cli.output;
    match command {
        ApiCommand::Backup(args) => backup::run(args, client, output).await,
        ApiCommand::Vm(args) => vm::run(args, client, output).await,
        ApiCommand::Host(args) => host::run(args, client, output).await,
        ApiCommand::InstanceType(args) => instance_type::run(args, client, output).await,
        ApiCommand::StoragePool(args) => storage::run_pool(args, client, output).await,
        ApiCommand::StorageObject(args) => storage::run_object(args, client, output).await,
        ApiCommand::Network(args) => network::run(args, client, output).await,
        ApiCommand::SecurityGroup(args) => security_group::run(args, client, output).await,
        ApiCommand::Transfer(args) => transfer::run(args, client, output).await,
        ApiCommand::BootSource(args) => boot_source::run(args, client, output).await,
        ApiCommand::VmTemplate(args) => vm_template::run(args, client, output).await,
        ApiCommand::Hook(args) => hook::run(args, client, output).await,
        ApiCommand::Job(args) => job::run(args, client, output).await,
        ApiCommand::Sandbox(args) => sandbox::run(args, client, output).await,
        ApiCommand::AuditLog(args) => audit_log::run(args, client, output).await,
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    /// Clap checks the arguments of the subcommand it parses; this checks all
    /// of them, such as groups and conflicts naming arguments that exist.
    #[test]
    fn commands_are_well_formed() {
        super::Cli::command().debug_assert();
    }
}
