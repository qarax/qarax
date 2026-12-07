"""
E2E tests for the top-level backup API.

These tests cover:
- VM backup create/list/get/restore through /backups
- Control-plane database backup/restore through /backups
- Backup deletion, including removal of the stored snapshot / dump
- VM deletion removing the VM's backups and their snapshots
- A database restore keeping the database backups' records
- A VM backup copied to a pool on another host over NBD, file for file and
  with its disk's holes kept, and a VM restored from a copy of its backup
"""

import shlex
import uuid

import pytest_asyncio

from helpers import (
    MIB,
    NODE_CONTAINER_PREFIX,
    Api,
    compose_container,
    create_vm,
    docker,
    exec_when_ready,
    local_pool,
    path_exists_in_any,
    read_disk_marker,
    running_vm_with_disk,
    start_vm,
    up_hosts,
    wait_for_job,
    wait_for_status,
    write_disk_marker,
)

VM_OPERATION_TIMEOUT = 60


async def _vm_backup(client, vm_id, pool_id, name):
    """A backup of the VM, in pool_id."""
    return await client.post(
        "/backups",
        json={
            "backup_type": "vm",
            "vm_id": vm_id,
            "storage_pool_id": pool_id,
            "name": name,
        },
        expect=201,
    )


async def _database_backup(client, pool_id, name):
    """A backup of the control plane's database, in pool_id."""
    return await client.post(
        "/backups",
        json={"backup_type": "database", "storage_pool_id": pool_id, "name": name},
        expect=201,
    )


async def _pool_on(client, host_id, name):
    """A Local pool of this name, in a directory of the same name."""
    return await local_pool(client, name, f"/var/lib/qarax/{name}", [host_id])


async def _backup_data_path(client, backup):
    storage_object = await client.get(f"/storage-objects/{backup['storage_object_id']}")
    return storage_object["config"]["path"]


async def _assert_backup_deleted(client, backup):
    await client.delete(f"/backups/{backup['id']}")
    await client.get(f"/backups/{backup['id']}", expect=404)
    await client.get(f"/storage-objects/{backup['storage_object_id']}", expect=404)


@pytest_asyncio.fixture(scope="module", loop_scope="module")
async def backup_storage_pool():
    """Create a local storage pool backed by the control-plane filesystem."""
    async with Api() as client:
        hosts = await up_hosts(client)
        assert hosts, "No UP hosts registered"
        pool_id = await local_pool(
            client,
            f"e2e-backup-pool-{uuid.uuid4().hex[:8]}",
            "/tmp/qarax-e2e-backups",
            [hosts[0]["id"]],
        )
        yield pool_id
        await client.delete(f"/storage-pools/{pool_id}")


async def test_vm_backup_lifecycle(client, backup_storage_pool):
    vm_id = await create_vm(client, f"e2e-backup-vm-{uuid.uuid4().hex[:8]}")
    backup = None
    try:
        await start_vm(client, vm_id, timeout=VM_OPERATION_TIMEOUT)

        backup = await _vm_backup(
            client, vm_id, backup_storage_pool, f"e2e-vm-backup-{uuid.uuid4().hex[:8]}"
        )
        assert backup["backup_type"] == "vm"
        assert backup["status"] == "ready"
        assert backup["vm_id"] == vm_id
        assert backup["snapshot_id"] is not None

        backups = (await client.get(f"/backups?name={backup['name']}"))["items"]
        assert [b["id"] for b in backups] == [backup["id"]]

        assert (await client.get(f"/backups/{backup['id']}"))["id"] == backup["id"]

        await client.post(f"/vms/{vm_id}/stop")
        await wait_for_status(client, vm_id, "shutdown", timeout=VM_OPERATION_TIMEOUT)

        restored = await client.post(f"/backups/{backup['id']}/restore")
        assert restored["backup_id"] == backup["id"]
        assert restored["vm_id"] == vm_id

        await wait_for_status(client, vm_id, "running", timeout=VM_OPERATION_TIMEOUT)
        await client.post(f"/vms/{vm_id}/stop")
    finally:
        # Before the VM: deleting it cascades the backup row away and would
        # leave the snapshot behind (and block the pool fixture's cleanup).
        if backup is not None:
            await client.delete(f"/backups/{backup['id']}")
        await client.delete(f"/vms/{vm_id}")


async def test_database_backup_restore(client, backup_storage_pool):
    before_name = f"e2e-before-backup-{uuid.uuid4().hex[:8]}"
    after_name = f"e2e-after-backup-{uuid.uuid4().hex[:8]}"

    before_id = await client.post(
        "/instance-types",
        json={
            "name": before_name,
            "boot_vcpus": 1,
            "max_vcpus": 1,
            "memory_size": 256 * MIB,
        },
        expect=201,
    )
    try:
        backup = await _database_backup(
            client, backup_storage_pool, f"e2e-db-backup-{uuid.uuid4().hex[:8]}"
        )
        assert backup["backup_type"] == "database"
        assert backup["status"] == "ready"

        after_id = await client.post(
            "/instance-types",
            json={
                "name": after_name,
                "boot_vcpus": 1,
                "max_vcpus": 1,
                "memory_size": 512 * MIB,
            },
            expect=201,
        )

        later = await _database_backup(
            client, backup_storage_pool, f"e2e-db-backup-later-{uuid.uuid4().hex[:8]}"
        )

        restored = await client.post(f"/backups/{backup['id']}/restore")
        assert restored["backup_id"] == backup["id"]
        assert restored["backup_type"] == "database"
        assert restored["database_name"] == "qarax"

        restored_before = await client.get(f"/instance-types/{before_id}")
        assert restored_before["name"] == before_name

        await client.get(f"/instance-types/{after_id}", expect=404)

        # The dumps are outside the database, so the restore keeps the
        # backups' records: the restored one, which the dump predates,
        # and a later one. Deleting them removes their dumps.
        for kept in (backup, later):
            dump_path = await _backup_data_path(client, kept)
            await _assert_backup_deleted(client, kept)
            assert not path_exists_in_any("e2e-qarax-1", dump_path)
    finally:
        await client.delete(f"/instance-types/{before_id}")


async def test_vm_backup_delete_removes_snapshot(client, backup_storage_pool):
    vm_id = await create_vm(client, f"e2e-backup-del-vm-{uuid.uuid4().hex[:8]}")
    try:
        await start_vm(client, vm_id, timeout=VM_OPERATION_TIMEOUT)

        backup = await _vm_backup(
            client,
            vm_id,
            backup_storage_pool,
            f"e2e-vm-backup-del-{uuid.uuid4().hex[:8]}",
        )
        snapshot_dir = await _backup_data_path(client, backup)
        assert path_exists_in_any(NODE_CONTAINER_PREFIX, snapshot_dir)

        await _assert_backup_deleted(client, backup)
        assert not path_exists_in_any(NODE_CONTAINER_PREFIX, snapshot_dir)
    finally:
        await client.delete(f"/vms/{vm_id}")


async def test_database_backup_delete_removes_dump(client, backup_storage_pool):
    backup = await _database_backup(
        client, backup_storage_pool, f"e2e-db-backup-del-{uuid.uuid4().hex[:8]}"
    )

    dump_path = await _backup_data_path(client, backup)
    assert path_exists_in_any("e2e-qarax-1", dump_path)

    await _assert_backup_deleted(client, backup)
    assert not path_exists_in_any("e2e-qarax-1", dump_path)


async def test_vm_delete_removes_its_backups(client, backup_storage_pool):
    vm_id = await create_vm(client, f"e2e-backup-vm-del-{uuid.uuid4().hex[:8]}")
    try:
        await start_vm(client, vm_id, timeout=VM_OPERATION_TIMEOUT)
        backup = await _vm_backup(
            client,
            vm_id,
            backup_storage_pool,
            f"e2e-vm-backup-vm-del-{uuid.uuid4().hex[:8]}",
        )
        snapshot_dir = await _backup_data_path(client, backup)
        assert path_exists_in_any(NODE_CONTAINER_PREFIX, snapshot_dir)

        await client.post(f"/vms/{vm_id}/stop")
    finally:
        # The delete under test, and the cleanup when the test fails before it.
        await client.delete(f"/vms/{vm_id}")

    await client.get(f"/backups/{backup['id']}", expect=404)
    await client.get(f"/storage-objects/{backup['storage_object_id']}", expect=404)
    assert not path_exists_in_any(NODE_CONTAINER_PREFIX, snapshot_dir)


async def _backup_and_copy(client, vm_id, from_pool, to_pool, copy_name):
    """Back the VM up into from_pool and copy the backup to to_pool; returns
    the backup and its copy."""
    backup = await _vm_backup(client, vm_id, from_pool, f"{copy_name}-original")

    accepted = await client.post(
        f"/backups/{backup['id']}/copy",
        json={"storage_pool_id": to_pool, "name": copy_name},
        expect=202,
    )
    await wait_for_job(client, accepted["job_id"])
    (copy,) = (await client.get(f"/backups?name={copy_name}"))["items"]
    assert copy["status"] == "ready", copy
    assert copy["vm_id"] == vm_id
    assert copy["id"] != backup["id"]
    return backup, copy


def _digests(container, directory):
    """sha256 of each file under directory in container, by its path there."""
    script = f"cd {shlex.quote(directory)} && find . -type f -exec sha256sum {{}} +"
    lines = docker("exec", container, "sh", "-c", script).stdout.splitlines()
    return {path: digest for digest, path in (line.split(maxsplit=1) for line in lines)}


async def test_vm_backup_copies_to_another_host(client, two_hosts):
    """
    A VM backup copied to a pool on another host arrives whole: each of its
    files, the copy of the VM's disk among them, is the same on that host's
    node as on the one that took it, and the disk's holes stayed holes.
    """
    test_id = uuid.uuid4().hex[:8]
    hosts = {h["id"]: h for h in (await client.get("/hosts"))["items"]}
    from_pool = to_pool = None
    try:
        async with running_vm_with_disk(client, "cloud_hv", "raw") as vm_id:
            result = await exec_when_ready(client, vm_id, write_disk_marker("backup"))
            assert result["exit_code"] == 0, result
            host_id = (await client.get(f"/vms/{vm_id}"))["host_id"]
            (other,) = [h for h in two_hosts if h != host_id]
            from_pool = await _pool_on(client, host_id, f"e2e-bcopy-from-{test_id}")
            to_pool = await _pool_on(client, other, f"e2e-bcopy-to-{test_id}")

            backup, copy = await _backup_and_copy(
                client, vm_id, from_pool, to_pool, f"e2e-bcopy-{test_id}"
            )

            source = _digests(
                compose_container(hosts[host_id]["address"]),
                await _backup_data_path(client, backup),
            )
            copy_dir = await _backup_data_path(client, copy)
            target_node = compose_container(hosts[other]["address"])
            assert "./disks/0.img" in source and "./disks.json" in source, source
            assert _digests(target_node, copy_dir) == source
            # 64 MiB of disk, of which the guest wrote a marker.
            allocated = docker(
                "exec", target_node, "du", "-k", f"{copy_dir}/disks/0.img"
            )
            assert int(allocated.stdout.split()[0]) < 16 * 1024, allocated.stdout
    finally:
        # After the VM, whose deletion deletes its backups.
        for pool_id in (from_pool, to_pool):
            if pool_id:
                await client.delete(f"/storage-pools/{pool_id}")


async def test_a_vm_restores_from_a_copy_of_its_backup(client):
    """
    A copy is a backup of its own: with the original deleted, restoring the VM
    from the copy brings back its disk as it was when the backup was taken.
    """
    test_id = uuid.uuid4().hex[:8]
    from_pool = to_pool = None
    try:
        async with running_vm_with_disk(client, "cloud_hv", "raw") as vm_id:
            result = await exec_when_ready(client, vm_id, write_disk_marker("before"))
            assert result["exit_code"] == 0, result
            host_id = (await client.get(f"/vms/{vm_id}"))["host_id"]
            from_pool = await _pool_on(client, host_id, f"e2e-brest-from-{test_id}")
            to_pool = await _pool_on(client, host_id, f"e2e-brest-to-{test_id}")
            backup, copy = await _backup_and_copy(
                client, vm_id, from_pool, to_pool, f"e2e-brest-{test_id}"
            )
            await _assert_backup_deleted(client, backup)

            result = await exec_when_ready(client, vm_id, write_disk_marker("after!"))
            assert result["exit_code"] == 0, result
            await client.post(f"/vms/{vm_id}/stop")
            await wait_for_status(
                client, vm_id, "shutdown", timeout=VM_OPERATION_TIMEOUT
            )

            await client.post(f"/backups/{copy['id']}/restore")
            await wait_for_status(
                client, vm_id, "running", timeout=VM_OPERATION_TIMEOUT
            )
            result = await exec_when_ready(client, vm_id, read_disk_marker(6))
            assert result["exit_code"] == 0, result
            assert result["output"]["text"] == "before", result["output"]["text"]
    finally:
        for pool_id in (from_pool, to_pool):
            if pool_id:
                await client.delete(f"/storage-pools/{pool_id}")
