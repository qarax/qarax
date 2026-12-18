-- Pool VMs booted before guest agent protocol 2 run an agent that can't
-- serve the process API, and so would every sandbox forked from them. Fail
-- them, so the pools destroy them and boot current ones in their place.
UPDATE sandbox_pool_members
SET status = 'ERROR',
    error_message = 'booted with a guest agent older than this qarax',
    updated_at = NOW()
WHERE status = 'READY';
