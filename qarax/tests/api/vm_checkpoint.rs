//! Checkpointing a VM, short of a node: what the control plane asks the node,
//! the VM's status after, and what it refuses. The node's side, and the whole
//! path, are in e2e/test_vm_run.py.

use qarax::model::vms::{self, VmStatus};
use reqwest::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::support::{
    TestApp,
    fake_node::{SNAPSHOT_REFUSAL, add_forking_node},
    running_vm, set_total_memory, spawn_app,
};

const MIB: i64 = 1 << 20;

/// A running Cloud Hypervisor VM with the guest agent on `host_id`, and an
/// active pool for its checkpoints.
async fn checkpointable_vm(app: &TestApp, host_id: Uuid) -> Uuid {
    let res = reqwest::Client::new()
        .post(format!("{}/storage-pools", app.address))
        .json(&json!({
            "name": "checkpoints",
            "pool_type": "local",
            "config": { "path": "/tmp/checkpoints" }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let vm_id = running_vm(app, host_id, true).await;
    sqlx::query("UPDATE vms SET hypervisor = 'CLOUD_HV' WHERE id = $1")
        .bind(vm_id)
        .execute(&app.pool)
        .await
        .unwrap();
    vm_id
}

async fn checkpoint(app: &TestApp, vm_id: Uuid) -> (StatusCode, Value) {
    let res = reqwest::Client::new()
        .post(format!("{}/vms/{vm_id}/checkpoint", app.address))
        .json(&json!({ "name": "step-1" }))
        .send()
        .await
        .unwrap();
    (res.status(), res.json().await.unwrap())
}

/// The statuses of the VM's snapshots.
async fn snapshots(app: &TestApp, vm_id: Uuid) -> Vec<Value> {
    let snapshots: Vec<Value> = reqwest::get(format!("{}/vms/{vm_id}/snapshots", app.address))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    snapshots
        .into_iter()
        .map(|snapshot| snapshot["status"].clone())
        .collect()
}

async fn status(app: &TestApp, vm_id: Uuid) -> VmStatus {
    vms::get(&app.pool, vm_id).await.unwrap().status
}

/// Its node keeps the checkpoint in the pool and wakes the VM from it, on its
/// host whatever else has filled that: the VM never gave up its room.
#[tokio::test]
async fn a_checkpointed_vm_runs_on_without_being_placed_again() {
    let app = spawn_app().await;
    let (host_id, node) = add_forking_node(&app, "checkpoint-node").await;
    node.take_snapshots();
    let vm_id = checkpointable_vm(&app, host_id).await;
    // Its 256 MiB wouldn't fit.
    set_total_memory(&app, host_id, 100 * MIB).await;

    let (code, body) = checkpoint(&app, vm_id).await;
    assert_eq!(code, StatusCode::CREATED, "{body}");
    assert_eq!(body["name"], "step-1");
    assert_eq!(body["status"], "ready");
    assert_eq!(status(&app, vm_id).await, VmStatus::Running);

    let asked = node.checkpoints();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].vm_id, vm_id.to_string());
    let url = &asked[0].snapshot_url;
    assert!(url.starts_with("file:///tmp/checkpoints/"), "{url}");
    let woken: Vec<_> = node.woken().into_iter().map(|woken| woken.vm_id).collect();
    assert_eq!(woken, [vm_id.to_string()]);
}

/// Only a running Cloud Hypervisor VM with the guest agent is checkpointed,
/// and one refused has no snapshot to show for it.
#[tokio::test]
async fn a_vm_that_cannot_be_checkpointed_is_refused() {
    let app = spawn_app().await;
    let (host_id, node) = add_forking_node(&app, "checkpoint-refusals").await;
    node.take_snapshots();
    let vm_id = checkpointable_vm(&app, host_id).await;
    for (change, undo, because) in [
        (
            "UPDATE vms SET hypervisor = 'FIRECRACKER' WHERE id = $1",
            "UPDATE vms SET hypervisor = 'CLOUD_HV' WHERE id = $1",
            "only Cloud Hypervisor VMs",
        ),
        (
            "UPDATE vms SET config = '{\"guest_agent\": false}' WHERE id = $1",
            "UPDATE vms SET config = '{\"guest_agent\": true}' WHERE id = $1",
            "without the guest agent",
        ),
        (
            "UPDATE vms SET status = 'PAUSED' WHERE id = $1",
            "UPDATE vms SET status = 'RUNNING' WHERE id = $1",
            "must be running to checkpoint",
        ),
    ] {
        sqlx::query(change)
            .bind(vm_id)
            .execute(&app.pool)
            .await
            .unwrap();
        let (code, body) = checkpoint(&app, vm_id).await;
        assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(
            body["message"].as_str().unwrap().contains(because),
            "{body}"
        );
        sqlx::query(undo)
            .bind(vm_id)
            .execute(&app.pool)
            .await
            .unwrap();
    }
    assert!(node.checkpoints().is_empty());
    assert!(snapshots(&app, vm_id).await.is_empty());
}

/// A VM its node doesn't checkpoint runs on, never stopped.
#[tokio::test]
async fn a_vm_its_node_does_not_checkpoint_runs_on() {
    let app = spawn_app().await;
    let (host_id, node) = add_forking_node(&app, "checkpoint-refused").await;
    let vm_id = checkpointable_vm(&app, host_id).await;

    let (code, body) = checkpoint(&app, vm_id).await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["message"], SNAPSHOT_REFUSAL);
    assert_eq!(status(&app, vm_id).await, VmStatus::Running);
    assert!(node.woken().is_empty());
    assert_eq!(snapshots(&app, vm_id).await, ["failed"]);
}

/// A VM its node checkpoints and fails to wake is suspended, for a later call
/// to wake, and its checkpoint is there to use.
#[tokio::test]
async fn a_vm_that_fails_to_wake_from_its_checkpoint_is_suspended() {
    let app = spawn_app().await;
    let (host_id, node) = add_forking_node(&app, "checkpoint-asleep").await;
    node.take_snapshots();
    node.fail_wakes();
    let vm_id = checkpointable_vm(&app, host_id).await;

    let (code, body) = checkpoint(&app, vm_id).await;
    assert_eq!(code, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(status(&app, vm_id).await, VmStatus::Suspended);
    assert_eq!(snapshots(&app, vm_id).await, ["ready"]);
}
