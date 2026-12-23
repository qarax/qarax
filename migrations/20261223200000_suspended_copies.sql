-- A copy of a suspended VM in a storage pool, for another host to wake it. Its
-- files are its storage object's.
CREATE TYPE suspended_copy_state AS ENUM (
    -- The VM's host is writing it.
    'COPYING',
    -- It has the VM as it is suspended now.
    'READY',
    -- The host that took the VM from it wakes it, or runs it: its memory is
    -- there.
    'IN_USE'
);

CREATE TABLE suspended_copies (
    storage_object_id UUID PRIMARY KEY REFERENCES storage_objects(id),
    vm_id             UUID NOT NULL UNIQUE REFERENCES vms(id) ON DELETE CASCADE,
    state             suspended_copy_state NOT NULL DEFAULT 'COPYING'
);

CREATE OR REPLACE FUNCTION storage_object_in_use(object_id UUID) RETURNS BOOLEAN
LANGUAGE sql STABLE AS $$
    SELECT EXISTS (SELECT 1 FROM vm_disks WHERE storage_object_id = object_id)
        OR EXISTS (SELECT 1 FROM vm_templates WHERE root_disk_object_id = object_id)
        OR EXISTS (SELECT 1 FROM boot_sources
                   WHERE object_id IN (kernel_image_id, initrd_image_id, firmware_image_id))
        OR EXISTS (SELECT 1 FROM storage_objects WHERE parent_id = object_id)
        OR EXISTS (SELECT 1 FROM suspended_copies WHERE storage_object_id = object_id)
$$;

-- A VM woken from a copy that is older than its disks would corrupt them. So a
-- copy goes in the transaction that lets its VM leave SUSPENDED, whoever does
-- that, unless the VM is woken from it. One that was goes once the VM no longer
-- runs from it. Deleting the storage object queues its files for removal.
CREATE FUNCTION drop_suspended_copy() RETURNS TRIGGER LANGUAGE plpgsql AS $$
DECLARE dropped UUID;
BEGIN
    IF OLD.status = 'SUSPENDED' THEN
        DELETE FROM suspended_copies WHERE vm_id = NEW.id AND state <> 'IN_USE'
        RETURNING storage_object_id INTO dropped;
    ELSE
        DELETE FROM suspended_copies WHERE vm_id = NEW.id AND state = 'IN_USE'
        RETURNING storage_object_id INTO dropped;
    END IF;
    DELETE FROM storage_objects WHERE id = dropped;
    RETURN NULL;
END;
$$;

CREATE TRIGGER drop_suspended_copy AFTER UPDATE OF status ON vms
FOR EACH ROW
WHEN (OLD.status <> NEW.status
      AND (OLD.status = 'SUSPENDED' OR NEW.status IN ('SUSPENDED', 'SHUTDOWN', 'CREATED')))
EXECUTE FUNCTION drop_suspended_copy();
