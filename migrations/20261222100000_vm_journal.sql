-- The calls that changed a VM's guest, in order: its execs, file writes and
-- signals, and the restores of its snapshots. A call gets its step before it
-- goes to the guest, and its outcome once it returns.
CREATE TABLE vm_journal (
    vm_id UUID NOT NULL REFERENCES vms(id) ON DELETE CASCADE,
    step BIGINT NOT NULL,
    call JSONB NOT NULL,
    outcome JSONB NOT NULL,
    started_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (vm_id, step)
);

-- For the step that started a process, whose exit is seen later.
CREATE INDEX vm_journal_process
    ON vm_journal (vm_id, ((outcome->>'process_id')::bigint), step);

ALTER TABLE vms
    -- The VM's last step, 0 before its first.
    ADD COLUMN journal_step BIGINT NOT NULL DEFAULT 0,
    -- For a fork, the last step of its source that it continues from.
    ADD COLUMN forked_at_step BIGINT;
UPDATE vms SET forked_at_step = 0 WHERE forked_from IS NOT NULL;
ALTER TABLE vms ADD CONSTRAINT vms_fork_origin
    CHECK ((forked_from IS NULL) = (forked_at_step IS NULL));

-- The VM's last step a snapshot holds the effects of.
ALTER TABLE vm_snapshots ADD COLUMN journal_step BIGINT NOT NULL DEFAULT 0;
ALTER TABLE vm_snapshots ALTER COLUMN journal_step DROP DEFAULT;
