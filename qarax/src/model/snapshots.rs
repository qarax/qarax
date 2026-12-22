pub use qarax_api::snapshots::{Snapshot, SnapshotStatus};
use sqlx::PgPool;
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
INSERT INTO vm_snapshots (id, vm_id, storage_object_id, name, journal_step)
VALUES ($1, $2, $3, $4, $5)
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
