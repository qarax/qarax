//! Suspending a VM and waking it, short of a node: what the control plane
//! asks the node, the VM's status around it, and what it refuses. The node's
//! side, and the whole path, are in e2e/test_vm_run.py.

use qarax::model::vms::{self, VmStatus};
use reqwest::StatusCode;
use uuid::Uuid;

use crate::support::{
    TestApp, add_up_host, fake_node::add_forking_node, idle_for_four_minutes, running_vm,
    set_total_memory, set_vm_status, spawn_app,
};

const MIB: i64 = 1 << 20;

async fn post(app: &TestApp, vm_id: Uuid, op: &str) -> (StatusCode, String) {
    let res = reqwest::Client::new()
        .post(format!("{}/vms/{vm_id}/{op}", app.address))
        .send()
        .await
        .unwrap();
    (res.status(), res.text().await.unwrap())
}

async fn status(app: &TestApp, vm_id: Uuid) -> VmStatus {
    vms::get(&app.pool, vm_id).await.unwrap().status
}

/// Seconds since the VM's last activity.
async fn idle_secs(app: &TestApp, vm_id: Uuid) -> f64 {
    sqlx::query_scalar(
        "SELECT EXTRACT(EPOCH FROM NOW() - last_activity_at)::float8 FROM vms WHERE id = $1",
    )
    .bind(vm_id)
    .fetch_one(&app.pool)
    .await
    .unwrap()
}

/// Its node suspends a VM, and wakes it once it is resumed, on its host when
/// that has room for it: running again, its idle timeout counting from then.
#[tokio::test]
async fn a_suspended_vm_wakes_on_its_host_once_that_has_room() {
    let app = spawn_app().await;
    let (host_id, node) = add_forking_node(&app, "suspend-node").await;
    let vm_id = running_vm(&app, host_id, true).await;

    let (code, body) = post(&app, vm_id, "suspend").await;
    assert_eq!(code, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(status(&app, vm_id).await, VmStatus::Suspended);
    assert_eq!(node.suspended(), [vm_id.to_string()]);

    // Its 256 MiB don't fit.
    set_total_memory(&app, host_id, 100 * MIB).await;
    let (code, body) = post(&app, vm_id, "resume").await;
    assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body.contains("no room to wake it"), "{body}");
    assert_eq!(status(&app, vm_id).await, VmStatus::Suspended);
    assert!(node.woken().is_empty());

    set_total_memory(&app, host_id, 1024 * MIB).await;
    idle_for_four_minutes(&app, vm_id).await;
    let (code, body) = post(&app, vm_id, "resume").await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(status(&app, vm_id).await, VmStatus::Running);
    let woken = node.woken();
    assert_eq!(woken.len(), 1);
    assert_eq!(woken[0].vm_id, vm_id.to_string());
    assert!(idle_secs(&app, vm_id).await < 60.0);
}

/// Only a running VM with the guest agent is suspended, and a suspended one
/// is resumed, not started or stopped.
#[tokio::test]
async fn only_a_running_vm_with_the_guest_agent_is_suspended() {
    let app = spawn_app().await;
    let (host_id, node) = add_forking_node(&app, "suspend-refusals").await;
    let without_agent = running_vm(&app, host_id, false).await;
    let (code, body) = post(&app, without_agent, "suspend").await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.contains("without the guest agent"), "{body}");

    let vm_id = running_vm(&app, host_id, true).await;
    set_vm_status(&app.pool, vm_id, "SHUTDOWN").await;
    let (code, body) = post(&app, vm_id, "suspend").await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.contains("must be running to suspend"), "{body}");
    assert!(node.suspended().is_empty());

    set_vm_status(&app.pool, vm_id, "SUSPENDED").await;
    let (code, body) = post(&app, vm_id, "start").await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.contains("use POST /vms/{vm_id}/resume"), "{body}");
    let (code, body) = post(&app, vm_id, "stop").await;
    assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(status(&app, vm_id).await, VmStatus::Suspended);
}

/// A VM its node doesn't suspend runs on, its idle timeout counting anew so
/// that the idle reaper doesn't try again at once.
#[tokio::test]
async fn a_vm_its_node_fails_to_suspend_runs_on() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    // No qarax-node listens there.
    let host_id = add_up_host(&client, &app.address, "suspend-no-node").await;
    let vm_id = running_vm(&app, host_id, true).await;
    idle_for_four_minutes(&app, vm_id).await;

    let (code, body) = post(&app, vm_id, "suspend").await;
    assert_eq!(code, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(status(&app, vm_id).await, VmStatus::Running);
    assert!(idle_secs(&app, vm_id).await < 60.0);
}
