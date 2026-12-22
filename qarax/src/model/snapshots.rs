pub use qarax_api::snapshots::{Snapshot, SnapshotStatus};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

pub struct NewSnapshot {
    pub vm_id: Uuid,
    pub storage_object_id: Uuid,
    pub name: String,
    pub journal_step: i64,
}

pub async fn create(pool: &PgPool, new: &NewSnapshot) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::new_v4();
    sqlx::query!(
        r#"
INSERT INTO vm_snapshots (id, vm_id, storage_object_id, name, journal_step, shape)
VALUES ($1, $2, $3, $4, $5, vm_shape($2))
        "#,
        id,
        new.vm_id,
        new.storage_object_id,
        &new.name,
        new.journal_step
    )
    .execute(pool)
    .await?;

    Ok(id)
}

/// A copy of the snapshot `source_id` in another storage object: of the same
/// VM, as it was at the same moment.
pub async fn create_copy(
    pool: &PgPool,
    source_id: Uuid,
    storage_object_id: Uuid,
    name: &str,
) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::new_v4();
    sqlx::query!(
        r#"
INSERT INTO vm_snapshots (id, vm_id, storage_object_id, name, journal_step, shape)
SELECT $1, vm_id, $3, $4, journal_step, shape
FROM vm_snapshots
WHERE id = $2
        "#,
        id,
        source_id,
        storage_object_id,
        name
    )
    .execute(pool)
    .await?;

    Ok(id)
}

/// Whether the snapshot's VM still has the size, disks and NICs it had when
/// the snapshot was taken.
pub async fn vm_kept_its_shape(
    conn: &mut PgConnection,
    snapshot_id: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar!(
        r#"
SELECT shape = vm_shape(vm_id) AS "kept!"
FROM vm_snapshots
WHERE id = $1
        "#,
        snapshot_id
    )
    .fetch_one(conn)
    .await
}

pub async fn get(pool: &PgPool, snapshot_id: Uuid) -> Result<Snapshot, sqlx::Error> {
    sqlx::query_as!(
        Snapshot,
        r#"
SELECT id, vm_id, storage_object_id, name, status as "status: _", journal_step, created_at
FROM vm_snapshots
WHERE id = $1
        "#,
        snapshot_id
    )
    .fetch_one(pool)
    .await
}

pub async fn list_for_vm(
    pool: &PgPool,
    vm_id: Uuid,
    name_filter: Option<&str>,
) -> Result<Vec<Snapshot>, sqlx::Error> {
    sqlx::query_as!(
        Snapshot,
        r#"
SELECT id, vm_id, storage_object_id, name, status as "status: _", journal_step, created_at
FROM vm_snapshots
WHERE vm_id = $1 AND ($2::text IS NULL OR name = $2)
ORDER BY created_at ASC
        "#,
        vm_id,
        name_filter
    )
    .fetch_all(pool)
    .await
}

pub async fn update_status(
    pool: &PgPool,
    snapshot_id: Uuid,
    status: SnapshotStatus,
) -> Result<(), sqlx::Error> {
    sqlx::query!(
        r#"
UPDATE vm_snapshots
SET status = $2
WHERE id = $1
        "#,
        snapshot_id,
        &status as &SnapshotStatus
    )
    .execute(pool)
    .await?;

    Ok(())
}
