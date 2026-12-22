-- A security-group rule's peer is anyone, a CIDR or a hostname. Nodes check a
-- hostname in a proxy, which sees outgoing TCP connections only.
ALTER TABLE security_group_rules
    ADD COLUMN hostname TEXT,
    ADD CONSTRAINT check_security_group_rule_one_peer CHECK (
        cidr IS NULL OR hostname IS NULL
    ),
    ADD CONSTRAINT check_security_group_rule_hostname_egress CHECK (
        hostname IS NULL OR (direction = 'EGRESS' AND protocol = 'TCP')
    );
