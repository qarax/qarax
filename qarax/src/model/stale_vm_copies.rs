//! What VMs left on hosts that they are no longer on, for
//! [`crate::stale_vm_copies`] to remove. No VM is placed on a host that has a
//! stale copy of it, so removing one never removes a VM where it belongs.

use sqlx::{PgExecutor, PgPool, Postgres, Transaction};
use uuid::Uuid;

pub struct StaleVmCopy {
    pub vm_id: Uuid,
    pub host_id: Uuid,
}

/// Record that `vm_id` left `host_id`, where a copy of it may remain.
pub async fn add<'e>(
    executor: impl PgExecutor<'e>,
    vm_id: Uuid,
    host_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "INSERT INTO stale_vm_copies (vm_id, host_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        vm_id,
        host_id
    )
    .execute(executor)
    .await?;
    Ok(())
}

pub async fn list(pool: &PgPool) -> Result<Vec<StaleVmCopy>, sqlx::Error> {
    sqlx::query_as!(StaleVmCopy, "SELECT vm_id, host_id FROM stale_vm_copies")
        .fetch_all(pool)
        .await
}

/// The hosts that may still have a stale copy of `vm_id`.
pub async fn host_ids(pool: &PgPool, vm_id: Uuid) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar!(
        "SELECT host_id FROM stale_vm_copies WHERE vm_id = $1",
        vm_id
    )
    .fetch_all(pool)
    .await
}

/// Lock the record of `host_id`'s stale copy of `vm_id` until `tx` ends.
/// `false` if there is none.
pub async fn lock_tx(
    tx: &mut Transaction<'_, Postgres>,
    vm_id: Uuid,
    host_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let locked = sqlx::query_scalar!(
        "SELECT vm_id FROM stale_vm_copies WHERE vm_id = $1 AND host_id = $2 FOR UPDATE",
        vm_id,
        host_id
    )
    .fetch_optional(tx.as_mut())
    .await?;
    Ok(locked.is_some())
}

/// Forget `host_id`'s copy of `vm_id`: it is gone, or stale no longer.
pub async fn delete_tx(
    tx: &mut Transaction<'_, Postgres>,
    vm_id: Uuid,
    host_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "DELETE FROM stale_vm_copies WHERE vm_id = $1 AND host_id = $2",
        vm_id,
        host_id
    )
    .execute(tx.as_mut())
    .await?;
    Ok(())
}
