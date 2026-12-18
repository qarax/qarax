-- OverlayBD is gone: a VM made from an OCI image boots it from EROFS, the
-- only way there is, so a VM or template no longer says how. There is no
-- OverlayBD pool, OCI image object or OverlayBD writable layer any more.
ALTER TABLE vms DROP COLUMN image_boot;
ALTER TABLE vm_templates DROP COLUMN image_boot;
DROP TYPE image_boot;
ALTER TABLE vms ADD CONSTRAINT vms_image_resolved_ref_with_image_ref
    CHECK (image_resolved_ref IS NULL OR image_ref IS NOT NULL);

ALTER TABLE vm_disks DROP COLUMN upper_storage_object_id;
ALTER TABLE storage_cleanup DROP COLUMN upper_layer;

CREATE OR REPLACE FUNCTION storage_object_in_use(object_id UUID) RETURNS BOOLEAN
LANGUAGE sql STABLE AS $$
    SELECT EXISTS (SELECT 1 FROM vm_disks WHERE storage_object_id = object_id)
        OR EXISTS (SELECT 1 FROM vm_templates WHERE root_disk_object_id = object_id)
        OR EXISTS (SELECT 1 FROM boot_sources
                   WHERE object_id IN (kernel_image_id, initrd_image_id, firmware_image_id))
        OR EXISTS (SELECT 1 FROM storage_objects WHERE parent_id = object_id)
$$;

CREATE OR REPLACE FUNCTION queue_storage_cleanup() RETURNS TRIGGER LANGUAGE plpgsql AS $$
DECLARE targets UUID[];
BEGIN
    IF OLD.managed_host_ids IS NOT NULL THEN
        targets := OLD.managed_host_ids;
        IF cardinality(targets) = 0 THEN
            SELECT ARRAY(SELECT host_id FROM host_storage_pools
                         WHERE storage_pool_id = OLD.storage_pool_id) INTO targets;
        END IF;
        INSERT INTO storage_cleanup(object_id, pool_id, size_bytes, host_ids)
        VALUES (OLD.id, OLD.storage_pool_id, GREATEST(OLD.size_bytes, 0), targets);
        -- account_storage_object has already released this allocation. Avoid
        -- re-applying the growth check to legacy pools already over capacity.
        UPDATE storage_pools SET allocated_bytes = allocated_bytes + GREATEST(OLD.size_bytes, 0)
        WHERE id = OLD.storage_pool_id;
    END IF;
    RETURN NULL;
END;
$$;

ALTER TYPE storage_pool_type RENAME TO storage_pool_type_old;
CREATE TYPE storage_pool_type AS ENUM ('LOCAL', 'NFS', 'BLOCK');
ALTER TABLE storage_pools
    ALTER COLUMN pool_type TYPE storage_pool_type USING pool_type::text::storage_pool_type;
DROP TYPE storage_pool_type_old;

ALTER TYPE storage_object_type RENAME TO storage_object_type_old;
CREATE TYPE storage_object_type AS ENUM (
    'DISK', 'KERNEL', 'INITRD', 'ISO', 'SNAPSHOT', 'DATABASE_BACKUP'
);
ALTER TABLE storage_objects
    ALTER COLUMN object_type TYPE storage_object_type USING object_type::text::storage_object_type;
ALTER TABLE transfers
    ALTER COLUMN object_type TYPE storage_object_type USING object_type::text::storage_object_type;
DROP TYPE storage_object_type_old;
