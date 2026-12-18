-- VMs that come and go are charged what they use: a fork that shares its
-- source's memory, as before, and now a VM with an idle timeout too. Such a VM
-- is charged the memory its node measures it to hold, with no headroom of its
-- own (the floor on a host's available memory is the reserve for what they
-- grow by between measurements), and none of its host's vCPUs.
DROP FUNCTION vm_memory_charge(BIGINT, BOOLEAN, BIGINT, DOUBLE PRECISION);

-- Whether a VM is charged by use: a fork whose memory is its source's,
-- copy-on-write, or a VM with an idle timeout.
CREATE FUNCTION vm_charged_by_use(vm vms) RETURNS BOOLEAN
LANGUAGE SQL IMMUTABLE
AS $$
    SELECT vm.memory_copy_on_write OR vm.idle_timeout_secs IS NOT NULL
$$;

-- What a VM is charged of its host's memory: its memory size, or for a VM
-- charged by use, the memory its node last measured it to hold, and
-- unmeasured_ratio of its size before its node has; never more than its size.
CREATE FUNCTION vm_memory_charge(vm vms, unmeasured_ratio DOUBLE PRECISION) RETURNS BIGINT
LANGUAGE SQL IMMUTABLE
AS $$
    SELECT CASE
        WHEN vm_charged_by_use(vm) THEN LEAST(
            vm.memory_size,
            COALESCE(vm.memory_private_bytes, (vm.memory_size * unmeasured_ratio)::BIGINT)
        )
        ELSE vm.memory_size
    END
$$;
