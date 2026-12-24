use std::time::Duration;

use crate::support::{
    add_host, add_up_host, create_vm,
    fake_node::{EROFS_PINNED_REF, add_forking_node, add_forking_node_at},
    running_vm, set_erofs_image_boot, set_vm_status, spawn_app, spawn_app_on_one_connection,
    spawn_app_with_ha_every_second,
};
use qarax::grpc_client::node::ConsoleMode;
use qarax::model::{
    jobs, networks as network_model, stale_vm_copies, storage_objects, storage_pools, vm_disks,
    vm_failovers,
    vms::{self, VmStatus},
};
use reqwest::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const MIB: i64 = 1024 * 1024;
const GIB: i64 = 1024 * MIB;

/// The smallest VM create body; tests add the fields they care about.
fn vm_body(name: &str) -> Value {
    json!({
        "name": name,
        "hypervisor": "cloud_hv",
        "boot_vcpus": 1,
        "max_vcpus": 1,
        "memory_size": 256 * MIB,
        "config": {}
    })
}

fn with(mut body: Value, extra: Value) -> Value {
    for (key, value) in extra.as_object().unwrap() {
        body[key] = value.clone();
    }
    body
}

async fn get_json(client: &reqwest::Client, url: String) -> Value {
    let res = client.get(url).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    res.json().await.unwrap()
}

async fn list_vm_names(client: &reqwest::Client, url: String) -> Vec<String> {
    let vms = get_json(client, url).await;
    let mut names: Vec<String> = vms["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|vm| vm["name"].as_str().unwrap().to_string())
        .collect();
    names.sort();
    names
}

/// Asserts a 422 whose message contains `expected`.
async fn assert_unprocessable(res: reqwest::Response, expected: &str) {
    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body: Value = res.json().await.unwrap();
    let message = body["message"].as_str().unwrap_or_default();
    assert!(
        message.contains(expected),
        "expected {expected:?} in {message:?}"
    );
}

async fn set_host_architecture(pool: &PgPool, host_id: Uuid, architecture: &str) {
    sqlx::query("UPDATE hosts SET architecture = $1 WHERE id = $2")
        .bind(architecture)
        .bind(host_id)
        .execute(pool)
        .await
        .unwrap();
}

/// Creates a local storage pool and attaches it to `host_id` in the database,
/// which skips the node call the attach endpoint would make.
async fn create_local_pool(
    client: &reqwest::Client,
    address: &str,
    db_pool: &PgPool,
    host_id: Uuid,
    name: &str,
) -> Uuid {
    let res = client
        .post(format!("{address}/storage-pools"))
        .json(&json!({
            "name": name,
            "pool_type": "local",
            "config": {"path": format!("/tmp/{name}")}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let pool_id = res.text().await.unwrap().parse().unwrap();
    storage_pools::attach_host(db_pool, pool_id, host_id)
        .await
        .unwrap();
    pool_id
}

async fn create_disk_object(
    client: &reqwest::Client,
    address: &str,
    pool_id: Uuid,
    name: &str,
    size_bytes: i64,
) -> Uuid {
    let res = client
        .post(format!("{address}/storage-objects"))
        .json(&json!({
            "name": name,
            "storage_pool_id": pool_id,
            "object_type": "disk",
            "size_bytes": size_bytes,
            "config": {"path": format!("/tmp/{pool_id}/{name}"), "format": "raw"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    res.text().await.unwrap().parse().unwrap()
}

async fn attach_disk(
    client: &reqwest::Client,
    address: &str,
    vm_id: Uuid,
    body: Value,
) -> reqwest::Response {
    client
        .post(format!("{address}/vms/{vm_id}/disks"))
        .json(&body)
        .send()
        .await
        .unwrap()
}

async fn create_network(
    client: &reqwest::Client,
    address: &str,
    name: &str,
    subnet: &str,
    gateway: &str,
) -> Uuid {
    let res = client
        .post(format!("{address}/networks"))
        .json(&json!({
            "name": name,
            "subnet": subnet,
            "gateway": gateway
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    res.text().await.unwrap().parse().unwrap()
}

async fn attach_network_to_host(pool: &PgPool, network_id: Uuid, host_id: Uuid, bridge: &str) {
    network_model::attach_host(pool, network_id, host_id, bridge, None)
        .await
        .unwrap();
}

/// Makes the VM one made from an OCI image, as its create would, with
/// nothing of the image imported, as a failed import leaves it.
async fn set_vm_image(pool: &PgPool, vm_id: Uuid) {
    sqlx::query("UPDATE vms SET image_ref = 'registry.invalid/img:latest' WHERE id = $1")
        .bind(vm_id)
        .execute(pool)
        .await
        .unwrap();
}

/// Polls a job until it has finished, for up to 10 s, and returns it.
async fn wait_for_job(client: &reqwest::Client, address: &str, job_id: &str) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let job = get_json(client, format!("{address}/jobs/{job_id}")).await;
        if job["status"] == "completed" || job["status"] == "failed" {
            return job;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "job {job_id} is still {}",
            job["status"]
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn count_for_vm(pool: &PgPool, table: &str, vm_id: Uuid) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT COUNT(*) FROM {table} WHERE vm_id = $1"
    )))
    .bind(vm_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn test_boot_mode_defaults_to_kernel_and_round_trips() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    add_up_host(&client, &app.address, "test-host").await;

    let cases = [
        ("vm-default", None, "kernel"),
        ("vm-kernel", Some("kernel"), "kernel"),
        ("vm-firmware", Some("firmware"), "firmware"),
    ];
    for (name, boot_mode, expected) in cases {
        let mut body = vm_body(name);
        if let Some(boot_mode) = boot_mode {
            body["boot_mode"] = json!(boot_mode);
        }
        let vm_id = create_vm(&client, &app.address, body).await;
        let vm = get_json(&client, format!("{}/vms/{vm_id}", app.address)).await;
        assert_eq!(vm["boot_mode"], expected, "{name}");
    }

    let vms = get_json(&client, format!("{}/vms", app.address)).await;
    let vms = vms["items"].as_array().unwrap();
    assert_eq!(vms.len(), cases.len());
    for (name, _, expected) in cases {
        let vm = vms.iter().find(|vm| vm["name"] == name).unwrap();
        assert_eq!(vm["boot_mode"], expected, "{name}");
    }
}

#[tokio::test]
async fn test_tags_round_trip_through_get_and_list() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    add_up_host(&client, &app.address, "test-host").await;

    let tagged = create_vm(
        &client,
        &app.address,
        with(vm_body("vm-tagged"), json!({"tags": ["batch", "blue"]})),
    )
    .await;
    create_vm(&client, &app.address, vm_body("vm-untagged")).await;

    let vm = get_json(&client, format!("{}/vms/{tagged}", app.address)).await;
    assert_eq!(vm["tags"], json!(["batch", "blue"]));

    let vms = get_json(&client, format!("{}/vms", app.address)).await;
    let vms = vms["items"].as_array().unwrap();
    let tagged_vm = vms.iter().find(|v| v["name"] == "vm-tagged").unwrap();
    assert_eq!(tagged_vm["tags"], json!(["batch", "blue"]));
    let untagged_vm = vms.iter().find(|v| v["name"] == "vm-untagged").unwrap();
    assert_eq!(untagged_vm["tags"], json!([]));
}

#[tokio::test]
async fn test_list_vms_filters_by_all_tags() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    add_up_host(&client, &app.address, "test-host").await;
    create_vm(
        &client,
        &app.address,
        with(
            vm_body("vm-a"),
            json!({"tags": ["env:test", "team:platform"]}),
        ),
    )
    .await;
    create_vm(
        &client,
        &app.address,
        with(vm_body("vm-b"), json!({"tags": ["env:test"]})),
    )
    .await;

    let url = |tags: &str| format!("{}/vms?tags={tags}", app.address);
    assert_eq!(
        list_vm_names(&client, url("env:test")).await,
        ["vm-a", "vm-b"]
    );
    assert_eq!(
        list_vm_names(&client, url("env:test,team:platform")).await,
        ["vm-a"]
    );
    assert!(list_vm_names(&client, url("env:prod")).await.is_empty());
}

#[tokio::test]
async fn test_cloud_init_fields_round_trip() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    add_up_host(&client, &app.address, "test-host").await;
    let user_data = "#cloud-config\npackages: []\n";
    let meta_data = "instance-id: cloud-init-test\n";
    let network_config = "version: 2\nethernets: {}\n";

    let without_network = create_vm(
        &client,
        &app.address,
        with(
            vm_body("vm-cloud-init"),
            json!({"cloud_init_user_data": user_data, "cloud_init_meta_data": meta_data}),
        ),
    )
    .await;
    let vm = get_json(&client, format!("{}/vms/{without_network}", app.address)).await;
    assert_eq!(vm["cloud_init_user_data"], user_data);
    assert_eq!(vm["cloud_init_meta_data"], meta_data);
    assert!(vm["cloud_init_network_config"].is_null());

    let with_network = create_vm(
        &client,
        &app.address,
        with(
            vm_body("vm-cloud-init-net"),
            json!({"cloud_init_user_data": user_data, "cloud_init_network_config": network_config}),
        ),
    )
    .await;
    let vm = get_json(&client, format!("{}/vms/{with_network}", app.address)).await;
    assert_eq!(vm["cloud_init_user_data"], user_data);
    assert_eq!(vm["cloud_init_network_config"], network_config);
}

#[tokio::test]
async fn test_ha_enabled_round_trips() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    add_up_host(&client, &app.address, "test-host").await;

    let ha_vm = create_vm(
        &client,
        &app.address,
        with(vm_body("vm-ha"), json!({"ha_enabled": true})),
    )
    .await;
    let plain_vm = create_vm(&client, &app.address, vm_body("vm-no-ha")).await;

    let vm = get_json(&client, format!("{}/vms/{ha_vm}", app.address)).await;
    assert_eq!(vm["ha_enabled"], true);
    let vm = get_json(&client, format!("{}/vms/{plain_vm}", app.address)).await;
    assert_eq!(vm["ha_enabled"], false);
}

#[tokio::test]
async fn test_create_network_with_vpc_name() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();

    let res = client
        .post(format!("{}/networks", app.address))
        .json(&json!({
            "name": "vpc-aware-net",
            "subnet": "10.77.0.0/24",
            "gateway": "10.77.0.1",
            "vpc_name": "dev-vpc"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let network_id = res.text().await.unwrap();

    let network = get_json(&client, format!("{}/networks/{network_id}", app.address)).await;
    assert_eq!(network["vpc_name"], "dev-vpc");
}

#[tokio::test]
async fn test_vm_security_group_bindings() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    add_up_host(&client, &app.address, "test-host").await;

    let res = client
        .post(format!("{}/security-groups", app.address))
        .json(&json!({
            "name": "vm-bindings-sg",
            "description": "test group"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let security_group_id = res.text().await.unwrap();

    let vm_id = create_vm(
        &client,
        &app.address,
        with(
            vm_body("vm-with-sg"),
            json!({"security_group_ids": [security_group_id]}),
        ),
    )
    .await;

    assert_eq!(
        count_for_vm(&app.pool, "vm_security_groups", vm_id).await,
        1
    );

    let groups = get_json(
        &client,
        format!("{}/vms/{vm_id}/security-groups", app.address),
    )
    .await;
    assert_eq!(groups.as_array().unwrap().len(), 1);

    let res = client
        .delete(format!(
            "{}/vms/{vm_id}/security-groups/{security_group_id}",
            app.address
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        count_for_vm(&app.pool, "vm_security_groups", vm_id).await,
        0
    );
}

#[tokio::test]
async fn test_attach_disk_explicit_logical_name() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let host_id = add_up_host(&client, &app.address, "test-host").await;
    let vm_id = create_vm(&client, &app.address, vm_body("vm-disk-explicit")).await;
    let pool_id = create_local_pool(&client, &app.address, &app.pool, host_id, "expl-pool").await;
    let object_id = create_disk_object(&client, &app.address, pool_id, "expl-disk", GIB).await;

    let res = attach_disk(
        &client,
        &app.address,
        vm_id,
        json!({"storage_object_id": object_id, "logical_name": "rootfs"}),
    )
    .await;
    assert_eq!(res.status(), StatusCode::CREATED);
    let disk: Value = res.json().await.unwrap();
    assert_eq!(disk["logical_name"], "rootfs");
    assert_eq!(disk["device_path"], "/dev/rootfs");
}

#[tokio::test]
async fn test_attach_multiple_disks_auto_names() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let host_id = add_up_host(&client, &app.address, "test-host").await;
    let vm_id = create_vm(&client, &app.address, vm_body("vm-multi-disk")).await;
    let pool_id = create_local_pool(&client, &app.address, &app.pool, host_id, "multi-pool").await;

    let mut attached = vec![];
    for i in 0..3 {
        let object_id =
            create_disk_object(&client, &app.address, pool_id, &format!("disk-{i}"), GIB).await;
        let res = attach_disk(
            &client,
            &app.address,
            vm_id,
            json!({ "storage_object_id": object_id }),
        )
        .await;
        assert_eq!(res.status(), StatusCode::CREATED);
        let disk: Value = res.json().await.unwrap();
        attached.push((
            disk["logical_name"].as_str().unwrap().to_string(),
            disk["device_path"].as_str().unwrap().to_string(),
        ));
    }

    assert_eq!(
        attached,
        [
            ("disk0".to_string(), "/dev/disk0".to_string()),
            ("disk1".to_string(), "/dev/disk1".to_string()),
            ("disk2".to_string(), "/dev/disk2".to_string()),
        ]
    );
}

#[tokio::test]
async fn test_list_disks_in_boot_order() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let host_id = add_up_host(&client, &app.address, "test-host").await;
    let vm_id = create_vm(&client, &app.address, vm_body("vm-list-disks")).await;
    let pool_id = create_local_pool(&client, &app.address, &app.pool, host_id, "list-pool").await;
    let data = create_disk_object(&client, &app.address, pool_id, "data", GIB).await;
    let boot = create_disk_object(&client, &app.address, pool_id, "boot", GIB).await;
    for body in [
        json!({"storage_object_id": data, "logical_name": "scratch", "boot_order": 1}),
        json!({"storage_object_id": boot, "logical_name": "system", "boot_order": 0}),
    ] {
        let res = attach_disk(&client, &app.address, vm_id, body).await;
        assert_eq!(res.status(), StatusCode::CREATED);
    }

    let res = client
        .get(format!("{}/vms/{vm_id}/disks", app.address))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let disks: Vec<Value> = res.json().await.unwrap();
    // The first to boot first, though its name sorts after the other's.
    let listed: Vec<(String, String)> = disks
        .iter()
        .map(|disk| {
            (
                disk["logical_name"].as_str().unwrap().to_string(),
                disk["storage_object_id"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        listed,
        [
            ("system".to_string(), boot.to_string()),
            ("scratch".to_string(), data.to_string())
        ]
    );

    let res = client
        .get(format!("{}/vms/{}/disks", app.address, Uuid::new_v4()))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_attach_disk_duplicate_logical_name_rejected() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let host_id = add_up_host(&client, &app.address, "test-host").await;
    let vm_id = create_vm(&client, &app.address, vm_body("vm-dup-disk")).await;
    let pool_id = create_local_pool(&client, &app.address, &app.pool, host_id, "dup-pool").await;
    let first = create_disk_object(&client, &app.address, pool_id, "dup-disk-0", GIB).await;
    let second = create_disk_object(&client, &app.address, pool_id, "dup-disk-1", GIB).await;

    let res = attach_disk(
        &client,
        &app.address,
        vm_id,
        json!({"storage_object_id": first, "logical_name": "mydata"}),
    )
    .await;
    assert_eq!(res.status(), StatusCode::CREATED);

    let res = attach_disk(
        &client,
        &app.address,
        vm_id,
        json!({"storage_object_id": second, "logical_name": "mydata"}),
    )
    .await;
    assert_eq!(res.status(), StatusCode::CONFLICT);
    assert_eq!(count_for_vm(&app.pool, "vm_disks", vm_id).await, 1);
}

#[tokio::test]
async fn test_attach_disk_rejects_storage_object_used_by_other_vm() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let host_id = add_up_host(&client, &app.address, "test-host").await;
    let vm_owner = create_vm(&client, &app.address, vm_body("vm-disk-owner")).await;
    let vm_other = create_vm(&client, &app.address, vm_body("vm-disk-other")).await;
    let pool_id = create_local_pool(
        &client,
        &app.address,
        &app.pool,
        host_id,
        "shared-disk-pool",
    )
    .await;
    let object_id = create_disk_object(&client, &app.address, pool_id, "shared-disk", GIB).await;

    let res = attach_disk(
        &client,
        &app.address,
        vm_owner,
        json!({"storage_object_id": object_id}),
    )
    .await;
    assert_eq!(res.status(), StatusCode::CREATED);

    let res = attach_disk(
        &client,
        &app.address,
        vm_other,
        json!({"storage_object_id": object_id}),
    )
    .await;
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let body: Value = res.json().await.unwrap();
    assert!(
        body["message"]
            .as_str()
            .unwrap_or_default()
            .contains("vm-disk-owner")
    );
}

#[tokio::test]
async fn test_create_vm_rejects_root_disk_reused_by_other_vm() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let host_id = add_up_host(&client, &app.address, "test-host").await;
    let pool_id =
        create_local_pool(&client, &app.address, &app.pool, host_id, "root-disk-pool").await;
    let object_id = create_disk_object(&client, &app.address, pool_id, "root-disk", GIB).await;

    create_vm(
        &client,
        &app.address,
        with(
            vm_body("vm-root-owner"),
            json!({"root_disk_object_id": object_id}),
        ),
    )
    .await;

    let res = client
        .post(format!("{}/vms", app.address))
        .json(&with(
            vm_body("vm-root-other"),
            json!({"root_disk_object_id": object_id}),
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let body: Value = res.json().await.unwrap();
    assert!(
        body["message"]
            .as_str()
            .unwrap_or_default()
            .contains("vm-root-owner")
    );
}

/// A placement keeps its host locked until it commits, and others wait for
/// it: a query of its own on a second connection could wait behind them for
/// as long as the pool lets it. Each create here runs every query of its
/// placement: on one connection, one that needed two would fail.
#[tokio::test]
async fn test_vm_creates_run_on_one_database_connection() {
    let app = spawn_app_on_one_connection().await;
    let client = reqwest::Client::new();
    let host_id = add_up_host(&client, &app.address, "test-host").await;
    let pool_id =
        create_local_pool(&client, &app.address, &app.pool, host_id, "one-connection").await;
    let object_id = create_disk_object(&client, &app.address, pool_id, "root-disk", GIB).await;

    create_vm(
        &client,
        &app.address,
        with(
            vm_body("vm-root-owner"),
            json!({"root_disk_object_id": object_id}),
        ),
    )
    .await;
    let res = client
        .post(format!("{}/vms", app.address))
        .json(&with(
            vm_body("vm-root-other"),
            json!({"root_disk_object_id": object_id}),
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);

    // From an OCI image, on a host whose node makes EROFS images, with a boot
    // source and a persistent upper disk on the local pool.
    set_erofs_image_boot(&app, host_id).await;
    let res = client
        .post(format!("{}/storage-objects", app.address))
        .json(&json!({
            "name": "kernel",
            "storage_pool_id": pool_id,
            "object_type": "kernel",
            "size_bytes": MIB,
            "config": {"path": "/tmp/one-connection/vmlinux"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let kernel_id: Uuid = res.text().await.unwrap().parse().unwrap();
    let res = client
        .post(format!("{}/boot-sources", app.address))
        .json(&json!({"name": "one-connection", "kernel_image_id": kernel_id}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let boot_source_id: Uuid = res.text().await.unwrap().parse().unwrap();

    let res = client
        .post(format!("{}/vms", app.address))
        .json(&with(
            vm_body("vm-from-image"),
            json!({
                "image_ref": "registry.invalid/img:latest",
                "boot_source_id": boot_source_id,
                "persistent_upper_pool_id": pool_id
            }),
        ))
        .send()
        .await
        .unwrap();
    let status = res.status();
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "{}",
        res.text().await.unwrap()
    );
}

/// Attaching a disk and resizing one lock its storage object in a
/// transaction, then read its pool in it (and, for a stopped VM, whether the
/// VM's host has that pool): on one connection (see
/// `test_vm_creates_run_on_one_database_connection`), a read on a second
/// would fail.
#[tokio::test]
async fn test_disk_attach_and_resize_run_on_one_database_connection() {
    let app = spawn_app_on_one_connection().await;
    let client = reqwest::Client::new();
    let host_id = add_up_host(&client, &app.address, "test-host").await;
    let vm_id = create_vm(&client, &app.address, vm_body("vm-one-connection-disks")).await;
    let pool_id =
        create_local_pool(&client, &app.address, &app.pool, host_id, "one-connection").await;
    let object_id = create_disk_object(&client, &app.address, pool_id, "data-disk", 2 * GIB).await;

    let res = attach_disk(
        &client,
        &app.address,
        vm_id,
        json!({"storage_object_id": object_id}),
    )
    .await;
    assert_eq!(res.status(), StatusCode::CREATED);
    let res = client
        .put(format!("{}/vms/{vm_id}/disks/disk0/resize", app.address))
        .json(&json!({"new_size_bytes": GIB}))
        .send()
        .await
        .unwrap();
    assert_unprocessable(res, "must be greater than current size").await;

    // A stopped VM's disk is added on its host, which must have the pool.
    set_vm_status(&app.pool, vm_id, "SHUTDOWN").await;
    let elsewhere = storage_pools::create(
        &app.pool,
        storage_pools::NewStoragePool {
            name: "one-connection-elsewhere".into(),
            pool_type: storage_pools::StoragePoolType::Local,
            config: json!({"path": "/tmp/one-connection-elsewhere"}),
            capacity_bytes: None,
        },
    )
    .await
    .unwrap();
    let object_id = create_disk_object(&client, &app.address, elsewhere, "other-disk", GIB).await;
    let res = attach_disk(
        &client,
        &app.address,
        vm_id,
        json!({"storage_object_id": object_id}),
    )
    .await;
    assert_unprocessable(res, "is not attached to local storage pool").await;
}

#[tokio::test]
async fn test_block_disk_has_one_writer_even_with_concurrent_attachments() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let host_id = add_up_host(&client, &app.address, "test-host").await;
    let pool_id = storage_pools::create(
        &app.pool,
        storage_pools::NewStoragePool {
            name: "block-pool".into(),
            pool_type: storage_pools::StoragePoolType::Block,
            config: json!({"transport": "iscsi", "portal": "127.0.0.1:3260", "iqn": "iqn.2026-10.qarax:test"}),
            capacity_bytes: None,
        },
    )
    .await
    .unwrap();
    storage_pools::attach_host(&app.pool, pool_id, host_id)
        .await
        .unwrap();

    let res = client
        .post(format!("{}/storage-pools/{pool_id}/luns", app.address))
        .json(&json!({"name": "lun0", "lun": 0, "size_bytes": GIB}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let lun: Value = res.json().await.unwrap();
    let object_id: Uuid = lun["storage_object_id"].as_str().unwrap().parse().unwrap();

    let mut vm_ids = Vec::new();
    for name in ["block-writer-a", "block-writer-b"] {
        vm_ids.push(create_vm(&client, &app.address, vm_body(name)).await);
    }
    let attach = |vm_id: Uuid| {
        client
            .post(format!("{}/vms/{vm_id}/disks", app.address))
            .json(&json!({"storage_object_id": object_id}))
            .send()
    };
    let (a, b) = tokio::join!(attach(vm_ids[0]), attach(vm_ids[1]));
    let mut statuses = [a.unwrap().status().as_u16(), b.unwrap().status().as_u16()];
    statuses.sort();
    assert_eq!(statuses, [201, 409]);
    let disks = vm_disks::list_by_storage_object(&app.pool, object_id)
        .await
        .unwrap();
    assert_eq!(disks.len(), 1);
    assert!(!disks[0].read_only);

    let response = client
        .post(format!("{}/vms", app.address))
        .json(&with(
            vm_body("block-root-writer"),
            json!({"root_disk_object_id": object_id}),
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);

    vm_disks::delete(&app.pool, disks[0].id).await.unwrap();
    assert_eq!(
        attach(vm_ids[0]).await.unwrap().status(),
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn test_start_with_conflicting_disk_keeps_vm_created() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let host_id = add_up_host(&client, &app.address, "test-host").await;
    let vm_owner = create_vm(&client, &app.address, vm_body("vm-start-owner")).await;
    let vm_other = create_vm(&client, &app.address, vm_body("vm-start-other")).await;
    let pool_id = create_local_pool(
        &client,
        &app.address,
        &app.pool,
        host_id,
        "start-conflict-pool",
    )
    .await;
    let object_id =
        create_disk_object(&client, &app.address, pool_id, "start-conflict-disk", GIB).await;

    let res = attach_disk(
        &client,
        &app.address,
        vm_owner,
        json!({"storage_object_id": object_id}),
    )
    .await;
    assert_eq!(res.status(), StatusCode::CREATED);

    // A second writer the API would refuse, as rows from older versions can hold.
    sqlx::query(
        r#"
        INSERT INTO vm_disks (
            id, vm_id, storage_object_id, logical_name, device_path, boot_order,
            read_only, direct, vhost_user, vhost_socket,
            num_queues, queue_size, rate_limiter, rate_limit_group,
            pci_segment, serial_number, config
        )
        VALUES (
            $1, $2, $3, 'rootfs', '/dev/vda', 0,
            false, false, false, NULL,
            1, 128, NULL, NULL,
            0, NULL, '{}'::jsonb
        )
        "#,
    )
    .bind(Uuid::new_v4())
    .bind(vm_other)
    .bind(object_id)
    .execute(&app.pool)
    .await
    .unwrap();

    let res = client
        .post(format!("{}/vms/{vm_other}/start", app.address))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);

    let vm = get_json(&client, format!("{}/vms/{vm_other}", app.address)).await;
    assert_eq!(vm["status"], "created");
}

#[tokio::test]
async fn test_start_refuses_a_disk_whose_pool_is_not_on_the_vm_host() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let vm_host = add_up_host(&client, &app.address, "vm-host").await;
    let vm_id = create_vm(&client, &app.address, vm_body("vm-pool-elsewhere")).await;
    // The pool lives on a host the VM wasn't placed on.
    let other_host = add_host(&client, &app.address, "pool-host").await;
    let pool_id = create_local_pool(
        &client,
        &app.address,
        &app.pool,
        other_host,
        "elsewhere-pool",
    )
    .await;
    let object_id = create_disk_object(&client, &app.address, pool_id, "elsewhere-disk", GIB).await;
    let res = attach_disk(
        &client,
        &app.address,
        vm_id,
        json!({"storage_object_id": object_id}),
    )
    .await;
    assert_eq!(res.status(), StatusCode::CREATED);
    let vm = get_json(&client, format!("{}/vms/{vm_id}", app.address)).await;
    assert_eq!(vm["host_id"], vm_host.to_string());

    let res = client
        .post(format!("{}/vms/{vm_id}/start", app.address))
        .send()
        .await
        .unwrap();
    assert_unprocessable(
        res,
        "storage pool elsewhere-pool, which the VM's host isn't attached to",
    )
    .await;
    let vm = get_json(&client, format!("{}/vms/{vm_id}", app.address)).await;
    assert_eq!(vm["status"], "created");
}

/// On a VM that was never started, disk and NIC changes only touch the
/// database; no node call is made.
#[tokio::test]
async fn test_created_vm_disk_and_nic_changes() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let host_id = add_up_host(&client, &app.address, "test-host").await;
    let vm_id = create_vm(&client, &app.address, vm_body("vm-created-changes")).await;
    let pool_id =
        create_local_pool(&client, &app.address, &app.pool, host_id, "changes-pool").await;
    let object_id = create_disk_object(&client, &app.address, pool_id, "changes-disk", GIB).await;
    let vm_url = format!("{}/vms/{vm_id}", app.address);

    let res = attach_disk(
        &client,
        &app.address,
        vm_id,
        json!({"storage_object_id": object_id}),
    )
    .await;
    assert_eq!(res.status(), StatusCode::CREATED);
    let res = client
        .delete(format!("{vm_url}/disks/disk0"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    assert_eq!(count_for_vm(&app.pool, "vm_disks", vm_id).await, 0);
    let res = client
        .delete(format!("{vm_url}/disks/nonexistent"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    let add_nic = || {
        client
            .post(format!("{vm_url}/nics"))
            .json(&json!({"id": "net0"}))
            .send()
    };
    let res = add_nic().await.unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let nic: Value = res.json().await.unwrap();
    assert_eq!(nic["device_id"], "net0");
    assert_eq!(add_nic().await.unwrap().status(), StatusCode::CONFLICT);

    let res = client
        .delete(format!("{vm_url}/nics/net0"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        count_for_vm(&app.pool, "network_interfaces", vm_id).await,
        0
    );
    let res = client
        .delete(format!("{vm_url}/nics/net99"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_remove_nic_releases_ip_allocation() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let host_id = add_up_host(&client, &app.address, "test-host").await;
    let network_id = create_network(
        &client,
        &app.address,
        "remove-nic-net",
        "10.91.0.0/24",
        "10.91.0.1",
    )
    .await;
    attach_network_to_host(&app.pool, network_id, host_id, "testbr91").await;

    let vm_id = create_vm(
        &client,
        &app.address,
        with(vm_body("vm-remove-nic"), json!({"network_id": network_id})),
    )
    .await;

    assert_eq!(count_for_vm(&app.pool, "ip_allocations", vm_id).await, 1);
    assert_eq!(
        count_for_vm(&app.pool, "network_interfaces", vm_id).await,
        1
    );

    let res = client
        .delete(format!("{}/vms/{vm_id}/nics/net0", app.address))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);

    assert_eq!(count_for_vm(&app.pool, "ip_allocations", vm_id).await, 0);
    assert_eq!(
        count_for_vm(&app.pool, "network_interfaces", vm_id).await,
        0
    );
}

#[tokio::test]
async fn test_delete_network_refuses_while_a_vm_uses_it() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let host_id = add_up_host(&client, &app.address, "net-in-use-host").await;
    let network_id = create_network(
        &client,
        &app.address,
        "in-use-net",
        "10.94.0.0/24",
        "10.94.0.1",
    )
    .await;
    attach_network_to_host(&app.pool, network_id, host_id, "testbr94").await;
    let vm_id = create_vm(
        &client,
        &app.address,
        with(vm_body("vm-on-net"), json!({"network_id": network_id})),
    )
    .await;
    // Detach the host so the only thing standing in the way is the VM.
    network_model::detach_host(&app.pool, network_id, host_id)
        .await
        .unwrap();

    let res = client
        .delete(format!("{}/networks/{network_id}", app.address))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let body: Value = res.json().await.unwrap();
    assert!(
        body["message"].as_str().unwrap().contains("vm vm-on-net"),
        "{body}"
    );

    let res = client
        .delete(format!("{}/vms/{vm_id}", app.address))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    let res = client
        .delete(format!("{}/networks/{network_id}", app.address))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn test_delete_network_detaches_it_from_up_hosts_first() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    // Test hosts point at a closed port, so the node teardown fails.
    let up_host = add_up_host(&client, &app.address, "teardown-up-host").await;
    let down_host = add_host(&client, &app.address, "teardown-down-host").await;
    let network_id = create_network(
        &client,
        &app.address,
        "teardown-net",
        "10.95.0.0/24",
        "10.95.0.1",
    )
    .await;
    attach_network_to_host(&app.pool, network_id, up_host, "testbr95").await;
    attach_network_to_host(&app.pool, network_id, down_host, "testbr96").await;

    let hosts = get_json(
        &client,
        format!("{}/networks/{network_id}/hosts", app.address),
    )
    .await;
    let mut bridges: Vec<&str> = hosts
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["bridge_name"].as_str().unwrap())
        .collect();
    bridges.sort_unstable();
    assert_eq!(bridges, ["testbr95", "testbr96"]);

    let res = client
        .delete(format!("{}/networks/{network_id}", app.address))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
    get_json(&client, format!("{}/networks/{network_id}", app.address)).await;

    // A host that isn't up can't be reached, so only its record is dropped.
    let res = client
        .patch(format!("{}/hosts/{up_host}", app.address))
        .json(&json!({"status": "down"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let res = client
        .delete(format!("{}/networks/{network_id}", app.address))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    let res = client
        .get(format!("{}/networks/{network_id}", app.address))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_malformed_static_ip_is_rejected() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let host_id = add_up_host(&client, &app.address, "bad-ip-host").await;
    let network_id = create_network(
        &client,
        &app.address,
        "bad-ip-net",
        "10.93.0.0/24",
        "10.93.0.1",
    )
    .await;
    attach_network_to_host(&app.pool, network_id, host_id, "testbr93").await;

    let res = client
        .post(format!("{}/vms", app.address))
        .json(&with(
            vm_body("vm-bad-ip"),
            json!({"networks": [{"id": "net0", "network_id": network_id, "ip": ""}]}),
        ))
        .send()
        .await
        .unwrap();
    assert_unprocessable(res, "Invalid IP address \"\"").await;

    let vm_id = create_vm(&client, &app.address, vm_body("vm-bad-nic-ip")).await;
    let res = client
        .post(format!("{}/vms/{vm_id}/nics", app.address))
        .json(&json!({"id": "net0", "network_id": network_id, "ip": "10.93.0.300"}))
        .send()
        .await
        .unwrap();
    assert_unprocessable(res, "Invalid IP address \"10.93.0.300\"").await;
    assert_eq!(
        count_for_vm(&app.pool, "network_interfaces", vm_id).await,
        0
    );
}

/// Disk and NIC rate limiters are stored as given. A token bucket that could
/// not limit anything is refused, naming the field, on each endpoint taking
/// one: Cloud Hypervisor ignores a zero bucket and refuses a negative one.
#[tokio::test]
async fn test_disk_and_nic_rate_limiters() {
    async fn assert_invalid_field(res: reqwest::Response, pointer: &str) {
        assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: Value = res.json().await.unwrap();
        assert!(
            body["errors"].pointer(pointer).is_some(),
            "expected an error at {pointer} in {body}"
        );
    }

    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let host_id = add_up_host(&client, &app.address, "limits-host").await;
    let vm_id = create_vm(&client, &app.address, vm_body("vm-limits")).await;
    let pool_id = create_local_pool(&client, &app.address, &app.pool, host_id, "limits-pool").await;
    let object_id = create_disk_object(&client, &app.address, pool_id, "limits-disk", GIB).await;
    let nics_url = format!("{}/vms/{vm_id}/nics", app.address);

    let zero_refill = json!({"bandwidth": {"size": MIB, "refill_time": 0}});
    let negative_size = json!({"ops": {"size": -1, "refill_time": 1000}});
    let res = attach_disk(
        &client,
        &app.address,
        vm_id,
        json!({"storage_object_id": object_id, "rate_limiter": zero_refill}),
    )
    .await;
    assert_invalid_field(res, "/bandwidth/refill_time").await;
    let res = client
        .post(&nics_url)
        .json(&json!({"id": "net0", "rate_limiter": negative_size}))
        .send()
        .await
        .unwrap();
    assert_invalid_field(res, "/ops/size").await;
    let res = client
        .post(format!("{}/vms", app.address))
        .json(&with(
            vm_body("vm-bad-limits"),
            json!({"networks": [{"id": "net0", "rate_limiter": zero_refill}]}),
        ))
        .send()
        .await
        .unwrap();
    assert_invalid_field(res, "/bandwidth/refill_time").await;

    let limiter = json!({
        "bandwidth": {"size": MIB, "refill_time": 1000, "one_time_burst": 4 * MIB},
        "ops": {"size": 100, "refill_time": 500, "one_time_burst": 0},
    });
    let res = attach_disk(
        &client,
        &app.address,
        vm_id,
        json!({"storage_object_id": object_id, "rate_limiter": limiter}),
    )
    .await;
    assert_eq!(res.status(), StatusCode::CREATED);
    let disk: Value = res.json().await.unwrap();
    assert_eq!(disk["rate_limiter"], limiter);
    let res = client
        .post(&nics_url)
        .json(&json!({"id": "net0", "rate_limiter": limiter}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let nic: Value = res.json().await.unwrap();
    assert_eq!(nic["rate_limiter"], limiter);
}

/// A VM-wide disk limit is validated like any token bucket, refused for
/// Firecracker, which can't share one between disks, and returned on the VM.
#[tokio::test]
async fn test_vm_disk_rate_limiter() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    add_up_host(&client, &app.address, "disk-limit-host").await;
    let create = |body: Value| {
        client
            .post(format!("{}/vms", app.address))
            .json(&body)
            .send()
    };

    let res = create(with(
        vm_body("vm-fc-disk-limit"),
        json!({
            "hypervisor": "firecracker",
            "disk_rate_limiter": {"bandwidth": {"size": MIB, "refill_time": 1000}},
        }),
    ))
    .await
    .unwrap();
    assert_unprocessable(res, "disk_rate_limiter isn't supported for firecracker VMs").await;

    let res = create(with(
        vm_body("vm-bad-disk-limit"),
        json!({"disk_rate_limiter": {"ops": {"size": 0, "refill_time": 1000}}}),
    ))
    .await
    .unwrap();
    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body: Value = res.json().await.unwrap();
    assert!(body["errors"]["ops"]["size"].is_array(), "{body}");

    let limiter = json!({
        "bandwidth": {"size": 200 * MIB, "refill_time": 1000, "one_time_burst": null},
        "ops": null,
    });
    let vm_id = create_vm(
        &client,
        &app.address,
        with(
            vm_body("vm-disk-limit"),
            json!({"disk_rate_limiter": limiter}),
        ),
    )
    .await;
    let vm = get_json(&client, format!("{}/vms/{vm_id}", app.address)).await;
    assert_eq!(vm["disk_rate_limiter"], limiter);
}

#[tokio::test]
async fn test_add_nic_hotplug_failure_cleans_up_allocation_and_record() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let host_id = add_up_host(&client, &app.address, "hotplug-host").await;
    let network_id = create_network(
        &client,
        &app.address,
        "hotplug-fail-net",
        "10.92.0.0/24",
        "10.92.0.1",
    )
    .await;
    attach_network_to_host(&app.pool, network_id, host_id, "testbr92").await;

    let vm_id = create_vm(&client, &app.address, vm_body("vm-hotplug-fail")).await;
    set_vm_status(&app.pool, vm_id, "RUNNING").await;

    let res = client
        .post(format!("{}/vms/{vm_id}/nics", app.address))
        .json(&json!({
            "id": "",
            "network_id": network_id
        }))
        .send()
        .await
        .unwrap();
    let status = res.status();
    let body = res.text().await.unwrap();
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");

    assert_eq!(count_for_vm(&app.pool, "ip_allocations", vm_id).await, 0);
    assert_eq!(
        count_for_vm(&app.pool, "network_interfaces", vm_id).await,
        0
    );
}

#[tokio::test]
async fn test_resize_rejects_invalid_requests() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    add_up_host(&client, &app.address, "test-host").await;
    let memory_size = 256 * MIB;
    let hotplug_size = 256 * MIB;
    let vm_id = create_vm(
        &client,
        &app.address,
        with(
            vm_body("vm-resize"),
            json!({"max_vcpus": 4, "memory_size": memory_size, "memory_hotplug_size": hotplug_size}),
        ),
    )
    .await;
    let resize = |body: Value| {
        client
            .put(format!("{}/vms/{vm_id}/resize", app.address))
            .json(&body)
            .send()
    };

    assert_unprocessable(
        resize(json!({"desired_vcpus": 2})).await.unwrap(),
        "VM must be running to resize CPU or memory",
    )
    .await;

    // Everything below is rejected before the node is called.
    set_vm_status(&app.pool, vm_id, "RUNNING").await;
    let cases = [
        (
            json!({}),
            "At least one of desired_vcpus or desired_ram must be provided".to_string(),
        ),
        (
            json!({"desired_vcpus": 5}),
            "desired_vcpus 5 is out of range [1, 4]".to_string(),
        ),
        (
            json!({"desired_ram": memory_size + hotplug_size + 128 * MIB}),
            format!(
                "desired_ram {} is out of range",
                memory_size + hotplug_size + 128 * MIB
            ),
        ),
        (
            json!({"desired_ram": memory_size + 64 * MIB}),
            "is not a multiple of".to_string(),
        ),
    ];
    for (body, expected) in cases {
        assert_unprocessable(resize(body).await.unwrap(), &expected).await;
    }
}

#[tokio::test]
async fn test_disk_resize_rejects_invalid_requests() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let host_id = add_up_host(&client, &app.address, "test-host").await;
    let vm_id = create_vm(&client, &app.address, vm_body("vm-disk-resize")).await;
    let pool_id = create_local_pool(&client, &app.address, &app.pool, host_id, "resize-pool").await;
    let object_id =
        create_disk_object(&client, &app.address, pool_id, "resize-disk", 2 * GIB).await;
    let res = attach_disk(
        &client,
        &app.address,
        vm_id,
        json!({"storage_object_id": object_id}),
    )
    .await;
    assert_eq!(res.status(), StatusCode::CREATED);
    let resize = |disk: &str, new_size_bytes: i64| {
        client
            .put(format!("{}/vms/{vm_id}/disks/{disk}/resize", app.address))
            .json(&json!({"new_size_bytes": new_size_bytes}))
            .send()
    };

    let res = resize("nonexistent", 4 * GIB).await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    assert_unprocessable(
        resize("disk0", GIB).await.unwrap(),
        "must be greater than current size",
    )
    .await;
    assert_unprocessable(
        resize("disk0", 2 * GIB + 500 * 1024).await.unwrap(),
        "must be a multiple of 1 MiB",
    )
    .await;

    set_vm_status(&app.pool, vm_id, "PAUSED").await;
    assert_unprocessable(
        resize("disk0", 4 * GIB).await.unwrap(),
        "VM must be running or stopped (Created or Shutdown) to resize a disk",
    )
    .await;
}

/// Start, migrate and commit hold a VM in Pending, Migrating or Committing
/// until their job finishes. Meanwhile the other lifecycle operations are
/// refused before they reach the node, and the status stays the job's.
#[tokio::test]
async fn test_vm_held_by_a_job_refuses_other_operations() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    add_up_host(&client, &app.address, "test-host").await;
    let vm_id = create_vm(&client, &app.address, vm_body("vm-held-by-job")).await;
    let post = |op: &str| {
        client
            .post(format!("{}/vms/{vm_id}/{op}", app.address))
            .send()
    };

    for (status, held) in [
        (VmStatus::Pending, "pending job completion"),
        (VmStatus::Migrating, "being migrated"),
        (VmStatus::Committing, "being committed"),
    ] {
        let db_status = status.to_string().to_uppercase();
        set_vm_status(&app.pool, vm_id, &db_status).await;
        for op in ["start", "stop", "pause", "resume"] {
            assert_unprocessable(post(op).await.unwrap(), held).await;
        }
        assert_eq!(vms::get(&app.pool, vm_id).await.unwrap().status, status);
    }
}

/// A commit moves the VM to Committing only once the request has passed
/// validation, so a rejected commit doesn't strand the VM there: here, a VM
/// whose image import hasn't resolved yet.
#[tokio::test]
async fn test_rejected_commit_leaves_vm_status_alone() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    add_up_host(&client, &app.address, "test-host").await;
    let vm_id = create_vm(&client, &app.address, vm_body("vm-commit-rejected")).await;
    set_vm_image(&app.pool, vm_id).await;

    let res = client
        .post(format!("{}/vms/{vm_id}/commit", app.address))
        .json(&json!({"storage_pool_id": Uuid::new_v4(), "size_bytes": GIB}))
        .send()
        .await
        .unwrap();
    assert_unprocessable(res, "VM's EROFS image isn't on its host").await;

    assert_eq!(
        vms::get(&app.pool, vm_id).await.unwrap().status,
        VmStatus::Created
    );
}

/// A failed image import leaves its VM without the pinned image its host's
/// import records: nothing of the image to boot.
#[tokio::test]
async fn test_start_refuses_a_vm_without_its_image() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    add_up_host(&client, &app.address, "test-host").await;
    let vm_id = create_vm(&client, &app.address, vm_body("vm-import-failed")).await;
    set_vm_image(&app.pool, vm_id).await;
    set_vm_status(&app.pool, vm_id, "UNKNOWN").await;

    let res = client
        .post(format!("{}/vms/{vm_id}/start", app.address))
        .send()
        .await
        .unwrap();
    assert_unprocessable(res, "VM's EROFS image isn't on its host").await;

    assert_eq!(
        vms::get(&app.pool, vm_id).await.unwrap().status,
        VmStatus::Unknown
    );
}

/// What an image boot request refuses: the image's fields
/// (`image_upper_size_bytes`, `image_transport`) without `image_ref`,
/// firmware boot mode, or an upper disk smaller than 16 MiB.
#[tokio::test]
async fn test_create_refuses_what_an_erofs_boot_cannot_do() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    add_up_host(&client, &app.address, "test-host").await;
    let image = json!({"image_ref": "registry.invalid/img:latest"});
    for (extra, expected) in [
        (
            json!({"image_upper_size_bytes": 32 * MIB}),
            "image_upper_size_bytes needs an image_ref",
        ),
        (
            json!({"image_transport": "virtio_blk"}),
            "image_transport needs an image_ref",
        ),
        (
            with(image.clone(), json!({"boot_mode": "firmware"})),
            "it needs boot_mode kernel",
        ),
        (
            with(image, json!({"image_upper_size_bytes": 4 * MIB})),
            "image_upper_size_bytes must be at least",
        ),
    ] {
        let res = client
            .post(format!("{}/vms", app.address))
            .json(&with(vm_body("vm-erofs-refused"), extra))
            .send()
            .await
            .unwrap();
        assert_unprocessable(res, expected).await;
    }
}

/// A VM made from an OCI image boots its EROFS image: its host makes the
/// image and pins it, the VM gets no disk of it, and its node is
/// asked to boot the pinned image from /dev/pmem0, with an initramfs it makes
/// itself (none of ours).
#[tokio::test]
async fn test_erofs_vm_boots_the_image_its_host_pinned() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (host_id, node) = add_forking_node(&app, "erofs-node").await;
    // It needs a host whose node makes EROFS images.
    let erofs = with(
        vm_body("vm-erofs"),
        json!({"image_ref": "registry.invalid/img:latest"}),
    );
    let res = client
        .post(format!("{}/vms", app.address))
        .json(&erofs)
        .send()
        .await
        .unwrap();
    assert_unprocessable(res, "no hosts in UP state").await;

    set_erofs_image_boot(&app, host_id).await;
    let res = client
        .post(format!("{}/vms", app.address))
        .json(&erofs)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    let created: Value = res.json().await.unwrap();
    let vm_id: Uuid = created["vm_id"].as_str().unwrap().parse().unwrap();
    let job = wait_for_job(&client, &app.address, created["job_id"].as_str().unwrap()).await;
    assert_eq!(job["status"], "completed", "{job}");

    let vm = get_json(&client, format!("{}/vms/{vm_id}", app.address)).await;
    assert_eq!(vm["status"], "created");
    assert_eq!(vm["image_resolved_ref"], EROFS_PINNED_REF);
    assert_eq!(count_for_vm(&app.pool, "vm_disks", vm_id).await, 0);

    // The node refuses the VM, once it has the request.
    let res = client
        .post(format!("{}/vms/{vm_id}/start", app.address))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    let started: Value = res.json().await.unwrap();
    wait_for_job(&client, &app.address, started["job_id"].as_str().unwrap()).await;
    let [config]: [_; 1] = node.created().try_into().unwrap();
    assert_eq!(config.image.unwrap().image_ref, EROFS_PINNED_REF);
    assert!(config.pmem.is_empty(), "the node adds the image's device");
    // The kernel's log goes to the virtio console, which attach reads, and
    // not through the emulated serial port, which is off.
    assert_eq!(
        config.serial.map(|serial| serial.mode),
        Some(ConsoleMode::Off as i32)
    );
    assert_eq!(
        config.console.map(|console| console.mode),
        Some(ConsoleMode::Pty as i32)
    );
    let payload = config.payload.unwrap();
    assert_eq!(payload.initramfs, None);
    let cmdline = payload.cmdline.unwrap();
    let params: Vec<&str> = cmdline.split_whitespace().collect();
    for param in [
        "console=hvc0",
        "root=/dev/pmem0",
        "rootfstype=erofs",
        "rootflags=dax=always",
    ] {
        assert!(params.contains(&param), "{param} isn't in {cmdline:?}");
    }
    // qarax-init is the initramfs's /init, and the image is read-only.
    assert!(
        !params.iter().any(|p| *p == "rw" || p.starts_with("init=")),
        "{cmdline:?}"
    );
}

/// The VM its node is asked to run has the VM's CPU and memory tuning, and a
/// VM given none runs as Cloud Hypervisor runs one by default.
#[tokio::test]
async fn test_started_vm_gets_its_cpu_and_memory_tuning() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (host_id, node) = add_forking_node(&app, "tuning-node").await;
    set_erofs_image_boot(&app, host_id).await;
    let image = json!({"image_ref": "registry.invalid/img:latest"});
    let tuning = json!({
        "boot_vcpus": 2,
        "max_vcpus": 4,
        "cpu_topology": {
            "threads_per_core": 2,
            "cores_per_die": 2,
            "dies_per_package": 1,
            "packages": 1
        },
        "kvm_hyperv": true,
        "memory_mergeable": true,
        "memory_hugepages": true,
        "memory_hugepage_size": 2 * MIB,
        "memory_prefault": true,
        "memory_thp": false
    });

    for (name, extra) in [("vm-untuned", json!({})), ("vm-tuned", tuning)] {
        let res = client
            .post(format!("{}/vms", app.address))
            .json(&with(with(vm_body(name), image.clone()), extra))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::ACCEPTED, "{name}");
        let created: Value = res.json().await.unwrap();
        let job = wait_for_job(&client, &app.address, created["job_id"].as_str().unwrap()).await;
        assert_eq!(job["status"], "completed", "{job}");

        // The node refuses the VM, once it has the request.
        let res = client
            .post(format!(
                "{}/vms/{}/start",
                app.address,
                created["vm_id"].as_str().unwrap()
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::ACCEPTED, "{name}");
        let started: Value = res.json().await.unwrap();
        wait_for_job(&client, &app.address, started["job_id"].as_str().unwrap()).await;
    }

    let [untuned, tuned]: [_; 2] = node.created().try_into().unwrap();

    let cpus = untuned.cpus.unwrap();
    assert_eq!(cpus.topology, None);
    assert_eq!(cpus.kvm_hyperv, Some(false));
    let memory = untuned.memory.unwrap();
    assert_eq!(memory.mergeable, Some(false));
    assert_eq!(memory.hugepage_size, None);
    assert_eq!(memory.prefault, Some(false));
    assert_eq!(memory.thp, Some(true));

    let cpus = tuned.cpus.unwrap();
    let topology = cpus.topology.unwrap();
    assert_eq!(
        (
            topology.threads_per_core,
            topology.cores_per_die,
            topology.dies_per_package,
            topology.packages
        ),
        (Some(2), Some(2), Some(1), Some(1))
    );
    assert_eq!(cpus.kvm_hyperv, Some(true));
    let memory = tuned.memory.unwrap();
    assert_eq!(memory.mergeable, Some(true));
    assert_eq!(memory.hugepages, Some(true));
    assert_eq!(memory.hugepage_size, Some(2 * MIB));
    assert_eq!(memory.prefault, Some(true));
    assert_eq!(memory.thp, Some(false));
}

#[tokio::test]
async fn test_create_vm_rejects_tuning_it_could_not_boot_with() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    add_up_host(&client, &app.address, "test-host").await;
    let two_sockets = json!({
        "threads_per_core": 1,
        "cores_per_die": 1,
        "dies_per_package": 1,
        "packages": 2
    });
    for (extra, expected) in [
        (
            // vm_body has one vCPU.
            json!({"cpu_topology": two_sockets}),
            "cpu_topology describes 2 vCPUs, and the VM's max_vcpus is 1",
        ),
        (
            json!({"memory_hugepage_size": 2 * MIB}),
            "memory_hugepage_size needs memory_hugepages",
        ),
        (
            json!({"memory_hugepages": true, "memory_hugepage_size": 3 * MIB}),
            "memory_hugepage_size must be a power of two",
        ),
        (
            json!({"hypervisor": "firecracker", "kvm_hyperv": true}),
            "kvm_hyperv isn't supported for firecracker VMs",
        ),
        (
            // Firecracker has no switch for it: off is what can't be had.
            json!({"hypervisor": "firecracker", "memory_thp": false}),
            "memory_thp isn't supported for firecracker VMs",
        ),
    ] {
        let res = client
            .post(format!("{}/vms", app.address))
            .json(&with(vm_body("vm-tuning-refused"), extra))
            .send()
            .await
            .unwrap();
        assert_unprocessable(res, expected).await;
    }

    // A topology is all four counts.
    let res = client
        .post(format!("{}/vms", app.address))
        .json(&with(
            vm_body("vm-tuning-refused"),
            json!({"cpu_topology": {"packages": 1}}),
        ))
        .send()
        .await
        .unwrap();
    assert!(res.status().is_client_error(), "{}", res.status());
}

#[tokio::test]
async fn test_migrate_rejects_invalid_requests() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let source = add_up_host(&client, &app.address, "source-host").await;
    let target = add_up_host(&client, &app.address, "target-host").await;
    let migrate_with = |vm_id: Uuid, target_host_id: Uuid, options: Value| {
        client
            .post(format!("{}/vms/{vm_id}/migrate", app.address))
            .json(&with(json!({"target_host_id": target_host_id}), options))
            .send()
    };
    let migrate =
        |vm_id: Uuid, target_host_id: Uuid| migrate_with(vm_id, target_host_id, json!({}));

    let res = migrate(Uuid::new_v4(), target).await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    let vm_id = create_vm(&client, &app.address, vm_body("vm-migrate")).await;
    assert_unprocessable(
        migrate(vm_id, target).await.unwrap(),
        "VM must be running or paused to migrate",
    )
    .await;

    set_vm_status(&app.pool, vm_id, "RUNNING").await;
    let vm = get_json(&client, format!("{}/vms/{vm_id}", app.address)).await;
    let current_host: Uuid = vm["host_id"].as_str().unwrap().parse().unwrap();
    assert_unprocessable(
        migrate(vm_id, current_host).await.unwrap(),
        "Source and destination hosts are the same",
    )
    .await;
    let other_host = if current_host == target {
        source
    } else {
        target
    };

    assert_unprocessable(
        migrate_with(
            vm_id,
            other_host,
            json!({"memory_mode": "postcopy", "connections": 2}),
        )
        .await
        .unwrap(),
        "postcopy migration uses a single connection",
    )
    .await;

    for (option, value) in [
        ("connections", 0),
        ("connections", 129),
        ("timeout_secs", 0),
    ] {
        let res = migrate_with(vm_id, other_host, json!({ option: value }))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY, "{option}");
        let body: Value = res.json().await.unwrap();
        assert!(body["errors"][option].is_array(), "{option}: {body}");
    }

    // What the VM left there on an earlier move is yet to be removed.
    stale_vm_copies::add(&app.pool, vm_id, other_host)
        .await
        .unwrap();
    assert_unprocessable(
        migrate(vm_id, other_host).await.unwrap(),
        "still has an old copy of the VM",
    )
    .await;
    sqlx::query("DELETE FROM stale_vm_copies")
        .execute(&app.pool)
        .await
        .unwrap();

    // Whether to migrate over TLS is the nodes' to say, and neither answers.
    assert_unprocessable(
        migrate(vm_id, other_host).await.unwrap(),
        "to plan the migration",
    )
    .await;

    // Postcopy can't move memory a vhost-user backend maps; refused before
    // asking the nodes anything.
    let vhost_vm = create_vm(
        &client,
        &app.address,
        with(
            vm_body("vm-migrate-vhost"),
            json!({"networks": [
                {"id": "net0", "vhost_user": true, "vhost_socket": "/run/vhost-net0.sock"}
            ]}),
        ),
    )
    .await;
    set_vm_status(&app.pool, vhost_vm, "RUNNING").await;
    let vm = get_json(&client, format!("{}/vms/{vhost_vm}", app.address)).await;
    let vhost_vm_host: Uuid = vm["host_id"].as_str().unwrap().parse().unwrap();
    let res = migrate_with(
        vhost_vm,
        if vhost_vm_host == target {
            source
        } else {
            target
        },
        json!({"memory_mode": "postcopy"}),
    )
    .await
    .unwrap();
    assert_unprocessable(
        res,
        "postcopy migration is not supported for VMs with vhost-user disks or NICs",
    )
    .await;

    // EROFS migration requires an EROFS-capable destination and a resolved image ref.
    let erofs_vm = create_vm(&client, &app.address, vm_body("vm-migrate-erofs")).await;
    set_vm_image(&app.pool, erofs_vm).await;
    set_vm_status(&app.pool, erofs_vm, "RUNNING").await;
    let vm = get_json(&client, format!("{}/vms/{erofs_vm}", app.address)).await;
    let erofs_vm_host: Uuid = vm["host_id"].as_str().unwrap().parse().unwrap();
    let erofs_target = if erofs_vm_host == target {
        source
    } else {
        target
    };
    let res = migrate(erofs_vm, erofs_target).await.unwrap();
    assert_unprocessable(res, "does not support EROFS image boot").await;

    set_erofs_image_boot(&app, erofs_target).await;
    let res = migrate(erofs_vm, erofs_target).await.unwrap();
    assert_unprocessable(res, "VM's EROFS image isn't on its host").await;
}

#[tokio::test]
async fn test_preflight_requires_non_empty_image_ref() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();

    let res = client
        .post(format!("{}/vms/preflight", app.address))
        .json(&json!({
            "image_ref": ""
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["message"], "image_ref is required");
}

#[tokio::test]
async fn test_preflight_rejects_selected_host_architecture_mismatch() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let host_id = add_up_host(&client, &app.address, "arch-host").await;
    set_host_architecture(&app.pool, host_id, "x86_64").await;

    let res = client
        .post(format!("{}/vms/preflight", app.address))
        .json(&json!({
            "image_ref": "registry:5000/test/busybox:latest",
            "host_id": host_id,
            "architecture": "aarch64"
        }))
        .send()
        .await
        .unwrap();

    assert_unprocessable(
        res,
        "selected host architecture x86_64 does not match VM architecture aarch64",
    )
    .await;
}

/// A writer acting on an earlier read, like the VM monitor, writes only from
/// the status it read. A status another writer set since then must survive.
#[tokio::test]
async fn test_transition_keeps_newer_status() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    add_up_host(&client, &app.address, "test-host").await;
    let vm_id = create_vm(&client, &app.address, vm_body("test-vm-status-cas")).await;

    // The monitor reads the VM while it is still created...
    let stale = vms::get(&app.pool, vm_id).await.unwrap();
    assert_eq!(stale.status, VmStatus::Created);

    // ...a handler pauses it before the monitor writes...
    set_vm_status(&app.pool, vm_id, "PAUSED").await;

    // ...so the monitor's write from the stale read is skipped.
    assert_eq!(
        vms::transition(&app.pool, vm_id, &[stale.status], VmStatus::Running)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        vms::get(&app.pool, vm_id).await.unwrap().status,
        VmStatus::Paused
    );

    // A write from a current read goes through and reports what it left.
    let current = vms::get(&app.pool, vm_id).await.unwrap();
    assert_eq!(
        vms::transition(&app.pool, vm_id, &[current.status], VmStatus::Running)
            .await
            .unwrap(),
        Some(VmStatus::Paused)
    );
    assert_eq!(
        vms::get(&app.pool, vm_id).await.unwrap().status,
        VmStatus::Running
    );
}

#[tokio::test]
async fn stopping_a_vm_on_an_unreachable_node_fails_and_leaves_it_running() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    // No qarax-node listens on a test host's port.
    let host_id = add_up_host(&client, &app.address, "unreachable-host").await;

    for op in ["stop", "force-stop"] {
        let vm_id = running_vm(&app, host_id, false).await;
        let res = client
            .post(format!("{}/vms/{vm_id}/{op}", app.address))
            .send()
            .await
            .unwrap();
        assert!(res.status().is_server_error(), "{op}: {}", res.status());
        assert_eq!(
            vms::get(&app.pool, vm_id).await.unwrap().status,
            VmStatus::Running,
            "{op}"
        );
    }
}

/// A host an operator confirmed fenced runs none of its VMs, so stopping one
/// asks no node.
#[tokio::test]
async fn stopping_a_vm_on_a_fenced_host_needs_no_node() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    // No qarax-node listens on a test host's port.
    let host_id = add_up_host(&client, &app.address, "fenced-host").await;
    let vms_on_host: Vec<Uuid> = [
        running_vm(&app, host_id, false).await,
        running_vm(&app, host_id, false).await,
    ]
    .into();
    for status in ["down", "fenced"] {
        let res = client
            .patch(format!("{}/hosts/{host_id}", app.address))
            .json(&json!({ "status": status }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{status}");
    }

    for (op, vm_id) in ["stop", "force-stop"].into_iter().zip(vms_on_host) {
        let res = client
            .post(format!("{}/vms/{vm_id}/{op}", app.address))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{op}");
        assert_eq!(
            vms::get(&app.pool, vm_id).await.unwrap().status,
            VmStatus::Shutdown,
            "{op}"
        );
    }
}

/// A failover whose VM doesn't boot where it went puts the VM back on its
/// fenced host as it was, to be tried again, and leaves the node it went to
/// nothing of it: its next start there defines it again, and a fenced host
/// that recovers keeps the copy it runs.
#[tokio::test]
async fn a_failover_whose_vm_does_not_boot_puts_it_back_on_its_fenced_host() {
    let app = spawn_app_with_ha_every_second().await;
    let client = reqwest::Client::new();
    let dead_host = add_up_host(&client, &app.address, "dead").await;
    let vm_id = create_vm(
        &client,
        &app.address,
        with(vm_body("ha-vm"), json!({"ha_enabled": true})),
    )
    .await;
    set_vm_status(&app.pool, vm_id, "RUNNING").await;
    let (_, node) = add_forking_node(&app, "target").await;
    node.define_vms();
    for status in ["down", "fenced"] {
        let res = client
            .patch(format!("{}/hosts/{dead_host}", app.address))
            .json(&json!({"status": status}))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let failover_job: Uuid = loop {
        let job = sqlx::query_scalar(
            "SELECT id FROM jobs WHERE resource_id = $1 AND job_type = 'VM_FAILOVER'",
        )
        .bind(vm_id)
        .fetch_optional(&app.pool)
        .await
        .unwrap();
        if let Some(job) = job {
            break job;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "VM {vm_id} never failed over"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let job = wait_for_job(&client, &app.address, &failover_job.to_string()).await;
    assert_eq!(job["status"], "failed", "{job}");
    assert!(
        job["error"].as_str().unwrap().contains("start_vm failed"),
        "{job}"
    );

    assert_eq!(node.created().len(), 1);
    assert_eq!(node.deleted(), vec![vm_id.to_string()]);
    let vm = get_json(&client, format!("{}/vms/{vm_id}", app.address)).await;
    assert_eq!(vm["host_id"], dead_host.to_string(), "{vm}");
    assert_eq!(vm["status"], "running", "{vm}");
    assert!(
        stale_vm_copies::host_ids(&app.pool, vm_id)
            .await
            .unwrap()
            .is_empty(),
        "the host would lose the VM it has again"
    );
}

/// A down host that nobody confirmed fenced may still run its VMs. Past the
/// grace period, a VM on Cloud Hypervisor with a writable disk on an NFS pool
/// fails over all the same, once the NFS server no longer holds its disk's
/// lock for that host: until then it is left alone. Its other VMs wait for the
/// confirmation: Firecracker locks no disk, a read lock keeps no second VM
/// out, and a VM without a disk has nothing to lock. What the VM left on the
/// down host goes once that answers again.
#[tokio::test]
async fn a_down_hosts_vm_that_its_storage_lease_fences_fails_over_unconfirmed() {
    let app = spawn_app_with_ha_every_second().await;
    let client = reqwest::Client::new();
    let (dead_host, dead_node) = add_forking_node_at(&app, "dead", "127.0.0.2").await;
    dead_node.cut_off();
    let nfs = storage_pools::create(
        &app.pool,
        storage_pools::NewStoragePool {
            name: "nfs".into(),
            pool_type: storage_pools::StoragePoolType::Nfs,
            config: json!({"url": "nfs.test:/export"}),
            capacity_bytes: None,
        },
    )
    .await
    .unwrap();
    let ha_vm_with_disk = async |name: &str, read_only: bool| {
        let vm_id = create_vm(
            &client,
            &app.address,
            with(vm_body(name), json!({"ha_enabled": true})),
        )
        .await;
        let object = storage_objects::create(
            &app.pool,
            storage_objects::NewStorageObject {
                name: format!("{name}-disk"),
                storage_pool_id: Some(nfs),
                object_type: storage_objects::StorageObjectType::Disk,
                size_bytes: GIB,
                config: json!({
                    "path": format!("/var/lib/qarax/pools/nfs/{name}.raw"),
                    "format": "raw",
                }),
                parent_id: None,
            },
        )
        .await
        .unwrap();
        vm_disks::create(
            &app.pool,
            &vm_disks::NewVmDisk {
                vm_id,
                storage_object_id: Some(object),
                logical_name: "disk0".into(),
                device_path: "/dev/vda".into(),
                read_only: Some(read_only),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        set_vm_status(&app.pool, vm_id, "RUNNING").await;
        vm_id
    };
    let leased = ha_vm_with_disk("leased", false).await;
    let firecracker = ha_vm_with_disk("firecracker", false).await;
    sqlx::query("UPDATE vms SET hypervisor = 'FIRECRACKER' WHERE id = $1")
        .bind(firecracker)
        .execute(&app.pool)
        .await
        .unwrap();
    let read_only = ha_vm_with_disk("read-only", true).await;
    let diskless = create_vm(
        &client,
        &app.address,
        with(vm_body("diskless"), json!({"ha_enabled": true})),
    )
    .await;
    set_vm_status(&app.pool, diskless, "RUNNING").await;
    let (target, node) = add_forking_node(&app, "target").await;
    node.define_vms();
    node.boot_vms();
    node.set_disks_locked(true);
    for host_id in [dead_host, target] {
        storage_pools::attach_host(&app.pool, nfs, host_id)
            .await
            .unwrap();
    }
    let res = client
        .patch(format!("{}/hosts/{dead_host}", app.address))
        .json(&json!({"status": "down"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let failover_jobs = async |vm_id: Uuid| -> Vec<Uuid> {
        sqlx::query_scalar(
            "SELECT id FROM jobs WHERE resource_id = $1 AND job_type = 'VM_FAILOVER'",
        )
        .bind(vm_id)
        .fetch_all(&app.pool)
        .await
        .unwrap()
    };
    // Nothing to wait for when nothing happens: give the monitor, which looks
    // every second, two looks at the host past its grace period of a second.
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(
        failover_jobs(leased).await.is_empty(),
        "it failed over while its disk was locked"
    );

    node.set_disks_locked(false);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let vm = vms::get(&app.pool, leased).await.unwrap();
        if vm.host_id == Some(target) && vm.status == VmStatus::Running {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "VM {leased} never failed over: {} on {:?}",
            vm.status,
            vm.host_id
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for (name, vm_id) in [
        ("firecracker", firecracker),
        ("read-only", read_only),
        ("diskless", diskless),
    ] {
        assert!(failover_jobs(vm_id).await.is_empty(), "{name} failed over");
    }

    assert!(dead_node.deleted().is_empty());
    dead_node.reconnect();
    dead_node.wait_until_deleted(leased).await;
}

/// The control plane may restart while a VM it fails over starts. The next one
/// ends the failover as the host the VM went to says: the VM runs there, or it
/// goes back to its old host as it was, to be tried again. Until then, neither
/// would happen: a VM that is `Created` or `Pending` is no failover candidate.
#[tokio::test]
async fn a_failover_that_a_restart_interrupted_is_ended() {
    let app = spawn_app_with_ha_every_second().await;
    let client = reqwest::Client::new();
    let old_host = add_up_host(&client, &app.address, "old").await;
    let (started_host, started) = add_forking_node_at(&app, "started", "127.0.0.1").await;
    started.boot_vms();
    let (failed_host, failed) = add_forking_node_at(&app, "failed", "127.0.0.2").await;
    failed.forget_vms();

    let interrupted = async |target: Uuid, status: &str| {
        let vm_id = running_vm(&app, target, false).await;
        set_vm_status(&app.pool, vm_id, status).await;
        let job = jobs::create(
            &app.pool,
            jobs::NewJob {
                job_type: jobs::JobType::VmFailover,
                description: None,
                resource_id: Some(vm_id),
                resource_type: None,
            },
        )
        .await
        .unwrap();
        let mut tx = app.pool.begin().await.unwrap();
        vm_failovers::begin_tx(
            &mut tx,
            &vm_failovers::VmFailover {
                vm_id,
                source_host_id: old_host,
                previous_status: VmStatus::Paused,
                job_id: job.id,
            },
        )
        .await
        .unwrap();
        stale_vm_copies::add(tx.as_mut(), vm_id, old_host)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        (vm_id, job.id.to_string())
    };
    let (runs, runs_job) = interrupted(started_host, "PENDING").await;
    let (defined, defined_job) = interrupted(failed_host, "PENDING").await;
    let (moved, moved_job) = interrupted(failed_host, "CREATED").await;

    for (vm_id, job_id, job_status, host_id, status, stale_on) in [
        (
            runs,
            runs_job,
            "completed",
            started_host,
            VmStatus::Running,
            vec![old_host],
        ),
        (
            defined,
            defined_job,
            "failed",
            old_host,
            VmStatus::Paused,
            vec![],
        ),
        (
            moved,
            moved_job,
            "failed",
            old_host,
            VmStatus::Paused,
            vec![],
        ),
    ] {
        let job = wait_for_job(&client, &app.address, &job_id).await;
        assert_eq!(job["status"], job_status, "{job}");
        let vm = vms::get(&app.pool, vm_id).await.unwrap();
        assert_eq!((vm.host_id, vm.status), (Some(host_id), status), "{job}");
        assert_eq!(
            stale_vm_copies::host_ids(&app.pool, vm_id).await.unwrap(),
            stale_on,
            "{job}"
        );
    }
}

/// What a VM left on a host goes whatever the host's status, also when an
/// operator had it `up` again first. A node that no longer has it, as after a
/// restart that found the VM's hypervisor dead, isn't asked again.
#[tokio::test]
async fn a_stale_copy_its_node_no_longer_has_is_gone() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (left, node) = add_forking_node(&app, "left").await;
    node.forget_vms();
    let target = add_up_host(&client, &app.address, "target").await;
    let vm_id = running_vm(&app, target, false).await;
    stale_vm_copies::add(&app.pool, vm_id, left).await.unwrap();

    node.wait_until_deleted(vm_id).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !stale_vm_copies::host_ids(&app.pool, vm_id)
        .await
        .unwrap()
        .is_empty()
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "VM {vm_id} still waits for its stale copy to go"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A host that doesn't answer doesn't keep its VM from being deleted. It may
/// still run it, until it is back.
#[tokio::test]
async fn a_vm_deleted_while_its_host_is_cut_off_goes_once_the_host_is_back() {
    let app = spawn_app().await;
    let (host_id, node) = add_forking_node(&app, "cut-off").await;
    let vm_id = running_vm(&app, host_id, false).await;
    node.cut_off();

    let res = reqwest::Client::new()
        .delete(format!("{}/vms/{vm_id}", app.address))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    assert!(node.deleted().is_empty());

    node.reconnect();
    node.wait_until_deleted(vm_id).await;
}

/// A running VM past its idle timeout is suspended on its node. One that
/// isn't running or has no timeout is left as it is.
#[tokio::test]
async fn an_idle_running_vm_is_suspended() {
    let app = spawn_app().await;
    let (host_id, node) = add_forking_node(&app, "idle-node").await;
    let idle = running_vm(&app, host_id, true).await;
    let stopped = running_vm(&app, host_id, true).await;
    let no_timeout = running_vm(&app, host_id, true).await;
    // Stopped before it is past its idle timeout: the reaper, which suspends
    // running VMs past theirs, must not find it running in between.
    set_vm_status(&app.pool, stopped, "SHUTDOWN").await;
    for vm_id in [idle, stopped] {
        sqlx::query(
            "UPDATE vms SET idle_timeout_secs = 1, last_activity_at = NOW() - INTERVAL '1 hour' \
             WHERE id = $1",
        )
        .bind(vm_id)
        .execute(&app.pool)
        .await
        .unwrap();
    }
    sqlx::query("UPDATE vms SET last_activity_at = NOW() - INTERVAL '1 hour' WHERE id = $1")
        .bind(no_timeout)
        .execute(&app.pool)
        .await
        .unwrap();

    let status_of = async |vm_id: Uuid| vms::get(&app.pool, vm_id).await.unwrap().status;
    // The reaper looks every 10 s.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while status_of(idle).await != VmStatus::Suspended {
        assert!(
            std::time::Instant::now() < deadline,
            "the idle VM is still {}",
            status_of(idle).await
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(node.suspended(), [idle.to_string()]);
    assert_eq!(status_of(stopped).await, VmStatus::Shutdown);
    assert_eq!(status_of(no_timeout).await, VmStatus::Running);
}

/// Deleting a VM that is starting tells its node to delete it: the node may
/// have it already. One that was never started isn't on its node.
#[tokio::test]
async fn deleting_a_starting_vm_deletes_it_on_its_node() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (host_id, node) = add_forking_node(&app, "delete-node").await;
    let starting = running_vm(&app, host_id, false).await;
    set_vm_status(&app.pool, starting, "PENDING").await;
    let never_started = running_vm(&app, host_id, false).await;
    set_vm_status(&app.pool, never_started, "CREATED").await;

    for vm_id in [starting, never_started] {
        let res = client
            .delete(format!("{}/vms/{vm_id}", app.address))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NO_CONTENT);
    }
    assert_eq!(node.deleted(), [starting.to_string()]);
}

/// EROFS VMs support persistent ext4 upper disks (`persistent_upper_pool_id`),
/// node-local ephemeral disk uppers (`image_upper_size_bytes`), and explicit
/// transport selection (`image_transport: virtio_blk`).
#[tokio::test]
async fn test_erofs_persistent_upper_ephemeral_upper_and_transport() {
    use qarax::grpc_client::node::{ErofsTransport as ProtoTransport, create_disk_request::Source};

    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (host_id, node) = add_forking_node(&app, "erofs-upper-node").await;
    set_erofs_image_boot(&app, host_id).await;
    let pool_id = create_local_pool(&client, &app.address, &app.pool, host_id, "erofs-upper").await;

    // 1. Persistent upper disk + explicit virtio_blk transport.
    let res = client
        .post(format!("{}/vms", app.address))
        .json(&with(
            vm_body("vm-erofs-persistent"),
            json!({
                "image_ref": "registry.invalid/img:latest",
                "persistent_upper_pool_id": pool_id,
                "image_upper_size_bytes": 32 * MIB,
                "image_transport": "virtio_blk",
            }),
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    let created: Value = res.json().await.unwrap();
    let persistent_vm_id: Uuid = created["vm_id"].as_str().unwrap().parse().unwrap();
    let job = wait_for_job(&client, &app.address, created["job_id"].as_str().unwrap()).await;
    assert_eq!(job["status"], "completed", "{job}");

    // The node was asked to format a 32 MiB ext4 upper disk.
    let disks = node.create_disks();
    assert_eq!(disks.len(), 1);
    assert_eq!(disks[0].size_bytes, 32 * MIB);
    match disks[0].source.as_ref().unwrap() {
        Source::Blank(blank) => {
            assert!(!blank.preallocate);
            assert!(blank.format_ext4);
        }
        other => panic!("expected Blank ext4 source, got {other:?}"),
    }
    assert_eq!(
        count_for_vm(&app.pool, "vm_disks", persistent_vm_id).await,
        1
    );

    // Starting passes upper_disk_id="image_upper", transport=VirtioBlk, and the disk itself.
    let res = client
        .post(format!("{}/vms/{persistent_vm_id}/start", app.address))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    let started: Value = res.json().await.unwrap();
    wait_for_job(&client, &app.address, started["job_id"].as_str().unwrap()).await;

    let created_vms = node.created();
    assert_eq!(created_vms.len(), 1);
    let img = created_vms[0].image.as_ref().unwrap();
    assert_eq!(img.image_ref, EROFS_PINNED_REF);
    assert_eq!(img.transport, ProtoTransport::VirtioBlk as i32);
    assert_eq!(img.upper_disk_id.as_deref(), Some("image_upper"));
    assert_eq!(img.ephemeral_upper_size_bytes, None);
    assert_eq!(created_vms[0].disks.len(), 1);
    assert_eq!(created_vms[0].disks[0].id, "image_upper");

    // 2. Node-local ephemeral disk upper (image_upper_size_bytes without persistent_upper_pool_id).
    let res = client
        .post(format!("{}/vms", app.address))
        .json(&with(
            vm_body("vm-erofs-ephemeral-disk"),
            json!({
                "image_ref": "registry.invalid/img:latest",
                "image_upper_size_bytes": 64 * MIB,
            }),
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    let created: Value = res.json().await.unwrap();
    let ephemeral_vm_id: Uuid = created["vm_id"].as_str().unwrap().parse().unwrap();
    let job = wait_for_job(&client, &app.address, created["job_id"].as_str().unwrap()).await;
    assert_eq!(job["status"], "completed", "{job}");
    assert_eq!(
        count_for_vm(&app.pool, "vm_disks", ephemeral_vm_id).await,
        0
    );

    let res = client
        .post(format!("{}/vms/{ephemeral_vm_id}/start", app.address))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    let started: Value = res.json().await.unwrap();
    wait_for_job(&client, &app.address, started["job_id"].as_str().unwrap()).await;

    let created_vms = node.created();
    assert_eq!(created_vms.len(), 2);
    let img = created_vms[1].image.as_ref().unwrap();
    assert_eq!(img.transport, ProtoTransport::Auto as i32);
    assert_eq!(img.upper_disk_id, None);
    assert_eq!(img.ephemeral_upper_size_bytes, Some(64 * MIB));
}

/// Live migration of EROFS VMs validates destination EROFS support and upper
/// storage shareability, pre-imports the pinned EROFS image on the destination
/// before `receive_migration`, and completes cleanly for tmpfs and NFS uppers.
#[tokio::test]
async fn test_erofs_live_migration_pre_imports_and_validates_upper() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (src_host_id, src_node) = add_forking_node(&app, "erofs-mig-src").await;
    let (dst_host_id, dst_node) =
        crate::support::fake_node::add_forking_node_at(&app, "erofs-mig-dst", "127.0.0.2").await;
    set_erofs_image_boot(&app, src_host_id).await;

    // Create a tmpfs-upper EROFS VM on src_host (only host with erofs_image_boot).
    let res = client
        .post(format!("{}/vms", app.address))
        .json(&with(
            vm_body("vm-erofs-mig-tmpfs"),
            json!({
                "image_ref": "registry.invalid/img:latest",
            }),
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    let created: Value = res.json().await.unwrap();
    let tmpfs_vm_id: Uuid = created["vm_id"].as_str().unwrap().parse().unwrap();
    let job = wait_for_job(&client, &app.address, created["job_id"].as_str().unwrap()).await;
    assert_eq!(job["status"], "completed", "{job}");
    set_vm_status(&app.pool, tmpfs_vm_id, "RUNNING").await;

    // 1. Destination without erofs_image_boot is rejected (422).
    let res = client
        .post(format!("{}/vms/{tmpfs_vm_id}/migrate", app.address))
        .json(&json!({"target_host_id": dst_host_id}))
        .send()
        .await
        .unwrap();
    assert_unprocessable(res, "does not support EROFS image boot").await;

    // Enable EROFS on destination host.
    set_erofs_image_boot(&app, dst_host_id).await;

    // 2. Host-local ephemeral disk upper is rejected (422).
    let eph_vm_id = create_vm(&client, &app.address, vm_body("vm-erofs-mig-eph")).await;
    sqlx::query(
        "UPDATE vms SET host_id = $1, status = 'RUNNING', image_ref = 'registry.invalid/img:latest', \
         image_resolved_ref = $2, config = $3 WHERE id = $4",
    )
    .bind(src_host_id)
    .bind(EROFS_PINNED_REF)
    .bind(json!({"image_upper_size_bytes": 32 * MIB}))
    .bind(eph_vm_id)
    .execute(&app.pool)
    .await
    .unwrap();
    let res = client
        .post(format!("{}/vms/{eph_vm_id}/migrate", app.address))
        .json(&json!({"target_host_id": dst_host_id}))
        .send()
        .await
        .unwrap();
    assert_unprocessable(res, "host-local ephemeral upper disk").await;

    // 3. Mismatched EROFS image bytes between source and destination aborts
    // migration BEFORE receive_migration is called.
    dst_node.set_erofs_image_sha256(&format!("sha256:{}", "bb".repeat(32)));
    let res = client
        .post(format!("{}/vms/{tmpfs_vm_id}/migrate", app.address))
        .json(&json!({"target_host_id": dst_host_id}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    let bad_mig: Value = res.json().await.unwrap();
    let bad_job = wait_for_job(&client, &app.address, bad_mig["job_id"].as_str().unwrap()).await;
    assert_eq!(bad_job["status"], "failed", "{bad_job}");
    assert!(
        bad_job["error"]
            .as_str()
            .unwrap_or_default()
            .contains("different EROFS image"),
        "{bad_job}"
    );
    assert!(dst_node.received_migrations().is_empty());
    let vm_after_fail = get_json(&client, format!("{}/vms/{tmpfs_vm_id}", app.address)).await;
    assert_eq!(vm_after_fail["status"], "running");
    assert_eq!(vm_after_fail["host_id"], src_host_id.to_string());

    // Restore matching EROFS image SHA-256 on destination.
    dst_node.set_erofs_image_sha256(&format!("sha256:{}", "aa".repeat(32)));

    // 4. tmpfs-upper EROFS VM migrates cleanly and pre-imports EROFS on destination.
    let res = client
        .post(format!("{}/vms/{tmpfs_vm_id}/migrate", app.address))
        .json(&json!({"target_host_id": dst_host_id}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    let mig: Value = res.json().await.unwrap();
    let job = wait_for_job(&client, &app.address, mig["job_id"].as_str().unwrap()).await;
    assert_eq!(job["status"], "completed", "{job}");

    let vm = get_json(&client, format!("{}/vms/{tmpfs_vm_id}", app.address)).await;
    assert_eq!(vm["status"], "running");
    assert_eq!(vm["host_id"], dst_host_id.to_string());

    let dst_imports = dst_node.erofs_imports();
    assert_eq!(dst_imports.len(), 2);
    assert_eq!(dst_imports[1].image_ref, EROFS_PINNED_REF);
    assert_eq!(dst_node.received_migrations().len(), 1);
    assert_eq!(src_node.sent_migrations().len(), 1);
    assert_eq!(src_node.deleted(), [tmpfs_vm_id.to_string()]);
}

/// An image preflight goes to a host whose node makes EROFS images, and a
/// commit flattens the pinned EROFS image + optional persistent upper disk
/// into a standalone raw disk, clearing `image_ref`.
#[tokio::test]
async fn test_erofs_preflight_and_commit() {
    use qarax::grpc_client::node::create_disk_request::Source;

    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (host_id, node) = add_forking_node(&app, "erofs-pf-commit").await;
    set_erofs_image_boot(&app, host_id).await;
    let pool_id =
        create_local_pool(&client, &app.address, &app.pool, host_id, "erofs-commit").await;

    // 1. Preflight.
    let res = client
        .post(format!("{}/vms/preflight", app.address))
        .json(&json!({"image_ref": "registry.invalid/img:latest"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let pf: Value = res.json().await.unwrap();
    assert_eq!(pf["bootable"], true);
    assert_eq!(pf["resolved_image_ref"], EROFS_PINNED_REF);
    assert_eq!(node.preflights().len(), 1);

    // 2. Create EROFS VM with persistent upper disk and commit it.
    let res = client
        .post(format!("{}/vms", app.address))
        .json(&with(
            vm_body("vm-erofs-commit"),
            json!({
                "image_ref": "registry.invalid/img:latest",
                "persistent_upper_pool_id": pool_id,
                "image_upper_size_bytes": 32 * MIB,
            }),
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    let created: Value = res.json().await.unwrap();
    let vm_id: Uuid = created["vm_id"].as_str().unwrap().parse().unwrap();
    let job = wait_for_job(&client, &app.address, created["job_id"].as_str().unwrap()).await;
    assert_eq!(job["status"], "completed", "{job}");

    let res = client
        .post(format!("{}/vms/{vm_id}/commit", app.address))
        .json(&json!({"storage_pool_id": pool_id, "size_bytes": GIB}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    let committed: Value = res.json().await.unwrap();
    let job = wait_for_job(&client, &app.address, committed["job_id"].as_str().unwrap()).await;
    assert_eq!(job["status"], "completed", "{job}");

    // Verify the node received CreateDisk with Source::Erofs including upper_disk_path.
    let disk_reqs = node.create_disks();
    assert_eq!(disk_reqs.len(), 2); // 1 for ext4 upper, 1 for commit
    match disk_reqs[1].source.as_ref().unwrap() {
        Source::Erofs(src) => {
            assert_eq!(src.image_ref, EROFS_PINNED_REF);
            assert!(src.upper_disk_path.is_some());
        }
        other => panic!("expected Source::Erofs, got {other:?}"),
    }

    // Verify VM image fields were cleared and vm_disks now has a "rootfs" disk.
    let vm_after = get_json(&client, format!("{}/vms/{vm_id}", app.address)).await;
    assert_eq!(vm_after["status"], "created");
    assert!(vm_after["image_ref"].is_null());
    assert!(vm_after["image_resolved_ref"].is_null());
    let disks_after = get_json(&client, format!("{}/vms/{vm_id}/disks", app.address)).await;
    let items = disks_after.as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["logical_name"], "rootfs");

    // The upper disk's files went with the commit: nothing of it is left for
    // the cleanup worker, which would keep its pool from being deleted.
    let pending: i64 = sqlx::query_scalar("SELECT count(*) FROM storage_cleanup")
        .fetch_one(&app.pool)
        .await
        .unwrap();
    assert_eq!(pending, 0);
}
