-- Every call to a VM's guest updates its row of vms.

-- Nothing reads it, and its trigger runs on each update.
DROP TRIGGER update_vms_modtime ON vms;
ALTER TABLE vms DROP COLUMN updated_at;

-- Each touch of last_activity_at had to add an entry to every index of vms, as
-- an update of an indexed column does. The idle reaper can't look idle VMs up
-- in this one: each has a timeout of its own.
DROP INDEX idx_vms_last_activity;
