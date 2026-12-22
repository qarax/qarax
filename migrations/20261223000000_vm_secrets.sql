-- The secrets a VM uses without seeing them: where each one's value comes from
-- (never the value), the hosts it may be sent to, and the placeholder that the
-- guest has instead. The CA signs the certificates that the VM's gateway shows
-- the guest for those hosts. Forks share their source's placeholders and CA,
-- which are in the memory they start from.
CREATE TABLE vm_secrets (
    vm_id UUID PRIMARY KEY REFERENCES vms(id) ON DELETE CASCADE,
    -- [{name, credential_ref, hosts, placeholder}]
    secrets JSONB NOT NULL,
    ca_certificate TEXT NOT NULL,
    ca_key TEXT NOT NULL
);

-- [{name, credential_ref, hosts}], for the VMs made from the template.
ALTER TABLE vm_templates ADD COLUMN secrets JSONB NOT NULL DEFAULT '[]';
