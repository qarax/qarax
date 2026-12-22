use crate::support::spawn_app;
use qarax::model::{
    hosts::{self, HostStatus, NewHost},
    storage_objects,
    storage_pools::{self, NewStoragePool, StoragePoolType},
};
use reqwest::StatusCode;
use serde_json::json;
use sqlx::PgPool;
use std::assert_matches;
use uuid::Uuid;

async fn create_test_pool(pool: &PgPool, pool_type: StoragePoolType) -> Uuid {
    let config = match &pool_type {
        StoragePoolType::Local => json!({ "path": format!("/tmp/{}", Uuid::new_v4()) }),
        StoragePoolType::Nfs => json!({
            "server": "127.0.0.1",
            "export_path": format!("/exports/{}", Uuid::new_v4()),
        }),
        StoragePoolType::Block => json!({
            "transport": "iscsi",
            "portal": "127.0.0.1:3260",
            "iqn": "iqn.2024-01.qarax:test",
        }),
    };

    storage_pools::create(
        pool,
        NewStoragePool {
            name: format!("test-pool-{}", Uuid::new_v4()),
            pool_type,
            config,
            capacity_bytes: None,
        },
    )
    .await
    .unwrap()
}

async fn create_test_host(pool: &PgPool, status: HostStatus) -> Uuid {
    let host_id = hosts::add(
        pool,
        &NewHost {
            name: format!("test-host-{}", Uuid::new_v4()),
            address: "127.0.0.1".to_string(),
            port: 1,
            host_user: "root".to_string(),
            credential_ref: None,
            reservation_class: None,
            placement_labels: std::collections::BTreeMap::new(),
        },
    )
    .await
    .unwrap();

    hosts::transition(pool, host_id, &[HostStatus::Down], status)
        .await
        .unwrap();

    host_id
}

async fn attach_host_to_pool(pool: &PgPool, pool_id: Uuid, host_id: Uuid) {
    storage_pools::attach_host(pool, pool_id, host_id)
        .await
        .unwrap();
}

/// Resizes through the transaction-scoped writer the resize handler uses.
async fn set_size_bytes(pool: &PgPool, id: Uuid, size_bytes: i64) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    storage_objects::update_size_bytes_tx(&mut tx, id, size_bytes).await?;
    tx.commit().await
}

#[tokio::test]
async fn pool_capacity_tracks_concurrent_creates_resizes_and_deletes() {
    use qarax::model::storage_objects::{self, NewStorageObject, StorageObjectType};

    let app = spawn_app().await;
    let pool_id = storage_pools::create(
        &app.pool,
        NewStoragePool {
            name: "limited-pool".into(),
            pool_type: StoragePoolType::Local,
            config: json!({"path": "/tmp/capacity-test"}),
            capacity_bytes: Some(10),
        },
    )
    .await
    .unwrap();
    let object = |name: &str| NewStorageObject {
        name: name.into(),
        storage_pool_id: Some(pool_id),
        object_type: StorageObjectType::Disk,
        size_bytes: 6,
        config: json!({}),
        parent_id: None,
    };
    let (a, b) = tokio::join!(
        storage_objects::create(&app.pool, object("a")),
        storage_objects::create(&app.pool, object("b")),
    );
    let (id, error) = match (a, b) {
        (Ok(id), Err(error)) | (Err(error), Ok(id)) => (id, error),
        other => panic!("exactly one reservation must succeed: {other:?}"),
    };
    assert_matches!(
        qarax::errors::Error::from(error),
        qarax::errors::Error::UnprocessableEntity(_)
    );
    assert_eq!(
        storage_pools::get(&app.pool, pool_id)
            .await
            .unwrap()
            .allocated_bytes,
        Some(6)
    );
    assert!(set_size_bytes(&app.pool, id, 11).await.is_err());
    assert_eq!(
        storage_objects::get(&app.pool, id)
            .await
            .unwrap()
            .size_bytes,
        6
    );
    set_size_bytes(&app.pool, id, 8).await.unwrap();
    assert!(set_size_bytes(&app.pool, id, -1).await.is_err());
    assert_eq!(
        storage_pools::get(&app.pool, pool_id)
            .await
            .unwrap()
            .allocated_bytes,
        Some(8)
    );
    storage_objects::delete(&app.pool, id).await.unwrap();
    assert_eq!(
        storage_pools::get(&app.pool, pool_id)
            .await
            .unwrap()
            .allocated_bytes,
        Some(0)
    );

    let response = reqwest::Client::new().post(format!("{}/storage-objects", app.address))
        .json(&json!({"name": "too-large", "storage_pool_id": pool_id, "object_type": "disk", "size_bytes": 11}))
        .send().await.unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(response.text().await.unwrap().contains("capacity"));
}

/// A registered disk's image format is `raw` or `qcow2`, and is kept next to
/// the path the pool gives it.
#[tokio::test]
async fn storage_object_format_is_validated_and_kept() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let pool_id = create_test_pool(&app.pool, StoragePoolType::Local).await;
    let register = |name: &str, format: &str| {
        client
            .post(format!("{}/storage-objects", app.address))
            .json(&json!({
                "name": name, "storage_pool_id": pool_id, "object_type": "disk",
                "size_bytes": 1024, "config": {"format": format},
            }))
            .send()
    };

    let response = register("vmdk-disk", "vmdk").await.unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        response
            .text()
            .await
            .unwrap()
            .contains(r#"config.format must be \"raw\" or \"qcow2\""#)
    );

    let response = register("qcow2-disk", "qcow2").await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let id: Uuid = response.text().await.unwrap().parse().unwrap();
    let config = storage_objects::get(&app.pool, id).await.unwrap().config;
    assert_eq!(config["format"], "qcow2");
    assert!(config["path"].is_string(), "{config}");
}

#[tokio::test]
async fn disk_resize_reserves_capacity_before_rpc_and_rolls_back_on_failure() {
    use qarax::model::storage_objects::{self, NewStorageObject, StorageObjectType};
    const MIB: i64 = 1024 * 1024;
    let app = spawn_app().await;
    let pool_id = storage_pools::create(
        &app.pool,
        NewStoragePool {
            name: "resize-pool".into(),
            pool_type: StoragePoolType::Local,
            config: json!({"path": "/tmp/resize-capacity-test"}),
            capacity_bytes: Some(2 * MIB),
        },
    )
    .await
    .unwrap();
    let host_id = create_test_host(&app.pool, HostStatus::Up).await;
    attach_host_to_pool(&app.pool, pool_id, host_id).await;
    let object_id = storage_objects::create(
        &app.pool,
        NewStorageObject {
            name: "disk".into(),
            storage_pool_id: Some(pool_id),
            object_type: StorageObjectType::Disk,
            size_bytes: MIB,
            // Recorded, so resizing doesn't ask the unreachable node for it.
            config: json!({"format": "raw"}),
            parent_id: None,
        },
    )
    .await
    .unwrap();
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{}/vms", app.address))
        .json(&json!({
            "name": "resize-vm", "hypervisor": "cloud_hv", "boot_vcpus": 1, "max_vcpus": 1,
            "memory_size": 268435456, "root_disk_object_id": object_id,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let vm_id: String = response.json().await.unwrap();
    let url = format!("{}/vms/{vm_id}/disks/rootfs/resize", app.address);
    let response = client
        .put(&url)
        .json(&json!({"new_size_bytes": 3 * MIB}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(response.text().await.unwrap().contains("capacity"));

    // The host's gRPC port is deliberately unreachable: no filesystem changed.
    let response = client
        .put(url)
        .json(&json!({"new_size_bytes": 2 * MIB}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        storage_objects::get(&app.pool, object_id)
            .await
            .unwrap()
            .size_bytes,
        MIB
    );
    assert_eq!(
        storage_pools::get(&app.pool, pool_id)
            .await
            .unwrap()
            .allocated_bytes,
        Some(MIB)
    );
}

#[tokio::test]
async fn create_disk_accepts_source_backed_requests_without_size_bytes() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let pool_id = create_test_pool(&app.pool, StoragePoolType::Local).await;
    let host_id = create_test_host(&app.pool, HostStatus::Up).await;
    attach_host_to_pool(&app.pool, pool_id, host_id).await;

    let response = client
        .post(format!("{}/storage-pools/{pool_id}/disks", app.address))
        .json(&json!({
            "name": "downloaded-disk",
            "source_url": "http://127.0.0.1:1/disk.img",
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let body: serde_json::Value = response.json().await.unwrap();
    Uuid::parse_str(body["storage_object_id"].as_str().unwrap()).unwrap();
    Uuid::parse_str(body["job_id"].as_str().unwrap()).unwrap();
}

#[tokio::test]
async fn create_disk_requires_positive_size_for_blank_disks() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let pool_id = create_test_pool(&app.pool, StoragePoolType::Local).await;

    let missing_size = client
        .post(format!("{}/storage-pools/{pool_id}/disks", app.address))
        .json(&json!({
            "name": "blank-disk",
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(missing_size.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let missing_body: serde_json::Value = missing_size.json().await.unwrap();
    assert_eq!(
        missing_body["message"],
        "size_bytes is required when source_url is not provided"
    );

    let zero_size = client
        .post(format!("{}/storage-pools/{pool_id}/disks", app.address))
        .json(&json!({
            "name": "blank-disk",
            "size_bytes": 0,
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(zero_size.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let zero_body: serde_json::Value = zero_size.json().await.unwrap();
    assert_eq!(zero_body["message"], "size_bytes must be greater than 0");
}

#[tokio::test]
async fn create_disk_requires_an_up_host_attached_to_the_pool() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let pool_id = create_test_pool(&app.pool, StoragePoolType::Local).await;
    let down_host_id = create_test_host(&app.pool, HostStatus::Down).await;
    attach_host_to_pool(&app.pool, pool_id, down_host_id).await;

    let response = client
        .post(format!("{}/storage-pools/{pool_id}/disks", app.address))
        .json(&json!({
            "name": "blank-disk",
            "size_bytes": 1024,
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["message"], "No UP host attached to this storage pool");
}

#[tokio::test]
async fn test_list_pool_hosts() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let res = client
        .post(format!("{}/storage-pools", app.address))
        .json(&serde_json::json!({
            "name": "listed-pool",
            "pool_type": "local",
            "config": {"path": "/tmp/listed-pool"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::CREATED);
    let pool_id: uuid::Uuid = res.text().await.unwrap().parse().unwrap();
    for name in ["pool-host-b", "pool-host-a"] {
        let host_id = crate::support::add_host(&client, &app.address, name).await;
        qarax::model::storage_pools::attach_host(&app.pool, pool_id, host_id)
            .await
            .unwrap();
    }
    crate::support::add_host(&client, &app.address, "pool-host-unattached").await;

    let res = client
        .get(format!("{}/storage-pools/{pool_id}/hosts", app.address))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::OK);
    let hosts: Vec<serde_json::Value> = res.json().await.unwrap();
    let names: Vec<&str> = hosts
        .iter()
        .map(|h| h["host_name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["pool-host-a", "pool-host-b"]);

    let res = client
        .get(format!(
            "{}/storage-pools/{}/hosts",
            app.address,
            uuid::Uuid::new_v4()
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), reqwest::StatusCode::NOT_FOUND);
}

/// A BLOCK pool's config is stored as nodes read it, whatever the caller left
/// out, and one that names no target of its transport is refused.
#[tokio::test]
async fn test_block_pool_stores_its_target() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let create = |name: &str, config: serde_json::Value| {
        client
            .post(format!("{}/storage-pools", app.address))
            .json(&json!({"name": name, "pool_type": "block", "config": config}))
            .send()
    };
    let (iqn, nqn) = ("iqn.2024-01.io.qarax:test", "nqn.2024-01.io.qarax:test");
    for (transport, name, target, port) in
        [("iscsi", "iqn", iqn, 3260), ("nvme_tcp", "nqn", nqn, 4420)]
    {
        let config = json!({"transport": transport, "portal": "10.0.0.5", name: target});
        let res = create(transport, config).await.unwrap();
        assert_eq!(res.status(), StatusCode::CREATED, "{transport}");
        let pool_id: Uuid = res.text().await.unwrap().parse().unwrap();
        let pool = storage_pools::get(&app.pool, pool_id).await.unwrap();
        assert_eq!(
            pool.config,
            json!({"transport": transport, "portal": format!("10.0.0.5:{port}"), name: target})
        );
    }
    for config in [
        json!({"portal": "10.0.0.5", "iqn": iqn}),
        json!({"transport": "iscsi", "portal": "10.0.0.5", "nqn": nqn}),
        json!({"transport": "nvme_tcp", "portal": "target", "nqn": nqn}),
    ] {
        let res = create("refused", config.clone()).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY, "{config}");
    }
}

/// A subsystem has no namespace 0, where an iSCSI target can have a LUN 0.
#[tokio::test]
async fn test_nvme_namespace_zero_cant_be_registered() {
    let app = spawn_app().await;
    let pool_id = storage_pools::create(
        &app.pool,
        NewStoragePool {
            name: "nvme".into(),
            pool_type: StoragePoolType::Block,
            config: json!({"transport": "nvme_tcp", "portal": "10.0.0.5:4420", "nqn": "nqn.x"}),
            capacity_bytes: None,
        },
    )
    .await
    .unwrap();
    for (nsid, status) in [
        (0, StatusCode::UNPROCESSABLE_ENTITY),
        (1, StatusCode::CREATED),
    ] {
        let res = reqwest::Client::new()
            .post(format!("{}/storage-pools/{pool_id}/luns", app.address))
            .json(&json!({"name": format!("ns{nsid}"), "lun": nsid, "size_bytes": 1 << 30}))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), status, "namespace {nsid}");
    }
}
