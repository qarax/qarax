pub use qarax_api::host_gpus::{AcceleratorConfig, HostGpu, NumaConfig};
use sqlx::{PgPool, Postgres, QueryBuilder, Transaction};
use uuid::Uuid;

/// GPU info from node discovery (mirrors proto GpuInfo)
pub struct GpuDiscovery {
    pub pci_address: String,
    pub model: String,
    pub vendor: String,
    pub vram_bytes: i64,
    pub iommu_group: i32,
    pub numa_node: i32,
}

impl GpuDiscovery {
    fn is_recorded_as(&self, gpu: &HostGpu) -> bool {
        self.pci_address == gpu.pci_address
            && Some(&self.model) == gpu.model.as_ref()
            && Some(&self.vendor) == gpu.vendor.as_ref()
            && Some(self.vram_bytes) == gpu.vram_bytes
            && self.iommu_group == gpu.iommu_group
            && self.numa_node == gpu.numa_node
    }
}

/// List all GPUs on a host.
pub async fn list_by_host(pool: &PgPool, host_id: Uuid) -> Result<Vec<HostGpu>, sqlx::Error> {
    sqlx::query_as!(
        HostGpu,
        "SELECT id, host_id, pci_address, model, vendor, vram_bytes, iommu_group, numa_node, vm_id, discovered_at, updated_at FROM host_gpus WHERE host_id = $1 ORDER BY pci_address",
        host_id,
    )
    .fetch_all(pool)
    .await
}

/// List all GPUs allocated to a VM.
pub async fn list_by_vm(pool: &PgPool, vm_id: Uuid) -> Result<Vec<HostGpu>, sqlx::Error> {
    sqlx::query_as!(
        HostGpu,
        "SELECT id, host_id, pci_address, model, vendor, vram_bytes, iommu_group, numa_node, vm_id, discovered_at, updated_at FROM host_gpus WHERE vm_id = $1 ORDER BY pci_address",
        vm_id,
    )
    .fetch_all(pool)
    .await
}

/// Sync GPU inventory from node discovery. Upserts discovered GPUs and removes stale entries.
/// Every probe of the host reports them and they rarely change, so they are
/// written only when they have.
pub async fn sync_gpus(
    pool: &PgPool,
    host_id: Uuid,
    gpus: &[GpuDiscovery],
) -> Result<(), sqlx::Error> {
    let known = list_by_host(pool, host_id).await?;
    let is_recorded = |gpu: &GpuDiscovery| known.iter().any(|known| gpu.is_recorded_as(known));
    if known.len() == gpus.len() && gpus.iter().all(is_recorded) {
        return Ok(());
    }

    let mut tx = pool.begin().await?;

    if !gpus.is_empty() {
        let mut qb = QueryBuilder::<Postgres>::new(
            "INSERT INTO host_gpus (host_id, pci_address, model, vendor, vram_bytes, iommu_group, numa_node, updated_at) ",
        );
        qb.push_values(gpus.iter(), |mut row, gpu| {
            row.push_bind(host_id)
                .push_bind(&gpu.pci_address)
                .push_bind(&gpu.model)
                .push_bind(&gpu.vendor)
                .push_bind(gpu.vram_bytes)
                .push_bind(gpu.iommu_group)
                .push_bind(gpu.numa_node)
                .push("NOW()");
        });
        qb.push(
            " ON CONFLICT (host_id, pci_address) \
             DO UPDATE SET model = EXCLUDED.model, \
                           vendor = EXCLUDED.vendor, \
                           vram_bytes = EXCLUDED.vram_bytes, \
                           iommu_group = EXCLUDED.iommu_group, \
                           numa_node = EXCLUDED.numa_node, \
                           updated_at = NOW()",
        );
        qb.build().execute(tx.as_mut()).await?;
    }

    // Remove GPUs that are no longer present on the host (stale entries)
    if gpus.is_empty() {
        sqlx::query!("DELETE FROM host_gpus WHERE host_id = $1", host_id)
            .execute(tx.as_mut())
            .await?;
    } else {
        let pci_addresses: Vec<String> = gpus.iter().map(|g| g.pci_address.clone()).collect();
        sqlx::query!(
            "DELETE FROM host_gpus WHERE host_id = $1 AND pci_address != ALL($2)",
            host_id,
            &pci_addresses
        )
        .execute(tx.as_mut())
        .await?;
    }

    tx.commit().await?;
    Ok(())
}

/// Atomically allocate GPUs on a host to a VM. Uses FOR UPDATE SKIP LOCKED
/// to avoid contention with concurrent allocations.
pub async fn allocate_gpus(
    tx: &mut Transaction<'_, Postgres>,
    host_id: Uuid,
    vm_id: Uuid,
    count: i32,
    vendor: Option<&str>,
    model: Option<&str>,
    min_vram_bytes: Option<i64>,
) -> Result<Vec<HostGpu>, sqlx::Error> {
    let gpus = sqlx::query_as!(
        HostGpu,
        r#"
UPDATE host_gpus
SET vm_id = $1, updated_at = NOW()
WHERE id IN (
    SELECT id FROM host_gpus
    WHERE host_id = $2
      AND vm_id IS NULL
      AND ($3::VARCHAR IS NULL OR vendor = $3)
      AND ($4::VARCHAR IS NULL OR model = $4)
      AND ($5::BIGINT IS NULL OR vram_bytes >= $5)
    ORDER BY pci_address
    FOR UPDATE SKIP LOCKED
    LIMIT $6
)
RETURNING id, host_id, pci_address, model, vendor, vram_bytes, iommu_group, numa_node, vm_id, discovered_at, updated_at
        "#,
        vm_id,
        host_id,
        vendor,
        model,
        min_vram_bytes,
        i64::from(count),
    )
    .fetch_all(tx.as_mut())
    .await?;

    Ok(gpus)
}

/// Release all GPUs allocated to a VM.
pub async fn deallocate_by_vm(pool: &PgPool, vm_id: Uuid) -> Result<u64, sqlx::Error> {
    let result = sqlx::query!(
        "UPDATE host_gpus SET vm_id = NULL, updated_at = NOW() WHERE vm_id = $1",
        vm_id
    )
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

/// Release all GPUs allocated to a VM, within an existing transaction.
pub async fn deallocate_by_vm_tx(
    tx: &mut Transaction<'_, Postgres>,
    vm_id: Uuid,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query!(
        "UPDATE host_gpus SET vm_id = NULL, updated_at = NOW() WHERE vm_id = $1",
        vm_id
    )
    .execute(tx.as_mut())
    .await?;
    Ok(result.rows_affected())
}
