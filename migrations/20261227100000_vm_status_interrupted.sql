-- A VM that ran until its host stopped it, by rebooting, say. qarax starts it
-- again once the host is up.
ALTER TYPE vm_status ADD VALUE 'INTERRUPTED';
