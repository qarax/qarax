"""Storage lifecycle checks against the API and real node file operations."""

import asyncio
import os
import uuid

import pytest

from helpers import (
    MIB,
    compose_container,
    create_disk,
    create_vm,
    docker,
    qarax_cli,
    start_vm,
    up_hosts,
)


@pytest.mark.parametrize("pool_type", ["local", "nfs"])
async def test_pool_capacity_accounts_for_create_resize_and_delete(client, pool_type):
    name = f"e2e-capacity-{uuid.uuid4().hex[:8]}"
    host = (await up_hosts(client))[0]
    nfs_export = f"{os.getenv('NFS_SERVER_HOST', 'nfs-server')}:{os.getenv('NFS_EXPORT_PATH', '/nfs-export')}"
    pool_id = await client.post(
        "/storage-pools",
        json={
            "name": name,
            "pool_type": pool_type,
            "capacity_bytes": 2 * MIB,
            "config": {"path": f"/var/lib/qarax/{name}"}
            if pool_type == "local"
            else {"url": nfs_export},
        },
        expect=201,
    )
    pool = f"/storage-pools/{pool_id}"
    object_id = vm_id = None
    try:
        await client.post(f"{pool}/hosts", json={"host_id": host["id"]}, expect=204)
        new_disk = {"name": "disk", "size_bytes": MIB, "preallocate": True}
        created = await client.post(f"{pool}/disks", json=new_disk, expect=201)
        object_id = created["storage_object_id"]
        disk = await client.get(f"/storage-objects/{object_id}")
        disk_path = disk["config"]["path"]
        container = compose_container(host["address"])
        docker("exec", container, "test", "-f", disk_path)
        # An externally registered alias must never remove the actual file.
        alias_id = await create_disk(client, "external-alias", pool_id, disk_path, 0)
        await client.delete(f"/storage-objects/{alias_id}")
        docker("exec", container, "test", "-f", disk_path)
        vm_id = await create_vm(client, name, root_disk_object_id=object_id)
        # The node must have created the VM before it can route a resize.
        await start_vm(client, vm_id)
        await client.post(f"/vms/{vm_id}/stop")
        resize_url = f"/vms/{vm_id}/disks/rootfs/resize"
        await client.put(resize_url, json={"new_size_bytes": 3 * MIB}, expect=422)
        await client.put(resize_url, json={"new_size_bytes": 2 * MIB})
        assert (await client.get(pool))["allocated_bytes"] == 2 * MIB
        over_capacity = {"name": "over-capacity", "size_bytes": MIB}
        await client.post(f"{pool}/disks", json=over_capacity, expect=422)
        await client.delete(f"/vms/{vm_id}")
        vm_id = None
        result = await asyncio.to_thread(
            qarax_cli, "storage-object", "delete", object_id
        )
        assert "Deleted storage object" in result.stdout
        docker("exec", container, "test", "!", "-e", disk_path)
        object_id = None
        assert (await client.get(pool))["allocated_bytes"] == 0
    finally:
        if vm_id:
            await client.delete(f"/vms/{vm_id}")
        if object_id:
            await client.delete(f"/storage-objects/{object_id}")
        await client.delete(pool)
