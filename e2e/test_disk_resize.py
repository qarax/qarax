"""
E2E tests for disk images on a real Cloud Hypervisor node.

Resize (PUT /vms/{vm_id}/disks/{disk_id}/resize): a raw or qcow2 image
attached to a Shutdown VM, checking the API response and the image's virtual
size on the VM's node, and a raw image of a running VM, checking the guest
sees the new size. Format: a guest can't make its raw disk be opened as qcow2
by writing a qcow2 header to it. Each disk is a per-test image, never a shared
one.
"""

import contextlib
import json
import os
import uuid

import pytest

from helpers import (
    MIB,
    compose_container,
    create_disk,
    create_image_on_nodes,
    create_vm,
    docker,
    exec_when_ready,
    get_host,
    local_pool,
    remove_file_from_nodes,
    start_vm,
    up_hosts,
    wait_for_status,
)


@contextlib.asynccontextmanager
async def vm_with_disk(client, disk_path, image_format, size):
    """A VM with the guest agent, not started, with a disk of its own
    attached: a new size-byte image at disk_path, in a local pool, the image's
    directory, on every UP host. Yields the attached disk; all deleted on exit."""
    pool_dir = os.path.dirname(disk_path)
    name = os.path.basename(pool_dir)
    hosts = await up_hosts(client)
    assert hosts, "No UP hosts available"
    pool_id = await local_pool(client, name, pool_dir, [h["id"] for h in hosts])
    disk_id = vm_id = None
    try:
        create_image_on_nodes(disk_path, size, image_format)
        disk_id = await create_disk(client, name, pool_id, disk_path, size)
        vm_id = await create_vm(client, name, guest_agent=True)
        yield await client.post(
            f"/vms/{vm_id}/disks", json={"storage_object_id": disk_id}, expect=201
        )
    finally:
        if vm_id:
            await client.delete(f"/vms/{vm_id}")
        if disk_id:
            await client.delete(f"/storage-objects/{disk_id}")
        await client.delete(f"/storage-pools/{pool_id}")
        remove_file_from_nodes(disk_path)


async def resize(client, disk, new_size):
    resized = await client.put(
        f"/vms/{disk['vm_id']}/disks/{disk['logical_name']}/resize",
        json={"new_size_bytes": new_size},
    )
    assert resized["size_bytes"] == new_size, (
        f"Expected size_bytes={new_size}, got {resized['size_bytes']}"
    )


@pytest.mark.parametrize("image_format", ["raw", "qcow2"])
@pytest.mark.parametrize("started", [True, False], ids=["shutdown", "never-started"])
async def test_resize_disk_stopped_vm(client, image_format, started):
    """
    Resize a disk attached to a stopped VM: one started and stopped, or one
    never started, which its node doesn't know yet.

    Creates a local pool and a disk backed by a per-test image, then doubles
    the disk. Verifies the returned StorageObject and the image's virtual size
    on the VM's node: for qcow2 that lives in the image header, which growing
    the file alone leaves as it was.
    """
    initial_size = 256 * MIB
    new_size = initial_size * 2
    disk_path = (
        f"/var/lib/qarax/e2e-drs-{uuid.uuid4().hex[:8]}/resize-disk.{image_format}"
    )
    async with vm_with_disk(client, disk_path, image_format, initial_size) as disk:
        vm_id = disk["vm_id"]
        stopped_status = "created"
        if started:
            await start_vm(client, vm_id)
            await client.post(f"/vms/{vm_id}/stop")
            await wait_for_status(client, vm_id, "shutdown")
            stopped_status = "shutdown"

        await resize(client, disk, new_size)

        # The VM stays stopped.
        vm = await client.get(f"/vms/{vm_id}")
        assert vm["status"] == stopped_status, (
            f"VM should remain {stopped_status} after disk resize, got {vm['status']}"
        )

        # The node grew the image, not just the database record.
        address = (await get_host(client, vm["host_id"]))["address"]
        info = docker(
            "exec",
            compose_container(address),
            "qemu-img",
            "info",
            "-f",
            image_format,
            "--output=json",
            disk_path,
        )
        virtual_size = json.loads(info.stdout)["virtual-size"]
        assert virtual_size == new_size, (
            f"Expected {disk_path} on {address} to be {new_size} bytes, "
            f"got {virtual_size}"
        )


async def test_resize_disk_running_vm(client):
    """
    Resize a disk of a running VM: the guest sees the new size without a
    restart, and the VM keeps running.
    """
    initial_size = 256 * MIB
    new_size = initial_size * 2
    disk_path = f"/var/lib/qarax/e2e-drs-{uuid.uuid4().hex[:8]}/resize-disk.raw"
    async with vm_with_disk(client, disk_path, "raw", initial_size) as disk:
        vm_id = disk["vm_id"]
        await start_vm(client, vm_id)

        # The guest's only disk; its size is in 512-byte sectors.
        size_in_guest = "cat /sys/block/vda/size"
        result = await exec_when_ready(client, vm_id, size_in_guest)
        assert result["output"]["text"].strip() == str(initial_size // 512), result

        await resize(client, disk, new_size)

        result = await exec_when_ready(
            client,
            vm_id,
            "for i in 1 2 3 4 5 6 7 8 9 10; do "
            f'  [ "$({size_in_guest})" = {new_size // 512} ] && exit 0; sleep 1; '
            f"done; {size_in_guest}; exit 1",
        )
        assert result["exit_code"] == 0, (
            f"the guest still sees {result['output']['text'].strip()} sectors, "
            f"not {new_size // 512}"
        )
        vm = await client.get(f"/vms/{vm_id}")
        assert vm["status"] == "running", vm["status"]


async def test_guest_cannot_turn_its_raw_disk_into_qcow2(client):
    """
    A guest writes the qcow2 magic over the start of its raw disk; plugged in
    again, the disk is still raw, with the guest's bytes at its start. Its
    format was recorded when the VM first started, before the guest could
    write to it. The node used to read it from the image every time it built
    the disk's config, so it then opened the image as qcow2 with a header the
    guest wrote, one that could claim any size.
    """
    size = 64 * MIB
    disk_path = f"/var/lib/qarax/e2e-drs-{uuid.uuid4().hex[:8]}/planted.raw"
    async with vm_with_disk(client, disk_path, "raw", size) as disk:
        vm_id = disk["vm_id"]
        await start_vm(client, vm_id)

        result = await exec_when_ready(
            client,
            vm_id,
            "printf 'QFI\\373' | busybox dd of=/dev/vda conv=notrunc 2>/dev/null && busybox sync",
        )
        assert result["exit_code"] == 0, result

        await client.delete(f"/vms/{vm_id}/disks/{disk['logical_name']}")
        # Right away: removal returns once the guest has ejected the disk,
        # so its id is free again.
        await client.post(
            f"/vms/{vm_id}/disks",
            json={"storage_object_id": disk["storage_object_id"]},
            expect=201,
        )

        # The guest sees the disk again, its size and first bytes unchanged.
        result = await exec_when_ready(
            client,
            vm_id,
            "for i in 1 2 3 4 5 6 7 8 9 10; do "
            f'  [ "$(cat /sys/block/vda/size 2>/dev/null)" = {size // 512} ] && '
            "    exec busybox od -An -tx1 -N4 /dev/vda; "
            "  sleep 1; "
            "done; exit 1",
        )
        assert result["exit_code"] == 0, f"the guest never saw the disk again: {result}"
        output = result["output"]["text"]
        assert output.split() == ["51", "46", "49", "fb"], output
