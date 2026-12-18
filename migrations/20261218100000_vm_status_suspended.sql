-- A VM its node saved to disk and stopped: it holds none of its host's
-- memory or vCPUs until it is woken.
ALTER TYPE vm_status ADD VALUE 'SUSPENDED';
