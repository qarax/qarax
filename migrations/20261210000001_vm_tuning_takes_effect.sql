-- A VM's CPU topology, Hyper-V, KSM, huge page size, prefault and THP settings
-- were stored and never sent to its node. Now they are, so what was stored
-- unchecked and would keep a VM from booting goes, and VMs keep running as
-- they did.

-- Any JSON was accepted; it is now four counts that multiply to max_vcpus.
UPDATE vms SET cpu_topology = NULL WHERE cpu_topology IS NOT NULL;
UPDATE vm_templates SET cpu_topology = NULL WHERE cpu_topology IS NOT NULL;
UPDATE instance_types SET cpu_topology = NULL WHERE cpu_topology IS NOT NULL;

-- A size without huge pages, or one that isn't a power of two, is refused.
UPDATE vms SET memory_hugepage_size = NULL
WHERE memory_hugepage_size IS NOT NULL
  AND (memory_hugepages IS NOT TRUE
       OR memory_hugepage_size <= 0
       OR memory_hugepage_size & (memory_hugepage_size - 1) <> 0);

-- A VM created without memory_thp was stored as false and ran with
-- transparent huge pages, Cloud Hypervisor's default. A template made from
-- such a VM copied the false.
UPDATE vms SET memory_thp = TRUE;
UPDATE vm_templates SET memory_thp = NULL WHERE memory_thp IS FALSE;
