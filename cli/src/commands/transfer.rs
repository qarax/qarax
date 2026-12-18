use clap::{Args, Subcommand};
use qarax_api::{
    storage_objects::StorageObjectType,
    storage_pools::StoragePool,
    transfers::{NewTransfer, Transfer},
};
use uuid::Uuid;

use crate::{
    client::{Call, Client, NO_QUERY, resolve},
    output::{OutputFormat, bytes, emit, emit_list, or_dash, row},
    wait,
};

#[derive(Args)]
pub struct TransferArgs {
    #[command(subcommand)]
    command: TransferCommand,
}

#[derive(Subcommand)]
enum TransferCommand {
    /// List all transfers in a storage pool
    List {
        /// Storage pool name or ID
        #[arg(long)]
        pool: String,
    },
    /// Get details of a specific transfer
    Get {
        /// Storage pool name or ID
        #[arg(long)]
        pool: String,
        /// Transfer ID
        id: Uuid,
    },
    /// Start a new transfer into a storage pool
    Create {
        /// Storage pool name or ID
        #[arg(long)]
        pool: String,
        /// Transfer name
        #[arg(long)]
        name: String,
        /// Source URL (http/https) or local path
        #[arg(long)]
        source: String,
        /// Object type
        #[arg(long, value_enum)]
        object_type: StorageObjectType,
        /// Block until the transfer completes
        #[arg(short, long)]
        wait: bool,
    },
}

row!(Transfer, |transfer| {
    "ID": transfer.id,
    "Name": transfer.name,
    "Status": transfer.status,
    "Type": transfer.object_type,
    "Progress": match transfer.total_bytes {
        Some(total) => format!("{}/{}", bytes(transfer.transferred_bytes), bytes(total)),
        None => bytes(transfer.transferred_bytes),
    },
    "Object": or_dash(transfer.storage_object_id),
});

pub async fn run(args: TransferArgs, client: &Client, output: OutputFormat) -> anyhow::Result<()> {
    let transfers = |pool: Uuid| format!("/storage-pools/{pool}/transfers");
    match args.command {
        TransferCommand::List { pool } => {
            let pool = resolve::<StoragePool>(client, &pool).await?;
            let transfers: Vec<Transfer> =
                client.list(&transfers(pool), &NO_QUERY, usize::MAX).await?;
            emit_list(&transfers, output)
        }
        TransferCommand::Get { pool, id } => {
            let pool = resolve::<StoragePool>(client, &pool).await?;
            let transfer: Transfer = client
                .get(&format!("{}/{id}", transfers(pool)))
                .fetch()
                .await?;
            emit(&transfer, output)
        }
        TransferCommand::Create {
            pool,
            name,
            source,
            object_type,
            wait,
        } => {
            let pool = resolve::<StoragePool>(client, &pool).await?;
            let new = NewTransfer {
                name,
                source,
                object_type,
            };
            let transfer: Transfer = client.post(&transfers(pool)).json(&new).fetch().await?;
            let transfer = match wait {
                true => wait::transfer(client, pool, transfer.id).await?,
                false => transfer,
            };
            emit(&transfer, output)
        }
    }
}
