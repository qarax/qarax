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

import pytest
from qarax_api_client import Client
from qarax_api_client.api.backups import copy as copy_backup
from qarax_api_client.api.hosts import list_ as list_hosts
from qarax_api_client.api.instance_types import create as create_instance_type
from qarax_api_client.api.instance_types import delete as delete_instance_type
from qarax_api_client.api.instance_types import get as get_instance_type
from qarax_api_client.api.storage_pools import attach_host as attach_pool_host
from qarax_api_client.api.storage_pools import create as create_pool
from qarax_api_client.api.storage_pools import delete as delete_pool
from qarax_api_client.api.vms import create as create_vm
from qarax_api_client.api.vms import delete as delete_vm
from qarax_api_client.api.vms import get as get_vm
from qarax_api_client.api.vms import start as start_vm
from qarax_api_client.api.vms import stop as stop_vm
from qarax_api_client.models import (
    HostStatus,
    Hypervisor,
    NewInstanceType,
    NewStoragePool,
    NewVm,
    StoragePoolType,
    VmStatus,
)
from qarax_api_client.models.attach_pool_host_request import AttachPoolHostRequest
from qarax_api_client.models.copy_backup_request import CopyBackupRequest

from helpers import (
    AUTH_HEADERS,
    NODE_CONTAINER_PREFIX,
    QARAX_URL,
    call_api,
    compose_container,
    docker,
    exec_when_ready,
    local_pool,
    path_exists_in_any,
    read_disk_marker,
    running_vm_with_disk,
    wait_for_job,
    wait_for_status,
    write_disk_marker,
)

VM_OPERATION_TIMEOUT = 60


async def _backup_data_path(httpx_client, backup):
    resp = await httpx_client.get(
        f"{QARAX_URL}/v1/storage-objects/{backup['storage_object_id']}"
    )
    assert resp.status_code == 200, resp.text
    return resp.json()["config"]["path"]


async def _assert_backup_deleted(httpx_client, backup):
    resp = await httpx_client.delete(f"{QARAX_URL}/v1/backups/{backup['id']}")
    assert resp.status_code == 204, resp.text
    resp = await httpx_client.get(f"{QARAX_URL}/v1/backups/{backup['id']}")
    assert resp.status_code == 404, resp.text
    resp = await httpx_client.get(
        f"{QARAX_URL}/v1/storage-objects/{backup['storage_object_id']}"
    )
    assert resp.status_code == 404, resp.text


@pytest.fixture
def client():
    return Client(base_url=QARAX_URL, headers=AUTH_HEADERS)


@pytest.fixture(scope="module")
def backup_storage_pool():
    """Create a local storage pool backed by the control-plane filesystem."""
    with Client(base_url=QARAX_URL, headers=AUTH_HEADERS) as c:
        hosts = [h for h in list_hosts.sync(client=c).items if h.status == HostStatus.UP]
        assert hosts, "No UP hosts registered"
        host_id = hosts[0].id

        pool_id_raw = create_pool.sync(
            client=c,
            body=NewStoragePool(
                name=f"e2e-backup-pool-{uuid.uuid4().hex[:8]}",
                pool_type=StoragePoolType.LOCAL,
                config={"path": "/tmp/qarax-e2e-backups"},
            ),
        )
        assert pool_id_raw is not None, "Failed to create backup storage pool"
        pool_id = uuid.UUID(str(pool_id_raw).strip('"'))

        attach_pool_host.sync_detailed(
            client=c,
            pool_id=pool_id,
            body=AttachPoolHostRequest(host_id=host_id),
        )

        yield pool_id

        delete_pool.sync_detailed(client=c, pool_id=pool_id)


@pytest.mark.asyncio
async def test_vm_backup_lifecycle(client, backup_storage_pool):
    async with client as c:
        httpx_client = c.get_async_httpx_client()
        new_vm = NewVm(
            name=f"e2e-backup-vm-{uuid.uuid4().hex[:8]}",
            hypervisor=Hypervisor.CLOUD_HV,
            boot_vcpus=1,
            max_vcpus=1,
            memory_size=256 * 1024 * 1024,
        )
        vm_id = uuid.UUID(str(await create_vm.asyncio(client=c, body=new_vm)).strip('"'))
        backup = None

        try:
            await start_vm.asyncio_detailed(client=c, vm_id=vm_id)
            await wait_for_status(c, vm_id, VmStatus.RUNNING, timeout=VM_OPERATION_TIMEOUT)

            create_resp = await httpx_client.post(
                f"{QARAX_URL}/v1/backups",
                json={
                    "backup_type": "vm",
                    "vm_id": str(vm_id),
                    "storage_pool_id": str(backup_storage_pool),
                    "name": f"e2e-vm-backup-{uuid.uuid4().hex[:8]}",
                },
            )
            assert create_resp.status_code == 201, create_resp.text
            backup = create_resp.json()
            assert backup["backup_type"] == "vm"
            assert backup["status"] == "ready"
            assert backup["vm_id"] == str(vm_id)
            assert backup["snapshot_id"] is not None

            list_resp = await httpx_client.get(
                f"{QARAX_URL}/v1/backups", params={"name": backup["name"]}
            )
            assert list_resp.status_code == 200, list_resp.text
            backups = list_resp.json()["items"]
            assert len(backups) == 1
            assert backups[0]["id"] == backup["id"]

            get_resp = await httpx_client.get(f"{QARAX_URL}/v1/backups/{backup['id']}")
            assert get_resp.status_code == 200, get_resp.text
            assert get_resp.json()["id"] == backup["id"]

            await stop_vm.asyncio_detailed(client=c, vm_id=vm_id)
            await wait_for_status(c, vm_id, VmStatus.SHUTDOWN, timeout=VM_OPERATION_TIMEOUT)

            restore_resp = await httpx_client.post(
                f"{QARAX_URL}/v1/backups/{backup['id']}/restore"
            )
            assert restore_resp.status_code == 200, restore_resp.text
            restored = restore_resp.json()
            assert restored["backup_id"] == backup["id"]
            assert restored["vm_id"] == str(vm_id)

            await wait_for_status(c, vm_id, VmStatus.RUNNING, timeout=VM_OPERATION_TIMEOUT)
            await stop_vm.asyncio_detailed(client=c, vm_id=vm_id)
        finally:
            # Before the VM: deleting it cascades the backup row away and would
            # leave the snapshot behind (and block the pool fixture's cleanup).
            if backup is not None:
                await httpx_client.delete(f"{QARAX_URL}/v1/backups/{backup['id']}")
            await delete_vm.asyncio_detailed(client=c, vm_id=vm_id)


@pytest.mark.asyncio
async def test_database_backup_restore(client, backup_storage_pool):
    async with client as c:
        httpx_client = c.get_async_httpx_client()
        before_name = f"e2e-before-backup-{uuid.uuid4().hex[:8]}"
        after_name = f"e2e-after-backup-{uuid.uuid4().hex[:8]}"

        before_id = await create_instance_type.asyncio(
            client=c,
            body=NewInstanceType(
                name=before_name,
                boot_vcpus=1,
                max_vcpus=1,
                memory_size=256 * 1024 * 1024,
            ),
        )
        assert before_id is not None

        try:
            create_resp = await httpx_client.post(
                f"{QARAX_URL}/v1/backups",
                json={
                    "backup_type": "database",
                    "storage_pool_id": str(backup_storage_pool),
                    "name": f"e2e-db-backup-{uuid.uuid4().hex[:8]}",
                },
            )
            assert create_resp.status_code == 201, create_resp.text
            backup = create_resp.json()
            assert backup["backup_type"] == "database"
            assert backup["status"] == "ready"

            after_id = await create_instance_type.asyncio(
                client=c,
                body=NewInstanceType(
                    name=after_name,
                    boot_vcpus=1,
                    max_vcpus=1,
                    memory_size=512 * 1024 * 1024,
                ),
            )
            assert after_id is not None

            later_resp = await httpx_client.post(
                f"{QARAX_URL}/v1/backups",
                json={
                    "backup_type": "database",
                    "storage_pool_id": str(backup_storage_pool),
                    "name": f"e2e-db-backup-later-{uuid.uuid4().hex[:8]}",
                },
            )
            assert later_resp.status_code == 201, later_resp.text
            later = later_resp.json()

            restore_resp = await httpx_client.post(
                f"{QARAX_URL}/v1/backups/{backup['id']}/restore"
            )
            assert restore_resp.status_code == 200, restore_resp.text
            restored = restore_resp.json()
            assert restored["backup_id"] == backup["id"]
            assert restored["backup_type"] == "database"
            assert restored["database_name"] == "qarax"

            restored_before = await get_instance_type.asyncio(
                client=c, instance_type_id=str(before_id)
            )
            assert restored_before is not None
            assert restored_before.name == before_name

            after_resp = await get_instance_type.asyncio_detailed(
                client=c, instance_type_id=str(after_id)
            )
            assert after_resp.status_code.value == 404, after_resp.content

            # The dumps are outside the database, so the restore keeps the
            # backups' records: the restored one, which the dump predates,
            # and a later one. Deleting them removes their dumps.
            for kept in (backup, later):
                dump_path = await _backup_data_path(httpx_client, kept)
                await _assert_backup_deleted(httpx_client, kept)
                assert not path_exists_in_any("e2e-qarax-1", dump_path)
        finally:
            await delete_instance_type.asyncio_detailed(
                client=c, instance_type_id=str(before_id)
            )


@pytest.mark.asyncio
async def test_vm_backup_delete_removes_snapshot(client, backup_storage_pool):
    async with client as c:
        httpx_client = c.get_async_httpx_client()
        new_vm = NewVm(
            name=f"e2e-backup-del-vm-{uuid.uuid4().hex[:8]}",
            hypervisor=Hypervisor.CLOUD_HV,
            boot_vcpus=1,
            max_vcpus=1,
            memory_size=256 * 1024 * 1024,
        )
        vm_id = uuid.UUID(
            str(await create_vm.asyncio(client=c, body=new_vm)).strip('"')
        )

        try:
            await start_vm.asyncio_detailed(client=c, vm_id=vm_id)
            await wait_for_status(
                c, vm_id, VmStatus.RUNNING, timeout=VM_OPERATION_TIMEOUT
            )

            create_resp = await httpx_client.post(
                f"{QARAX_URL}/v1/backups",
                json={
                    "backup_type": "vm",
                    "vm_id": str(vm_id),
                    "storage_pool_id": str(backup_storage_pool),
                    "name": f"e2e-vm-backup-del-{uuid.uuid4().hex[:8]}",
                },
            )
            assert create_resp.status_code == 201, create_resp.text
            backup = create_resp.json()

            snapshot_dir = await _backup_data_path(httpx_client, backup)
            assert path_exists_in_any(NODE_CONTAINER_PREFIX, snapshot_dir)

            await _assert_backup_deleted(httpx_client, backup)
            assert not path_exists_in_any(NODE_CONTAINER_PREFIX, snapshot_dir)
        finally:
            await stop_vm.asyncio_detailed(client=c, vm_id=vm_id)
            await delete_vm.asyncio_detailed(client=c, vm_id=vm_id)


@pytest.mark.asyncio
async def test_database_backup_delete_removes_dump(client, backup_storage_pool):
    async with client as c:
        httpx_client = c.get_async_httpx_client()
        create_resp = await httpx_client.post(
            f"{QARAX_URL}/v1/backups",
            json={
                "backup_type": "database",
                "storage_pool_id": str(backup_storage_pool),
                "name": f"e2e-db-backup-del-{uuid.uuid4().hex[:8]}",
            },
        )
        assert create_resp.status_code == 201, create_resp.text
        backup = create_resp.json()

        dump_path = await _backup_data_path(httpx_client, backup)
        assert path_exists_in_any("e2e-qarax-1", dump_path)

        await _assert_backup_deleted(httpx_client, backup)
        assert not path_exists_in_any("e2e-qarax-1", dump_path)


@pytest.mark.asyncio
async def test_vm_delete_removes_its_backups(client, backup_storage_pool):
    async with client as c:
        httpx_client = c.get_async_httpx_client()
        new_vm = NewVm(
            name=f"e2e-backup-vm-del-{uuid.uuid4().hex[:8]}",
            hypervisor=Hypervisor.CLOUD_HV,
            boot_vcpus=1,
            max_vcpus=1,
            memory_size=256 * 1024 * 1024,
        )
        vm_id = uuid.UUID(
            str(await create_vm.asyncio(client=c, body=new_vm)).strip('"')
        )
        deleted = False
        try:
            await start_vm.asyncio_detailed(client=c, vm_id=vm_id)
            await wait_for_status(
                c, vm_id, VmStatus.RUNNING, timeout=VM_OPERATION_TIMEOUT
            )
            create_resp = await httpx_client.post(
                f"{QARAX_URL}/v1/backups",
                json={
                    "backup_type": "vm",
                    "vm_id": str(vm_id),
                    "storage_pool_id": str(backup_storage_pool),
                    "name": f"e2e-vm-backup-vm-del-{uuid.uuid4().hex[:8]}",
                },
            )
            assert create_resp.status_code == 201, create_resp.text
            backup = create_resp.json()
            snapshot_dir = await _backup_data_path(httpx_client, backup)
            assert path_exists_in_any(NODE_CONTAINER_PREFIX, snapshot_dir)

            await stop_vm.asyncio_detailed(client=c, vm_id=vm_id)
            resp = await delete_vm.asyncio_detailed(client=c, vm_id=vm_id)
            assert resp.status_code.value == 204, resp.content
            deleted = True

            resp = await httpx_client.get(f"{QARAX_URL}/v1/backups/{backup['id']}")
            assert resp.status_code == 404, resp.text
            resp = await httpx_client.get(
                f"{QARAX_URL}/v1/storage-objects/{backup['storage_object_id']}"
            )
            assert resp.status_code == 404, resp.text
            assert not path_exists_in_any(NODE_CONTAINER_PREFIX, snapshot_dir)
        finally:
            if not deleted:
                await stop_vm.asyncio_detailed(client=c, vm_id=vm_id)
                await delete_vm.asyncio_detailed(client=c, vm_id=vm_id)


async def _backup_and_copy(c, httpx_client, vm_id, from_pool, to_pool, copy_name):
    """Back the VM up into from_pool and copy the backup to to_pool; returns
    the backup and its copy."""
    resp = await httpx_client.post(
        f"{QARAX_URL}/v1/backups",
        json={
            "backup_type": "vm",
            "vm_id": str(vm_id),
            "storage_pool_id": str(from_pool),
            "name": f"{copy_name}-original",
        },
    )
    assert resp.status_code == 201, resp.text
    backup = resp.json()

    accepted = await call_api(
        copy_backup,
        client=c,
        backup_id=uuid.UUID(backup["id"]),
        body=CopyBackupRequest(storage_pool_id=to_pool, name=copy_name),
    )
    await wait_for_job(c, accepted.job_id)
    resp = await httpx_client.get(f"{QARAX_URL}/v1/backups", params={"name": copy_name})
    assert resp.status_code == 200, resp.text
    (copy,) = resp.json()["items"]
    assert copy["status"] == "ready", copy
    assert copy["vm_id"] == str(vm_id)
    assert copy["id"] != backup["id"]
    return backup, copy


def _digests(container, directory):
    """sha256 of each file under directory in container, by its path there."""
    script = f"cd {shlex.quote(directory)} && find . -type f -exec sha256sum {{}} +"
    lines = docker("exec", container, "sh", "-c", script).stdout.splitlines()
    return {path: digest for digest, path in (line.split(maxsplit=1) for line in lines)}


@pytest.mark.asyncio
async def test_vm_backup_copies_to_another_host(client, two_hosts):
    """
    A VM backup copied to a pool on another host arrives whole: each of its
    files, the copy of the VM's disk among them, is the same on that host's
    node as on the one that took it, and the disk's holes stayed holes.
    """
    test_id = uuid.uuid4().hex[:8]
    async with client as c:
        httpx_client = c.get_async_httpx_client()
        hosts = {h.id: h for h in (await call_api(list_hosts, client=c)).items}
        from_pool = to_pool = None
        try:
            async with running_vm_with_disk(c, Hypervisor.CLOUD_HV, "raw") as vm_id:
                result = await exec_when_ready(c, vm_id, write_disk_marker("backup"))
                assert result.exit_code == 0, result
                vm = await call_api(get_vm, client=c, vm_id=vm_id)
                (other,) = [h for h in two_hosts if h != vm.host_id]
                from_pool = await local_pool(
                    c, f"e2e-bcopy-from-{test_id}", f"/var/lib/qarax/e2e-bcopy-from-{test_id}", vm.host_id
                )
                to_pool = await local_pool(
                    c, f"e2e-bcopy-to-{test_id}", f"/var/lib/qarax/e2e-bcopy-to-{test_id}", other
                )

                backup, copy = await _backup_and_copy(
                    c, httpx_client, vm_id, from_pool, to_pool, f"e2e-bcopy-{test_id}"
                )

                source = _digests(
                    compose_container(hosts[vm.host_id].address),
                    await _backup_data_path(httpx_client, backup),
                )
                copy_dir = await _backup_data_path(httpx_client, copy)
                target_node = compose_container(hosts[other].address)
                assert "./disks/0.img" in source and "./disks.json" in source, source
                assert _digests(target_node, copy_dir) == source
                # 64 MiB of disk, of which the guest wrote a marker.
                allocated = docker("exec", target_node, "du", "-k", f"{copy_dir}/disks/0.img")
                assert int(allocated.stdout.split()[0]) < 16 * 1024, allocated.stdout
        finally:
            # After the VM, whose deletion deletes its backups.
            for pool_id in (from_pool, to_pool):
                if pool_id:
                    await httpx_client.delete(f"{QARAX_URL}/v1/storage-pools/{pool_id}")


@pytest.mark.asyncio
async def test_a_vm_restores_from_a_copy_of_its_backup(client):
    """
    A copy is a backup of its own: with the original deleted, restoring the VM
    from the copy brings back its disk as it was when the backup was taken.
    """
    test_id = uuid.uuid4().hex[:8]
    async with client as c:
        httpx_client = c.get_async_httpx_client()
        from_pool = to_pool = None
        try:
            async with running_vm_with_disk(c, Hypervisor.CLOUD_HV, "raw") as vm_id:
                result = await exec_when_ready(c, vm_id, write_disk_marker("before"))
                assert result.exit_code == 0, result
                vm = await call_api(get_vm, client=c, vm_id=vm_id)
                from_pool = await local_pool(
                    c, f"e2e-brest-from-{test_id}", f"/var/lib/qarax/e2e-brest-from-{test_id}", vm.host_id
                )
                to_pool = await local_pool(
                    c, f"e2e-brest-to-{test_id}", f"/var/lib/qarax/e2e-brest-to-{test_id}", vm.host_id
                )
                backup, copy = await _backup_and_copy(
                    c, httpx_client, vm_id, from_pool, to_pool, f"e2e-brest-{test_id}"
                )
                await _assert_backup_deleted(httpx_client, backup)

                result = await exec_when_ready(c, vm_id, write_disk_marker("after!"))
                assert result.exit_code == 0, result
                await stop_vm.asyncio_detailed(client=c, vm_id=vm_id)
                await wait_for_status(c, vm_id, VmStatus.SHUTDOWN, timeout=VM_OPERATION_TIMEOUT)

                resp = await httpx_client.post(f"{QARAX_URL}/v1/backups/{copy['id']}/restore")
                assert resp.status_code == 200, resp.text
                await wait_for_status(c, vm_id, VmStatus.RUNNING, timeout=VM_OPERATION_TIMEOUT)
                result = await exec_when_ready(c, vm_id, read_disk_marker(6))
                assert result.exit_code == 0, result
                assert result.output.text == "before", result.output.text
        finally:
            for pool_id in (from_pool, to_pool):
                if pool_id:
                    await httpx_client.delete(f"{QARAX_URL}/v1/storage-pools/{pool_id}")
