-- The VM a fork was forked from. No foreign key: a fork keeps its lineage
-- once its source is deleted, so the forks of a deleted VM still show as
-- siblings. VMs forked before this have none.
ALTER TABLE vms ADD COLUMN forked_from UUID;
