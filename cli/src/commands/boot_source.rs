use clap::{Args, Subcommand};
use qarax_api::{
    boot_sources::{BootSource, NewBootSource},
    storage_objects::StorageObject,
};

use crate::{
    client::{Client, NO_QUERY, create, delete, get, list, resolve, resolve_opt},
    output::{OutputFormat, created, emit, emit_list, or_dash, row},
};

#[derive(Args)]
pub struct BootSourceArgs {
    #[command(subcommand)]
    command: BootSourceCommand,
}

#[derive(Subcommand)]
enum BootSourceCommand {
    /// List all boot sources
    List,
    /// Get details of a boot source
    Get {
        /// Boot source name or ID
        boot_source: String,
    },
    /// Create a new boot source
    Create {
        /// Boot source name
        #[arg(long)]
        name: String,
        /// Kernel storage object name or ID
        #[arg(long)]
        kernel: String,
        /// Description
        #[arg(long)]
        description: Option<String>,
        /// Kernel command-line parameters
        #[arg(long)]
        params: Option<String>,
        /// Initrd storage object name or ID
        #[arg(long)]
        initrd: Option<String>,
    },
    /// Delete a boot source
    Delete {
        /// Boot source name or ID
        boot_source: String,
    },
}

row!(BootSource, |source| {
    "ID": source.id,
    "Name": source.name,
    "Kernel": source.kernel_image_id,
    "Initrd": or_dash(source.initrd_image_id),
    "Params": or_dash(source.kernel_params.as_ref()),
});

pub async fn run(
    args: BootSourceArgs,
    client: &Client,
    output: OutputFormat,
) -> anyhow::Result<()> {
    match args.command {
        BootSourceCommand::List => emit_list(&list::<BootSource>(client, &NO_QUERY).await?, output),
        BootSourceCommand::Get { boot_source } => {
            let id = resolve::<BootSource>(client, &boot_source).await?;
            emit(&get::<BootSource>(client, id).await?, output)
        }
        BootSourceCommand::Create {
            name,
            kernel,
            description,
            params,
            initrd,
        } => {
            let new = NewBootSource {
                name,
                description,
                kernel_image_id: resolve::<StorageObject>(client, &kernel).await?,
                kernel_params: params,
                initrd_image_id: resolve_opt::<StorageObject>(client, initrd.as_deref()).await?,
            };
            created(
                "boot source",
                create::<BootSource>(client, &new).await?,
                output,
            )
        }
        BootSourceCommand::Delete { boot_source } => {
            let id = resolve::<BootSource>(client, &boot_source).await?;
            delete::<BootSource>(client, id).await?;
            println!("Deleted boot source: {id}");
            Ok(())
        }
    }
}
