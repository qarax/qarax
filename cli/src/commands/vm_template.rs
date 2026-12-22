use clap::{Args, Subcommand};
use qarax_api::{
    boot_sources::BootSource,
    networks::Network,
    storage_objects::StorageObject,
    template_pools::{ConfigureTemplatePoolRequest, TemplatePool},
    vm_secrets::NewVmSecret,
    vm_templates::{CreateVmTemplateFromVmRequest, NewVmTemplate, VmTemplate},
    vms::{BootMode, Hypervisor, Vm},
};

use super::{parse_secret, parse_size};
use crate::{
    client::{Call, Client, NO_QUERY, create, delete, get, list, resolve, resolve_opt},
    output::{OutputFormat, bytes, created, emit, emit_list, or_dash, row},
};

#[derive(Args)]
pub struct VmTemplateArgs {
    #[command(subcommand)]
    command: VmTemplateCommand,
}

#[derive(Subcommand)]
enum VmTemplateCommand {
    /// List all VM templates
    List,
    /// Get details of a VM template
    Get {
        /// VM template name or ID
        vm_template: String,
    },
    /// Create a new VM template, from flags or from an existing VM
    Create {
        /// VM template name
        #[arg(long)]
        name: String,
        /// Description
        #[arg(long)]
        description: Option<String>,
        /// Create the template from an existing VM name or ID
        #[arg(long, conflicts_with = "spec")]
        from_vm: Option<String>,
        #[command(flatten)]
        spec: TemplateSpec,
    },
    /// Delete a VM template
    Delete {
        /// VM template name or ID
        vm_template: String,
    },
    /// Manage the pools that keep VMs of a template ready for `qarax vm run`
    Pool {
        #[command(subcommand)]
        command: PoolCommand,
    },
}

#[derive(Subcommand)]
enum PoolCommand {
    /// List the templates' pools
    List,
    /// Get a VM template's pool
    Get {
        /// VM template name or ID
        vm_template: String,
    },
    /// Give a VM template a pool, or change the one it has
    Set {
        /// VM template name or ID
        vm_template: String,
        /// Keep at least this many VMs ready to hand out; with --fork, 0
        /// keeps only the seed
        #[arg(long)]
        min_ready: i32,
        /// Make them by forking one booted VM of the template, the pool's
        /// seed, rather than booting each one. A VM asked for when none is
        /// ready is forked from the seed too
        #[arg(long)]
        fork: bool,
        /// With --fork: keep a seed on this many hosts, one each, and spread
        /// the forks across them
        #[arg(long, default_value_t = 1, requires = "fork")]
        seed_hosts: i32,
    },
    /// Delete a VM template's pool, and the VMs it keeps
    Delete {
        /// VM template name or ID
        vm_template: String,
    },
}

/// A template's settings, given one by one.
#[derive(Args)]
#[group(id = "spec", multiple = true)]
struct TemplateSpec {
    /// Hypervisor for VMs created from this template
    #[arg(long, value_enum)]
    hypervisor: Option<Hypervisor>,
    /// Number of vCPUs at boot
    #[arg(long)]
    vcpus: Option<i32>,
    /// Maximum vCPUs
    #[arg(long)]
    max_vcpus: Option<i32>,
    /// Memory size (e.g. 2GiB, or bytes)
    #[arg(long, value_parser = parse_size)]
    memory: Option<i64>,
    /// Boot source name or ID
    #[arg(long)]
    boot_source: Option<String>,
    /// Root disk storage object name or ID
    #[arg(long)]
    root_disk: Option<String>,
    /// Boot mode
    #[arg(long, value_enum)]
    boot_mode: Option<BootMode>,
    /// OCI image reference, which its VMs boot from EROFS: the host flattens
    /// it into a read-only EROFS image mapped into the guest
    #[arg(long)]
    image_ref: Option<String>,
    /// Network name or ID to attach the VM to
    #[arg(long)]
    network: Option<String>,
    /// The workload marks its fork point, by running
    /// /run/qarax/bin/qarax-fork-point: the template's VMs are ready once it
    /// waits there, and its forks go on from it
    #[arg(long)]
    fork_point: bool,
    /// A secret for the template's VMs, as in `qarax vm create --secret`
    #[arg(long = "secret", value_name = "NAME=REFERENCE@HOST[,HOST]", value_parser = parse_secret)]
    secrets: Vec<NewVmSecret>,
}

row!(TemplatePool, |pool| {
    "Template": pool.vm_template_name,
    "Min Ready": pool.min_ready,
    "Fork": pool.fork,
    "Seeds": pool.seeds.len(),
    "Ready": pool.current_ready,
    "Provisioning": pool.current_provisioning,
    "Error": pool.current_error,
});

row!(VmTemplate, |template| {
    "ID": template.id,
    "Name": template.name,
    "Hypervisor": or_dash(template.hypervisor.as_ref()),
    "vCPUs": or_dash(template.boot_vcpus),
    "Memory": or_dash(template.memory_size.map(bytes)),
    "Image": or_dash(template.image_ref.as_ref()),
    "Fork Point": template.fork_point,
});

pub async fn run(
    args: VmTemplateArgs,
    client: &Client,
    output: OutputFormat,
) -> anyhow::Result<()> {
    match args.command {
        VmTemplateCommand::List => emit_list(&list::<VmTemplate>(client, &NO_QUERY).await?, output),
        VmTemplateCommand::Get { vm_template } => {
            let id = resolve::<VmTemplate>(client, &vm_template).await?;
            emit(&get::<VmTemplate>(client, id).await?, output)
        }
        VmTemplateCommand::Create {
            name,
            description,
            from_vm: Some(vm),
            spec: _,
        } => {
            let vm = resolve::<Vm>(client, &vm).await?;
            let request = CreateVmTemplateFromVmRequest { name, description };
            let id = client
                .post(&format!("/vms/{vm}/template"))
                .json(&request)
                .id()
                .await?;
            created("VM template", id, output)
        }
        VmTemplateCommand::Create {
            name,
            description,
            from_vm: None,
            spec,
        } => {
            let new = NewVmTemplate {
                name,
                description,
                hypervisor: spec.hypervisor,
                boot_vcpus: spec.vcpus,
                max_vcpus: spec.max_vcpus,
                memory_size: spec.memory,
                boot_source_id: resolve_opt::<BootSource>(client, spec.boot_source.as_deref())
                    .await?,
                root_disk_object_id: resolve_opt::<StorageObject>(
                    client,
                    spec.root_disk.as_deref(),
                )
                .await?,
                boot_mode: spec.boot_mode,
                image_ref: spec.image_ref,
                network_id: resolve_opt::<Network>(client, spec.network.as_deref()).await?,
                fork_point: spec.fork_point,
                secrets: spec.secrets,
                ..NewVmTemplate::default()
            };
            created(
                "VM template",
                create::<VmTemplate>(client, &new).await?,
                output,
            )
        }
        VmTemplateCommand::Delete { vm_template } => {
            let id = resolve::<VmTemplate>(client, &vm_template).await?;
            delete::<VmTemplate>(client, id).await?;
            println!("Deleted VM template: {id}");
            Ok(())
        }
        VmTemplateCommand::Pool { command } => pool(client, command, output).await,
    }
}

async fn pool(client: &Client, command: PoolCommand, output: OutputFormat) -> anyhow::Result<()> {
    let path = async |vm_template: &str| {
        let id = resolve::<VmTemplate>(client, vm_template).await?;
        anyhow::Ok(format!("/vm-templates/{id}/pool"))
    };
    match command {
        PoolCommand::List => {
            let pools: Vec<TemplatePool> = client
                .list("/template-pools", &NO_QUERY, usize::MAX)
                .await?;
            emit_list(&pools, output)
        }
        PoolCommand::Get { vm_template } => {
            let path = path(&vm_template).await?;
            emit(&client.get(&path).fetch::<TemplatePool>().await?, output)
        }
        PoolCommand::Set {
            vm_template,
            min_ready,
            fork,
            seed_hosts,
        } => {
            let request = ConfigureTemplatePoolRequest {
                min_ready,
                fork,
                seed_hosts,
            };
            let path = path(&vm_template).await?;
            let pool: TemplatePool = client.put(&path).json(&request).fetch().await?;
            emit(&pool, output)
        }
        PoolCommand::Delete { vm_template } => {
            client.delete(&path(&vm_template).await?).call().await?;
            println!("Deleted the pool of VM template: {vm_template}");
            Ok(())
        }
    }
}
