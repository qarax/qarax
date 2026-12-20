-- A host an operator confirmed off, or cut off from its shared storage: none
-- of its VMs runs, so its HA VMs fail over without waiting.
ALTER TYPE host_status ADD VALUE 'FENCED';
