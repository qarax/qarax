use clap::{Args, Subcommand};
use qarax_api::instance_types::{InstanceType, NewInstanceType};

use super::{Gpus, parse_size};
use crate::{
    client::{Client, NO_QUERY, create, delete, get, list, resolve},
    output::{OutputFormat, bytes, created, emit, emit_list, or_dash, row},
};

#[derive(Args)]
pub struct InstanceTypeArgs {
    #[command(subcommand)]
    command: InstanceTypeCommand,
}

#[derive(Subcommand)]
enum InstanceTypeCommand {
    /// List all instance types
    List,
    /// Get details of an instance type
    Get {
        /// Instance type name or ID
        instance_type: String,
    },
    /// Create a new instance type
    Create {
        /// Instance type name
        #[arg(long)]
        name: String,
        /// Number of vCPUs at boot
        #[arg(long)]
        vcpus: i32,
        /// Maximum vCPUs (default: --vcpus)
        #[arg(long)]
        max_vcpus: Option<i32>,
        /// Memory size (e.g. 2GiB, or bytes)
        #[arg(long, value_parser = parse_size)]
        memory: i64,
        /// Description
        #[arg(long)]
        description: Option<String>,
        /// Target architecture (e.g. x86_64, aarch64, riscv64)
        #[arg(long)]
        architecture: Option<String>,
        #[command(flatten)]
        gpus: Option<Gpus>,
    },
    /// Delete an instance type
    Delete {
        /// Instance type name or ID
        instance_type: String,
    },
}

row!(InstanceType, |instance_type| {
    "ID": instance_type.id,
    "Name": instance_type.name,
    "vCPUs": format!("{}/{}", instance_type.boot_vcpus, instance_type.max_vcpus),
    "Memory": bytes(instance_type.memory_size),
    "Arch": or_dash(instance_type.architecture.as_ref()),
});

pub async fn run(
    args: InstanceTypeArgs,
    client: &Client,
    output: OutputFormat,
) -> anyhow::Result<()> {
    match args.command {
        InstanceTypeCommand::List => {
            emit_list(&list::<InstanceType>(client, &NO_QUERY).await?, output)
        }
        InstanceTypeCommand::Get { instance_type } => {
            let id = resolve::<InstanceType>(client, &instance_type).await?;
            emit(&get::<InstanceType>(client, id).await?, output)
        }
        InstanceTypeCommand::Create {
            name,
            vcpus,
            max_vcpus,
            memory,
            description,
            architecture,
            gpus,
        } => {
            let new = NewInstanceType {
                name,
                description,
                architecture,
                boot_vcpus: vcpus,
                // The API requires it; a type that can't grow has as many as it boots with.
                max_vcpus: max_vcpus.unwrap_or(vcpus),
                memory_size: memory,
                accelerator_config: serde_json::to_value(gpus)?,
                ..NewInstanceType::default()
            };
            created(
                "instance type",
                create::<InstanceType>(client, &new).await?,
                output,
            )
        }
        InstanceTypeCommand::Delete { instance_type } => {
            let id = resolve::<InstanceType>(client, &instance_type).await?;
            delete::<InstanceType>(client, id).await?;
            println!("Deleted instance type: {id}");
            Ok(())
        }
    }
}
