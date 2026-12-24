-- What a VM that is on another host, or deleted, may have left on a host: a
-- hypervisor that still runs it there, or its files. The control plane has the
-- host's node remove it, for as long as it takes the node to answer. No foreign
-- key to the VM, whose copies outlive it.
CREATE TABLE stale_vm_copies (
    vm_id   UUID NOT NULL,
    host_id UUID NOT NULL REFERENCES hosts(id) ON DELETE CASCADE,
    PRIMARY KEY (vm_id, host_id)
);
CREATE INDEX stale_vm_copies_host ON stale_vm_copies (host_id);

-- The failovers under way: the VM is on the host it fails over to (its
-- host_id), which has yet to start it. One whose VM doesn't start there goes
-- back to the source host as it was. A row outlives a control plane that
-- restarts meanwhile, and the next one ends the failover.
CREATE TABLE vm_failovers (
    vm_id           UUID PRIMARY KEY REFERENCES vms(id) ON DELETE CASCADE,
    -- A failover from a host that is deleted meanwhile can't go back.
    source_host_id  UUID NOT NULL REFERENCES hosts(id) ON DELETE CASCADE,
    previous_status vm_status NOT NULL,
    job_id          UUID NOT NULL
);
