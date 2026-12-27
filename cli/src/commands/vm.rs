use std::{num::NonZeroU16, path::PathBuf};

use anyhow::Context;
use clap::{Args, Subcommand};
use qarax_api::{
    boot_sources::BootSource,
    hosts::Host,
    instance_types::InstanceType,
    network_interfaces::{NetworkInterface, RateLimiterConfig, TokenBucket},
    networks::Network,
    security_groups::SecurityGroup,
    snapshots::Snapshot,
    storage_objects::StorageObject,
    storage_pools::StoragePool,
    vm_disks::VmDisk,
    vm_secrets::{NewVmSecret, VmSecret},
    vm_templates::VmTemplate,
    vms::{
        AttachDiskRequest, AttachSecurityGroupRequest, BootMode, CommitVmRequest, CommitVmResponse,
        CreateSnapshotRequest, CreateVmResponse, DiskResizeRequest, ErofsTransport, ForkVmRequest,
        Hypervisor, MigrationMemoryMode, MigrationOptions, MigrationTimeoutAction, NewVm,
        NewVmNetwork, RestoreRequest, RunVmRequest, Vm, VmImagePreflightRequest,
        VmImagePreflightResponse, VmMigrateRequest, VmMigrateResponse, VmResizeRequest,
        VmStartResponse, VmStatus,
    },
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    Gpus, Placement,
    files::{self, FileCommand},
    journal::{self, JournalArgs},
    parse_secret, parse_size,
    process::{self, ProcessCommand},
};
use crate::{
    client::{Call, Client, delete, get, list, pick, resolve, resolve_opt},
    console,
    output::{OutputFormat, bytes, created, emit, emit_list, or_dash, row},
    wait,
};

#[derive(Args)]
pub struct VmArgs {
    #[command(subcommand)]
    command: VmCommand,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum VmCommand {
    /// List all VMs
    List {
        /// Filter by tag (can be repeated; VMs must have all specified tags)
        #[arg(long = "tag")]
        tags: Vec<String>,
    },
    /// Get a VM, with its disks and NICs
    Get {
        /// VM name or ID
        vm: String,
    },
    /// Create a new VM
    Create(CreateArgs),
    /// Run a VM of a template: made, started and followed until its guest
    /// agent answers. A template with a pool hands one out at once
    Run {
        /// VM template name or ID
        #[arg(long)]
        template: String,
        /// VM name (one is made up if omitted)
        #[arg(long)]
        name: Option<String>,
        /// Delete the VM once nothing has called its guest (exec, cp, ...)
        /// for this many seconds. Kept until deleted if omitted
        #[arg(long)]
        idle_timeout: Option<i32>,
        /// Network name or ID to attach the VM to, instead of its
        /// template's; the VM is then booted, not taken from the pool
        #[arg(long)]
        network: Option<String>,
    },
    /// Count now as a VM's last activity, which restarts its idle timeout
    /// and wakes it if it is suspended
    Keepalive {
        /// VM name or ID
        vm: String,
    },
    /// Delete a VM
    Delete {
        /// VM name or ID
        vm: String,
    },
    /// Start a VM
    Start {
        /// VM name or ID
        vm: String,
    },
    /// Check whether an OCI image is likely to boot on a real Qarax host/backend
    Preflight {
        /// OCI image reference
        #[arg(long)]
        image_ref: String,
        /// Host name or ID to check on (default: one the scheduler picks)
        #[arg(long)]
        host: Option<String>,
        /// Target architecture
        #[arg(long)]
        architecture: Option<String>,
        /// Boot mode (default: kernel)
        #[arg(long, value_enum)]
        boot_mode: Option<BootMode>,
    },
    /// Stop a VM, letting the guest shut down first (forced off after the
    /// node's graceful stop timeout)
    Stop(Power),
    /// Force stop (hard power-off) a VM
    ForceStop(Power),
    /// Pause a VM
    Pause(Power),
    /// Resume a paused VM, or wake a suspended one
    Resume(Power),
    /// Suspend a running VM to its host's disk: it holds none of the host's
    /// memory or vCPUs until a call to its guest, a keepalive or a resume
    /// wakes it where it left off
    Suspend(Power),
    /// Checkpoint a running VM: take a snapshot of it that it goes on from, so
    /// that its next one stores only what changed since, where the host's
    /// filesystem has reflinks. Cuts off calls to its guest that still run
    Checkpoint {
        /// VM name or ID
        vm: String,
        /// Name for the checkpoint (auto-generated if omitted)
        #[arg(long)]
        name: Option<String>,
        /// Storage pool name or ID to store it in (auto-selected if omitted)
        #[arg(long)]
        pool: Option<String>,
    },
    /// Fork a VM: new VMs on its host that continue from its current state
    /// (memory, processes, files), or from a snapshot of it
    Fork {
        /// VM name or ID
        vm: String,
        /// How many forks to make, from 1 to 16
        #[arg(long, default_value_t = 1)]
        count: u32,
        /// Snapshot name or ID to continue from; the VM needn't be running
        #[arg(long)]
        snapshot: Option<String>,
    },
    /// Print the VM's console log
    Console {
        /// VM name or ID
        vm: String,
    },
    /// Attach an interactive WebSocket console to a running VM
    Attach {
        /// VM name or ID
        vm: String,
    },
    #[command(flatten)]
    Process(ProcessCommand),
    #[command(flatten)]
    Files(FileCommand),
    /// List what was done in its guest through the API: commands run, files
    /// written, signals sent and snapshots restored, oldest first
    Journal(JournalArgs),
    /// Attach a storage object as a disk on a VM (local, NFS, or iSCSI)
    AttachDisk {
        /// VM name or ID
        vm: String,
        /// Storage object name or ID to attach as a disk
        #[arg(long)]
        object: String,
        /// Logical device name inside the VM (e.g. "vda"); auto-generated if omitted
        #[arg(long)]
        logical_name: Option<String>,
        /// Boot order priority (lower = higher priority; default: 0)
        #[arg(long)]
        boot_order: Option<i32>,
        /// Limit the disk to this many bytes per second (e.g. 50MiB)
        #[arg(long, value_parser = parse_size)]
        bandwidth_limit: Option<i64>,
        /// Limit the disk to this many I/O operations per second
        #[arg(long)]
        ops_limit: Option<i64>,
    },
    /// Remove a disk from a VM (hotunplugs if VM is running)
    RemoveDisk {
        /// VM name or ID
        vm: String,
        /// Disk logical name to remove (e.g. "disk0")
        #[arg(long)]
        device_id: String,
    },
    /// Add a NIC to a VM (hotplugs if VM is running)
    AddNic {
        /// VM name or ID
        vm: String,
        /// Device ID for the new NIC (e.g. "net1"); auto-generated if omitted
        #[arg(long, default_value = "")]
        device_id: String,
        /// Network name or ID for managed IP allocation
        #[arg(long)]
        network: Option<String>,
        /// Static IP address (requires --network)
        #[arg(long, requires = "network")]
        ip: Option<String>,
        /// Guest MAC address
        #[arg(long)]
        mac: Option<String>,
        /// Pre-created TAP device name
        #[arg(long)]
        tap: Option<String>,
        /// MTU override
        #[arg(long)]
        mtu: Option<i32>,
        /// Enable TCP Segmentation Offload for the NIC
        #[arg(long)]
        offload_tso: Option<bool>,
        /// Enable UDP Fragmentation Offload for the NIC
        #[arg(long)]
        offload_ufo: Option<bool>,
        /// Enable checksum offload for the NIC
        #[arg(long)]
        offload_csum: Option<bool>,
        /// Limit the NIC to this many bytes per second each way (e.g. 10MiB)
        #[arg(long, value_parser = parse_size)]
        bandwidth_limit: Option<i64>,
        /// Limit the NIC to this many packets per second each way
        #[arg(long)]
        ops_limit: Option<i64>,
    },
    /// Remove a NIC from a VM (hotunplugs if VM is running)
    RemoveNic {
        /// VM name or ID
        vm: String,
        /// NIC device ID to remove (e.g. "net0")
        #[arg(long)]
        device_id: String,
    },
    /// List the secrets a VM uses, by the variables with their placeholders
    ListSecrets {
        /// VM name or ID
        vm: String,
    },
    /// List security groups bound to a VM
    ListSecurityGroups {
        /// VM name or ID
        vm: String,
    },
    /// Bind a security group to a VM
    AttachSecurityGroup {
        /// VM name or ID
        vm: String,
        /// Security group name or ID
        #[arg(long)]
        security_group: String,
    },
    /// Remove a security group from a VM
    DetachSecurityGroup {
        /// VM name or ID
        vm: String,
        /// Security group name or ID
        #[arg(long)]
        security_group: String,
    },
    /// Open a port of a VM: the ingress takes HTTP requests to it, from
    /// whoever reaches it, without an API token
    OpenPort {
        /// VM name or ID
        vm: String,
        /// The port, on the guest's loopback
        port: NonZeroU16,
    },
    /// Close a port of a VM: requests to it need an API token again
    ClosePort {
        /// VM name or ID
        vm: String,
        /// The port, on the guest's loopback
        port: NonZeroU16,
    },
    /// Grow a VM's disk: live, seen by the guest at once, when the VM is running
    ResizeDisk {
        /// VM name or ID
        vm: String,
        /// Logical disk name (e.g. "rootfs" or "disk0")
        #[arg(long)]
        disk: String,
        /// New size (e.g. 20GiB; larger than the current size, a multiple of 1 MiB)
        #[arg(long, value_parser = parse_size)]
        size: i64,
    },
    /// Resize vCPUs and/or memory of a running VM (hotplug)
    Resize {
        /// VM name or ID
        vm: String,
        /// Target vCPU count (must be within [boot_vcpus, max_vcpus])
        #[arg(long, required_unless_present = "ram")]
        vcpus: Option<i32>,
        /// Target memory size (e.g. 4GiB; must be within [memory_size, memory_size + hotplug_size])
        #[arg(long, value_parser = parse_size)]
        ram: Option<i64>,
    },
    /// Live-migrate a running VM to another host (NFS-backed storage only)
    Migrate {
        /// VM name or ID
        vm: String,
        /// Destination host name or ID
        #[arg(long)]
        host: String,
        /// Longest pause of the guest at switch-over to aim for, in
        /// milliseconds (default 300)
        #[arg(long)]
        max_downtime_ms: Option<i64>,
        /// Give up after this many seconds (default 3600)
        #[arg(long)]
        timeout_secs: Option<i64>,
        /// At the timeout, cancel, or switch over with a longer pause
        #[arg(long, value_enum, default_value_t)]
        on_timeout: MigrationTimeoutAction,
        /// Parallel TCP connections for the memory transfer (1-128, default 1;
        /// precopy only)
        #[arg(long)]
        connections: Option<i32>,
        /// Move memory before switching over (precopy), or after (postcopy:
        /// always finishes, but the VM is lost if the source host or network
        /// fails before all of it has moved)
        #[arg(long, value_enum, default_value_t)]
        memory_mode: MigrationMemoryMode,
    },
    /// Convert an OCI image VM to a standalone raw disk (like docker commit)
    Commit {
        /// VM name or ID
        vm: String,
        /// Storage pool name or ID for the committed raw disk (Local or NFS)
        #[arg(long)]
        storage_pool: String,
        /// Size of the committed disk (e.g. 10GiB, or bytes)
        #[arg(long, value_parser = parse_size)]
        size: i64,
    },
    /// Manage VM snapshots
    Snapshot {
        #[command(subcommand)]
        command: SnapshotCommand,
    },
}

#[derive(Args)]
struct CreateArgs {
    /// VM name
    #[arg(long)]
    name: String,
    /// VM tag to attach. Repeat to set multiple tags.
    #[arg(long = "tag")]
    tags: Vec<String>,
    /// Number of vCPUs at boot
    #[arg(long)]
    vcpus: Option<i32>,
    /// Maximum vCPUs (default: the instance type's or template's, else --vcpus)
    #[arg(long)]
    max_vcpus: Option<i32>,
    /// Memory size (e.g. 2GiB, 512MiB, 1073741824)
    #[arg(long, value_parser = parse_size)]
    memory: Option<i64>,
    /// VM template name or ID
    #[arg(long)]
    template: Option<String>,
    /// Instance type name or ID
    #[arg(long)]
    instance_type: Option<String>,
    /// Hypervisor (default: the template's, else cloud_hv)
    #[arg(long, value_enum)]
    hypervisor: Option<Hypervisor>,
    /// Target architecture (e.g. x86_64, aarch64, riscv64)
    #[arg(long)]
    architecture: Option<String>,
    /// Boot source name or ID
    #[arg(long)]
    boot_source: Option<String>,
    /// Root disk storage object name or ID
    #[arg(long)]
    root_disk: Option<String>,
    /// Description
    #[arg(long)]
    description: Option<String>,
    /// OCI image reference (triggers async creation). The host flattens the
    /// image into a read-only EROFS image mapped into the guest; its writes
    /// live in guest tmpfs by default, or on a disk with --image-upper-size or
    /// --persistent-upper-pool
    #[arg(long)]
    image_ref: Option<String>,
    /// Size of the ext4 overlayfs upper disk for EROFS VMs (e.g. 10GiB; min 16MiB).
    /// With --persistent-upper-pool, sizes the persistent upper disk (default 64GiB);
    /// without it, creates a node-local ephemeral sparse ext4 upper disk instead of tmpfs.
    #[arg(long, value_parser = parse_size)]
    image_upper_size: Option<i64>,
    /// Guest block/memory transport for EROFS root images: auto (default),
    /// pmem (virtio-pmem DAX), or virtio-blk (read-only block device)
    #[arg(long, value_enum)]
    image_transport: Option<ErofsTransport>,
    /// Boot mode: kernel (direct Linux boot via kernel+initramfs, default) or
    /// firmware (UEFI/EDK2: for cloud images, Windows, or any disk with its
    /// own EFI bootloader; use with --root-disk pointing to a UEFI image)
    #[arg(long, value_enum)]
    boot_mode: Option<BootMode>,
    /// Network name or ID to attach the VM to (allocates an IP automatically)
    #[arg(long)]
    network: Option<String>,
    /// Static IP address to assign to the VM (requires --network)
    #[arg(long, requires = "network")]
    ip: Option<String>,
    /// Security group name or ID to bind to the VM. Repeat to attach multiple groups.
    #[arg(long = "security-group")]
    security_groups: Vec<String>,
    /// A secret the VM uses without seeing it, such as
    /// API_KEY=env://API_KEY@api.example.com. The reference is one of the
    /// control plane's: env://VARIABLE or file:///path. The guest gets a
    /// placeholder in the variable, which the host replaces in requests to the
    /// hosts given (*.example.com for all under one). Repeat for more; they
    /// replace the template's. Needs --image-ref
    #[arg(long = "secret", value_name = "NAME=REFERENCE@HOST[,HOST]", value_parser = parse_secret)]
    secrets: Vec<NewVmSecret>,
    /// Enable TCP Segmentation Offload for the primary NIC (requires --ip)
    #[arg(long, requires = "ip")]
    offload_tso: Option<bool>,
    /// Enable UDP Fragmentation Offload for the primary NIC (requires --ip)
    #[arg(long, requires = "ip")]
    offload_ufo: Option<bool>,
    /// Enable checksum offload for the primary NIC (requires --ip)
    #[arg(long, requires = "ip")]
    offload_csum: Option<bool>,
    /// Path to cloud-init user-data file (triggers NoCloud seed disk attachment)
    #[arg(long, value_name = "FILE")]
    cloud_init_user_data: Option<PathBuf>,
    /// Path to cloud-init meta-data file (auto-generated from VM name/id if omitted)
    #[arg(long, value_name = "FILE", requires = "cloud_init_user_data")]
    cloud_init_meta_data: Option<PathBuf>,
    /// Path to cloud-init network-config file (suppresses kernel ip= params when set)
    #[arg(long, value_name = "FILE", requires = "cloud_init_user_data")]
    cloud_init_network_config: Option<PathBuf>,
    /// Enable the guest agent used by `qarax vm exec`
    #[arg(long)]
    guest_agent: bool,
    /// Enable high availability: restart the VM on another host if its
    /// host fails. Requires all VM disks to be on shared storage pools.
    #[arg(long)]
    ha: bool,
    /// Limit the VM's disks together to this many bytes per second (e.g.
    /// 200MiB); disks attached with a limit of their own keep theirs
    #[arg(long, value_parser = parse_size)]
    disk_bandwidth_limit: Option<i64>,
    /// Limit the VM's disks together to this many I/O operations per second
    #[arg(long)]
    disk_ops_limit: Option<i64>,
    #[command(flatten)]
    gpus: Option<Gpus>,
    /// Pin VM to a specific host NUMA node (0-indexed). Ignored when --gpu-count is set
    /// (GPU-local NUMA is used automatically in that case).
    #[arg(long)]
    numa_node: Option<i32>,
    /// Storage pool name or ID for a persistent OCI upper layer (requires --image-ref).
    /// The pool must be Local or NFS and attached to the host running the VM.
    #[arg(long, requires = "image_ref")]
    persistent_upper_pool: Option<String>,
    #[command(flatten)]
    placement: Option<Placement>,
}

/// A change of a VM's power state, which `--wait` waits out.
#[derive(Args)]
struct Power {
    /// VM name or ID
    vm: String,
    /// Block until the VM is in the state the command puts it in
    #[arg(short, long)]
    wait: bool,
}

#[derive(Subcommand)]
enum SnapshotCommand {
    /// Create a snapshot of a running VM
    Create {
        /// VM name or ID
        vm: String,
        /// Name for the snapshot (auto-generated if omitted)
        #[arg(long)]
        name: Option<String>,
        /// Storage pool name or ID to store the snapshot in (auto-selected if omitted)
        #[arg(long)]
        pool: Option<String>,
    },
    /// List snapshots for a VM
    List {
        /// VM name or ID
        vm: String,
    },
    /// Restore a VM from a snapshot
    Restore {
        /// VM name or ID
        vm: String,
        /// Snapshot name or ID to restore from
        #[arg(long)]
        snapshot: String,
    },
    /// Delete a snapshot, its backup and its stored data
    Delete {
        /// VM name or ID
        vm: String,
        /// Snapshot name or ID to delete
        #[arg(long)]
        snapshot: String,
    },
}

/// A VM with its disks and NICs, as `vm get` shows it.
#[derive(Serialize)]
struct VmDetail {
    #[serde(flatten)]
    vm: Vm,
    disks: Vec<VmDisk>,
    nics: Vec<NetworkInterface>,
}

/// What creating a VM answers: its ID, or, for one that pulls an image first,
/// the job that makes it.
#[derive(Deserialize)]
#[serde(untagged)]
enum Created {
    Accepted(CreateVmResponse),
    Id(Uuid),
}

row!(VmSecret, |secret| {
    "Name": secret.name,
    "Hosts": secret.hosts.join(", "),
});

row!(Vm, |vm| {
    "ID": vm.id,
    "Name": vm.name,
    "Status": vm.status,
    "Host": or_dash(vm.host_id),
    "vCPUs": format!("{}/{}", vm.boot_vcpus, vm.max_vcpus),
    "Memory": bytes(vm.memory_size),
    "Image": or_dash(vm.image_ref.as_ref()),
    "Tags": vm.tags.join(","),
});

row!(Snapshot, |snapshot| {
    "ID": snapshot.id,
    "Name": snapshot.name,
    "Status": snapshot.status,
    "Created": snapshot.created_at,
});

pub async fn run(args: VmArgs, client: &Client, output: OutputFormat) -> anyhow::Result<()> {
    match args.command {
        VmCommand::List { tags } => {
            let tags = (!tags.is_empty()).then(|| tags.join(","));
            emit_list(&list::<Vm>(client, &[("tags", tags)]).await?, output)
        }
        VmCommand::Get { vm } => {
            let id = resolve::<Vm>(client, &vm).await?;
            let detail = VmDetail {
                vm: get(client, id).await?,
                disks: client.get(&format!("/vms/{id}/disks")).fetch().await?,
                nics: client.get(&format!("/vms/{id}/nics")).fetch().await?,
            };
            emit(&detail, output)
        }
        VmCommand::Create(args) => create(client, args, output).await,
        VmCommand::Run {
            template,
            name,
            idle_timeout,
            network,
        } => {
            let name = name.unwrap_or_else(|| format!("vm-{}", &Uuid::new_v4().to_string()[..8]));
            let template_id = resolve::<VmTemplate>(client, &template).await?;
            let request = RunVmRequest {
                name: name.clone(),
                idle_timeout_secs: idle_timeout,
                instance_type_id: None,
                network_id: resolve_opt::<Network>(client, network.as_deref()).await?,
            };
            let started: CreateVmResponse = client
                .post(&format!("/vm-templates/{template_id}/run"))
                .json(&request)
                .fetch()
                .await?;
            wait::follow(
                client,
                &format!("Running VM: {name} ({})", started.vm_id),
                started.job_id,
                &started,
                output,
            )
            .await
        }
        VmCommand::Keepalive { vm } => {
            let id = resolve::<Vm>(client, &vm).await?;
            client.post(&format!("/vms/{id}/keepalive")).call().await?;
            println!("Kept VM alive: {vm}");
            Ok(())
        }
        VmCommand::Delete { vm } => {
            delete::<Vm>(client, resolve::<Vm>(client, &vm).await?).await?;
            println!("Deleted VM: {vm}");
            Ok(())
        }
        VmCommand::Start { vm } => {
            let id = resolve::<Vm>(client, &vm).await?;
            let started: VmStartResponse = client.post(&format!("/vms/{id}/start")).fetch().await?;
            wait::follow(
                client,
                &format!("Starting VM: {vm}"),
                started.job_id,
                &started,
                output,
            )
            .await
        }
        VmCommand::Preflight {
            image_ref,
            host,
            architecture,
            boot_mode,
        } => {
            let request = VmImagePreflightRequest {
                image_ref,
                host_id: resolve_opt::<Host>(client, host.as_deref()).await?,
                architecture,
                boot_mode,
            };
            let response: VmImagePreflightResponse =
                client.post("/vms/preflight").json(&request).fetch().await?;
            emit(&response, output)
        }
        VmCommand::Stop(power) => {
            power
                .run(client, "stop", VmStatus::Shutdown, "Stopped")
                .await
        }
        VmCommand::ForceStop(power) => {
            power
                .run(client, "force-stop", VmStatus::Shutdown, "Force stopped")
                .await
        }
        VmCommand::Pause(power) => power.run(client, "pause", VmStatus::Paused, "Paused").await,
        VmCommand::Resume(power) => {
            power
                .run(client, "resume", VmStatus::Running, "Resumed")
                .await
        }
        VmCommand::Suspend(power) => {
            power
                .run(client, "suspend", VmStatus::Suspended, "Suspended")
                .await
        }
        VmCommand::Checkpoint { vm, name, pool } => {
            let id = resolve::<Vm>(client, &vm).await?;
            let request = CreateSnapshotRequest {
                name,
                storage_pool_id: resolve_opt::<StoragePool>(client, pool.as_deref()).await?,
            };
            let checkpoint: Snapshot = client
                .post(&format!("/vms/{id}/checkpoint"))
                .json(&request)
                .fetch()
                .await?;
            emit(&checkpoint, output)
        }
        VmCommand::Fork {
            vm,
            count,
            snapshot,
        } => {
            let id = resolve::<Vm>(client, &vm).await?;
            let snapshot_id = match snapshot {
                Some(snapshot) => {
                    let (_, snapshots) = snapshots(client, &vm).await?;
                    Some(pick(snapshots, &snapshot)?.id)
                }
                None => None,
            };
            let forks: Vec<Vm> = client
                .post(&format!("/vms/{id}/fork"))
                .json(&ForkVmRequest {
                    count: Some(count),
                    snapshot_id,
                })
                .fetch()
                .await?;
            emit_list(&forks, output)
        }
        VmCommand::Console { vm } => {
            let id = resolve::<Vm>(client, &vm).await?;
            print!(
                "{}",
                client
                    .get(&format!("/vms/{id}/console"))
                    .call()
                    .await?
                    .text()
                    .await?
            );
            Ok(())
        }
        VmCommand::Attach { vm } => {
            console::attach(
                client.base_url(),
                client.token(),
                resolve::<Vm>(client, &vm).await?,
            )
            .await
        }
        VmCommand::Process(command) => {
            let id = resolve::<Vm>(client, command.target()).await?;
            process::run(client, &format!("/vms/{id}"), command, output).await
        }
        VmCommand::Files(command) => {
            let copy = command.copy()?;
            let id = resolve::<Vm>(client, &copy.target).await?;
            files::run(client, &format!("/vms/{id}"), copy, output).await
        }
        VmCommand::Journal(args) => {
            let id = resolve::<Vm>(client, &args.vm).await?;
            journal::run(client, &format!("/vms/{id}"), args, output).await
        }
        VmCommand::AttachDisk {
            vm,
            object,
            logical_name,
            boot_order,
            bandwidth_limit,
            ops_limit,
        } => {
            let id = resolve::<Vm>(client, &vm).await?;
            let request = AttachDiskRequest {
                storage_object_id: resolve::<StorageObject>(client, &object).await?,
                logical_name,
                boot_order,
                rate_limiter: per_second(bandwidth_limit, ops_limit),
            };
            let disk: VmDisk = client
                .post(&format!("/vms/{id}/disks"))
                .json(&request)
                .fetch()
                .await?;
            emit(&disk, output)
        }
        VmCommand::RemoveDisk { vm, device_id } => {
            let id = resolve::<Vm>(client, &vm).await?;
            client
                .delete(&format!("/vms/{id}/disks/{device_id}"))
                .call()
                .await?;
            println!("Removed disk {device_id} from VM {vm}");
            Ok(())
        }
        VmCommand::AddNic {
            vm,
            device_id,
            network,
            ip,
            mac,
            tap,
            mtu,
            offload_tso,
            offload_ufo,
            offload_csum,
            bandwidth_limit,
            ops_limit,
        } => {
            let id = resolve::<Vm>(client, &vm).await?;
            let request = NewVmNetwork {
                id: device_id,
                network_id: resolve_opt::<Network>(client, network.as_deref()).await?,
                ip,
                mac,
                tap,
                mtu,
                offload_tso,
                offload_ufo,
                offload_csum,
                rate_limiter: per_second(bandwidth_limit, ops_limit),
                ..NewVmNetwork::default()
            };
            let nic: NetworkInterface = client
                .post(&format!("/vms/{id}/nics"))
                .json(&request)
                .fetch()
                .await?;
            emit(&nic, output)
        }
        VmCommand::RemoveNic { vm, device_id } => {
            let id = resolve::<Vm>(client, &vm).await?;
            client
                .delete(&format!("/vms/{id}/nics/{device_id}"))
                .call()
                .await?;
            println!("Removed NIC {device_id} from VM {vm}");
            Ok(())
        }
        VmCommand::ListSecrets { vm } => {
            let id = resolve::<Vm>(client, &vm).await?;
            let secrets: Vec<VmSecret> = client.get(&format!("/vms/{id}/secrets")).fetch().await?;
            emit_list(&secrets, output)
        }
        VmCommand::ListSecurityGroups { vm } => {
            let id = resolve::<Vm>(client, &vm).await?;
            let groups: Vec<SecurityGroup> = client
                .get(&format!("/vms/{id}/security-groups"))
                .fetch()
                .await?;
            emit_list(&groups, output)
        }
        VmCommand::AttachSecurityGroup { vm, security_group } => {
            let id = resolve::<Vm>(client, &vm).await?;
            let request = AttachSecurityGroupRequest {
                security_group_id: resolve::<SecurityGroup>(client, &security_group).await?,
            };
            client
                .post(&format!("/vms/{id}/security-groups"))
                .json(&request)
                .call()
                .await?;
            println!("Attached security group {security_group} to VM {vm}");
            Ok(())
        }
        VmCommand::DetachSecurityGroup { vm, security_group } => {
            let id = resolve::<Vm>(client, &vm).await?;
            let group_id = resolve::<SecurityGroup>(client, &security_group).await?;
            client
                .delete(&format!("/vms/{id}/security-groups/{group_id}"))
                .call()
                .await?;
            println!("Detached security group {security_group} from VM {vm}");
            Ok(())
        }
        VmCommand::OpenPort { vm, port } => {
            let id = resolve::<Vm>(client, &vm).await?;
            client
                .put(&format!("/vms/{id}/open-ports/{port}"))
                .call()
                .await?;
            println!("Opened port {port} of VM {vm}: requests to it need no API token");
            Ok(())
        }
        VmCommand::ClosePort { vm, port } => {
            let id = resolve::<Vm>(client, &vm).await?;
            client
                .delete(&format!("/vms/{id}/open-ports/{port}"))
                .call()
                .await?;
            println!("Closed port {port} of VM {vm}: requests to it need an API token");
            Ok(())
        }
        VmCommand::ResizeDisk { vm, disk, size } => {
            let id = resolve::<Vm>(client, &vm).await?;
            let resized: StorageObject = client
                .put(&format!("/vms/{id}/disks/{disk}/resize"))
                .json(&DiskResizeRequest {
                    new_size_bytes: size,
                })
                .fetch()
                .await?;
            emit(&resized, output)
        }
        VmCommand::Resize { vm, vcpus, ram } => {
            let id = resolve::<Vm>(client, &vm).await?;
            let request = VmResizeRequest {
                desired_vcpus: vcpus,
                desired_ram: ram,
            };
            let resized: Vm = client
                .put(&format!("/vms/{id}/resize"))
                .json(&request)
                .fetch()
                .await?;
            emit(&resized, output)
        }
        VmCommand::Migrate {
            vm,
            host,
            max_downtime_ms,
            timeout_secs,
            on_timeout,
            connections,
            memory_mode,
        } => {
            let id = resolve::<Vm>(client, &vm).await?;
            let request = VmMigrateRequest {
                target_host_id: resolve::<Host>(client, &host).await?,
                options: MigrationOptions {
                    max_downtime_ms,
                    timeout_secs,
                    on_timeout,
                    connections,
                    memory_mode,
                },
            };
            let accepted: VmMigrateResponse = client
                .post(&format!("/vms/{id}/migrate"))
                .json(&request)
                .fetch()
                .await?;
            wait::follow(
                client,
                &format!("Migrating VM: {vm}"),
                accepted.job_id,
                &accepted,
                output,
            )
            .await
        }
        VmCommand::Commit {
            vm,
            storage_pool,
            size,
        } => {
            let id = resolve::<Vm>(client, &vm).await?;
            let request = CommitVmRequest {
                storage_pool_id: resolve::<StoragePool>(client, &storage_pool).await?,
                size_bytes: size,
            };
            let accepted: CommitVmResponse = client
                .post(&format!("/vms/{id}/commit"))
                .json(&request)
                .fetch()
                .await?;
            wait::follow(
                client,
                &format!("Committing VM: {vm}"),
                accepted.job_id,
                &accepted,
                output,
            )
            .await
        }
        VmCommand::Snapshot { command } => snapshot(client, command, output).await,
    }
}

async fn create(client: &Client, args: CreateArgs, output: OutputFormat) -> anyhow::Result<()> {
    let read = |path: Option<PathBuf>| {
        path.map(|path| {
            std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))
        })
        .transpose()
    };
    // --network alone has the server allocate the NIC's address; a NIC with a
    // static one is spelled out (the server allocates only for the former).
    let (network_id, networks) = match args.network {
        None => (None, None),
        Some(network) => {
            let network_id = resolve::<Network>(client, &network).await?;
            match args.ip {
                None => (Some(network_id), None),
                Some(ip) => {
                    let nic = NewVmNetwork {
                        id: "net0".to_string(),
                        network_id: Some(network_id),
                        ip: Some(ip),
                        offload_tso: args.offload_tso,
                        offload_ufo: args.offload_ufo,
                        offload_csum: args.offload_csum,
                        ..NewVmNetwork::default()
                    };
                    (None, Some(vec![nic]))
                }
            }
        }
    };
    let mut security_group_ids = Vec::new();
    for group in &args.security_groups {
        security_group_ids.push(resolve::<SecurityGroup>(client, group).await?);
    }
    let new = NewVm {
        name: args.name,
        tags: Some(args.tags),
        vm_template_id: resolve_opt::<VmTemplate>(client, args.template.as_deref()).await?,
        instance_type_id: resolve_opt::<InstanceType>(client, args.instance_type.as_deref())
            .await?,
        hypervisor: args.hypervisor,
        architecture: args.architecture,
        boot_vcpus: args.vcpus,
        max_vcpus: args.max_vcpus,
        memory_size: args.memory,
        boot_source_id: resolve_opt::<BootSource>(client, args.boot_source.as_deref()).await?,
        root_disk_object_id: resolve_opt::<StorageObject>(client, args.root_disk.as_deref())
            .await?,
        boot_mode: args.boot_mode,
        description: args.description,
        image_ref: args.image_ref,
        image_upper_size_bytes: args.image_upper_size,
        image_transport: args.image_transport,
        network_id,
        networks,
        security_group_ids: Some(security_group_ids),
        secrets: (!args.secrets.is_empty()).then_some(args.secrets),
        cloud_init_user_data: read(args.cloud_init_user_data)?,
        cloud_init_meta_data: read(args.cloud_init_meta_data)?,
        cloud_init_network_config: read(args.cloud_init_network_config)?,
        accelerator_config: args.gpus.map(serde_json::to_value).transpose()?,
        numa_config: args
            .numa_node
            .map(|node| serde_json::json!({ "numa_node": node })),
        persistent_upper_pool_id: resolve_opt::<StoragePool>(
            client,
            args.persistent_upper_pool.as_deref(),
        )
        .await?,
        placement_policy: args.placement.map(Into::into),
        guest_agent: args.guest_agent.then_some(true),
        ha_enabled: args.ha.then_some(true),
        disk_rate_limiter: per_second(args.disk_bandwidth_limit, args.disk_ops_limit),
        ..NewVm::default()
    };
    match client.post("/vms").json(&new).fetch().await? {
        Created::Id(id) => created("VM", id, output),
        Created::Accepted(accepted) => {
            let what = format!("Creating VM: {}", accepted.vm_id);
            wait::follow(client, &what, accepted.job_id, &accepted, output).await
        }
    }
}

impl Power {
    /// POST `action` to the VM, and with `--wait` wait for it to be `settled`.
    async fn run(
        self,
        client: &Client,
        action: &str,
        settled: VmStatus,
        done: &str,
    ) -> anyhow::Result<()> {
        let id = resolve::<Vm>(client, &self.vm).await?;
        client.post(&format!("/vms/{id}/{action}")).call().await?;
        if self.wait {
            wait::vm(client, id, settled).await?;
        }
        println!("{done} VM: {}", self.vm);
        Ok(())
    }
}

async fn snapshot(
    client: &Client,
    command: SnapshotCommand,
    output: OutputFormat,
) -> anyhow::Result<()> {
    match command {
        SnapshotCommand::Create { vm, name, pool } => {
            let id = resolve::<Vm>(client, &vm).await?;
            let request = CreateSnapshotRequest {
                name,
                storage_pool_id: resolve_opt::<StoragePool>(client, pool.as_deref()).await?,
            };
            let snapshot: Snapshot = client
                .post(&format!("/vms/{id}/snapshots"))
                .json(&request)
                .fetch()
                .await?;
            emit(&snapshot, output)
        }
        SnapshotCommand::List { vm } => emit_list(&snapshots(client, &vm).await?.1, output),
        SnapshotCommand::Restore { vm, snapshot } => {
            let (id, snapshots) = snapshots(client, &vm).await?;
            let request = RestoreRequest {
                snapshot_id: pick(snapshots, &snapshot)?.id,
            };
            let restored: Vm = client
                .post(&format!("/vms/{id}/restore"))
                .json(&request)
                .fetch()
                .await?;
            emit(&restored, output)
        }
        SnapshotCommand::Delete { vm, snapshot } => {
            let (id, snapshots) = snapshots(client, &vm).await?;
            let snapshot_id = pick(snapshots, &snapshot)?.id;
            client
                .delete(&format!("/vms/{id}/snapshots/{snapshot_id}"))
                .call()
                .await?;
            println!("Deleted snapshot: {snapshot_id}");
            Ok(())
        }
    }
}

/// The ID of the VM `vm` names, and its snapshots.
async fn snapshots(client: &Client, vm: &str) -> anyhow::Result<(Uuid, Vec<Snapshot>)> {
    let id = resolve::<Vm>(client, vm).await?;
    Ok((
        id,
        client.get(&format!("/vms/{id}/snapshots")).fetch().await?,
    ))
}

/// A limit of `bandwidth` bytes and `ops` operations a second, if either is
/// set.
fn per_second(bandwidth: Option<i64>, ops: Option<i64>) -> Option<RateLimiterConfig> {
    let bucket = |size| TokenBucket {
        size,
        refill_time: 1000,
        one_time_burst: None,
    };
    (bandwidth.is_some() || ops.is_some()).then(|| RateLimiterConfig {
        bandwidth: bandwidth.map(bucket),
        ops: ops.map(bucket),
    })
}
