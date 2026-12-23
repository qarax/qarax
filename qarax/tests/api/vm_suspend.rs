//! Suspending a VM and waking it, short of a node: what the control plane
//! asks the node, the VM's status around it, and what it refuses. The node's
//! side, and the whole path, are in e2e/test_vm_run.py.

use std::time::Duration;

use qarax::{
    grpc_client::node::return_suspended_vm_response::Outcome,
    model::{
        networks, storage_pools, suspended_copies,
        vms::{self, Vm, VmStatus},
    },
};
use reqwest::StatusCode;
use serde_json::json;
use uuid::Uuid;

use crate::support::{
    TestApp, add_up_host,
    fake_node::{ForkingNode, add_forking_node, add_forking_node_at},
    idle_for_four_minutes, running_vm, set_total_memory, set_vm_status, spawn_app,
    spawn_app_copying_suspended_vms,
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

/// Two hosts, each with a node, that share the NFS pool "copies" and a
/// network.
struct TwoHosts {
    app: TestApp,
    pool_id: Uuid,
    network_id: Uuid,
    home: (Uuid, ForkingNode),
    other: (Uuid, ForkingNode),
}

impl TwoHosts {
    async fn new(app: TestApp) -> Self {
        let pool_id = storage_pools::create(
            &app.pool,
            storage_pools::NewStoragePool {
                name: "copies".into(),
                pool_type: storage_pools::StoragePoolType::Nfs,
                config: json!({"url": "nfs.test:/export"}),
                capacity_bytes: None,
            },
        )
        .await
        .unwrap();
        let network_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO networks (id, name, subnet, gateway, type) \
             VALUES ($1, 'net', '10.9.0.0/24', '10.9.0.1', 'isolated')",
        )
        .bind(network_id)
        .execute(&app.pool)
        .await
        .unwrap();
        let hosts = Self {
            home: add_forking_node(&app, "home").await,
            other: add_forking_node_at(&app, "other", "127.0.0.2").await,
            app,
            pool_id,
            network_id,
        };
        hosts.connect(hosts.home.0, "brhome").await;
        hosts.connect(hosts.other.0, "brother").await;
        hosts
    }

    async fn connect(&self, host_id: Uuid, bridge: &str) {
        storage_pools::attach_host(&self.app.pool, self.pool_id, host_id)
            .await
            .unwrap();
        networks::attach_host(&self.app.pool, self.network_id, host_id, bridge, None)
            .await
            .unwrap();
    }

    /// A VM with a NIC, suspended at home.
    async fn suspended_vm(&self) -> Uuid {
        let vm_id = running_vm(&self.app, self.home.0, true).await;
        sqlx::query(
            "INSERT INTO network_interfaces (network_id, vm_id, interface_type, device_id) \
             VALUES ($1, $2, 'tap', 'net0')",
        )
        .bind(self.network_id)
        .bind(vm_id)
        .execute(&self.app.pool)
        .await
        .unwrap();
        let (code, body) = post(&self.app, vm_id, "suspend").await;
        assert_eq!(code, StatusCode::NO_CONTENT, "{body}");
        vm_id
    }

    /// Copy the suspended VMs to the pool.
    async fn copy(&self) {
        let pool = &self.app.pool;
        for vm in suspended_copies::list_uncopied(pool, self.pool_id)
            .await
            .unwrap()
        {
            let object = suspended_copies::begin(pool, &vm, self.pool_id)
                .await
                .unwrap()
                .unwrap();
            assert!(suspended_copies::finish(pool, object.id).await.unwrap());
        }
    }

    async fn vm(&self, vm_id: Uuid) -> Vm {
        vms::get(&self.app.pool, vm_id).await.unwrap()
    }

    async fn has_copy(&self, vm_id: Uuid) -> bool {
        suspended_copies::ready(&self.app.pool, vm_id)
            .await
            .unwrap()
            .is_some()
    }
}

/// With a pool for them, a suspended VM's host copies it there, and once that
/// host is down, another wakes the VM from the copy, with its own bridge. The
/// host that is back removes what it has of the VM.
#[tokio::test]
async fn a_suspended_vm_whose_host_is_down_wakes_on_another() {
    let hosts = TwoHosts::new(spawn_app_copying_suspended_vms().await).await;
    let (home, other) = (&hosts.home.1, &hosts.other.1);
    let vm_id = hosts.suspended_vm().await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !hosts.has_copy(vm_id).await {
        assert!(tokio::time::Instant::now() < deadline, "it isn't copied");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let copied = home.copied();
    assert_eq!(copied.len(), 1);
    assert_eq!(copied[0].vm_id, vm_id.to_string());

    set_host_status(&hosts.app, hosts.home.0, "DOWN").await;
    let (code, body) = post(&hosts.app, vm_id, "resume").await;
    assert_eq!(code, StatusCode::OK, "{body}");
    let taken = other.taken();
    assert_eq!(taken.len(), 1);
    assert_eq!(taken[0].vm_id, vm_id.to_string());
    assert_eq!(taken[0].dir, copied[0].dir);
    assert_eq!(taken[0].networks.len(), 1);
    assert_eq!(taken[0].networks[0].bridge.as_deref(), Some("brother"));
    assert_eq!(other.woken().len(), 1);
    let vm = hosts.vm(vm_id).await;
    assert_eq!(
        (vm.status, vm.host_id),
        (VmStatus::Running, Some(hosts.other.0))
    );
    assert!(home.woken().is_empty());
    assert!(home.deleted().is_empty());
    assert_eq!(
        vm.config["failed_over_from"],
        json!(hosts.home.0),
        "nothing tells the HA monitor to remove it there"
    );
}

/// A suspended VM with a copy wakes on another host when its own has no room
/// for it, or no longer answers though it isn't marked down yet: asked to
/// wake the VM, it might. Nor is another host that doesn't answer given it. A
/// host that answers and has room wakes its own VMs.
#[tokio::test]
async fn a_suspended_vm_wakes_on_another_host_only_if_its_own_cant() {
    let hosts = TwoHosts::new(spawn_app().await).await;
    let (home_id, home) = &hosts.home;
    let (other_id, other) = &hosts.other;
    // No qarax-node listens there. It comes first among equals, by its name.
    let gone = add_up_host(&reqwest::Client::new(), &hosts.app.address, "gone").await;
    hosts.connect(gone, "brgone").await;
    let [stays, crowded_out, cut_off] = [
        hosts.suspended_vm().await,
        hosts.suspended_vm().await,
        hosts.suspended_vm().await,
    ];
    hosts.copy().await;

    let wake = async |vm_id: Uuid| {
        let (code, body) = post(&hosts.app, vm_id, "resume").await;
        assert_eq!(code, StatusCode::OK, "{body}");
        let vm = hosts.vm(vm_id).await;
        assert_eq!(vm.status, VmStatus::Running);
        (vm.host_id.unwrap(), vm.config["failed_over_from"].clone())
    };
    assert_eq!(wake(stays).await, (*home_id, json!(null)));
    assert!(!hosts.has_copy(stays).await, "it is older than the disks");

    set_total_memory(&hosts.app, *home_id, 100 * MIB).await;
    assert_eq!(wake(crowded_out).await, (*other_id, json!(null)));
    assert_eq!(home.deleted(), [crowded_out.to_string()]);

    set_total_memory(&hosts.app, *home_id, 4096 * MIB).await;
    home.fail_probes();
    assert_eq!(wake(cut_off).await, (*other_id, json!(home_id)));
    assert_eq!(home.woken().len(), 1);
    assert_eq!(other.woken().len(), 2);
}

/// When another host fails to wake a VM, its node says what became of it. One
/// that never ran is suspended on its own host as before, its copy good for
/// another try. One that ran has newer disks than its copy, so it stays with
/// the host it ran on, also when that can't tell.
#[tokio::test]
async fn a_vm_that_ran_elsewhere_never_goes_back_to_its_copy() {
    let hosts = TwoHosts::new(spawn_app().await).await;
    let (home, other) = (Some(hosts.home.0), Some(hosts.other.0));
    for (outcome, status, host_id, has_copy) in [
        (Some(Outcome::Returned), VmStatus::Suspended, home, true),
        (Some(Outcome::Suspended), VmStatus::Suspended, other, false),
        (Some(Outcome::Ran), VmStatus::Running, other, false),
        (None, VmStatus::Running, other, false),
    ] {
        set_host_status(&hosts.app, hosts.home.0, "UP").await;
        let vm_id = hosts.suspended_vm().await;
        hosts.copy().await;
        set_host_status(&hosts.app, hosts.home.0, "DOWN").await;
        hosts.other.1.fail_wakes_with(outcome);

        let (code, body) = post(&hosts.app, vm_id, "resume").await;
        assert_eq!(code, StatusCode::BAD_GATEWAY, "{outcome:?}: {body}");
        let vm = hosts.vm(vm_id).await;
        assert_eq!((vm.status, vm.host_id), (status, host_id), "{outcome:?}");
        assert_eq!(hosts.has_copy(vm_id).await, has_copy, "{outcome:?}");
    }
}

async fn set_host_status(app: &TestApp, host_id: Uuid, status: &str) {
    sqlx::query("UPDATE hosts SET status = $1::host_status WHERE id = $2")
        .bind(status)
        .bind(host_id)
        .execute(&app.pool)
        .await
        .unwrap();
}
