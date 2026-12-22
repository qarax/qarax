-- Nothing writes these. A backup is only recorded once its data is stored, so
-- it needs no status, and no host is UNKNOWN or INITIALIZING.
ALTER TABLE backups DROP COLUMN status, DROP COLUMN error_message;
DROP TYPE backup_status;

ALTER TYPE host_status RENAME TO host_status_old;
CREATE TYPE host_status AS ENUM (
    'DOWN', 'FENCED', 'INSTALLING', 'INSTALLATION_FAILED', 'MAINTENANCE', 'UP'
);
ALTER TABLE hosts
    ALTER COLUMN status TYPE host_status USING status::text::host_status;
DROP TYPE host_status_old;
