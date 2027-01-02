//! How a host comes up: by itself once its node answers, or when an operator
//! initializes it, and in both cases with its storage pools and networks
//! attached first, and the VMs that ran there started after. The node's side is
//! in e2e/test_node_restart.py and e2e/test_node_upgrade.py.

use std::time::Duration;

use qarax::model::{
    networks::{self, NewNetwork},
    storage_pools::{self, NewStoragePool, StoragePoolType},
    vms::{self, VmStatus},
};
use reqwest::StatusCode;
use uuid::Uuid;

use crate::support::{
    TestApp,
    fake_node::{ForkingNode, add_forking_node, add_forking_node_at},
    host_status, running_vm, set_host_status, set_vm_status, spawn_app,
    spawn_app_probing_every_second,
};

const BRIDGE: &str = "br-recovery";

/// Records a storage pool and a network as the host's, without its node.
/// Returns what the node is asked to attach for them.
async fn with_pool_and_network(app: &TestApp, host_id: Uuid) -> [String; 2] {
    let pool_id = storage_pools::create(
        &app.pool,
        NewStoragePool {
            name: "recovery-pool".to_string(),
            pool_type: StoragePoolType::Local,
            config: serde_json::json!({ "path": "/srv/recovery" }),
            capacity_bytes: None,
        },
    )
    .await
    .unwrap();
    storage_pools::attach_host(&app.pool, pool_id, host_id)
        .await
        .unwrap();
    let network_id = networks::create(
        &app.pool,
        NewNetwork {
            name: "recovery-net".to_string(),
            subnet: "10.61.0.0/24".to_string(),
            gateway: None,
            dns: None,
            vpc_name: None,
            network_type: Some("isolated".to_string()),
        },
    )
    .await
    .unwrap();
    networks::attach_host(&app.pool, network_id, host_id, BRIDGE, None)
        .await
        .unwrap();
    [pool_id.to_string(), BRIDGE.to_string()]
}

async fn until(what: &str, mut holds: impl AsyncFnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while !holds().await {
        assert!(tokio::time::Instant::now() < deadline, "never {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn until_status(app: &TestApp, host_id: Uuid, status: &str) {
    until(status, async || host_status(app, host_id).await == status).await;
}

/// Waits until the node was asked to attach something once more.
async fn until_asked_again(node: &ForkingNode) {
    let before = node.attachments().len();
    until("asked again", async || node.attachments().len() > before).await;
}

/// VMs are placed on a host by the pools and networks it is on record to have,
/// so it isn't up without them, however its node lost them.
#[tokio::test]
async fn a_host_is_up_while_its_node_answers_and_has_its_pools_and_networks() {
    let app = spawn_app_probing_every_second().await;
    let (host_id, node) = add_forking_node(&app, "recovering").await;
    let has = with_pool_and_network(&app, host_id).await;
    let (fenced_id, fenced_node) = add_forking_node_at(&app, "fenced", "127.0.0.2").await;
    set_host_status(&app, fenced_id, "FENCED").await;

    node.cut_off();
    until_status(&app, host_id, "DOWN").await;

    // It answers, but it can't have what it should, which is tried again.
    node.refuse_attachments(true);
    node.reconnect();
    until_asked_again(&node).await;
    until_asked_again(&node).await;
    assert_eq!(host_status(&app, host_id).await, "DOWN");

    let refused = node.attachments().len();
    node.refuse_attachments(false);
    until_status(&app, host_id, "UP").await;
    let attached = &node.attachments()[refused..];
    assert!(has.iter().all(|it| attached.contains(it)), "{attached:?}");

    // It answered every probe, but its networks went with its last run.
    node.restart_unnoticed();
    until_asked_again(&node).await;
    until_status(&app, host_id, "UP").await;

    node.refuse_attachments(true);
    node.restart_unnoticed();
    until_status(&app, host_id, "DOWN").await;

    // Only an operator brings a fenced host back.
    assert_eq!(host_status(&app, fenced_id).await, "FENCED");
    assert_eq!(fenced_node.attachments(), Vec::<String>::new());
}

/// A reboot takes a host's VMs with it. Those that ran start again, but not
/// before the host has the pools and networks they may need, and not one that
/// its user stopped, before the reboot or since.
#[tokio::test]
async fn the_vms_that_ran_on_a_host_start_again_once_it_is_up() {
    let app = spawn_app_probing_every_second().await;
    let (host_id, node) = add_forking_node(&app, "rebooting").await;
    with_pool_and_network(&app, host_id).await;
    node.define_vms();
    node.boot_vms();
    let ran = running_vm(&app, host_id, false).await;
    let unwanted = running_vm(&app, host_id, false).await;
    let stopped = running_vm(&app, host_id, false).await;
    set_vm_status(&app.pool, stopped, "SHUTDOWN").await;
    let status = async |vm_id| vms::get(&app.pool, vm_id).await.unwrap().status;

    node.refuse_attachments(true);
    node.forget_vms();
    node.restart_unnoticed();
    for vm_id in [ran, unwanted] {
        until("interrupted", async || {
            status(vm_id).await == VmStatus::Interrupted
        })
        .await;
    }
    until_status(&app, host_id, "DOWN").await;
    until_asked_again(&node).await;
    until_asked_again(&node).await;
    assert!(node.created().is_empty());
    let res = reqwest::Client::new()
        .post(format!("{}/vms/{unwanted}/stop", app.address))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    node.refuse_attachments(false);
    until("running", async || status(ran).await == VmStatus::Running).await;
    let started: Vec<String> = node.created().into_iter().map(|vm| vm.vm_id).collect();
    assert_eq!(started, [ran.to_string()]);
    for vm_id in [unwanted, stopped] {
        assert_eq!(status(vm_id).await, VmStatus::Shutdown);
    }
}

#[tokio::test]
async fn initializing_a_host_says_what_it_cant_attach() {
    let app = spawn_app().await;
    let (host_id, node) = add_forking_node(&app, "initialized").await;
    let has = with_pool_and_network(&app, host_id).await;
    set_host_status(&app, host_id, "FENCED").await;
    let init = async || {
        let res = reqwest::Client::new()
            .post(format!("{}/hosts/{host_id}/init", app.address))
            .send()
            .await
            .unwrap();
        (res.status(), res.text().await.unwrap())
    };

    node.refuse_attachments(true);
    let (status, body) = init().await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body.contains("recovery-pool") && body.contains("recovery-net"),
        "{body}"
    );
    assert_eq!(host_status(&app, host_id).await, "FENCED");

    node.refuse_attachments(false);
    let (status, body) = init().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(host_status(&app, host_id).await, "UP");
    assert_eq!(node.attachments(), [has.clone(), has].concat());
}
