-- What a fork of a VM takes of its row and its devices' rows, rather than from
-- the state it continues from: its size, its disks and its NICs.
CREATE FUNCTION vm_shape(id UUID) RETURNS JSONB LANGUAGE sql STABLE AS $$
    SELECT jsonb_build_object(
        'vcpus', vms.boot_vcpus,
        'memory_size', vms.memory_size,
        'disks', (
            SELECT jsonb_agg(
                jsonb_build_array(
                    disk.logical_name, object.id, object.size_bytes, disk.read_only
                )
                ORDER BY disk.logical_name
            )
            FROM vm_disks disk
            LEFT JOIN storage_objects object ON object.id = disk.storage_object_id
            WHERE disk.vm_id = vms.id
        ),
        'nics', (
            SELECT jsonb_agg(
                jsonb_build_array(nic.device_id, nic.network_id) ORDER BY nic.device_id
            )
            FROM network_interfaces nic
            WHERE nic.vm_id = vms.id
        )
    )
    FROM vms
    WHERE vms.id = vm_shape.id
$$;

-- The VM's shape when the snapshot was taken: the VM forks from the snapshot
-- only while it still has it. The snapshots there are have none, as they lack
-- the config a fork needs.
ALTER TABLE vm_snapshots ADD COLUMN shape JSONB NOT NULL DEFAULT '{}';
ALTER TABLE vm_snapshots ALTER COLUMN shape DROP DEFAULT;
