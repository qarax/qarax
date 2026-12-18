use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Postgres, Transaction, types::Json};
use uuid::Uuid;

use crate::model::network_interfaces::RateLimiterConfig;
pub use qarax_api::vm_disks::VmDisk;

type PgTransaction<'a> = Transaction<'a, Postgres>;

pub struct VmDiskRow {
    pub id: Uuid,
    pub vm_id: Uuid,
    pub storage_object_id: Option<Uuid>,
    pub logical_name: String,
    pub device_path: String,
    pub boot_order: Option<i32>,
    pub read_only: bool,
    pub direct: bool,
    pub vhost_user: bool,
    pub vhost_socket: Option<String>,
    pub num_queues: i32,
    pub queue_size: i32,
    pub rate_limiter: Option<Json<RateLimiterConfig>>,
    pub rate_limit_group: Option<String>,
    pub pci_segment: i32,
    pub serial_number: Option<String>,
    pub config: Json<serde_json::Value>,
}

impl From<VmDiskRow> for VmDisk {
    fn from(row: VmDiskRow) -> Self {
        VmDisk {
            id: row.id,
            vm_id: row.vm_id,
            storage_object_id: row.storage_object_id,
            logical_name: row.logical_name,
            device_path: row.device_path,
            boot_order: row.boot_order,
            read_only: row.read_only,
            direct: row.direct,
            vhost_user: row.vhost_user,
            vhost_socket: row.vhost_socket,
            num_queues: row.num_queues,
            queue_size: row.queue_size,
            rate_limiter: row.rate_limiter.map(|r| r.0),
            rate_limit_group: row.rate_limit_group,
            pci_segment: row.pci_segment,
            serial_number: row.serial_number,
            config: row.config.0,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct NewVmDisk {
    pub vm_id: Uuid,
    pub storage_object_id: Option<Uuid>,
    pub logical_name: String,
    pub device_path: String,
    pub boot_order: Option<i32>,
    pub read_only: Option<bool>,
    pub direct: Option<bool>,
    pub vhost_user: Option<bool>,
    pub vhost_socket: Option<String>,
    pub num_queues: Option<i32>,
    pub queue_size: Option<i32>,
    pub rate_limiter: Option<RateLimiterConfig>,
    pub rate_limit_group: Option<String>,
    pub pci_segment: Option<i32>,
    pub serial_number: Option<String>,

    #[serde(default)]
    pub config: serde_json::Value,
}

pub async fn list(pool: &PgPool) -> Result<Vec<VmDisk>, sqlx::Error> {
    let vm_disks: Vec<VmDiskRow> = sqlx::query_as!(
        VmDiskRow,
        r#"
SELECT id,
        vm_id,
        storage_object_id as "storage_object_id?",
        logical_name,
        device_path,
        boot_order as "boot_order?",
        read_only as "read_only!",
        direct as "direct!",
        vhost_user as "vhost_user!",
        vhost_socket as "vhost_socket?",
        num_queues as "num_queues!",
        queue_size as "queue_size!",
        rate_limiter as "rate_limiter: _",
        rate_limit_group as "rate_limit_group?",
        pci_segment as "pci_segment!",
        serial_number as "serial_number?",
        config as "config: _"
FROM vm_disks
        "#
    )
    .fetch_all(pool)
    .await?;

    let vm_disks: Vec<VmDisk> = vm_disks
        .into_iter()
        .map(|vd: VmDiskRow| vd.into())
        .collect();
    Ok(vm_disks)
}

pub async fn get(pool: &PgPool, id: Uuid) -> Result<VmDisk, sqlx::Error> {
    let vm_disk: VmDiskRow = sqlx::query_as!(
        VmDiskRow,
        r#"
SELECT id,
        vm_id,
        storage_object_id as "storage_object_id?",
        logical_name,
        device_path,
        boot_order as "boot_order?",
        read_only as "read_only!",
        direct as "direct!",
        vhost_user as "vhost_user!",
        vhost_socket as "vhost_socket?",
        num_queues as "num_queues!",
        queue_size as "queue_size!",
        rate_limiter as "rate_limiter: _",
        rate_limit_group as "rate_limit_group?",
        pci_segment as "pci_segment!",
        serial_number as "serial_number?",
        config as "config: _"
FROM vm_disks
WHERE id = $1
        "#,
        id
    )
    .fetch_one(pool)
    .await?;

    Ok(vm_disk.into())
}

pub async fn list_by_vm<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    vm_id: Uuid,
) -> Result<Vec<VmDisk>, sqlx::Error> {
    let vm_disks: Vec<VmDiskRow> = sqlx::query_as!(
        VmDiskRow,
        r#"
SELECT id,
        vm_id,
        storage_object_id as "storage_object_id?",
        logical_name,
        device_path,
        boot_order as "boot_order?",
        read_only as "read_only!",
        direct as "direct!",
        vhost_user as "vhost_user!",
        vhost_socket as "vhost_socket?",
        num_queues as "num_queues!",
        queue_size as "queue_size!",
        rate_limiter as "rate_limiter: _",
        rate_limit_group as "rate_limit_group?",
        pci_segment as "pci_segment!",
        serial_number as "serial_number?",
        config as "config: _"
FROM vm_disks
WHERE vm_id = $1
ORDER BY boot_order NULLS LAST, device_path
        "#,
        vm_id
    )
    .fetch_all(executor)
    .await?;

    let vm_disks: Vec<VmDisk> = vm_disks
        .into_iter()
        .map(|vd: VmDiskRow| vd.into())
        .collect();
    Ok(vm_disks)
}

pub async fn list_by_storage_object(
    pool: &PgPool,
    storage_object_id: Uuid,
) -> Result<Vec<VmDisk>, sqlx::Error> {
    let vm_disks: Vec<VmDiskRow> = sqlx::query_as!(
        VmDiskRow,
        r#"
SELECT id,
        vm_id,
        storage_object_id,
        logical_name,
        device_path,
        boot_order,
        read_only AS "read_only!",
        direct AS "direct!",
        vhost_user AS "vhost_user!",
        vhost_socket,
        num_queues AS "num_queues!",
        queue_size AS "queue_size!",
        rate_limiter AS "rate_limiter: _",
        rate_limit_group,
        pci_segment AS "pci_segment!",
        serial_number,
        config AS "config: _"
FROM vm_disks
WHERE storage_object_id = $1
ORDER BY vm_id, boot_order NULLS LAST, device_path
        "#,
        storage_object_id
    )
    .fetch_all(pool)
    .await?;

    Ok(vm_disks.into_iter().map(Into::into).collect())
}

pub async fn list_by_storage_object_tx(
    tx: &mut PgTransaction<'_>,
    storage_object_id: Uuid,
) -> Result<Vec<VmDisk>, sqlx::Error> {
    let vm_disks: Vec<VmDiskRow> = sqlx::query_as!(
        VmDiskRow,
        r#"
SELECT id,
       vm_id,
       storage_object_id,
       logical_name,
       device_path,
       boot_order,
       read_only AS "read_only!",
       direct AS "direct!",
       vhost_user AS "vhost_user!",
       vhost_socket,
       num_queues AS "num_queues!",
       queue_size AS "queue_size!",
       rate_limiter AS "rate_limiter: _",
       rate_limit_group,
       pci_segment AS "pci_segment!",
       serial_number,
       config AS "config: _"
FROM vm_disks
WHERE storage_object_id = $1
ORDER BY vm_id, boot_order NULLS LAST, device_path
        "#,
        storage_object_id
    )
    .fetch_all(tx.as_mut())
    .await?;

    Ok(vm_disks.into_iter().map(Into::into).collect())
}

pub async fn create(pool: &PgPool, disk: &NewVmDisk) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::new_v4();

    create_with_id(pool, id, disk).await?;

    Ok(id)
}

/// Give `fork_vm_id` a copy of disk `source_disk_id` of the VM it was forked
/// from, on `storage_object_id`, the fork's own copy of the disk's object.
pub async fn copy_for_fork_tx(
    tx: &mut PgTransaction<'_>,
    source_disk_id: Uuid,
    fork_vm_id: Uuid,
    storage_object_id: Uuid,
) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::new_v4();
    let inserted = sqlx::query!(
        r#"
INSERT INTO vm_disks (
    id, vm_id, storage_object_id, logical_name, device_path, boot_order,
    read_only, direct, vhost_user, vhost_socket,
    num_queues, queue_size, rate_limiter, rate_limit_group,
    pci_segment, serial_number, config
)
SELECT
    $1, $2, $3, logical_name, device_path, boot_order,
    read_only, direct, vhost_user, vhost_socket,
    num_queues, queue_size, rate_limiter, rate_limit_group,
    pci_segment, serial_number, config
FROM vm_disks
WHERE id = $4
        "#,
        id,
        fork_vm_id,
        storage_object_id,
        source_disk_id
    )
    .execute(tx.as_mut())
    .await?
    .rows_affected();
    if inserted == 0 {
        return Err(sqlx::Error::RowNotFound);
    }
    Ok(id)
}

pub async fn create_tx(tx: &mut PgTransaction<'_>, disk: &NewVmDisk) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::new_v4();

    create_tx_with_id(tx, id, disk).await?;

    Ok(id)
}

async fn create_with_id(pool: &PgPool, id: Uuid, disk: &NewVmDisk) -> Result<(), sqlx::Error> {
    insert_disk_query(id, disk).execute(pool).await?;

    Ok(())
}

async fn create_tx_with_id(
    tx: &mut PgTransaction<'_>,
    id: Uuid,
    disk: &NewVmDisk,
) -> Result<(), sqlx::Error> {
    insert_disk_query(id, disk).execute(tx.as_mut()).await?;

    Ok(())
}

fn insert_disk_query<'a>(
    id: Uuid,
    disk: &'a NewVmDisk,
) -> sqlx::query::Query<'a, sqlx::Postgres, sqlx::postgres::PgArguments> {
    sqlx::query!(
        r#"
INSERT INTO vm_disks (
    id, vm_id, storage_object_id, logical_name, device_path, boot_order,
    read_only, direct, vhost_user, vhost_socket,
    num_queues, queue_size, rate_limiter, rate_limit_group,
    pci_segment, serial_number, config
)
VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)
        "#,
        id,
        disk.vm_id,
        disk.storage_object_id,
        &disk.logical_name,
        &disk.device_path,
        disk.boot_order,
        disk.read_only.unwrap_or(false),
        disk.direct.unwrap_or(false),
        disk.vhost_user.unwrap_or(false),
        disk.vhost_socket.as_deref(),
        disk.num_queues.unwrap_or(1),
        disk.queue_size.unwrap_or(128),
        disk.rate_limiter.as_ref().map(Json) as Option<Json<&RateLimiterConfig>>,
        disk.rate_limit_group.as_deref(),
        disk.pci_segment.unwrap_or(0),
        disk.serial_number.as_deref(),
        &disk.config
    )
}

pub async fn delete(pool: &PgPool, disk_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query!("DELETE FROM vm_disks WHERE id = $1", disk_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn get_by_logical_name(
    pool: &PgPool,
    vm_id: Uuid,
    logical_name: &str,
) -> Result<Option<VmDisk>, sqlx::Error> {
    let row: Option<VmDiskRow> = sqlx::query_as!(
        VmDiskRow,
        r#"
SELECT id,
        vm_id,
        storage_object_id as "storage_object_id?",
        logical_name,
        device_path,
        boot_order as "boot_order?",
        read_only as "read_only!",
        direct as "direct!",
        vhost_user as "vhost_user!",
        vhost_socket as "vhost_socket?",
        num_queues as "num_queues!",
        queue_size as "queue_size!",
        rate_limiter as "rate_limiter: _",
        rate_limit_group as "rate_limit_group?",
        pci_segment as "pci_segment!",
        serial_number as "serial_number?",
        config as "config: _"
FROM vm_disks
WHERE vm_id = $1 AND logical_name = $2
        "#,
        vm_id,
        logical_name
    )
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| r.into()))
}

#[cfg(test)]
mod db_tests {
    use serde_json::json;

    use super::*;
    use crate::model::{
        storage_objects::{self, NewStorageObject, StorageObjectType},
        storage_pools::{self, NewStoragePool, StoragePoolType},
        vms,
    };
    use crate::test_support::{TestDatabase, resolved_vm};

    #[tokio::test]
    async fn a_fork_gets_its_sources_disks() {
        let db = TestDatabase::new().await;
        let pool_id = storage_pools::create(
            &db.pool,
            NewStoragePool {
                name: "local".into(),
                pool_type: StoragePoolType::Local,
                config: json!({"path": "/var/lib/qarax/storage"}),
                capacity_bytes: None,
            },
        )
        .await
        .unwrap();
        let image = storage_objects::create(
            &db.pool,
            NewStorageObject {
                name: "image".into(),
                storage_pool_id: Some(pool_id),
                object_type: StorageObjectType::Disk,
                size_bytes: 1,
                config: json!({}),
                parent_id: None,
            },
        )
        .await
        .unwrap();
        let mut tx = db.pool.begin().await.unwrap();
        let source = vms::create_tx(&mut tx, &resolved_vm("source"), None)
            .await
            .unwrap();
        let fork = vms::create_tx(&mut tx, &resolved_vm("fork"), None)
            .await
            .unwrap();
        let source_disk = create_tx(
            &mut tx,
            &NewVmDisk {
                vm_id: source,
                storage_object_id: Some(image),
                logical_name: "rootfs".into(),
                device_path: "/dev/vda".into(),
                boot_order: Some(0),
                read_only: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        copy_for_fork_tx(&mut tx, source_disk, fork, image)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let disks = list_by_vm(&db.pool, fork).await.unwrap();
        assert_eq!(disks.len(), 1);
        let disk = &disks[0];
        assert_ne!(disk.id, source_disk);
        assert_eq!(disk.vm_id, fork);
        assert_eq!(disk.storage_object_id, Some(image));
        assert_eq!(
            (disk.logical_name.as_str(), disk.device_path.as_str()),
            ("rootfs", "/dev/vda")
        );
        assert_eq!((disk.boot_order, disk.read_only), (Some(0), true));
        assert_eq!(list_by_vm(&db.pool, source).await.unwrap().len(), 1);
    }
}
