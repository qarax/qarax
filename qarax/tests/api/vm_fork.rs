//! Forking a VM, short of the node: what is refused before any node
//! call, that a fork whose node call fails leaves no rows behind, and which
//! fork the node is asked for. The fork itself needs a real node; it is in
//! e2e/test_vm_run.py.

use crate::support::{
    TestApp, add_up_host, create_vm, fake_node::add_forking_node, set_total_memory, set_vm_status,
    spawn_app, spawn_app_on_one_connection,
};
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

const MIB: i64 = 1024 * 1024;

/// A running VM with the guest agent, as the node would leave one. `extra`
/// goes into its create body.
async fn forkable_vm(
    app: &TestApp,
    client: &reqwest::Client,
    name: &str,
    hypervisor: &str,
    extra: Value,
) -> Uuid {
    let mut body = json!({
        "name": name,
        "hypervisor": hypervisor,
        "boot_vcpus": 1,
        "max_vcpus": 1,
        "memory_size": 256 * MIB,
        "guest_agent": true,
        "config": {}
    });
    for (key, value) in extra.as_object().unwrap() {
        body[key] = value.clone();
    }
    let vm_id = create_vm(client, &app.address, body).await;
    set_vm_status(&app.pool, vm_id, "RUNNING").await;
    vm_id
}

async fn fork(
    app: &TestApp,
    client: &reqwest::Client,
    vm_id: Uuid,
    body: Value,
) -> (StatusCode, String) {
    let res = client
        .post(format!("{}/vms/{vm_id}/fork", app.address))
        .json(&body)
        .send()
        .await
        .unwrap();
    (res.status(), res.text().await.unwrap())
}

async fn assert_refused(app: &TestApp, client: &reqwest::Client, vm_id: Uuid, because: &str) {
    let (status, body) = fork(app, client, vm_id, json!({})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.contains(because), "expected {because:?} in {body}");
}

async fn count(app: &TestApp, table: &str) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
        .fetch_one(&app.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_vm_s_forks_continue_from_its_current_state() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (_, node) = add_forking_node(&app, "fork-node").await;
    let vm_id = forkable_vm(&app, &client, "source", "firecracker", json!({})).await;

    let (status, body) = fork(&app, &client, vm_id, json!({"count": 2})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    // Not a seed's: no kept snapshot.
    assert!(node.seed_forks().is_empty());
    let forks = node.forks();
    assert_eq!(forks.len(), 1);
    assert_eq!(forks[0].source_vm_id, vm_id.to_string());
    assert_eq!(forks[0].forks.len(), 2);
}

/// A snapshot of `vm_id`, whose node takes snapshots, in the pool
/// "snapshots", which it adds.
async fn snapshot(app: &TestApp, client: &reqwest::Client, vm_id: Uuid) -> Value {
    let res = client
        .post(format!("{}/storage-pools", app.address))
        .json(&json!({
            "name": "snapshots",
            "pool_type": "local",
            "config": { "path": "/tmp/snapshots" }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let res = client
        .post(format!("{}/vms/{vm_id}/snapshots", app.address))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    res.json().await.unwrap()
}

#[tokio::test]
async fn a_vm_s_forks_continue_from_a_snapshot_of_it_when_it_is_stopped() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (_, node) = add_forking_node(&app, "fork-node").await;
    node.take_snapshots();
    let vm_id = forkable_vm(&app, &client, "source", "firecracker", json!({})).await;
    let snapshot = snapshot(&app, &client, vm_id).await;
    set_vm_status(&app.pool, vm_id, "SHUTDOWN").await;

    let body = json!({ "count": 2, "snapshot_id": snapshot["id"] });
    let (status, body) = fork(&app, &client, vm_id, body).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let forks: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(forks[0]["status"], "running");

    assert!(node.forks().is_empty());
    let asked = node.snapshot_forks();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].source_vm_id, vm_id.to_string());
    assert_eq!(
        asked[0].hypervisor(),
        qarax::grpc_client::node::HypervisorType::Firecracker
    );
    let url = &asked[0].snapshot_url;
    assert!(url.starts_with("file:///tmp/snapshots/"), "{url}");
    assert_eq!(asked[0].forks.len(), 2);

    // Another VM's snapshot.
    let other = forkable_vm(&app, &client, "other", "firecracker", json!({})).await;
    let body = json!({ "snapshot_id": snapshot["id"] });
    let (status, body) = fork(&app, &client, other, body).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

/// The forks' rows copy the VM's as they are, and their node continues them
/// from the VM as it was: the two must have the same size and devices.
#[tokio::test]
async fn a_vm_with_another_size_or_devices_than_at_a_snapshot_is_not_forked_from_it() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (_, node) = add_forking_node(&app, "fork-node").await;
    node.take_snapshots();
    let vm_id = forkable_vm(&app, &client, "source", "cloud_hv", json!({})).await;
    let snapshot = snapshot(&app, &client, vm_id).await;

    let changes = [
        (
            "UPDATE vms SET memory_size = memory_size * 2 WHERE id = $1",
            "UPDATE vms SET memory_size = memory_size / 2 WHERE id = $1",
        ),
        (
            "INSERT INTO network_interfaces (vm_id, interface_type, device_id)
             VALUES ($1, 'tap', 'net9')",
            "DELETE FROM network_interfaces WHERE vm_id = $1",
        ),
        (
            "INSERT INTO vm_disks (vm_id, storage_object_id, device_path, logical_name, read_only)
             SELECT $1, id, '/dev/vdz', 'extra', true FROM storage_objects",
            "DELETE FROM vm_disks WHERE vm_id = $1",
        ),
    ];
    for (change, undo) in changes {
        sqlx::query(change)
            .bind(vm_id)
            .execute(&app.pool)
            .await
            .unwrap();
        let body = json!({ "snapshot_id": snapshot["id"] });
        let (status, body) = fork(&app, &client, vm_id, body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{change}: {body}");
        assert!(body.contains("since snapshot"), "{change}: {body}");
        sqlx::query(undo)
            .bind(vm_id)
            .execute(&app.pool)
            .await
            .unwrap();
    }
    assert!(node.snapshot_forks().is_empty());

    let body = json!({ "snapshot_id": snapshot["id"] });
    let (status, body) = fork(&app, &client, vm_id, body).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn a_fork_is_a_running_vm_with_its_source_s_idle_timeout_but_not_its_open_ports() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    add_forking_node(&app, "fork-node").await;
    let vm_id = forkable_vm(&app, &client, "source", "firecracker", json!({})).await;
    sqlx::query("UPDATE vms SET idle_timeout_secs = 300, open_ports = '{8080}' WHERE id = $1")
        .bind(vm_id)
        .execute(&app.pool)
        .await
        .unwrap();

    let (status, body) = fork(&app, &client, vm_id, json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let forks: Value = serde_json::from_str(&body).unwrap();
    let fork_id = forks[0]["id"].as_str().unwrap();
    assert_ne!(fork_id, vm_id.to_string());

    let fork: Value = client
        .get(format!("{}/vms/{fork_id}", app.address))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(fork["status"], "running");
    assert_eq!(fork["idle_timeout_secs"], 300);
    assert_eq!(fork["open_ports"], json!([]));
    assert!(fork["name"].as_str().unwrap().starts_with("source-fork-"));
}

/// A fork says which VM it was forked from, and still does once that VM is
/// deleted, so the forks of a deleted VM show as siblings.
#[tokio::test]
async fn a_fork_names_its_source_also_once_that_is_deleted() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    add_forking_node(&app, "fork-node").await;
    let vm_id = forkable_vm(&app, &client, "source", "firecracker", json!({})).await;

    let (status, body) = fork(&app, &client, vm_id, json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let forks: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(forks[0]["forked_from"], vm_id.to_string());
    let fork_url = format!("{}/vms/{}", app.address, forks[0]["id"].as_str().unwrap());

    let res = client
        .delete(format!("{}/vms/{vm_id}", app.address))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    let fork: Value = client
        .get(fork_url)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(fork["forked_from"], vm_id.to_string());
}

#[tokio::test]
async fn forks_share_one_connection_to_their_node() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (_, node) = add_forking_node(&app, "fork-node").await;
    let mut sources = Vec::new();
    for name in ["a", "b", "c"] {
        sources.push(forkable_vm(&app, &client, name, "firecracker", json!({})).await);
    }

    // At once, so each call to the node finds no connection open yet.
    let forks = futures::future::join_all(
        sources
            .iter()
            .map(|&vm_id| fork(&app, &client, vm_id, json!({}))),
    )
    .await;
    for (status, body) in forks {
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let (status, body) = fork(&app, &client, sources[0], json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(node.forks().len(), 4);
    // The monitors' calls to the node, if any came, on it too.
    assert_eq!(node.connections(), 1);
}

#[tokio::test]
async fn a_node_that_restarts_is_forked_on_again() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (_, node) = add_forking_node(&app, "fork-node").await;
    let vm_id = forkable_vm(&app, &client, "source", "firecracker", json!({})).await;
    let (status, body) = fork(&app, &client, vm_id, json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    node.restart().await;
    let (status, body) = fork(&app, &client, vm_id, json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(node.forks().len(), 2);
    assert_eq!(node.connections(), 2);
}

#[tokio::test]
async fn a_fork_on_a_node_that_stopped_answering_fails_within_seconds() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (_, node) = add_forking_node(&app, "fork-node").await;
    let vm_id = forkable_vm(&app, &client, "source", "firecracker", json!({})).await;
    let (status, body) = fork(&app, &client, vm_id, json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // Its connection stays open, and nothing answers on it: only the
    // control plane's keepalive tells.
    node.freeze();
    let started = Instant::now();
    let (status, body) = fork(&app, &client, vm_id, json!({})).await;
    assert!(status.is_server_error(), "{status} {body}");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(10),
        "failed after {elapsed:?}"
    );

    // Then forks at once, each connecting anew to a node that takes the
    // connection and never answers.
    let started = Instant::now();
    let forks =
        futures::future::join_all((0..3).map(|_| fork(&app, &client, vm_id, json!({})))).await;
    for (status, body) in forks {
        assert!(status.is_server_error(), "{status} {body}");
    }
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(10),
        "failed after {elapsed:?}"
    );
}

#[tokio::test]
async fn forking_a_missing_vm_is_404() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (status, _) = fork(&app, &client, Uuid::new_v4(), json!({})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_fork_count_outside_1_to_16_is_refused() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    add_up_host(&client, &app.address, "fork-host").await;
    let vm_id = forkable_vm(&app, &client, "fork-count", "firecracker", json!({})).await;

    for count in [0, 17] {
        let (status, body) = fork(&app, &client, vm_id, json!({ "count": count })).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{count}: {body}");
        assert!(body.contains("between 1 and 16"), "{count}: {body}");
    }
}

#[tokio::test]
async fn a_vm_that_cant_fork_is_refused_before_the_node() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let host_id = add_up_host(&client, &app.address, "fork-host").await;

    let stopped = forkable_vm(&app, &client, "fork-stopped", "firecracker", json!({})).await;
    set_vm_status(&app.pool, stopped, "SHUTDOWN").await;
    assert_refused(&app, &client, stopped, "is not running").await;

    let no_agent = forkable_vm(
        &app,
        &client,
        "fork-no-agent",
        "firecracker",
        json!({ "guest_agent": false }),
    )
    .await;
    assert_refused(&app, &client, no_agent, "guest agent").await;

    let with_nic = forkable_vm(&app, &client, "fork-nic", "firecracker", json!({})).await;
    sqlx::query(
        "INSERT INTO network_interfaces (vm_id, interface_type, device_id) \
         VALUES ($1, 'tap', 'net0')",
    )
    .bind(with_nic)
    .execute(&app.pool)
    .await
    .unwrap();
    assert_refused(
        &app,
        &client,
        with_nic,
        "outside a managed bridge or isolated network",
    )
    .await;

    let cloud_init_network = forkable_vm(
        &app,
        &client,
        "fork-cloud-init-network",
        "firecracker",
        json!({
            "cloud_init_user_data": "#cloud-config\n",
            "cloud_init_network_config": "version: 2\n",
        }),
    )
    .await;
    add_nic(&app, host_id, cloud_init_network).await;
    assert_refused(
        &app,
        &client,
        cloud_init_network,
        "network config comes from cloud-init",
    )
    .await;

    let pool = storage_pool(&app, "BLOCK").await;
    let with_data_disk =
        forkable_vm(&app, &client, "fork-data-disk", "firecracker", json!({})).await;
    add_disk(
        &app,
        with_data_disk,
        "vdb",
        storage_object(&app, pool, "DISK").await,
    )
    .await;
    assert_refused(&app, &client, with_data_disk, "on a local or NFS pool").await;

    // Nothing refused made a row.
    assert_eq!(count(&app, "vms").await, 5);
}

/// An isolated network attached to `host_id`, and a NIC of `vm_id` on it with
/// one of its addresses, as the API makes them.
async fn add_nic(app: &TestApp, host_id: Uuid, vm_id: Uuid) {
    let network_id = Uuid::new_v4();
    for (sql, bind_vm) in [
        (
            "INSERT INTO networks (id, name, subnet, gateway, type) \
             VALUES ($1, 'fork-net', '10.9.0.0/24', '10.9.0.1', 'isolated')",
            false,
        ),
        (
            "INSERT INTO ip_allocations (network_id, ip_address, vm_id) \
             VALUES ($1, '10.9.0.2', $2)",
            true,
        ),
        (
            "INSERT INTO network_interfaces (network_id, vm_id, interface_type, device_id, \
             ip_address) VALUES ($1, $2, 'tap', 'net0', '10.9.0.2')",
            true,
        ),
    ] {
        let query = sqlx::query(sql).bind(network_id);
        let query = if bind_vm { query.bind(vm_id) } else { query };
        query.execute(&app.pool).await.unwrap();
    }
    sqlx::query(
        "INSERT INTO host_networks (host_id, network_id, bridge_name) VALUES ($1, $2, 'brfork')",
    )
    .bind(host_id)
    .bind(network_id)
    .execute(&app.pool)
    .await
    .unwrap();
}

async fn add_security_group(app: &TestApp, vm_id: Uuid) {
    let group = Uuid::new_v4();
    sqlx::query("INSERT INTO security_groups (id, name) VALUES ($1, 'fork-sg')")
        .bind(group)
        .execute(&app.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO vm_security_groups (vm_id, security_group_id) VALUES ($1, $2)")
        .bind(vm_id)
        .bind(group)
        .execute(&app.pool)
        .await
        .unwrap();
}

async fn storage_pool(app: &TestApp, pool_type: &str) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO storage_pools (id, name, pool_type, status, config) \
         VALUES ($1, $2, $3::storage_pool_type, 'ACTIVE', $4)",
    )
    .bind(id)
    .bind(format!("pool-{id}"))
    .bind(pool_type)
    .bind(json!({ "path": format!("/var/lib/qarax/pool-{id}") }))
    .execute(&app.pool)
    .await
    .unwrap();
    id
}

async fn storage_object(app: &TestApp, pool: Uuid, object_type: &str) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO storage_objects (id, name, storage_pool_id, object_type, size_bytes) \
         VALUES ($1, $2, $3, $4::storage_object_type, 1)",
    )
    .bind(id)
    .bind(format!("object-{id}"))
    .bind(pool)
    .bind(object_type)
    .execute(&app.pool)
    .await
    .unwrap();
    id
}

async fn add_disk(app: &TestApp, vm_id: Uuid, name: &str, object: Uuid) {
    sqlx::query(
        "INSERT INTO vm_disks (vm_id, storage_object_id, logical_name, device_path) \
         VALUES ($1, $2, $3, '/dev/' || $3)",
    )
    .bind(vm_id)
    .bind(object)
    .bind(name)
    .execute(&app.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn a_fork_needs_room_on_its_source_host_and_a_failed_one_leaves_no_rows() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let host_id = add_up_host(&client, &app.address, "fork-host").await;
    // Room for the source and one fork, which shares the source's memory and
    // is charged a quarter of it until its node measures what it holds
    // (scheduling.unmeasured_memory_ratio).
    set_total_memory(&app, host_id, (256 + 100) * MIB).await;
    // With a data disk, a NIC on a network and a security group: they all
    // fork with it.
    let vm_id = forkable_vm(&app, &client, "fork-room", "firecracker", json!({})).await;
    add_nic(&app, host_id, vm_id).await;
    add_security_group(&app, vm_id).await;
    let local = storage_pool(&app, "LOCAL").await;
    add_disk(
        &app,
        vm_id,
        "vdb",
        storage_object(&app, local, "DISK").await,
    )
    .await;

    let (status, body) = fork(&app, &client, vm_id, json!({ "count": 2 })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.contains("no room for 2 more VMs"), "{body}");

    // One fits, and goes to the host, where no qarax-node listens.
    let (status, body) = fork(&app, &client, vm_id, json!({ "count": 1 })).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(count(&app, "vms").await, 1);
    assert_eq!(count(&app, "vm_disks").await, 1);
    // The fork's disk copy went with its row, the copy's file to the cleanup
    // queue.
    assert_eq!(count(&app, "storage_objects").await, 1);
    assert_eq!(count(&app, "storage_cleanup").await, 1);
    assert_eq!(count(&app, "network_interfaces").await, 1);
    assert_eq!(count(&app, "ip_allocations").await, 1);
    assert_eq!(count(&app, "vm_security_groups").await, 1);
}

/// On one database connection, as a placement must run (see
/// `test_vm_creates_run_on_one_database_connection`): the fork's transaction
/// reads its source's disks and NICs, places it, copies its data disk and only
/// then finds its network full.
#[tokio::test]
async fn a_fork_with_no_address_left_on_its_network_is_refused_and_leaves_no_rows() {
    let app = spawn_app_on_one_connection().await;
    let client = reqwest::Client::new();
    let host_id = add_up_host(&client, &app.address, "fork-host").await;
    let vm_id = forkable_vm(&app, &client, "fork-full-network", "firecracker", json!({})).await;
    add_nic(&app, host_id, vm_id).await;
    // The gateway and the source hold its only addresses.
    sqlx::query("UPDATE networks SET subnet = '10.9.0.0/30' WHERE name = 'fork-net'")
        .execute(&app.pool)
        .await
        .unwrap();
    let local = storage_pool(&app, "LOCAL").await;
    add_disk(
        &app,
        vm_id,
        "vdb",
        storage_object(&app, local, "DISK").await,
    )
    .await;

    assert_refused(&app, &client, vm_id, "has no address left for a fork").await;
    assert_eq!(count(&app, "vms").await, 1);
    assert_eq!(count(&app, "storage_objects").await, 1);
    assert_eq!(count(&app, "ip_allocations").await, 1);
}

#[tokio::test]
async fn a_fork_with_a_copy_of_its_source_s_memory_needs_room_for_all_of_it() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let host_id = add_up_host(&client, &app.address, "fork-host").await;
    set_total_memory(&app, host_id, (256 + 100) * MIB).await;
    // Cloud Hypervisor restores a VM with shared memory with a copy of it.
    let vm_id = forkable_vm(
        &app,
        &client,
        "fork-shared",
        "cloud_hv",
        json!({ "memory_shared": true }),
    )
    .await;

    let (status, body) = fork(&app, &client, vm_id, json!({})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.contains("no room for 1 more VMs"), "{body}");
}
