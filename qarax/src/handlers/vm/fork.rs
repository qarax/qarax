//! Forking a VM: the rows of its forks, and having their node start them from
//! the source's current state or a snapshot of it.

use axum::{Extension, Json, extract::Path};
use http::StatusCode;
use sqlx::{Postgres, Transaction};
use tracing::instrument;
use uuid::Uuid;

use super::handler::{guest_hostname, net_configs_on_host, ready_snapshot};
use crate::{
    App,
    errors::Error,
    grpc_client::{
        NodeClient,
        node::{DiskCopy, Fork},
    },
    handlers::{ApiResponse, Result},
    model::{
        hosts::{self, Charge, Host, SchedulingRequest},
        journal, network_interfaces, networks, security_groups,
        snapshots::{self, Snapshot},
        storage_objects::{self, StorageObject, StorageObjectType},
        storage_pools::{self, StoragePoolType},
        vm_disks, vm_secrets,
        vms::{self, ForkVmRequest, Hypervisor, Vm, VmStatus},
    },
    network_policy,
};

/// The most forks one request makes.
pub(crate) const MAX_FORKS: u32 = 16;

/// `vms.name` is VARCHAR(50).
const MAX_VM_NAME_CHARS: usize = 50;

/// Fork a VM
///
/// Makes `count` new VMs that continue from this one's current state: its
/// memory, its running processes and its files. They run on the same host and
/// are running when this returns; this one keeps running. With a
/// `snapshot_id`, they continue from that snapshot of it instead, and this
/// one is left alone, running or not. Each fork's random
/// generator is reseeded and its clock set. A fork of a VM booted from an OCI
/// image gets the image and the VM's changes to it as they were, and a copy of
/// each of its writable disks on local and NFS pools, of its own; read-only
/// disks are shared. Each of a fork's network interfaces is on its source's
/// network with an address of its own, and the fork has its source's security
/// groups and idle timeout; a VM's cloud-init seed disk is each fork's own.
/// Each fork's guest takes a hostname from the fork's name and, where its
/// source has them, a machine ID and SSH host keys of its own; then a
/// workload waiting at its fork point (`/run/qarax/bin/qarax-fork-point`)
/// goes on, with `QARAX_VM_ID`, `QARAX_FORK_INDEX` (from 0, in the order
/// of the forks returned) and `QARAX_FORK_COUNT` in its environment.
/// Only VMs with the guest agent, no network interface outside a managed
/// bridge or isolated network (nor one whose network config comes from
/// cloud-init) and no writable disk on another kind of pool fork, and only a
/// running one from its current state. A VM resized since a snapshot, or with
/// a disk or network interface added, removed or resized, doesn't fork from
/// that snapshot.
#[utoipa::path(
    post,
    path = "/v1/vms/{vm_id}/fork",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier")
    ),
    request_body = ForkVmRequest,
    responses(
        (status = 201, description = "The forks, running", body = Vec<Vm>),
        (status = 404, description = "VM not found, or it has no such snapshot"),
        (status = 422, description = "The VM can't be forked, or its host has no room for the forks"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn fork(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
    Json(req): Json<ForkVmRequest>,
) -> Result<ApiResponse<Vec<Vm>>> {
    let count = req.count.unwrap_or(1);
    if !(1..=MAX_FORKS).contains(&count) {
        return Err(Error::UnprocessableEntity(format!(
            "count must be between 1 and {MAX_FORKS}"
        )));
    }

    let vm = vms::get(env.pool(), vm_id).await?;
    let names: Vec<String> = (0..count)
        .map(|_| fork_name(&vm.name, Uuid::new_v4()))
        .collect();
    let snapshot = match req.snapshot_id {
        Some(id) => Some(ready_snapshot(&env, vm_id, id).await?),
        None => None,
    };
    let from = match &snapshot {
        Some((snapshot, _)) => ForkFrom::Snapshot(snapshot),
        None => ForkFrom::Now,
    };
    let mut tx = env.pool().begin().await?;
    let forks = create_forks_tx(&env, &mut tx, &vm, from, &names).await?;
    tx.commit().await?;
    let fork_ids = forks.vm_ids.clone();
    match snapshot {
        Some((_, url)) => start_snapshot_forks(&env, forks, &vm.hypervisor, &url).await?,
        None => {
            vms::touch_activity(env.pool(), vm_id).await?;
            start_forks(&env, forks).await?;
        }
    }

    let mut forked = Vec::with_capacity(fork_ids.len());
    for fork_id in fork_ids {
        forked.push(vms::get(env.pool(), fork_id).await?);
    }
    Ok(ApiResponse {
        data: forked,
        code: StatusCode::CREATED,
    })
}

/// What a VM's forks continue from.
#[derive(Clone, Copy)]
pub(crate) enum ForkFrom<'a> {
    /// The running VM as it is now, or as its node keeps it if it is a pool's
    /// seed.
    Now,
    /// A snapshot of it, whatever became of it since.
    Snapshot(&'a Snapshot),
}

/// Forks whose rows [`create_forks_tx`] made, for [`start_forks`] to start.
pub(crate) struct PendingForks {
    host: Host,
    source_vm_id: Uuid,
    /// The forks' VMs, in the order of the names they were made with.
    pub(crate) vm_ids: Vec<Uuid>,
    copies: Vec<Vec<DiskCopy>>,
    /// Their guests' hostnames, from their names.
    hostnames: Vec<String>,
}

/// The rows of forks of `vm`, one with each of `names`, made in `tx` with the
/// capacity check that keeps their host from taking more than it holds. Each
/// has a copy of its source's image object and writable data disks, NICs with
/// addresses of their own, its source's security groups and its source's
/// journal, up to the last step that had returned at the point `from` that
/// they continue from. The VMs stay
/// PENDING, out of the VM monitor's way, until [`start_forks`] has started
/// them.
pub(crate) async fn create_forks_tx(
    env: &App,
    tx: &mut Transaction<'_, Postgres>,
    vm: &Vm,
    from: ForkFrom<'_>,
    names: &[String],
) -> Result<PendingForks> {
    ensure_forkable(tx, vm, from).await?;
    let disks = forkable_disks(tx, vm).await?;
    let nics = forkable_nics(tx, vm).await?;
    let host_id = vm
        .host_id
        .ok_or_else(|| Error::UnprocessableEntity("the VM has no assigned host".into()))?;

    let count = names.len();
    let memory_copy_on_write = forks_share_memory(vm);
    let host = hosts::pick_host_tx(
        tx,
        &SchedulingRequest {
            memory_bytes: vm.memory_size * count as i64,
            vcpus: vm.boot_vcpus * count as i32,
            // As `vm_charged_by_use` will have it of their rows.
            charge: if memory_copy_on_write || vm.idle_timeout_secs.is_some() {
                Charge::ByUse
            } else {
                Charge::Reserved
            },
            disk_bytes: 0,
            architecture: None,
            storage_pool_id: None,
            required_network_ids: vec![],
            boots_image: false,
            gpu: None,
            placement_policy: None,
            excluded_host_ids: vec![],
            required_host_id: Some(host_id),
        },
        env.scheduling(),
    )
    .await?
    .ok_or_else(|| {
        Error::UnprocessableEntity(format!(
            "the VM's host is not up or has no room for {count} more VMs like it"
        ))
    })?;
    let at_step = match from {
        ForkFrom::Now => journal::last_returned(tx.as_mut(), vm.id).await?,
        ForkFrom::Snapshot(snapshot) => snapshot.journal_step,
    };
    let mut vm_ids = Vec::with_capacity(count);
    let mut copies = Vec::with_capacity(count);
    for name in names {
        let fork_vm_id =
            vms::create_fork_tx(tx, vm.id, name, at_step, memory_copy_on_write).await?;
        journal::copy_for_fork(tx.as_mut(), vm.id, fork_vm_id, at_step).await?;
        let mut disk_copies = Vec::new();
        for disk in &disks {
            let object_id = match disk {
                ForkDisk::Shared { object_id, .. } => *object_id,
                ForkDisk::Copied {
                    drive_id, object, ..
                } => {
                    let copy = storage_objects::create_disk_copy_for_fork_tx(
                        tx,
                        object,
                        format!("fork-{fork_vm_id}-{drive_id}"),
                        fork_vm_id,
                        host.id,
                    )
                    .await?;
                    let path =
                        storage_objects::get_path_from_config(&copy.config).ok_or_else(|| {
                            Error::UnprocessableEntity(format!(
                                "the storage pool of disk {drive_id} has no path for a copy"
                            ))
                        })?;
                    disk_copies.push(DiskCopy {
                        drive_id: drive_id.clone(),
                        path,
                    });
                    copy.id
                }
            };
            vm_disks::copy_for_fork_tx(tx, disk.id(), fork_vm_id, object_id).await?;
        }
        copies.push(disk_copies);
        for nic in &nics {
            let address = networks::allocate_ip_tx(tx, nic.network_id, None, fork_vm_id)
                .await?
                .ok_or_else(|| {
                    Error::UnprocessableEntity(format!(
                        "network {} has no address left for a fork",
                        nic.network_id
                    ))
                })?;
            network_interfaces::copy_for_fork_tx(tx, nic.id, fork_vm_id, &address.ip_address)
                .await?;
        }
        security_groups::copy_for_fork_tx(tx, vm.id, fork_vm_id).await?;
        vm_secrets::copy_for_fork_tx(tx, vm.id, fork_vm_id).await?;
        vm_ids.push(fork_vm_id);
    }
    Ok(PendingForks {
        host,
        source_vm_id: vm.id,
        vm_ids,
        copies,
        hostnames: names.iter().map(|name| guest_hostname(name)).collect(),
    })
}

/// Have the forks' node start them from their source's current state, and
/// move their VMs to RUNNING. The node starts all of them or none: when it
/// fails, their rows go, and with them their NICs, addresses, security groups
/// and own disks; the files of their disk copies go through the cleanup
/// queue.
pub(crate) async fn start_forks(env: &App, forks: PendingForks) -> Result<()> {
    let started = async {
        let node_forks = node_forks(env, &forks).await?;
        forks
            .client()
            .fork_vm(forks.source_vm_id, node_forks)
            .await
            .map_err(|e| node_fork_error(forks.source_vm_id, e))
    }
    .await;
    settle_forks(env, &forks, started).await
}

/// Have the forks' node start them from the snapshot of their source, a
/// pool's seed, that it keeps, and move their VMs to RUNNING: they continue
/// from the seed's state when the node took the snapshot, at the seed's first
/// fork, not from its current state. All of them start or none does, as with
/// [`start_forks`].
pub(crate) async fn start_seed_forks(env: &App, forks: PendingForks) -> Result<()> {
    let started = async {
        let node_forks = node_forks(env, &forks).await?;
        forks
            .client()
            .fork_seed(forks.source_vm_id, node_forks)
            .await
            .map_err(|e| node_fork_error(forks.source_vm_id, e))
    }
    .await;
    settle_forks(env, &forks, started).await
}

/// Have the forks' node start them from the snapshot of their source, a
/// `hypervisor` VM, at `snapshot_url`, and move their VMs to RUNNING. All of
/// them start or none does, as with [`start_forks`].
async fn start_snapshot_forks(
    env: &App,
    forks: PendingForks,
    hypervisor: &Hypervisor,
    snapshot_url: &str,
) -> Result<()> {
    let started = async {
        let node_forks = node_forks(env, &forks).await?;
        forks
            .client()
            .fork_snapshot(forks.source_vm_id, hypervisor, snapshot_url, node_forks)
            .await
            .map_err(|e| node_fork_error(forks.source_vm_id, e))
    }
    .await;
    settle_forks(env, &forks, started).await
}

impl PendingForks {
    fn client(&self) -> NodeClient {
        NodeClient::new(&self.host.address, self.host.port as u16)
    }
}

/// Move the forks the node started to RUNNING, or remove the rows of those it
/// didn't.
async fn settle_forks(env: &App, forks: &PendingForks, started: Result<()>) -> Result<()> {
    if let Err(e) = started {
        for vm_id in &forks.vm_ids {
            match vms::delete(env.pool(), *vm_id).await {
                Ok(deleted) => crate::storage_cleanup::process_now(env.pool(), &deleted).await,
                Err(e) => {
                    tracing::error!(vm_id = %vm_id, error = %e, "Failed to delete the row of a failed fork")
                }
            }
        }
        return Err(e);
    }
    for vm_id in &forks.vm_ids {
        vms::transition(env.pool(), *vm_id, &[VmStatus::Pending], VmStatus::Running).await?;
    }
    Ok(())
}

/// What the forks' node gets of each: its NICs, security groups, copies of
/// the source's data disks and hostname.
async fn node_forks(env: &App, forks: &PendingForks) -> Result<Vec<Fork>> {
    let host = &forks.host;
    let mut node_forks = Vec::with_capacity(forks.vm_ids.len());
    for ((vm_id, disks), hostname) in forks.vm_ids.iter().zip(&forks.copies).zip(&forks.hostnames) {
        let nics = network_interfaces::list_by_vm(env.pool(), *vm_id).await?;
        let (networks, _) = net_configs_on_host(env, &nics, Some(host.id)).await?;
        let policy = network_policy::policy_for_vm(env, *vm_id, host.id).await?;
        node_forks.push(Fork {
            vm_id: vm_id.to_string(),
            networks,
            policy: Some(policy),
            disks: disks.clone(),
            hostname: hostname.clone(),
        });
    }
    Ok(node_forks)
}

fn node_fork_error(source_id: Uuid, e: anyhow::Error) -> Error {
    match e.downcast::<Error>() {
        Ok(err) => err,
        Err(err) => {
            tracing::error!(source_vm_id = %source_id, error = %err, "VM fork failed");
            Error::InternalServerError
        }
    }
}

/// Whether `vm`'s forks map its memory copy-on-write, sharing its pages until
/// they write them. Cloud Hypervisor restores a VM with shared memory or huge
/// pages with a copy of its memory; Firecracker has neither.
fn forks_share_memory(vm: &Vm) -> bool {
    match vm.hypervisor {
        Hypervisor::Firecracker => true,
        Hypervisor::CloudHv => !(vm.memory_shared || vm.memory_hugepages),
    }
}

/// Only a VM with the guest agent forks: a running one as it is now, and one
/// with the size and devices it had at a snapshot, which the forks' rows copy
/// from its own, from that snapshot. Its disks are [`forkable_disks`]'s, its
/// NICs [`forkable_nics`]'.
async fn ensure_forkable(
    tx: &mut Transaction<'_, Postgres>,
    vm: &Vm,
    from: ForkFrom<'_>,
) -> Result<()> {
    if !vm.guest_agent {
        return Err(Error::UnprocessableEntity(
            "a VM without the guest agent can't be forked: the agent reseeds each fork's \
             random generator"
                .into(),
        ));
    }
    let refusal = match from {
        ForkFrom::Now if vm.status != VmStatus::Running => {
            format!("VM {} is not running", vm.id)
        }
        ForkFrom::Snapshot(snapshot)
            if !snapshots::vm_kept_its_shape(tx.as_mut(), snapshot.id).await? =>
        {
            format!(
                "the VM was resized, or had a disk or network interface added, removed or \
                 resized, since snapshot {}: it can't be forked from it",
                snapshot.name
            )
        }
        ForkFrom::Now | ForkFrom::Snapshot(_) => return Ok(()),
    };
    Err(Error::UnprocessableEntity(refusal))
}

/// A NIC whose copy a fork gets, on `network_id` with an address of its own.
struct ForkNic {
    id: Uuid,
    network_id: Uuid,
}

/// The NICs of `vm` its forks get copies of: each on a managed bridge or
/// isolated network, where the fork gets an address of its own and its guest
/// agent switches the guest to it. Any other NIC is refused, as are NICs whose
/// guest configures them from cloud-init rather than the kernel command line:
/// the forks would keep their source's addresses.
async fn forkable_nics(tx: &mut Transaction<'_, Postgres>, vm: &Vm) -> Result<Vec<ForkNic>> {
    let nics = network_interfaces::list_by_vm(tx.as_mut(), vm.id).await?;
    if !nics.is_empty() && vm.cloud_init_network_config.is_some() {
        return Err(Error::UnprocessableEntity(
            "a VM whose network config comes from cloud-init can't be forked with its \
             network interfaces: its forks would keep its addresses"
                .into(),
        ));
    }
    let mut forkable = Vec::new();
    for nic in nics {
        let managed = match nic.network_id {
            Some(network_id) => {
                let network = networks::get(tx.as_mut(), network_id).await?;
                matches!(network.network_type.as_deref(), Some("bridge" | "isolated"))
                    .then_some(network_id)
            }
            None => None,
        };
        match managed {
            Some(network_id) if nic.ip_address.is_some() => forkable.push(ForkNic {
                id: nic.id,
                network_id,
            }),
            _ => {
                return Err(Error::UnprocessableEntity(format!(
                    "a VM with a network interface outside a managed bridge or isolated \
                     network can't be forked: its forks would keep its addresses (interface {})",
                    nic.device_id
                )));
            }
        }
    }
    Ok(forkable)
}

/// A disk of a VM, as its forks get it.
enum ForkDisk {
    /// A read-only disk, which the forks share.
    Shared { id: Uuid, object_id: Uuid },
    /// A writable disk on a local or NFS pool: each fork gets a copy of it as
    /// it was, its own.
    Copied {
        id: Uuid,
        drive_id: String,
        object: StorageObject,
    },
}

impl ForkDisk {
    fn id(&self) -> Uuid {
        match self {
            ForkDisk::Shared { id, .. } | ForkDisk::Copied { id, .. } => *id,
        }
    }
}

/// The disks of `vm`, as its forks get them. A disk outside a storage pool
/// or on another kind of pool can't be copied: the forks would write to the
/// same file. Those are refused.
async fn forkable_disks(tx: &mut Transaction<'_, Postgres>, vm: &Vm) -> Result<Vec<ForkDisk>> {
    let mut forkable = Vec::new();
    for disk in vm_disks::list_by_vm(tx.as_mut(), vm.id).await? {
        let object = match disk.storage_object_id {
            Some(id) => storage_objects::get(tx.as_mut(), id).await?,
            None => {
                return Err(Error::UnprocessableEntity(format!(
                    "a VM with a disk outside a storage pool can't be forked: its forks \
                     would write to the same file (disk {})",
                    disk.logical_name
                )));
            }
        };
        let fork_disk = if disk.read_only {
            ForkDisk::Shared {
                id: disk.id,
                object_id: object.id,
            }
        } else {
            let pool = storage_pools::get(tx.as_mut(), object.storage_pool_id).await?;
            if object.object_type != StorageObjectType::Disk
                || !matches!(
                    pool.pool_type,
                    StoragePoolType::Local | StoragePoolType::Nfs
                )
            {
                return Err(Error::UnprocessableEntity(format!(
                    "a VM with a writable disk that isn't a disk on a local or NFS pool \
                     can't be forked: its forks would write to the same file (disk {})",
                    disk.logical_name
                )));
            }
            ForkDisk::Copied {
                id: disk.id,
                drive_id: disk.logical_name,
                object,
            }
        };
        forkable.push(fork_disk);
    }
    Ok(forkable)
}

/// `<source>-fork-<8 hex>`, with the source's name cut to fit a VM name.
fn fork_name(source: &str, fork_id: Uuid) -> String {
    let suffix = format!("-fork-{}", &fork_id.simple().to_string()[..8]);
    let source: String = source
        .chars()
        .take(MAX_VM_NAME_CHARS - suffix.len())
        .collect();
    format!("{source}{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fork_name_fits_a_vm_name() {
        let fork_id = Uuid::new_v4();
        let name = fork_name(&"a".repeat(80), fork_id);
        assert_eq!(name.chars().count(), MAX_VM_NAME_CHARS);
        assert!(name.ends_with(&format!("-fork-{}", &fork_id.simple().to_string()[..8])));
        assert_eq!(fork_name("agent", fork_id).len(), "agent".len() + 14);
    }
}
