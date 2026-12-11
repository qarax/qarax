-- A sandbox was a row beside a VM that said whether the VM was ready, which
-- the job of the request that ran the VM now says. What made it a sandbox,
-- its idle timeout, its VM already carries.

-- Only a ready sandbox was deleted for being idle: the others' VMs stay.
UPDATE vms
SET idle_timeout_secs = NULL
WHERE id IN (SELECT vm_id FROM sandboxes WHERE status <> 'READY');

UPDATE jobs
SET resource_type = 'vm',
    resource_id = sandboxes.vm_id
FROM sandboxes
WHERE jobs.resource_type = 'sandbox'
  AND jobs.resource_id = sandboxes.id;

DROP TABLE sandboxes;
DROP TYPE sandbox_status;

ALTER TYPE job_type RENAME VALUE 'SANDBOX_CLAIM' TO 'VM_RUN';
