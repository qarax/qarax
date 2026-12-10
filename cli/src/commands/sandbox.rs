use clap::{Args, Subcommand};
use qarax_api::{
    networks::Network,
    sandbox_pools::{ConfigureSandboxPoolRequest, SandboxPool},
    sandboxes::{CreateSandboxResponse, ForkSandboxRequest, NewSandbox, Sandbox},
    vm_templates::VmTemplate,
};
use uuid::Uuid;

use super::{
    files::{self, FileCommand},
    process::{self, ProcessCommand},
};
use crate::{
    client::{Call, Client, NO_QUERY, delete, get, list, resolve, resolve_opt},
    output::{OutputFormat, emit, emit_list, or_dash, row},
    wait,
};

#[derive(Args)]
pub struct SandboxArgs {
    #[command(subcommand)]
    command: SandboxCommand,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum SandboxCommand {
    /// List all sandboxes
    List,
    /// Manage prewarmed sandbox pools
    Pool {
        #[command(subcommand)]
        command: SandboxPoolCommand,
    },
    /// Get details of a sandbox
    Get {
        /// Sandbox name or ID
        sandbox: String,
    },
    /// Create and start a new sandbox from a VM template
    Create {
        /// VM template name or ID to base the sandbox on
        #[arg(long)]
        template: String,
        /// Sandbox name (auto-generated if omitted)
        #[arg(long)]
        name: Option<String>,
        /// Idle timeout in seconds before the sandbox is auto-deleted (default: 300)
        #[arg(long)]
        idle_timeout: Option<i32>,
        /// Network name or ID to attach the sandbox to
        #[arg(long)]
        network: Option<String>,
        /// Block until the sandbox reaches 'ready' state
        #[arg(short, long)]
        wait: bool,
    },
    /// Delete a sandbox and its underlying VM
    Delete {
        /// Sandbox name or ID
        sandbox: String,
    },
    /// Reset a sandbox's idle clock without fetching its details
    Keepalive {
        /// Sandbox name or ID
        sandbox: String,
    },
    /// Fork a running sandbox: new sandboxes on its host that continue from its
    /// current state (memory, processes, files)
    Fork {
        /// Sandbox name or ID
        sandbox: String,
        /// How many forks to make, from 1 to 16
        #[arg(long, default_value_t = 1)]
        count: u32,
    },
    #[command(flatten)]
    Process(ProcessCommand),
    #[command(flatten)]
    Files(FileCommand),
}

#[derive(Subcommand)]
enum SandboxPoolCommand {
    /// List configured sandbox pools
    List,
    /// Get the sandbox pool for a VM template
    Get {
        /// VM template name or ID
        #[arg(long)]
        template: String,
    },
    /// Configure the sandbox pool for a VM template
    Set {
        /// VM template name or ID
        #[arg(long)]
        template: String,
        /// Keep at least this many prewarmed sandboxes ready; with --fork, 0
        /// keeps only the seed
        #[arg(long)]
        min_ready: i32,
        /// Make them by forking one booted VM of the template, the pool's
        /// seed, rather than booting each one. A sandbox asked for when none
        /// is ready is forked from the seed too
        #[arg(long)]
        fork: bool,
        /// With --fork: keep a seed on this many hosts, one each, and spread
        /// the forks across them
        #[arg(long, default_value_t = 1, requires = "fork")]
        seed_hosts: i32,
    },
    /// Delete the sandbox pool for a VM template
    Delete {
        /// VM template name or ID
        #[arg(long)]
        template: String,
    },
}

row!(Sandbox, |sandbox| {
    "ID": sandbox.id.to_string()[..8],
    "Name": sandbox.name,
    "Status": sandbox.status,
    "VM Status": or_dash(sandbox.vm_status),
    "IP": or_dash(sandbox.ip_address.as_ref()),
    "Idle Timeout": format!("{}s", sandbox.idle_timeout_secs),
});

row!(SandboxPool, |pool| {
    "Template": pool.vm_template_name,
    "Min Ready": pool.min_ready,
    "Fork": pool.fork,
    "Seeds": pool.seeds.len(),
    "Ready": pool.current_ready,
    "Provisioning": pool.current_provisioning,
    "Error": pool.current_error,
});

pub async fn run(args: SandboxArgs, client: &Client, output: OutputFormat) -> anyhow::Result<()> {
    match args.command {
        SandboxCommand::List => emit_list(&list::<Sandbox>(client, &NO_QUERY).await?, output),
        SandboxCommand::Pool { command } => pool(client, command, output).await,
        SandboxCommand::Get { sandbox } => {
            let id = resolve::<Sandbox>(client, &sandbox).await?;
            emit(&get::<Sandbox>(client, id).await?, output)
        }
        SandboxCommand::Create {
            template,
            name,
            idle_timeout,
            network,
            wait,
        } => {
            let request = NewSandbox {
                name: name
                    .unwrap_or_else(|| format!("sandbox-{}", &Uuid::new_v4().to_string()[..8])),
                vm_template_id: resolve::<VmTemplate>(client, &template).await?,
                idle_timeout_secs: idle_timeout,
                instance_type_id: None,
                network_id: resolve_opt::<Network>(client, network.as_deref()).await?,
            };
            let created: CreateSandboxResponse =
                client.post("/sandboxes").json(&request).fetch().await?;
            if wait {
                wait::sandbox(client, created.id).await?;
            }
            match output {
                OutputFormat::Table => {
                    println!("Sandbox created: {}", created.id);
                    println!("VM ID:          {}", created.vm_id);
                    println!("Job ID:         {}", created.job_id);
                    Ok(())
                }
                OutputFormat::Json | OutputFormat::Yaml => emit(&created, output),
            }
        }
        SandboxCommand::Delete { sandbox } => {
            let id = resolve::<Sandbox>(client, &sandbox).await?;
            delete::<Sandbox>(client, id).await?;
            println!("Deleted sandbox: {id}");
            Ok(())
        }
        SandboxCommand::Keepalive { sandbox } => {
            let id = resolve::<Sandbox>(client, &sandbox).await?;
            client
                .post(&format!("/sandboxes/{id}/keepalive"))
                .call()
                .await?;
            println!("Kept sandbox alive: {id}");
            Ok(())
        }
        SandboxCommand::Fork { sandbox, count } => {
            let id = resolve::<Sandbox>(client, &sandbox).await?;
            let forks: Vec<Sandbox> = client
                .post(&format!("/sandboxes/{id}/fork"))
                .json(&ForkSandboxRequest { count: Some(count) })
                .fetch()
                .await?;
            emit_list(&forks, output)
        }
        SandboxCommand::Process(command) => {
            let id = resolve::<Sandbox>(client, command.target()).await?;
            let vm_id = get::<Sandbox>(client, id).await?.vm_id;
            process::run(client, &format!("/vms/{vm_id}"), command, output).await
        }
        SandboxCommand::Files(command) => {
            let copy = command.copy()?;
            let id = resolve::<Sandbox>(client, &copy.target).await?;
            let vm_id = get::<Sandbox>(client, id).await?.vm_id;
            files::run(client, &format!("/vms/{vm_id}"), copy, output).await
        }
    }
}

async fn pool(
    client: &Client,
    command: SandboxPoolCommand,
    output: OutputFormat,
) -> anyhow::Result<()> {
    let path = |id: Uuid| format!("/vm-templates/{id}/sandbox-pool");
    match command {
        SandboxPoolCommand::List => {
            let pools: Vec<SandboxPool> =
                client.list("/sandbox-pools", &NO_QUERY, usize::MAX).await?;
            emit_list(&pools, output)
        }
        SandboxPoolCommand::Get { template } => {
            let id = resolve::<VmTemplate>(client, &template).await?;
            emit(&client.get(&path(id)).fetch::<SandboxPool>().await?, output)
        }
        SandboxPoolCommand::Set {
            template,
            min_ready,
            fork,
            seed_hosts,
        } => {
            let id = resolve::<VmTemplate>(client, &template).await?;
            let request = ConfigureSandboxPoolRequest {
                min_ready,
                fork,
                seed_hosts,
            };
            emit(
                &client
                    .put(&path(id))
                    .json(&request)
                    .fetch::<SandboxPool>()
                    .await?,
                output,
            )
        }
        SandboxPoolCommand::Delete { template } => {
            client
                .delete(&path(resolve::<VmTemplate>(client, &template).await?))
                .call()
                .await?;
            println!("Deleted sandbox pool for template: {template}");
            Ok(())
        }
    }
}
