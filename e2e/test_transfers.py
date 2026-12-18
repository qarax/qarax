"""
E2E tests for file transfers scoped to storage pools.

Tests verify the transfer lifecycle:
- Creating a storage pool with a host
- Submitting a local_copy transfer
- Polling until the transfer completes
- Verifying the resulting storage object
"""

import asyncio
import time
import uuid

from helpers import local_pool, up_hosts

TRANSFER_TIMEOUT = 30


async def test_local_copy_transfer(client):
    """Test submitting a local file copy transfer and verifying completion."""
    test_id = uuid.uuid4().hex[:8]
    pool_path = f"/var/lib/qarax/test-transfers-{test_id}"
    # 1. Find the e2e-node host
    host = (await up_hosts(client))[0]

    # 2. Create a storage pool and attach the host
    pool_id = await local_pool(
        client, f"test-transfer-pool-{test_id}", pool_path, [host["id"]]
    )
    transfers = f"/storage-pools/{pool_id}/transfers"
    try:
        # 3. Submit a local_copy transfer
        # The test kernel is already on the node at this path
        transfer = await client.post(
            transfers,
            json={"name": "test-kernel", "source": "/bin/sh", "object_type": "kernel"},
            expect=202,
        )
        assert transfer["status"] in ("pending", "running")

        # 4. Poll until completed or failed
        url = f"{transfers}/{transfer['id']}"
        deadline = time.monotonic() + TRANSFER_TIMEOUT
        while (transfer := await client.get(url))["status"] != "completed":
            assert transfer["status"] != "failed", (
                f"Transfer failed: {transfer.get('error_message')}"
            )
            assert time.monotonic() < deadline, (
                f"Transfer did not complete within {TRANSFER_TIMEOUT}s. "
                f"Status: {transfer['status']}"
            )
            await asyncio.sleep(0.5)

        # 5. Verify the transfer result
        assert transfer.get("storage_object_id") is not None
        assert transfer["transferred_bytes"] > 0

        # 6. Verify the created storage object
        storage_obj = await client.get(
            f"/storage-objects/{transfer['storage_object_id']}"
        )
        assert storage_obj["name"] == "test-kernel"
        assert storage_obj["object_type"] == "kernel"
        assert storage_obj["config"]["path"] == f"{pool_path}/test-kernel"

        # 7. Verify list endpoint
        assert any(
            t["id"] == transfer["id"] for t in (await client.get(transfers))["items"]
        )
    finally:
        # The storage object the transfer made, if it got that far.
        for obj in (await client.get(f"/storage-objects?pool_id={pool_id}"))["items"]:
            await client.delete(f"/storage-objects/{obj['id']}")
        await client.delete(f"/storage-pools/{pool_id}")
