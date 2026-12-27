-- The run of the host's node (NodeInfo.instance_id) that its storage pools and
-- networks were last attached on: another run needs them attached again.
ALTER TABLE hosts ADD COLUMN attached_instance_id TEXT;
