-- A VM's idle timeout and the time of its last activity are the VM's own, so
-- that a call to its guest counts as activity whichever way it arrives. A VM
-- without a timeout is never idle.
ALTER TABLE vms
    ADD COLUMN idle_timeout_secs INT,
    ADD COLUMN last_activity_at TIMESTAMPTZ NOT NULL DEFAULT NOW();

UPDATE vms
SET idle_timeout_secs = s.idle_timeout_secs,
    last_activity_at = s.last_activity_at
FROM sandboxes s
WHERE s.vm_id = vms.id;

DROP INDEX idx_sandboxes_last_activity;
ALTER TABLE sandboxes
    DROP COLUMN idle_timeout_secs,
    DROP COLUMN last_activity_at;

CREATE INDEX idx_vms_last_activity ON vms (last_activity_at) WHERE idle_timeout_secs IS NOT NULL;
