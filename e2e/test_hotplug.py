"""
E2E tests for disk and NIC hotplug / hotunplug against real Cloud Hypervisor VMs.

Covers:
  - Attaching / removing a disk on a Shutdown VM (applied to CH via gRPC)
  - Hotplugging a disk into a running VM, then hotunplugging it
  - Hotplugging a NIC into a running VM (isolated network), reaching the
    network through it, then hotunplugging it
  - Bandwidth limits on a hotplugged disk and NIC slowing down guest I/O
  - A VM-wide disk limit shared by all of the VM's disks

Each disk test uses its own sparse file, created on every node, as the raw
block device.
"""

import contextlib
import re
import time
import uuid

from helpers import (
    MIB,
    create_disk,
    create_sparse_file_on_nodes,
    create_vm,
    exec_when_ready,
    isolated_network,
    local_pool,
    remove_file_from_nodes,
    start_vm,
    up_hosts,
    vm_status,
    wait_for_status,
)

DISK_SIZE = 64 * MIB


@contextlib.asynccontextmanager
async def local_disk(client, name):
    """A disk object backed by a sparse file of its own, in a local pool on
    every UP host. Yields its id; deleted on exit, once the test has deleted
    its VM.

    Attaching a disk requires a Running/Shutdown VM's host to have the local
    pool, so the pool goes on every host to stay independent of VM placement.
    """
    hosts = await up_hosts(client)
    assert hosts, "No UP hosts available"
    pool_dir = f"/var/lib/qarax/{name}"
    disk_path = f"{pool_dir}/hotplug-disk.raw"
    pool_id = await local_pool(client, name, pool_dir, [h["id"] for h in hosts])
    disk_id = None
    try:
        create_sparse_file_on_nodes(disk_path, DISK_SIZE)
        disk_id = await create_disk(client, name, pool_id, disk_path, DISK_SIZE)
        yield disk_id
    finally:
        if disk_id:
            await client.delete(f"/storage-objects/{disk_id}")
        await client.delete(f"/storage-pools/{pool_id}")
        remove_file_from_nodes(disk_path)


def bandwidth_limit(bytes_per_second):
    return {"bandwidth": {"size": bytes_per_second, "refill_time": 1000}}


async def test_attach_remove_disk_shutdown_vm(client):
    """Attach and remove a disk on a Shutdown VM — applied to CH immediately."""
    test_id = uuid.uuid4().hex[:8]
    async with local_disk(client, f"e2e-hp-sd-{test_id}") as disk_id:
        vm_id = await create_vm(client, f"e2e-hp-vm-{test_id}", guest_agent=True)
        try:
            # Start then stop so status = SHUTDOWN
            await start_vm(client, vm_id)
            await client.post(f"/vms/{vm_id}/stop")
            await wait_for_status(client, vm_id, "shutdown")

            # Attach disk to shutdown VM — should succeed and apply via gRPC
            disk = await client.post(
                f"/vms/{vm_id}/disks", json={"storage_object_id": disk_id}, expect=201
            )

            # Verify VM is still shutdown
            assert await vm_status(client, vm_id) == "shutdown"

            # Remove the disk while still shutdown
            await client.delete(f"/vms/{vm_id}/disks/{disk['logical_name']}")
        finally:
            await client.delete(f"/vms/{vm_id}")


# Running-VM hotplug tests (require real Cloud Hypervisor)


async def test_disk_hotplug_running_vm(client):
    """
    Hotplug a disk into a running VM, verify the VM stays Running, then hotunplug.

    Uses a local pool attached to all hosts so the hotplug works regardless of VM
    placement, and a per-test sparse file that Cloud Hypervisor opens as a raw
    block device.
    """
    test_id = uuid.uuid4().hex[:8]
    async with local_disk(client, f"e2e-hp-{test_id}") as disk_id:
        vm_id = await create_vm(client, f"e2e-hp-vm-{test_id}", guest_agent=True)
        try:
            await start_vm(client, vm_id)

            # Hotplug — VM is Running so gRPC add_disk_device is called
            disk = await client.post(
                f"/vms/{vm_id}/disks", json={"storage_object_id": disk_id}, expect=201
            )
            assert await vm_status(client, vm_id) == "running", (
                "VM should still be running after disk hotplug"
            )

            # Hotunplug
            await client.delete(f"/vms/{vm_id}/disks/{disk['logical_name']}")
            assert await vm_status(client, vm_id) == "running", (
                "VM should still be running after disk hotunplug"
            )
        finally:
            await client.delete(f"/vms/{vm_id}")


async def test_nic_hotplug_running_vm(client):
    """
    Hotplug a NIC into a running VM, verify IP allocation and VM stays Running,
    then hotunplug.
    """
    test_id = uuid.uuid4().hex[:8]
    hosts = await up_hosts(client)
    assert hosts, "No UP hosts available"
    async with isolated_network(client, test_id, hosts, 97) as net_id:
        vm_id = await create_vm(client, f"e2e-hp-vm-{test_id}", guest_agent=True)
        try:
            await start_vm(client, vm_id)

            # Hotplug a NIC onto the isolated network
            nic = await client.post(
                f"/vms/{vm_id}/nics",
                json={"id": "net0", "network_id": net_id},
                expect=201,
            )
            assert nic["device_id"] == "net0"
            assert nic.get("ip_address") is not None, "Expected an IP to be allocated"
            assert await vm_status(client, vm_id) == "running", (
                "VM should still be running after NIC hotplug"
            )

            # The NIC is on its network: up in the guest with its address,
            # it reaches the gateway.
            address = nic["ip_address"].split("/")[0]
            result = await exec_when_ready(
                client,
                vm_id,
                f"ip addr add {address}/24 dev eth0 && ip link set eth0 up && "
                "ping -c 3 -W 1 10.97.0.1",
            )
            assert ", 0% packet loss" in result["output"]["text"], (
                f"exit={result['exit_code']} output={result['output']['text']!r}"
            )

            # Hotunplug
            await client.delete(f"/vms/{vm_id}/nics/net0")
            assert await vm_status(client, vm_id) == "running", (
                "VM should still be running after NIC hotunplug"
            )
        finally:
            await client.delete(f"/vms/{vm_id}")


async def test_rate_limits_throttle_hotplugged_disk_and_nic(client):
    """
    A disk and a NIC hotplugged with bandwidth limits slow the guest down.
    Reading 4 MiB from a disk limited to 1 MiB/s takes seconds, where it
    otherwise takes milliseconds. So does a 48 KB ping through a NIC limited
    to 16 KiB/s, which applies to the request and the reply. Token buckets
    start full, so each transfer is several times the bucket.
    """
    test_id = uuid.uuid4().hex[:8]
    hosts = await up_hosts(client)
    assert hosts, "No UP hosts available"
    async with (
        isolated_network(client, test_id, hosts, 96) as net_id,
        local_disk(client, f"e2e-rl-{test_id}") as disk_id,
    ):
        vm_id = await create_vm(client, f"e2e-hp-vm-{test_id}", guest_agent=True)
        try:
            await start_vm(client, vm_id)
            await client.post(
                f"/vms/{vm_id}/disks",
                json={
                    "storage_object_id": disk_id,
                    "rate_limiter": bandwidth_limit(MIB),
                },
                expect=201,
            )
            nic = await client.post(
                f"/vms/{vm_id}/nics",
                json={
                    "id": "net0",
                    "network_id": net_id,
                    "rate_limiter": bandwidth_limit(16 * 1024),
                },
                expect=201,
            )

            # Wait for the guest to see both devices; the disk is the one
            # of its size.
            result = await exec_when_ready(
                client,
                vm_id,
                "for i in 1 2 3 4 5 6 7 8 9 10; do "
                "  for d in /sys/block/vd*; do "
                f'    [ "$(cat $d/size)" = {DISK_SIZE // 512} ] && '
                "      [ -e /sys/class/net/eth0 ] && echo /dev/${d##*/} && exit 0; "
                "  done; sleep 1; "
                "done; exit 1",
            )
            assert result["exit_code"] == 0, (
                f"the guest never saw the disk and NIC: {result['output']['text']!r}"
            )
            disk_device = result["output"]["text"].strip()

            started = time.monotonic()
            result = await exec_when_ready(
                client, vm_id, f"busybox dd if={disk_device} of=/dev/null bs=1M count=4"
            )
            elapsed = time.monotonic() - started
            assert result["exit_code"] == 0, f"dd failed: {result['output']['text']!r}"
            assert elapsed >= 2, f"read 4 MiB at 1 MiB/s in {elapsed:.2f}s"

            address = nic["ip_address"].split("/")[0]
            result = await exec_when_ready(
                client,
                vm_id,
                f"ip addr add {address}/24 dev eth0 && ip link set eth0 up && "
                "ping -c 1 -s 48000 -W 15 10.96.0.1",
            )
            rtt = re.search(r"time=([\d.]+) ms", result["output"]["text"])
            assert rtt, (
                f"exit={result['exit_code']} output={result['output']['text']!r}"
            )
            assert float(rtt.group(1)) >= 1500, (
                f"a 48 KB ping at 16 KiB/s each way took {rtt.group(1)} ms"
            )
        finally:
            await client.delete(f"/vms/{vm_id}")


async def test_vm_disk_limit_is_shared_by_its_disks(client):
    """
    A VM's disk_rate_limiter is one limit for all of its disks: reading 3 MiB
    from each of two disks at once, at 1 MiB/s for the VM, takes as long as
    6 MiB from one disk (about 5 s, the bucket starting full), more than twice
    as long as with a limit per disk.
    """
    test_id = uuid.uuid4().hex[:8]
    async with (
        local_disk(client, f"e2e-rla-{test_id}") as disk_a,
        local_disk(client, f"e2e-rlb-{test_id}") as disk_b,
    ):
        vm_id = await create_vm(
            client,
            f"e2e-hp-vm-{test_id}",
            guest_agent=True,
            disk_rate_limiter=bandwidth_limit(MIB),
        )
        try:
            for disk_id in (disk_a, disk_b):
                await client.post(
                    f"/vms/{vm_id}/disks",
                    json={"storage_object_id": disk_id},
                    expect=201,
                )
            await start_vm(client, vm_id)
            result = await exec_when_ready(
                client, vm_id, "[ -e /dev/vda ] && [ -e /dev/vdb ]"
            )
            assert result["exit_code"] == 0, "the guest doesn't see both disks"

            started = time.monotonic()
            result = await exec_when_ready(
                client,
                vm_id,
                "busybox dd if=/dev/vda of=/dev/null bs=1M count=3 2>/dev/null & "
                "busybox dd if=/dev/vdb of=/dev/null bs=1M count=3 2>/dev/null; wait",
            )
            elapsed = time.monotonic() - started
            assert result["exit_code"] == 0, result
            assert elapsed >= 4, f"read 6 MiB under a shared 1 MiB/s in {elapsed:.2f}s"
        finally:
            await client.delete(f"/vms/{vm_id}")
