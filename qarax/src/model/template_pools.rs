use std::collections::HashMap;

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::{model::template_pool_members::TemplatePoolMemberStatus, pagination::PageRequest};
pub use qarax_api::template_pools::{ConfigureTemplatePoolRequest, TemplatePool, TemplatePoolSeed};

#[derive(Debug, Clone)]
struct TemplatePoolRow {
    pub id: Uuid,
    pub vm_template_id: Uuid,
    pub vm_template_name: String,
    pub min_ready: i32,
    pub fork: bool,
    pub seed_hosts: i32,
    pub current_ready: i64,
    pub current_provisioning: i64,
    pub current_error: i64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl TemplatePoolRow {
    fn with_seeds(self, seeds: Vec<TemplatePoolSeed>) -> TemplatePool {
        TemplatePool {
            id: self.id,
            vm_template_id: self.vm_template_id,
            vm_template_name: self.vm_template_name,
            min_ready: self.min_ready,
            fork: self.fork,
            seed_hosts: self.seed_hosts,
            seeds,
            current_ready: self.current_ready,
            current_provisioning: self.current_provisioning,
            current_error: self.current_error,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

struct SeedRow {
    template_pool_id: Uuid,
    vm_id: Uuid,
    host_id: Option<Uuid>,
    status: TemplatePoolMemberStatus,
}

/// Each row's pool, with its seeds.
async fn with_seeds(
    pool: &PgPool,
    rows: Vec<TemplatePoolRow>,
) -> Result<Vec<TemplatePool>, sqlx::Error> {
    let pool_ids: Vec<Uuid> = rows.iter().map(|row| row.id).collect();
    let seeds = sqlx::query_as!(
        SeedRow,
        r#"
SELECT seed.template_pool_id,
       seed.vm_id,
       v.host_id,
       seed.status AS "status: TemplatePoolMemberStatus"
FROM template_pool_members seed
JOIN vms v
  ON v.id = seed.vm_id
WHERE seed.template_pool_id = ANY($1)
  AND seed.seed
ORDER BY seed.created_at, seed.id
        "#,
        &pool_ids
    )
    .fetch_all(pool)
    .await?;
    let mut by_pool: HashMap<Uuid, Vec<TemplatePoolSeed>> = HashMap::new();
    for seed in seeds {
        by_pool
            .entry(seed.template_pool_id)
            .or_default()
            .push(TemplatePoolSeed {
                vm_id: seed.vm_id,
                host_id: seed.host_id,
                status: seed.status,
            });
    }
    Ok(rows
        .into_iter()
        .map(|row| {
            // A pool with no seed has no entry.
            let seeds = by_pool.remove(&row.id).unwrap_or_default();
            row.with_seeds(seeds)
        })
        .collect())
}

#[derive(Debug, Clone)]
pub struct TemplatePoolConfig {
    pub id: Uuid,
    pub vm_template_id: Uuid,
    pub min_ready: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Ordered by template name.
pub async fn list(pool: &PgPool, page: &PageRequest) -> Result<Vec<TemplatePool>, sqlx::Error> {
    let rows = sqlx::query_as!(
        TemplatePoolRow,
        r#"
SELECT sp.id,
       sp.vm_template_id,
       vt.name AS vm_template_name,
       sp.min_ready,
       sp.fork,
       sp.seed_hosts,
       COUNT(spm.id) FILTER (WHERE spm.status = 'READY')::bigint AS "current_ready!",
       COUNT(spm.id) FILTER (WHERE spm.status = 'PROVISIONING')::bigint AS "current_provisioning!",
       COUNT(spm.id) FILTER (WHERE spm.status = 'ERROR')::bigint AS "current_error!",
       sp.created_at,
       sp.updated_at
FROM template_pools sp
JOIN vm_templates vt
  ON vt.id = sp.vm_template_id
LEFT JOIN template_pool_members spm
  ON spm.template_pool_id = sp.id AND NOT spm.seed
WHERE ($1::text IS NULL OR (vt.name, sp.id) > ($1, $2::uuid))
GROUP BY sp.id, vt.name
ORDER BY vt.name, sp.id
LIMIT $3
        "#,
        page.after_key(),
        page.after_id(),
        page.fetch_limit()
    )
    .fetch_all(pool)
    .await?;

    with_seeds(pool, rows).await
}

pub async fn get_by_template(
    pool: &PgPool,
    vm_template_id: Uuid,
) -> Result<TemplatePool, sqlx::Error> {
    let row = sqlx::query_as!(
        TemplatePoolRow,
        r#"
SELECT sp.id,
       sp.vm_template_id,
       vt.name AS vm_template_name,
       sp.min_ready,
       sp.fork,
       sp.seed_hosts,
       COUNT(spm.id) FILTER (WHERE spm.status = 'READY')::bigint AS "current_ready!",
       COUNT(spm.id) FILTER (WHERE spm.status = 'PROVISIONING')::bigint AS "current_provisioning!",
       COUNT(spm.id) FILTER (WHERE spm.status = 'ERROR')::bigint AS "current_error!",
       sp.created_at,
       sp.updated_at
FROM template_pools sp
JOIN vm_templates vt
  ON vt.id = sp.vm_template_id
LEFT JOIN template_pool_members spm
  ON spm.template_pool_id = sp.id AND NOT spm.seed
WHERE sp.vm_template_id = $1
GROUP BY sp.id, vt.name
        "#,
        vm_template_id
    )
    .fetch_one(pool)
    .await?;

    Ok(with_seeds(pool, vec![row]).await?.remove(0))
}

pub async fn get_config(
    pool: &PgPool,
    vm_template_id: Uuid,
) -> Result<Option<TemplatePoolConfig>, sqlx::Error> {
    sqlx::query_as!(
        TemplatePoolConfig,
        r#"
SELECT id, vm_template_id, min_ready, created_at, updated_at
FROM template_pools
WHERE vm_template_id = $1
        "#,
        vm_template_id
    )
    .fetch_optional(pool)
    .await
}

pub async fn upsert(
    pool: &PgPool,
    vm_template_id: Uuid,
    request: &ConfigureTemplatePoolRequest,
) -> Result<TemplatePool, sqlx::Error> {
    sqlx::query!(
        r#"
INSERT INTO template_pools (vm_template_id, min_ready, fork, seed_hosts)
VALUES ($1, $2, $3, $4)
ON CONFLICT (vm_template_id)
DO UPDATE SET min_ready = EXCLUDED.min_ready,
              fork = EXCLUDED.fork,
              seed_hosts = EXCLUDED.seed_hosts,
              updated_at = NOW()
        "#,
        vm_template_id,
        request.min_ready,
        request.fork,
        request.seed_hosts
    )
    .execute(pool)
    .await?;

    get_by_template(pool, vm_template_id).await
}

pub async fn delete_tx(
    tx: &mut Transaction<'_, Postgres>,
    vm_template_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "DELETE FROM template_pools WHERE vm_template_id = $1",
        vm_template_id
    )
    .execute(tx.as_mut())
    .await?;
    Ok(())
}
