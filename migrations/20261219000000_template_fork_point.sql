-- A template whose workload marks its fork point: its VMs, other than forks,
-- are ready once the workload waits there, and its forks go on from it.
ALTER TABLE vm_templates ADD COLUMN fork_point BOOLEAN NOT NULL DEFAULT FALSE;

-- A fork's guest now takes a hostname, a machine ID and SSH host keys of its
-- own, which the agent of a seed booted before can't: fail the pools' seeds,
-- so the pools destroy them and boot current ones in their place.
UPDATE template_pool_members
SET status = 'ERROR',
    error_message = 'booted with a guest agent older than this qarax',
    updated_at = NOW()
WHERE seed AND status <> 'ERROR';
