-- The ports of the VM's guest that the ingress takes requests to without an API
-- token.
ALTER TABLE vms
    ADD COLUMN open_ports INT[] NOT NULL DEFAULT '{}'
        CHECK (1 <= ALL (open_ports) AND 65535 >= ALL (open_ports));
