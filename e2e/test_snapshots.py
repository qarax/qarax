"""
E2E tests for VM snapshot support.

These tests verify snapshot lifecycle against a real Cloud Hypervisor VM:
- Creating a snapshot of a running VM (pause → snapshot → resume)
- Listing snapshots for a VM
- Snapshot record persists with status 'ready' after success
- Restoring a stopped VM from a snapshot
- Deleting a snapshot removes its backup record and its data on the node
- A restore brings back the VM's disk as it was at the snapshot (Cloud
  Hypervisor and Firecracker), and a VM with a disk a snapshot can't capture
  isn't snapshotted
"""

import uuid

import pytest
import pytest_asyncio

from helpers import (
    NODE_CONTAINER_PREFIX,
    Api,
    create_vm,
    exec_when_ready,
    local_pool,
    path_exists_in_any,
    read_disk_marker,
    running_vm_with_disk,
    start_vm,
    up_hosts,
    wait_for_status,
    write_disk_marker,
)

VM_OPERATION_TIMEOUT = 60


@pytest_asyncio.fixture(scope="module", loop_scope="module")
async def snapshot_storage_pool():
    """Create a local storage pool for snapshot tests and attach it to the host."""
    async with Api() as client:
        hosts = await up_hosts(client)
        assert hosts, "No UP hosts registered"
        pool_id = await local_pool(
            client,
            f"e2e-snapshot-pool-{uuid.uuid4().hex[:8]}",
            "/var/lib/qarax/snapshots",
            [hosts[0]["id"]],
        )
        yield pool_id
        await client.delete(f"/storage-pools/{pool_id}")


async def test_snapshot_full_lifecycle(client, snapshot_storage_pool):
    """
    Full snapshot lifecycle with a real running VM:
    create VM → start → create snapshot → verify ready → list → stop → delete.
    """
    vm_id = await create_vm(client, "e2e-snap-lifecycle")
    try:
        await start_vm(client, vm_id, timeout=VM_OPERATION_TIMEOUT)

        # Create a snapshot
        snapshot = await client.post(f"/vms/{vm_id}/snapshots", json={}, expect=201)
        assert snapshot["vm_id"] == vm_id
        assert snapshot["status"] == "ready"
        assert snapshot["storage_object_id"] is not None

        # List snapshots — should show the one we just created
        snapshots = await client.get(f"/vms/{vm_id}/snapshots")
        assert len(snapshots) == 1, f"Expected 1 snapshot, got {len(snapshots)}"
        assert snapshots[0]["id"] == snapshot["id"]
        assert snapshots[0]["status"] == "ready"

        # VM should still be running after snapshot (pause → snapshot → resume)
        vm = await client.get(f"/vms/{vm_id}")
        assert vm["status"] == "running", (
            f"VM should be RUNNING after snapshot, got: {vm['status']}"
        )

        # Stop the VM
        await client.post(f"/vms/{vm_id}/stop")
    finally:
        await client.delete(f"/vms/{vm_id}")


async def test_snapshot_restore(client, snapshot_storage_pool):
    """
    Restore a VM from a snapshot:
    create VM → start → snapshot → stop → restore → verify RUNNING → stop → delete.
    """
    vm_id = await create_vm(client, "e2e-snap-restore")
    try:
        await start_vm(client, vm_id, timeout=VM_OPERATION_TIMEOUT)

        # Create a snapshot
        snapshot = await client.post(f"/vms/{vm_id}/snapshots", json={}, expect=201)
        assert snapshot["status"] == "ready"

        # Stop the VM
        await client.post(f"/vms/{vm_id}/stop")
        await wait_for_status(client, vm_id, "shutdown", timeout=VM_OPERATION_TIMEOUT)

        # Restore from snapshot
        restored_vm = await client.post(
            f"/vms/{vm_id}/restore", json={"snapshot_id": snapshot["id"]}
        )
        assert restored_vm["status"] == "running", (
            f"Expected RUNNING after restore, got: {restored_vm['status']}"
        )

        # Stop before cleanup
        await client.post(f"/vms/{vm_id}/stop")
    finally:
        await client.delete(f"/vms/{vm_id}")


async def test_snapshot_delete_removes_its_data(client, snapshot_storage_pool):
    vm_id = await create_vm(client, f"e2e-snap-delete-{uuid.uuid4().hex[:8]}")
    try:
        await start_vm(client, vm_id, timeout=VM_OPERATION_TIMEOUT)

        snapshot = await client.post(
            f"/vms/{vm_id}/snapshots",
            json={"storage_pool_id": snapshot_storage_pool},
            expect=201,
        )
        assert snapshot["status"] == "ready"
        storage_object = f"/storage-objects/{snapshot['storage_object_id']}"
        snapshot_dir = (await client.get(storage_object))["config"]["path"]
        assert path_exists_in_any(NODE_CONTAINER_PREFIX, snapshot_dir)

        await client.delete(f"/vms/{vm_id}/snapshots/{snapshot['id']}")

        assert await client.get(f"/vms/{vm_id}/snapshots") == []
        backups = (await client.get("/backups?backup_type=vm"))["items"]
        assert all(b["snapshot_id"] != snapshot["id"] for b in backups)
        await client.get(storage_object, expect=404)
        assert not path_exists_in_any(NODE_CONTAINER_PREFIX, snapshot_dir)
    finally:
        await client.delete(f"/vms/{vm_id}")


@pytest.mark.parametrize("hypervisor", ["cloud_hv", "firecracker"])
async def test_restore_brings_back_the_disk(client, hypervisor):
    """
    A restore puts the VM's disk back as it was at the snapshot, with its
    memory: over a disk the guest wrote to since, the guest's page cache and
    filesystems wouldn't match what's on it. The guest writes a marker to its
    disk, the VM is snapshotted, the guest overwrites the marker and the VM
    stops; once restored, the guest reads the first marker off the disk, past
    its page cache.

    Before that, the stopped VM is forked from the snapshot: the fork continues
    from it, with its own copy of the disk as it was.
    """
    async with running_vm_with_disk(client, hypervisor, "raw") as vm_id:
        before = await exec_when_ready(client, vm_id, write_disk_marker("before"))
        assert before["exit_code"] == 0, before

        snapshot = await client.post(f"/vms/{vm_id}/snapshots", json={}, expect=201)
        assert snapshot["status"] == "ready"

        result = await exec_when_ready(client, vm_id, write_disk_marker("after!"))
        assert result["exit_code"] == 0, result
        await client.post(f"/vms/{vm_id}/stop")
        await wait_for_status(client, vm_id, "shutdown", timeout=VM_OPERATION_TIMEOUT)

        (fork,) = await client.post(
            f"/vms/{vm_id}/fork", json={"snapshot_id": snapshot["id"]}, expect=201
        )
        try:
            assert fork["status"] == "running"
            assert fork["forked_at_step"] == snapshot["journal_step"]
            # Its guest agent has run what the source's had at the snapshot.
            processes = await client.get(f"/vms/{fork['id']}/processes")
            assert before["id"] == max(p["id"] for p in processes["items"]), processes
            result = await exec_when_ready(client, fork["id"], read_disk_marker(6))
            assert result["exit_code"] == 0, result
            assert result["output"]["text"] == "before", result["output"]["text"]
            result = await exec_when_ready(
                client, fork["id"], write_disk_marker("forked")
            )
            assert result["exit_code"] == 0, result
        finally:
            await client.delete(f"/vms/{fork['id']}")

        restored = await client.post(
            f"/vms/{vm_id}/restore", json={"snapshot_id": snapshot["id"]}
        )
        assert restored["status"] == "running"
        steps = (await client.get(f"/vms/{vm_id}/journal"))["items"]
        assert steps[-1]["call"] == {
            "kind": "restore",
            "snapshot_id": snapshot["id"],
            "journal_step": snapshot["journal_step"],
        }
        result = await exec_when_ready(client, vm_id, read_disk_marker(6))
        assert result["exit_code"] == 0, result
        assert result["output"]["text"] == "before", result["output"]["text"]


@pytest.mark.parametrize("hypervisor", ["cloud_hv", "firecracker"])
async def test_a_snapshot_leaves_a_paused_vm_paused(client, hypervisor):
    """
    A snapshot pauses a running VM for as long as it takes and resumes it. A
    VM that was paused already is snapshotted as it is and stays paused, on
    its node too, until it is resumed.
    """
    async with running_vm_with_disk(client, hypervisor, "raw") as vm_id:
        await client.post(f"/vms/{vm_id}/pause")

        snapshot = await client.post(f"/vms/{vm_id}/snapshots", json={}, expect=201)
        assert snapshot["status"] == "ready"

        # The metrics carry the status the VM's node reports.
        metrics = await client.get(f"/vms/{vm_id}/metrics")
        assert metrics["status"] == "paused", metrics
        vm = await client.get(f"/vms/{vm_id}")
        assert vm["status"] == "paused", vm

        await client.post(f"/vms/{vm_id}/resume")
        result = await exec_when_ready(client, vm_id, "true")
        assert result["exit_code"] == 0, result


async def test_a_vm_with_a_qcow2_disk_is_not_snapshotted(client):
    """
    Cloud Hypervisor keeps a qcow2 disk's metadata in memory and writes it to
    the image when the guest flushes the disk, so a copy taken while the VM is
    paused could miss what the guest wrote. Such a snapshot is refused, not
    taken without the disk, and the VM keeps running.
    """
    async with running_vm_with_disk(client, "cloud_hv", "qcow2") as vm_id:
        error = await client.post(f"/vms/{vm_id}/snapshots", json={}, expect=422)
        assert "qcow2" in error["message"], error
        vm = await client.get(f"/vms/{vm_id}")
        assert vm["status"] == "running"
