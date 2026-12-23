-- How to power a host off without its help: the system it is in the Redfish
-- API of its management controller. The password is a reference that is
-- resolved at each use, never the value.
CREATE TABLE host_power (
    host_id UUID PRIMARY KEY REFERENCES hosts(id) ON DELETE CASCADE,
    redfish_url TEXT NOT NULL,
    username TEXT NOT NULL,
    credential_ref TEXT NOT NULL,
    skip_tls_verify BOOLEAN NOT NULL
);
