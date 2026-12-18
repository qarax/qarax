-- No code ever wrote a row to these tables: every VM gets a PTY serial
-- console and no RNG device, and a VM's disk limit is in its config.
DROP TABLE vm_consoles;
DROP TABLE vm_rng;
DROP TABLE rate_limit_groups;
DROP TYPE console_mode;
