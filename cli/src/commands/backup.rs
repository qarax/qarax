use anyhow::Context;
use clap::{Args, Subcommand};
use qarax_api::{
    backups::{
        Backup, BackupType, CopyBackupRequest, CopyBackupResponse, CreateBackupRequest,
        RestoreBackupResponse,
    },
    storage_pools::StoragePool,
    vms::Vm,
};
use serde::Deserialize;
use uuid::Uuid;

use crate::{
    client::{Call, Client, delete, get, list, resolve, resolve_opt},
    output::{OutputFormat, emit, emit_list, or_dash, row},
    wait,
};

#[derive(Args)]
pub struct BackupArgs {
    #[command(subcommand)]
    command: BackupCommand,
}

#[derive(Subcommand)]
enum BackupCommand {
    /// List backups
    List {
        /// Only the backup with this name
        #[arg(long)]
        name: Option<String>,
        /// Only backups of this type
        #[arg(long = "type", value_enum)]
        backup_type: Option<BackupType>,
    },
    /// Get details of a backup
    Get {
        /// Backup name or ID
        backup: String,
    },
    /// Create a backup
    Create {
        #[command(subcommand)]
        command: CreateBackupCommand,
    },
    /// Restore from a backup
    Restore {
        /// Backup name or ID
        backup: String,
    },
    /// Copy a VM backup to another storage pool, such as one on another host,
    /// and wait for the copy
    Copy {
        /// Backup name or ID
        backup: String,
        /// Storage pool name or ID to copy it to (Local or NFS)
        #[arg(long)]
        pool: String,
        /// The copy's name (default: the backup's, with "-copy" after it)
        #[arg(long)]
        name: Option<String>,
    },
    /// Delete a backup and the data it stores (snapshot or database dump)
    Delete {
        /// Backup name or ID
        backup: String,
    },
}

#[derive(Subcommand)]
enum CreateBackupCommand {
    /// Create a VM backup (wraps snapshot creation)
    Vm {
        /// VM name or ID
        #[arg(long)]
        vm: String,
        #[command(flatten)]
        backup: NewBackup,
    },
    /// Create a control-plane database backup
    Database {
        #[command(flatten)]
        backup: NewBackup,
    },
}

#[derive(Args)]
struct NewBackup {
    /// Backup name (default: a generated one)
    #[arg(long)]
    name: Option<String>,
    /// Storage pool name or ID (default: one the server picks)
    #[arg(long)]
    pool: Option<String>,
}

/// What a finished copy job reports.
#[derive(Deserialize)]
struct Copied {
    backup_id: Uuid,
}

row!(Backup, |backup| {
    "ID": backup.id,
    "Name": backup.name,
    "Type": backup.backup_type,
    "Status": backup.status,
    "VM": or_dash(backup.vm_id),
    "Created": backup.created_at,
});

pub async fn run(args: BackupArgs, client: &Client, output: OutputFormat) -> anyhow::Result<()> {
    let backup_id = |backup: String| async move { resolve::<Backup>(client, &backup).await };
    match args.command {
        BackupCommand::List { name, backup_type } => {
            let query = [
                ("name", name),
                ("backup_type", backup_type.map(|kind| kind.to_string())),
            ];
            emit_list(&list::<Backup>(client, &query).await?, output)
        }
        BackupCommand::Get { backup } => emit(
            &get::<Backup>(client, backup_id(backup).await?).await?,
            output,
        ),
        BackupCommand::Create { command } => {
            let (backup_type, vm, backup) = match command {
                CreateBackupCommand::Vm { vm, backup } => (BackupType::Vm, Some(vm), backup),
                CreateBackupCommand::Database { backup } => (BackupType::Database, None, backup),
            };
            let request = CreateBackupRequest {
                name: backup.name,
                storage_pool_id: resolve_opt::<StoragePool>(client, backup.pool.as_deref()).await?,
                backup_type,
                vm_id: resolve_opt::<Vm>(client, vm.as_deref()).await?,
            };
            let backup: Backup = client.post("/backups").json(&request).fetch().await?;
            emit(&backup, output)
        }
        BackupCommand::Copy { backup, pool, name } => {
            let id = backup_id(backup).await?;
            let request = CopyBackupRequest {
                storage_pool_id: resolve::<StoragePool>(client, &pool).await?,
                name,
            };
            let accepted: CopyBackupResponse = client
                .post(&format!("/backups/{id}/copy"))
                .json(&request)
                .fetch()
                .await?;
            let job = wait::job(client, accepted.job_id).await?;
            let result = job
                .result
                .with_context(|| format!("job {} reports no copy", accepted.job_id))?;
            let copied: Copied = serde_json::from_value(result)?;
            emit(&get::<Backup>(client, copied.backup_id).await?, output)
        }
        BackupCommand::Restore { backup } => {
            let id = backup_id(backup).await?;
            let restored: RestoreBackupResponse = client
                .post(&format!("/backups/{id}/restore"))
                .fetch()
                .await?;
            emit(&restored, output)
        }
        BackupCommand::Delete { backup } => {
            let id = backup_id(backup).await?;
            delete::<Backup>(client, id).await?;
            println!("Deleted backup: {id}");
            Ok(())
        }
    }
}
