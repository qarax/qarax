//! The failovers under way ([`crate::ha_monitor`]).

use sqlx::{PgExecutor, PgPool, Postgres, Transaction};
use uuid::Uuid;

use super::vms::VmStatus;

/// A VM on the host it fails over to, which has yet to start it.
#[derive(Debug, Clone)]
pub struct VmFailover {
    pub vm_id: Uuid,
    /// The host the VM goes back to if it doesn't start, and as what.
    pub source_host_id: Uuid,
    pub previous_status: VmStatus,
    pub job_id: Uuid,
}

pub async fn begin_tx(
    tx: &mut Transaction<'_, Postgres>,
    failover: &VmFailover,
) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "INSERT INTO vm_failovers (vm_id, source_host_id, previous_status, job_id) \
         VALUES ($1, $2, $3, $4)",
        failover.vm_id,
        failover.source_host_id,
        failover.previous_status as VmStatus,
        failover.job_id
    )
    .execute(tx.as_mut())
    .await?;
    Ok(())
}

pub async fn list(pool: &PgPool) -> Result<Vec<VmFailover>, sqlx::Error> {
    sqlx::query_as!(
        VmFailover,
        r#"
SELECT vm_id, source_host_id, previous_status AS "previous_status: _", job_id
FROM vm_failovers
        "#
    )
    .fetch_all(pool)
    .await
}

/// End the failover of `vm_id`. `false` if there is none: its VM or its
/// source host was deleted.
pub async fn end<'e>(executor: impl PgExecutor<'e>, vm_id: Uuid) -> Result<bool, sqlx::Error> {
    let ended = sqlx::query!("DELETE FROM vm_failovers WHERE vm_id = $1", vm_id)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(ended == 1)
}
