"""
E2E test for waking a suspended VM on a host other than its own.

A host copies the VMs it suspended to the NFS pool the control plane names in
`suspend.copy_pool` (SUSPEND_COPY_POOL in docker-compose.yml). When the VM is
woken while its host is down, another host that has the pool and the VM's
disks takes it from there, its memory mapped from the pool.
"""

import asyncio
import os
import time
import uuid

import pytest

from helpers import (
    MIB,
    compose_container,
    create_vm,
    exec_when_ready,
    get_host,
    isolated_network,
    node_has_vm,
    read_disk_marker,
    start_vm,
    wait_for_host_status,
    write_disk_marker,
)

COPY_POOL = "e2e-suspended-copies"
NFS_URL = (
    f"{os.getenv('NFS_SERVER_HOST', 'nfs-server')}:{os.getenv('NFS_EXPORT_PATH', '/')}"
)
# The control plane looks for a pool that wasn't there 30 s later, and copies
# suspended VMs every 5 s.
COPY_TIMEOUT = 90
# Stale copies of VMs are looked for every 5 s, and storage to clean up every
# 30 s.
CLEANUP_TIMEOUT = 60
# Counts in the guest's memory alone.
COUNTER = (
    "/bin/busybox setsid /bin/sh -c "
    "'i=0; while :; do i=$((i+1)); echo $i > /root/counter; sleep 0.1; done' "
    "</dev/null >/dev/null 2>&1 &"
)


async def sh(client, vm_id, script):
    """Run a shell script in a VM's guest, failing unless it exits 0; returns
    its output, stripped."""
    result = await exec_when_ready(client, vm_id, script)
    assert result["exit_code"] == 0, result
    return result["output"]["text"].strip()


async def until(condition, timeout, message):
    """Poll condition() until it holds, failing with message past timeout."""
    deadline = time.monotonic() + timeout
    while not await condition():
        assert time.monotonic() < deadline, message
        await asyncio.sleep(1)


async def assert_continues(client, vm_id, gateway):
    """The VM's guest is the one that was suspended, with its processes, its
    disk and its network."""
    assert await sh(client, vm_id, "cat /root/state") == "kept"
    before = int(await sh(client, vm_id, "cat /root/counter"))
    await asyncio.sleep(1)
    assert int(await sh(client, vm_id, "cat /root/counter")) > before
    assert await sh(client, vm_id, read_disk_marker(6)) == "marker"
    await sh(client, vm_id, f"ping -c 1 -W 3 {gateway}")


@pytest.mark.parametrize("hypervisor", ["firecracker", "cloud_hv"])
async def test_a_suspended_vm_wakes_on_another_host_when_its_own_is_down(
    client, two_hosts, hypervisor
):
    """The VM goes on where it left off, on the other host's bridge, its host
    drops what it has of it once it is back, and the VM is suspended and woken
    where it is now like any other."""
    test_id = uuid.uuid4().hex[:8]
    name = f"e2e-suspended-copy-{test_id}"
    hosts = [await get_host(client, host_id) for host_id in two_hosts]
    pool_id = disk_id = vm_id = home = None
    async with isolated_network(client, test_id, hosts, 47) as network_id:
        try:
            pool_id = await client.post(
                "/storage-pools",
                json={
                    "name": COPY_POOL,
                    "pool_type": "nfs",
                    "config": {"url": NFS_URL},
                },
                expect=201,
            )
            for host_id in two_hosts:
                await client.post(
                    f"/storage-pools/{pool_id}/hosts",
                    json={"host_id": host_id},
                    expect=204,
                )
            disk = await client.post(
                f"/storage-pools/{pool_id}/disks",
                json={"name": name, "size_bytes": 64 * MIB},
                expect=201,
            )
            disk_id = disk["storage_object_id"]
            vm_id = await create_vm(
                client,
                name,
                hypervisor=hypervisor,
                guest_agent=True,
                network_id=network_id,
            )
            path = f"/vms/{vm_id}"
            await client.post(
                f"{path}/disks", json={"storage_object_id": disk_id}, expect=201
            )
            home = (await start_vm(client, vm_id))["host_id"]
            assert home in two_hosts
            await sh(client, vm_id, f"echo kept > /root/state && {COUNTER}")
            await sh(client, vm_id, write_disk_marker("marker"))
            # The guest knows its gateway from here on, by its MAC.
            await sh(client, vm_id, "ping -c 1 -W 3 10.47.0.1")
            await client.post(f"{path}/suspend", expect=204)

            async def is_being_copied():
                copies = await client.get(f"/storage-objects?name=suspended-{vm_id}")
                return copies["items"]

            await until(is_being_copied, COPY_TIMEOUT, "the VM wasn't copied")
            home_node = compose_container(
                "qarax-node" if home == two_hosts[0] else "qarax-node-2"
            )
            assert node_has_vm(home_node, vm_id)
            # Which keeps the VM from waking there, as its being down would.
            await client.patch(f"/hosts/{home}", json={"status": "maintenance"})

            async def wakes():
                response = await client.http.post(f"{path}/resume")
                # 503 until all of its copy is there.
                assert response.status_code in (200, 503), response.text
                return response.status_code == 200

            await until(wakes, COPY_TIMEOUT, "the VM didn't wake elsewhere")
            vm = await client.get(path)
            assert vm["status"] == "running", vm
            assert vm["host_id"] in set(two_hosts) - {home}, vm
            await assert_continues(client, vm_id, "10.47.0.1")

            # The node of the host in maintenance answers: it can clean up.
            async def left_its_own_host():
                return not node_has_vm(home_node, vm_id)

            await until(left_its_own_host, CLEANUP_TIMEOUT, "it is still on its host")

            await client.post(f"{path}/suspend", expect=204)
            await client.post(f"{path}/resume")
            await assert_continues(client, vm_id, "10.47.0.1")
        finally:
            if home is not None:
                await client.patch(f"/hosts/{home}", json={"status": "up"})
                await wait_for_host_status(client, home, "up")
            if vm_id is not None:
                await client.delete(f"/vms/{vm_id}")
            if disk_id is not None:
                await client.delete(f"/storage-objects/{disk_id}")
            if pool_id is not None:

                async def pool_is_deleted():
                    response = await client.http.delete(f"/storage-pools/{pool_id}")
                    # Not while files in it wait for their removal.
                    return response.status_code == 204

                await until(pool_is_deleted, CLEANUP_TIMEOUT, "the pool isn't empty")
