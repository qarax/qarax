//! Checkpointing a VM: a snapshot of it that the VM goes on from.
//!
//! Its node suspends it, keeping the snapshot in a storage pool too, and wakes
//! it from there at once ([`super::suspend`]). Its memory then maps the
//! snapshot's, so where the node's filesystem has reflinks the next checkpoint
//! takes the disk of the pages the guest changed in between. The VM is
//! `PENDING` from the first to the last, so its host keeps its room for it.

use axum::{Extension, Json, extract::Path};
use http::StatusCode;
use tracing::instrument;
use uuid::Uuid;

use super::{
    handler::{begin_snapshot, finish_snapshot, host_for_vm},
    suspend::{node_error, runs_on, wake_claimed},
};
use crate::{
    App,
    errors::Error,
    grpc_client::NodeClient,
    handlers::{ApiResponse, Result},
    model::{
        snapshots::Snapshot,
        vms::{self, Hypervisor, VmOp},
    },
};
use qarax_api::vms::CreateSnapshotRequest;

/// Checkpoint a VM
///
/// Takes a snapshot of the running VM, its memory, devices and writable disks,
/// that the VM then goes on from: listed, restored, forked from and deleted as
/// its other snapshots are, but not recorded as a backup. Where its host's
/// filesystem has reflinks and the storage pool is on it, a checkpoint after
/// the VM's first takes the disk of what its guest changed since the one
/// before, not of all its memory, and each can be deleted without the others.
/// So a long-running VM can keep many, and be forked from any. The VM's
/// hypervisor process is replaced by one that continues from the checkpoint:
/// its guest is paused meanwhile, its clock set and its random generator
/// reseeded after, and a call to its guest that is still running loses its
/// connection, so take one between calls. Only Cloud Hypervisor VMs with the
/// guest agent have checkpoints, and no writable disk a snapshot can't
/// capture.
#[utoipa::path(
    post,
    path = "/v1/vms/{vm_id}/checkpoint",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier")
    ),
    request_body = CreateSnapshotRequest,
    responses(
        (status = 201, description = "The checkpoint; the VM runs on from it", body = Snapshot),
        (status = 404, description = "VM not found"),
        (status = 422, description = "The VM isn't running, or can't be checkpointed"),
        (status = 500, description = "Internal server error"),
        (status = 502, description = "Its node failed to checkpoint it, and it runs on; or failed to wake it from the checkpoint, which it has, and it is suspended")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn checkpoint(
    Extension(env): Extension<App>,
    Path(vm_id): Path<Uuid>,
    Json(body): Json<CreateSnapshotRequest>,
) -> Result<ApiResponse<Snapshot>> {
    let vm = vms::get(env.pool(), vm_id).await?;
    if vm.hypervisor != Hypervisor::CloudHv {
        return Err(Error::UnprocessableEntity(
            "only Cloud Hypervisor VMs have checkpoints: Firecracker writes all of a VM's memory \
             each time, as a snapshot of it does"
                .into(),
        ));
    }
    if !vm.guest_agent {
        return Err(Error::UnprocessableEntity(
            "a VM without the guest agent can't be checkpointed: the agent sets its clock once \
             it goes on"
                .into(),
        ));
    }
    let host = host_for_vm(&env, vm_id).await?;
    vms::apply(env.pool(), vm_id, VmOp::Checkpoint).await?;

    let (snapshot_id, url) = match begin_snapshot(&env, vm_id, &body).await {
        Ok(begun) => begun,
        Err(e) => {
            runs_on(&env, vm_id).await?;
            return Err(e);
        }
    };
    let taken = NodeClient::new(&host.address, host.port as u16)
        .checkpoint_vm(vm_id, &url)
        .await
        .map_err(|e| node_error(vm_id, "checkpoint", e));
    let runs = match &taken {
        Ok(()) => wake_claimed(&env, &vm, &host).await,
        Err(_) => runs_on(&env, vm_id).await,
    };
    let checkpoint = finish_snapshot(&env, snapshot_id, taken).await?;
    runs?;
    Ok(ApiResponse {
        data: checkpoint,
        code: StatusCode::CREATED,
    })
}
