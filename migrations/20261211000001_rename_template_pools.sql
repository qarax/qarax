-- Sandboxes are gone as objects (20261211000000): the pools that keep VMs of
-- a template ready are the templates' pools.
ALTER TABLE sandbox_pool_members RENAME COLUMN sandbox_pool_id TO template_pool_id;
ALTER TABLE sandbox_pool_members RENAME TO template_pool_members;
ALTER TABLE sandbox_pools RENAME TO template_pools;
ALTER TYPE sandbox_pool_member_status RENAME TO template_pool_member_status;

-- Their constraints and indexes are named after the tables. Renaming a
-- constraint renames the index behind it, so the indexes left are the plain
-- ones.
DO $$
DECLARE
    r record;
BEGIN
    FOR r IN
        SELECT conrelid::regclass AS relation, conname
        FROM pg_constraint
        WHERE conname LIKE '%sandbox_pool%'
    LOOP
        EXECUTE format(
            'ALTER TABLE %s RENAME CONSTRAINT %I TO %I',
            r.relation, r.conname, replace(r.conname, 'sandbox_pool', 'template_pool')
        );
    END LOOP;
    FOR r IN
        SELECT indexname
        FROM pg_indexes
        WHERE schemaname = current_schema() AND indexname LIKE '%sandbox_pool%'
    LOOP
        EXECUTE format(
            'ALTER INDEX %I RENAME TO %I',
            r.indexname, replace(r.indexname, 'sandbox_pool', 'template_pool')
        );
    END LOOP;
END $$;
