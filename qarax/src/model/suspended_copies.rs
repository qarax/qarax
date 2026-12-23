//! Copies of suspended VMs in a storage pool ([`crate::suspended_copies`]).
//!
//! A copy is `COPYING` until all of it is there, then `READY`, and `IN_USE`
//! once a host wakes the VM from it. The database drops one that no longer has
//! its VM as it is, with its storage object, when the VM changes status (the
//! `drop_suspended_copy` trigger), so a `READY` one is always good to wake its
//! VM from.

use sqlx::{PgPool, PgTransaction};
use uuid::Uuid;

use super::storage_objects::{self, NewStorageObject, StorageObject, StorageObjectType};
use super::vms::{EROFS_UPPER_DISK_LOGICAL_NAME, Hypervisor};

/// A suspended VM without a copy, and the address of its host, which is up.
#[derive(Debug)]
pub struct Uncopied {
    pub vm_id: Uuid,
    pub hypervisor: Hypervisor,
    pub host_id: Uuid,
    pub address: String,
    pub port: i32,
}

/// The suspended VMs without a copy that another host could wake from one in
/// storage pool `pool_id`, which their hosts have: all that makes them up is
/// their snapshot and disks on shared storage. A GPU, a disk on their host or
/// a writable layer there would stay behind.
pub async fn list_uncopied(pool: &PgPool, pool_id: Uuid) -> Result<Vec<Uncopied>, sqlx::Error> {
    sqlx::query_as!(
        Uncopied,
        r#"
SELECT vms.id AS vm_id, vms.hypervisor AS "hypervisor: _", h.id AS host_id, h.address, h.port
FROM vms
JOIN hosts h ON h.id = vms.host_id AND h.status = 'UP'
JOIN host_storage_pools hp ON hp.host_id = h.id AND hp.storage_pool_id = $1
WHERE vms.status = 'SUSPENDED'
  AND NOT EXISTS (SELECT 1 FROM suspended_copies c WHERE c.vm_id = vms.id)
  AND NOT EXISTS (SELECT 1 FROM host_gpus g WHERE g.vm_id = vms.id)
  AND NOT EXISTS (
      SELECT 1 FROM vm_disks d
      LEFT JOIN storage_objects o ON o.id = d.storage_object_id
      LEFT JOIN storage_pools p ON p.id = o.storage_pool_id
      WHERE d.vm_id = vms.id AND (p.id IS NULL OR p.pool_type = 'LOCAL')
  )
  AND (vms.config->>'image_upper_size_bytes' IS NULL OR EXISTS (
      SELECT 1 FROM vm_disks d WHERE d.vm_id = vms.id AND d.logical_name = $2
  ))
        "#,
        pool_id,
        EROFS_UPPER_DISK_LOGICAL_NAME
    )
    .fetch_all(pool)
    .await
}

/// Start a copy of `vm` in storage pool `pool_id`: the storage object its
/// host is to write it as. `None` if the VM is no longer suspended.
pub async fn begin(
    pool: &PgPool,
    vm: &Uncopied,
    pool_id: Uuid,
) -> Result<Option<StorageObject>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let suspended = sqlx::query_scalar!(
        r#"SELECT status = 'SUSPENDED' AS "suspended!" FROM vms WHERE id = $1 FOR UPDATE"#,
        vm.vm_id
    )
    .fetch_optional(tx.as_mut())
    .await?;
    if suspended != Some(true) {
        return Ok(None);
    }
    let object = storage_objects::create_managed_owned_by_vm_tx(
        &mut tx,
        NewStorageObject {
            name: format!("suspended-{}", vm.vm_id),
            storage_pool_id: Some(pool_id),
            object_type: StorageObjectType::Snapshot,
            size_bytes: 0,
            config: serde_json::Value::Null,
            parent_id: None,
        },
        vm.host_id,
        vm.vm_id,
    )
    .await?;
    sqlx::query!(
        "INSERT INTO suspended_copies (storage_object_id, vm_id) VALUES ($1, $2)",
        object.id,
        vm.vm_id
    )
    .execute(tx.as_mut())
    .await?;
    tx.commit().await?;
    Ok(Some(object))
}

/// Record that all of copy `id` is there. `false` if it was dropped meanwhile:
/// its VM woke.
pub async fn finish(pool: &PgPool, id: Uuid) -> Result<bool, sqlx::Error> {
    let finished = sqlx::query!(
        "UPDATE suspended_copies SET state = 'READY' WHERE storage_object_id = $1",
        id
    )
    .execute(pool)
    .await?;
    Ok(finished.rows_affected() > 0)
}

/// Drop copy `id`, unfinished. `false` if it was dropped before: its VM woke.
pub async fn abandon(pool: &PgPool, id: Uuid) -> Result<bool, sqlx::Error> {
    let abandoned = sqlx::query!(
        "WITH abandoned AS (
             DELETE FROM suspended_copies WHERE storage_object_id = $1 AND state = 'COPYING'
             RETURNING storage_object_id
         )
         DELETE FROM storage_objects WHERE id IN (SELECT storage_object_id FROM abandoned)",
        id
    )
    .execute(pool)
    .await?;
    Ok(abandoned.rows_affected() > 0)
}

/// The unfinished copies.
pub async fn list_unfinished(pool: &PgPool) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar!("SELECT storage_object_id FROM suspended_copies WHERE state = 'COPYING'")
        .fetch_all(pool)
        .await
}

/// The copy to wake `vm_id` from, if there is one.
pub async fn ready(pool: &PgPool, vm_id: Uuid) -> Result<Option<StorageObject>, sqlx::Error> {
    let id = sqlx::query_scalar!(
        "SELECT storage_object_id FROM suspended_copies WHERE vm_id = $1 AND state = 'READY'",
        vm_id
    )
    .fetch_optional(pool)
    .await?;
    match id {
        Some(id) => storage_objects::get(pool, id).await.map(Some),
        None => Ok(None),
    }
}

/// Take copy `id` into use, before its VM leaves `SUSPENDED` in the same
/// transaction. `false` if it is no longer there to use.
pub async fn use_tx(tx: &mut PgTransaction<'_>, id: Uuid) -> Result<bool, sqlx::Error> {
    let used = sqlx::query!(
        "UPDATE suspended_copies SET state = 'IN_USE'
         WHERE storage_object_id = $1 AND state = 'READY'",
        id
    )
    .execute(tx.as_mut())
    .await?;
    Ok(used.rows_affected() > 0)
}

/// Undo [`use_tx`], before the VM is `SUSPENDED` again in the same
/// transaction: it never ran.
pub async fn unuse_tx(tx: &mut PgTransaction<'_>, id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "UPDATE suspended_copies SET state = 'READY' WHERE storage_object_id = $1",
        id
    )
    .execute(tx.as_mut())
    .await?;
    Ok(())
}

#[cfg(test)]
mod db_tests {
    use serde_json::json;

    use super::*;
    use crate::{
        model::{
            hosts::HostStatus,
            storage_pools::{self, NewStoragePool, StoragePoolType},
            vm_disks::{self, NewVmDisk},
            vms::{self, VmStatus},
        },
        test_support::{TestDatabase, resolved_vm},
    };

    async fn add_pool(db: &TestDatabase, name: &str, pool_type: StoragePoolType) -> Uuid {
        storage_pools::create(
            &db.pool,
            NewStoragePool {
                name: name.into(),
                pool_type,
                config: json!({"url": "nfs.test:/export", "path": "/srv"}),
                capacity_bytes: None,
            },
        )
        .await
        .unwrap()
    }

    async fn add_vm(
        db: &TestDatabase,
        name: &str,
        host_id: Uuid,
        status: VmStatus,
        config: serde_json::Value,
    ) -> Uuid {
        let vm = vms::ResolvedNewVm {
            config,
            ..resolved_vm(name)
        };
        let mut tx = db.pool.begin().await.unwrap();
        let vm_id = vms::create_tx_with_status(&mut tx, &vm, Some(host_id), status)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        vm_id
    }

    async fn add_disk(db: &TestDatabase, vm_id: Uuid, name: &str, pool_id: Uuid) {
        let object = storage_objects::create(
            &db.pool,
            NewStorageObject {
                name: format!("{vm_id}-{name}"),
                storage_pool_id: Some(pool_id),
                object_type: StorageObjectType::Disk,
                size_bytes: 1,
                config: json!({}),
                parent_id: None,
            },
        )
        .await
        .unwrap();
        vm_disks::create(
            &db.pool,
            &NewVmDisk {
                vm_id,
                storage_object_id: Some(object),
                logical_name: name.into(),
                device_path: "/dev/vda".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }

    /// Whatever a VM has besides its snapshot must be where another host can
    /// reach it, and its host must be there to copy it.
    #[tokio::test]
    async fn only_suspended_vms_that_another_host_could_run_are_copied() {
        let db = TestDatabase::new().await;
        let host = db.add_host("host", HostStatus::Up).await;
        let down = db.add_host("down", HostStatus::Down).await;
        let without_pool = db.add_host("without-pool", HostStatus::Up).await;
        let shared = add_pool(&db, "shared", StoragePoolType::Nfs).await;
        let local = add_pool(&db, "local", StoragePoolType::Local).await;
        for host_id in [host, down] {
            storage_pools::attach_host(&db.pool, shared, host_id)
                .await
                .unwrap();
        }
        let upper = json!({"image_upper_size_bytes": 1 << 30});
        let suspended = VmStatus::Suspended;

        let diskless = add_vm(&db, "diskless", host, suspended, json!({})).await;
        let on_shared = add_vm(&db, "on-shared", host, suspended, json!({})).await;
        add_disk(&db, on_shared, "disk0", shared).await;
        let shared_upper = add_vm(&db, "shared-upper", host, suspended, upper.clone()).await;
        add_disk(&db, shared_upper, EROFS_UPPER_DISK_LOGICAL_NAME, shared).await;

        let on_local = add_vm(&db, "on-local", host, suspended, json!({})).await;
        add_disk(&db, on_local, "disk0", shared).await;
        add_disk(&db, on_local, "disk1", local).await;
        add_vm(&db, "local-upper", host, suspended, upper).await;
        let with_gpu = add_vm(&db, "with-gpu", host, suspended, json!({})).await;
        sqlx::query(
            "INSERT INTO host_gpus (host_id, pci_address, iommu_group, vm_id) \
             VALUES ($1, '0000:01:00.0', 1, $2)",
        )
        .bind(host)
        .bind(with_gpu)
        .execute(&db.pool)
        .await
        .unwrap();
        add_vm(&db, "running", host, VmStatus::Running, json!({})).await;
        add_vm(&db, "host-down", down, suspended, json!({})).await;
        add_vm(&db, "no-pool", without_pool, suspended, json!({})).await;

        let mut uncopied: Vec<Uuid> = list_uncopied(&db.pool, shared)
            .await
            .unwrap()
            .iter()
            .map(|vm| vm.vm_id)
            .collect();
        uncopied.sort();
        let mut expected = [diskless, on_shared, shared_upper];
        expected.sort();
        assert_eq!(uncopied, expected);
    }

    /// Whoever moves a VM on, no copy older than its disks is left to wake it
    /// from, and the copy's files go.
    #[tokio::test]
    async fn a_copy_goes_once_its_vm_has_moved_on() {
        let db = TestDatabase::new().await;
        let host = db.add_host("host", HostStatus::Up).await;
        let shared = add_pool(&db, "shared", StoragePoolType::Nfs).await;
        storage_pools::attach_host(&db.pool, shared, host)
            .await
            .unwrap();
        let vm_id = add_vm(&db, "vm", host, VmStatus::Suspended, json!({})).await;
        let begin_copy = async || {
            let vms = list_uncopied(&db.pool, shared).await.unwrap();
            begin(&db.pool, &vms[0], shared).await.unwrap().unwrap().id
        };
        let set_status = async |status| {
            let from = vms::get(&db.pool, vm_id).await.unwrap().status;
            vms::transition(&db.pool, vm_id, &[from], status)
                .await
                .unwrap()
                .unwrap();
        };
        // The copy is gone, and its files are to be removed.
        let is_gone = async |id: Uuid| {
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM storage_cleanup WHERE object_id = $1) \
                 AND NOT EXISTS (SELECT 1 FROM storage_objects WHERE id = $1) \
                 AND NOT EXISTS (SELECT 1 FROM suspended_copies WHERE storage_object_id = $1)",
            )
            .bind(id)
            .fetch_one(&db.pool)
            .await
            .unwrap()
        };

        // Woken while it is copied.
        let copy = begin_copy().await;
        assert!(ready(&db.pool, vm_id).await.unwrap().is_none());
        set_status(VmStatus::Pending).await;
        assert!(is_gone(copy).await);
        assert!(!finish(&db.pool, copy).await.unwrap());

        // Woken where it is, once it is copied.
        set_status(VmStatus::Suspended).await;
        let copy = begin_copy().await;
        assert!(finish(&db.pool, copy).await.unwrap());
        assert_eq!(ready(&db.pool, vm_id).await.unwrap().unwrap().id, copy);
        set_status(VmStatus::Pending).await;
        assert!(is_gone(copy).await);

        // Woken from its copy, which holds its memory while it runs.
        for stopped in [VmStatus::Suspended, VmStatus::Shutdown] {
            set_status(VmStatus::Suspended).await;
            let copy = begin_copy().await;
            finish(&db.pool, copy).await.unwrap();
            let mut tx = db.pool.begin().await.unwrap();
            assert!(use_tx(&mut tx, copy).await.unwrap());
            tx.commit().await.unwrap();
            for status in [VmStatus::Pending, VmStatus::Running, VmStatus::Paused] {
                set_status(status).await;
                assert!(!is_gone(copy).await, "{status:?}");
            }
            set_status(VmStatus::Pending).await;
            set_status(stopped).await;
            assert!(is_gone(copy).await, "{stopped:?}");
        }

        // Deleted.
        set_status(VmStatus::Suspended).await;
        let copy = begin_copy().await;
        assert_eq!(vms::delete(&db.pool, vm_id).await.unwrap(), [copy]);
        assert!(is_gone(copy).await);
    }
}
