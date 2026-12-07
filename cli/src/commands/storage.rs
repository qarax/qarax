use clap::{ArgGroup, Args, Subcommand};
use qarax_api::{
    hosts::{Host, HostStatus},
    storage_objects::{ImageFormat, NewStorageObject, StorageObject, StorageObjectType},
    storage_pools::{
        AttachPoolHostRequest, CreateDiskRequest, CreateDiskResponse, ImportToPoolRequest,
        ImportToPoolResponse, NewStoragePool, PoolHost, RegisterLunRequest, StoragePool,
        StoragePoolType,
    },
};
use serde::Serialize;

use super::parse_size;
use crate::{
    client::{Call, Client, NO_QUERY, create, delete, get, list, resolve, resolve_opt},
    output::{OutputFormat, bytes, created, emit, emit_list, or_dash, row},
    wait,
};

#[derive(Args)]
pub struct StoragePoolArgs {
    #[command(subcommand)]
    command: StoragePoolCommand,
}

#[derive(Subcommand)]
enum StoragePoolCommand {
    /// List all storage pools
    List,
    /// Get details of a storage pool
    Get {
        /// Pool name or ID
        pool: String,
    },
    /// Create a storage pool
    Create {
        #[command(subcommand)]
        kind: NewPool,
    },
    /// Delete a storage pool
    Delete {
        /// Pool name or ID
        pool: String,
    },
    /// List the hosts a storage pool is attached to
    Hosts {
        /// Pool name or ID
        pool: String,
    },
    /// Attach a host, or every host that is up, to a storage pool
    #[command(group(ArgGroup::new("hosts").required(true).args(["host", "all"])))]
    AttachHost {
        /// Pool name or ID
        pool: String,
        /// Host name or ID
        host: Option<String>,
        /// Every host that is up; one that fails to attach is reported, and
        /// the rest still attached
        #[arg(long)]
        all: bool,
    },
    /// Detach a host from a storage pool
    DetachHost {
        /// Pool name or ID
        pool: String,
        /// Host name or ID
        host: String,
    },
    /// Create a disk in the pool: blank, or filled from a source URL
    #[command(group(ArgGroup::new("contents").required(true).multiple(true).args(["size", "source"])))]
    CreateDisk {
        /// Pool name or ID
        #[arg(long)]
        pool: String,
        /// Name for the resulting disk storage object
        #[arg(long)]
        name: String,
        /// Disk size (e.g. 10GiB, 20GB, 53687091200); with --source, the size
        /// reported until the download has finished
        #[arg(long, value_parser = parse_size)]
        size: Option<i64>,
        /// URL to fill the disk from (e.g. a cloud image), downloaded in the
        /// background
        #[arg(long)]
        source: Option<String>,
        /// Reserve blocks upfront with fallocate (default: sparse)
        #[arg(long)]
        preallocate: bool,
    },
    /// Register a pre-provisioned LUN on a BLOCK pool as a disk storage object
    RegisterLun {
        /// Pool name or ID
        #[arg(long)]
        pool: String,
        /// Name for the resulting disk storage object
        #[arg(long)]
        name: String,
        /// LUN number on the iSCSI target
        #[arg(long)]
        lun: u32,
        /// LUN size (e.g. 1GiB)
        #[arg(long, value_parser = parse_size)]
        size: i64,
    },
    /// Import an OCI image into the pool (convert to OverlayBD)
    Import {
        /// Pool name or ID
        #[arg(long)]
        pool: String,
        /// OCI image reference (e.g. public.ecr.aws/docker/library/alpine:latest)
        #[arg(long)]
        image_ref: String,
        /// Name for the resulting storage object
        #[arg(long)]
        name: String,
    },
}

/// A new pool, of each type with what that type needs. Shared pools (all but
/// local ones) attach to every host that is up by themselves.
#[derive(Subcommand)]
enum NewPool {
    /// A directory on one host
    Local {
        #[command(flatten)]
        pool: PoolArgs,
        /// The directory on the host (e.g. /var/lib/qarax/images)
        #[arg(long)]
        path: String,
        /// Host name or ID to attach the pool to
        #[arg(long)]
        host: String,
    },
    /// An NFS export
    Nfs {
        #[command(flatten)]
        pool: PoolArgs,
        /// The export (e.g. nfs://server/export)
        #[arg(long)]
        url: String,
    },
    /// An OCI registry serving OverlayBD images
    #[command(name = "overlaybd")]
    OverlayBd {
        #[command(flatten)]
        pool: PoolArgs,
        /// The registry (e.g. http://registry:5000)
        #[arg(long)]
        url: String,
    },
    /// An iSCSI target
    Block {
        #[command(flatten)]
        pool: PoolArgs,
        /// The target portal: an IP address, optionally with a port (default 3260)
        #[arg(long)]
        portal: String,
        /// The target's IQN
        #[arg(long)]
        iqn: String,
    },
}

#[derive(Args)]
struct PoolArgs {
    /// Pool name
    #[arg(long)]
    name: String,
    /// Capacity (e.g. 100GiB, or bytes)
    #[arg(long, value_parser = parse_size)]
    capacity: Option<i64>,
}

#[derive(Args)]
pub struct StorageObjectArgs {
    #[command(subcommand)]
    command: StorageObjectCommand,
}

#[derive(Subcommand)]
enum StorageObjectCommand {
    /// List all storage objects
    List {
        /// Filter by storage pool name or ID
        #[arg(long)]
        pool: Option<String>,
        /// Filter by object type
        #[arg(long, value_enum)]
        object_type: Option<StorageObjectType>,
    },
    /// Get details of a storage object
    Get {
        /// Object name or ID
        object: String,
    },
    /// Create a storage object
    Create {
        /// Object name
        #[arg(long)]
        name: String,
        /// Storage pool name or ID (a random active pool if omitted)
        #[arg(long)]
        pool: Option<String>,
        /// Object type
        #[arg(long, value_enum)]
        object_type: StorageObjectType,
        /// Size (e.g. 10GiB, or bytes)
        #[arg(long, value_parser = parse_size)]
        size: i64,
        /// Parent object name or ID
        #[arg(long)]
        parent: Option<String>,
        /// A disk image's format. Without it, the node reads it from the image
        /// when a VM first uses the disk, and records it.
        #[arg(long, value_enum)]
        format: Option<ImageFormat>,
    },
    /// Delete a storage object
    Delete {
        /// Object name or ID
        object: String,
    },
}

/// A storage object's `config` as the CLI sets it.
#[derive(Serialize)]
struct ObjectConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    format: Option<ImageFormat>,
}

row!(StoragePool, |pool| {
    "ID": pool.id,
    "Name": pool.name,
    "Type": pool.pool_type,
    "Status": pool.status,
    "Capacity": or_dash(pool.capacity_bytes.map(bytes)),
    "Allocated": or_dash(pool.allocated_bytes.map(bytes)),
});

row!(PoolHost, |host| {
    "Host ID": host.host_id,
    "Name": host.host_name,
});

row!(StorageObject, |object| {
    "ID": object.id,
    "Name": object.name,
    "Pool": object.storage_pool_id,
    "Type": object.object_type,
    "Size": bytes(object.size_bytes),
});

pub async fn run_pool(
    args: StoragePoolArgs,
    client: &Client,
    output: OutputFormat,
) -> anyhow::Result<()> {
    let pool_id = |pool: String| async move { resolve::<StoragePool>(client, &pool).await };
    match args.command {
        StoragePoolCommand::List => {
            emit_list(&list::<StoragePool>(client, &NO_QUERY).await?, output)
        }
        StoragePoolCommand::Get { pool } => emit(
            &get::<StoragePool>(client, pool_id(pool).await?).await?,
            output,
        ),
        StoragePoolCommand::Create { kind } => {
            let (pool, pool_type, config, host) = match kind {
                NewPool::Local { pool, path, host } => (
                    pool,
                    StoragePoolType::Local,
                    serde_json::json!({ "path": path }),
                    Some(host),
                ),
                NewPool::Nfs { pool, url } => (
                    pool,
                    StoragePoolType::Nfs,
                    serde_json::json!({ "url": url }),
                    None,
                ),
                NewPool::OverlayBd { pool, url } => (
                    pool,
                    StoragePoolType::OverlayBd,
                    serde_json::json!({ "url": url }),
                    None,
                ),
                NewPool::Block { pool, portal, iqn } => (
                    pool,
                    StoragePoolType::Block,
                    serde_json::json!({ "portal": portal, "iqn": iqn }),
                    None,
                ),
            };
            let new = NewStoragePool {
                name: pool.name,
                pool_type,
                config,
                capacity_bytes: pool.capacity,
            };
            let id = create::<StoragePool>(client, &new).await?;
            if let Some(host) = host {
                attach(client, id, resolve::<Host>(client, &host).await?).await?;
            }
            created("storage pool", id, output)
        }
        StoragePoolCommand::Delete { pool } => {
            let id = pool_id(pool).await?;
            delete::<StoragePool>(client, id).await?;
            println!("Deleted storage pool: {id}");
            Ok(())
        }
        StoragePoolCommand::Hosts { pool } => {
            let id = pool_id(pool).await?;
            let hosts: Vec<PoolHost> = client
                .get(&format!("/storage-pools/{id}/hosts"))
                .fetch()
                .await?;
            emit_list(&hosts, output)
        }
        StoragePoolCommand::AttachHost { pool, host, all: _ } => {
            let id = pool_id(pool.clone()).await?;
            match host {
                Some(host) => {
                    attach(client, id, resolve::<Host>(client, &host).await?).await?;
                    println!("Attached host {host} to pool {pool}");
                }
                // --all, which clap requires without a host.
                None => {
                    let hosts = list::<Host>(client, &NO_QUERY).await?;
                    for host in hosts.iter().filter(|host| host.status == HostStatus::Up) {
                        match attach(client, id, host.id).await {
                            Ok(()) => println!("Attached host {} to pool {pool}", host.name),
                            Err(error) => eprintln!(
                                "Warning: failed to attach host {} ({}): {error:#}",
                                host.name, host.id
                            ),
                        }
                    }
                }
            }
            Ok(())
        }
        StoragePoolCommand::DetachHost { pool, host } => {
            let id = pool_id(pool.clone()).await?;
            let host_id = resolve::<Host>(client, &host).await?;
            client
                .delete(&format!("/storage-pools/{id}/hosts/{host_id}"))
                .call()
                .await?;
            println!("Detached host {host} from pool {pool}");
            Ok(())
        }
        StoragePoolCommand::CreateDisk {
            pool,
            name,
            size,
            source,
            preallocate,
        } => {
            let id = pool_id(pool).await?;
            let request = CreateDiskRequest {
                name,
                size_bytes: size,
                source_url: source,
                preallocate,
            };
            let disk: CreateDiskResponse = client
                .post(&format!("/storage-pools/{id}/disks"))
                .json(&request)
                .fetch()
                .await?;
            match disk.job_id {
                None => created("disk", disk.storage_object_id, output),
                Some(job_id) => {
                    let what = format!("Downloading disk: {}", disk.storage_object_id);
                    wait::follow(client, &what, job_id, &disk, output).await
                }
            }
        }
        StoragePoolCommand::RegisterLun {
            pool,
            name,
            lun,
            size,
        } => {
            let id = pool_id(pool).await?;
            let request = RegisterLunRequest {
                name,
                lun,
                size_bytes: size,
            };
            let disk: CreateDiskResponse = client
                .post(&format!("/storage-pools/{id}/luns"))
                .json(&request)
                .fetch()
                .await?;
            created("disk", disk.storage_object_id, output)
        }
        StoragePoolCommand::Import {
            pool,
            image_ref,
            name,
        } => {
            let id = pool_id(pool).await?;
            let request = ImportToPoolRequest { name, image_ref };
            let import: ImportToPoolResponse = client
                .post(&format!("/storage-pools/{id}/import"))
                .json(&request)
                .fetch()
                .await?;
            let what = format!(
                "Importing into storage object: {}",
                import.storage_object_id
            );
            wait::follow(client, &what, import.job_id, &import, output).await
        }
    }
}

async fn attach(client: &Client, pool_id: uuid::Uuid, host_id: uuid::Uuid) -> anyhow::Result<()> {
    client
        .post(&format!("/storage-pools/{pool_id}/hosts"))
        .json(&AttachPoolHostRequest { host_id })
        .call()
        .await
        .map(drop)
}

pub async fn run_object(
    args: StorageObjectArgs,
    client: &Client,
    output: OutputFormat,
) -> anyhow::Result<()> {
    match args.command {
        StorageObjectCommand::List { pool, object_type } => {
            let query = [
                (
                    "pool_id",
                    resolve_opt::<StoragePool>(client, pool.as_deref())
                        .await?
                        .map(|id| id.to_string()),
                ),
                ("object_type", object_type.map(|kind| kind.to_string())),
            ];
            emit_list(&list::<StorageObject>(client, &query).await?, output)
        }
        StorageObjectCommand::Get { object } => {
            let id = resolve::<StorageObject>(client, &object).await?;
            emit(&get::<StorageObject>(client, id).await?, output)
        }
        StorageObjectCommand::Create {
            name,
            pool,
            object_type,
            size,
            parent,
            format,
        } => {
            let new = NewStorageObject {
                name,
                storage_pool_id: resolve_opt::<StoragePool>(client, pool.as_deref()).await?,
                object_type,
                size_bytes: size,
                config: serde_json::to_value(ObjectConfig { format })?,
                parent_id: resolve_opt::<StorageObject>(client, parent.as_deref()).await?,
            };
            created(
                "storage object",
                create::<StorageObject>(client, &new).await?,
                output,
            )
        }
        StorageObjectCommand::Delete { object } => {
            let id = resolve::<StorageObject>(client, &object).await?;
            let response = delete::<StorageObject>(client, id).await?;
            match response.status() {
                reqwest::StatusCode::ACCEPTED => println!(
                    "Deletion accepted for storage object {id}; file cleanup is pending and will be retried automatically"
                ),
                _ => println!("Deleted storage object: {id}"),
            }
            Ok(())
        }
    }
}
