"""
E2E tests for live VM migration, host evacuation and placement policies.

These tests verify VM migration between two qarax-node hosts:
- Migrating a running VM with a disk on a shared NFS pool to the other host
  succeeds (job reaches COMPLETED) and leaves the VM RUNNING on the target
- Evacuating a host moves its VMs off and puts it in maintenance
- Reservation classes, anti-affinity and spread tags steer placement

Live migration requires every disk to be on shared storage — OverlayBD and
local disks are not supported. The migration test creates a shared NFS pool,
attaches it to both hosts and attaches a disk from it before starting the VM.

Prerequisites (provided by docker-compose.yml):
- Two qarax-node instances: qarax-node (port 50051) and qarax-node-2 (port 50051)
- A shared NFS server at nfs-server:/nfs-export
"""

import os
import uuid

import pytest

from helpers import (
    MIB,
    NODE_RUNTIME_DIR,
    compose_container,
    create_vm,
    docker,
    exec_when_ready,
    get_host,
    start_vm,
    wait_for_host_status,
    wait_for_job,
    wait_for_status,
)

NFS_SERVER_HOST = os.getenv("NFS_SERVER_HOST", "nfs-server")
NFS_EXPORT_PATH = os.getenv("NFS_EXPORT_PATH", "/nfs-export")

VM_OPERATION_TIMEOUT = 60
MIGRATION_TIMEOUT = 120


async def _migrate(client, vm_id, target_host_id, **options):
    """Start migrating a VM to target_host_id; return the migration job's id."""
    job = await client.post(
        f"/vms/{vm_id}/migrate",
        json={"target_host_id": target_host_id, **options},
        expect=202,
    )
    return job["job_id"]


async def _set_reservation_class(client, host_id, reservation_class):
    """Set a host's reservation class, clearing its placement labels."""
    await client.put(
        f"/hosts/{host_id}/placement",
        json={"reservation_class": reservation_class, "placement_labels": {}},
    )


# Full live migration test


@pytest.mark.parametrize(
    "options",
    [
        pytest.param(
            {
                "connections": 4,
                "max_downtime_ms": 500,
                "timeout_secs": 300,
                "on_timeout": "finish",
            },
            id="precopy",
        ),
        pytest.param({"memory_mode": "postcopy"}, id="postcopy"),
    ],
)
async def test_live_migration(client, two_hosts, options):
    """
    Full live migration lifecycle, over TLS (the e2e nodes have migration
    certificates), with precopy tuning or postcopy:
    - Create NFS pool, attach to both hosts
    - Create a VM and attach a disk from the NFS pool before its first start
    - Start VM, wait for RUNNING
    - Migrate to the other host, wait for job COMPLETED
    - Assert VM is RUNNING and host_id == target host, and that its guest
      answers there
    """
    host1_id, host2_id = two_hosts
    pool_id = None
    disk_id = None
    vm_id = None
    try:
        # Create a shared NFS storage pool
        pool_id = await client.post(
            "/storage-pools",
            json={
                "name": f"e2e-migrate-nfs-{uuid.uuid4().hex[:6]}",
                "pool_type": "nfs",
                "config": {"url": f"{NFS_SERVER_HOST}:{NFS_EXPORT_PATH}"},
            },
            expect=201,
        )

        # Attach NFS pool to both hosts
        for host_id in (host1_id, host2_id):
            await client.post(
                f"/storage-pools/{pool_id}/hosts", json={"host_id": host_id}, expect=204
            )

        # A blank disk on the NFS share: both nodes open the same file.
        disk = await client.post(
            f"/storage-pools/{pool_id}/disks",
            json={
                "name": f"e2e-migrate-disk-{uuid.uuid4().hex[:6]}",
                "size_bytes": 64 * MIB,
            },
            expect=201,
        )
        disk_id = disk["storage_object_id"]

        vm_id = await create_vm(
            client, f"e2e-live-migrate-{uuid.uuid4().hex[:6]}", guest_agent=True
        )

        # Attached while Created, the disk is part of the VM config at boot.
        await client.post(
            f"/vms/{vm_id}/disks", json={"storage_object_id": disk_id}, expect=201
        )

        vm = await start_vm(client, vm_id, timeout=VM_OPERATION_TIMEOUT)
        source_host_id = vm["host_id"]
        assert source_host_id is not None, "VM should have an assigned host"
        target_host_id = host2_id if source_host_id == host1_id else host1_id

        # Trigger live migration to the other host, and wait for it to complete.
        job_id = await _migrate(client, vm_id, target_host_id, **options)
        await wait_for_job(client, job_id, timeout=MIGRATION_TIMEOUT)

        # Verify VM is RUNNING on the target host
        vm = await client.get(f"/vms/{vm_id}")
        assert vm["status"] == "running", (
            f"Expected RUNNING after migration, got: {vm['status']}"
        )
        assert vm["host_id"] == target_host_id, (
            f"Expected host_id={target_host_id} after migration, got: {vm['host_id']}"
        )
        # The guest itself moved: its agent answers through the target node.
        result = await exec_when_ready(client, vm_id, "echo alive")
        assert result["output"]["text"].strip() == "alive", (
            f"exit={result['exit_code']} output={result['output']['text']!r}"
        )
    finally:
        if vm_id is not None:
            await client.delete(f"/vms/{vm_id}")
        if disk_id is not None:
            await client.delete(f"/storage-objects/{disk_id}")
        if pool_id is not None:
            await client.delete(f"/storage-pools/{pool_id}")


def _vmm_processes(container, vm_id):
    """Command lines of the Cloud Hypervisor processes for vm_id in container."""
    cmdlines = docker(
        "exec",
        container,
        "sh",
        "-c",
        'for p in /proc/[0-9]*; do tr "\\0" " " < "$p/cmdline"; echo; done 2>/dev/null',
    ).stdout.splitlines()
    return [c for c in cmdlines if "cloud-hypervisor" in c and f"{vm_id}.sock" in c]


async def test_failed_migration_leaves_nothing_on_the_destination(client, two_hosts):
    """
    A migration that fails once the destination is receiving keeps the VM
    running on its source and leaves nothing on the destination, so a second
    migration there succeeds. The destination used to keep a Cloud Hypervisor
    and the VM's id, refusing every later migration of it there.

    The failure: a directory where the destination's Cloud Hypervisor puts the
    VM's vsock socket, which the node can't clear, so restoring the VM there
    can't bind it.
    """
    host1_id, host2_id = two_hosts
    vm_id = target = vsock_path = None
    try:
        vm_id = await create_vm(
            client, f"e2e-migrate-fail-{uuid.uuid4().hex[:6]}", guest_agent=True
        )
        vm = await start_vm(client, vm_id, timeout=VM_OPERATION_TIMEOUT)
        source_host_id = vm["host_id"]
        target_host_id = host2_id if source_host_id == host1_id else host1_id
        target = compose_container((await get_host(client, target_host_id))["address"])
        vsock_path = f"{NODE_RUNTIME_DIR}/{vm_id}.vsock"
        docker("exec", target, "mkdir", "-p", vsock_path)

        job_id = await _migrate(client, vm_id, target_host_id)
        # wait_for_job fails with the job's error.
        with pytest.raises(AssertionError, match="send_migration failed"):
            await wait_for_job(client, job_id, timeout=MIGRATION_TIMEOUT)

        # The job fails first, then hands the VM back.
        vm = await wait_for_status(client, vm_id, "running")
        assert vm["host_id"] == source_host_id
        result = await exec_when_ready(client, vm_id, "echo alive")
        assert result["output"]["text"].strip() == "alive", result
        assert not _vmm_processes(target, vm_id), (
            "the failed migration left a Cloud Hypervisor on the destination"
        )

        # Nothing of the VM left there to refuse it.
        docker("exec", target, "rmdir", vsock_path)
        vsock_path = None
        job_id = await _migrate(client, vm_id, target_host_id)
        await wait_for_job(client, job_id, timeout=MIGRATION_TIMEOUT)
        vm = await client.get(f"/vms/{vm_id}")
        assert (vm["status"], vm["host_id"]) == ("running", target_host_id)
    finally:
        if vsock_path is not None:
            docker("exec", target, "rm", "-rf", vsock_path, check=False)
        if vm_id is not None:
            await client.delete(f"/vms/{vm_id}")


async def test_host_evacuation_marks_maintenance_and_avoids_rescheduling(
    client, two_hosts
):
    vm_id = None
    extra_vm_id = None
    source_host_id = None
    try:
        vm_id = await create_vm(client, f"e2e-host-evacuate-{uuid.uuid4().hex[:6]}")
        vm = await start_vm(client, vm_id, timeout=VM_OPERATION_TIMEOUT)
        source_host_id = vm["host_id"]
        assert source_host_id is not None, "VM should have an assigned host"

        job = await client.post(f"/hosts/{source_host_id}/evacuate", expect=202)
        await wait_for_job(client, job["job_id"], timeout=MIGRATION_TIMEOUT)

        await wait_for_host_status(client, source_host_id, "maintenance")
        vm = await wait_for_status(
            client, vm_id, "running", timeout=VM_OPERATION_TIMEOUT
        )
        assert vm["host_id"] != source_host_id, "VM should move off the evacuated host"

        extra_vm_id = await create_vm(
            client, f"e2e-post-evacuate-{uuid.uuid4().hex[:6]}"
        )
        extra_vm = await client.get(f"/vms/{extra_vm_id}")
        assert extra_vm["host_id"] != source_host_id, (
            "maintenance host should be excluded from new scheduling"
        )
    finally:
        if source_host_id is not None:
            await client.patch(f"/hosts/{source_host_id}", json={"status": "up"})
        if vm_id is not None:
            await client.delete(f"/vms/{vm_id}")
        if extra_vm_id is not None:
            await client.delete(f"/vms/{extra_vm_id}")


async def test_scheduler_placement_policy_reservation_anti_affinity_and_spread(
    client, two_hosts
):
    host1_id, host2_id = two_hosts
    reservation_class = f"reserved-{uuid.uuid4().hex[:6]}"
    anti_affinity_tag = f"tenant:red-{uuid.uuid4().hex[:6]}"
    spread_tag = f"spread:web-{uuid.uuid4().hex[:6]}"
    vm_ids = []

    async def placed_vm(name, tags, placement_policy=None):
        """Create a VM, which the scheduler places at once; return its host's id."""
        vm_id = await create_vm(
            client,
            f"e2e-placement-{name}-{uuid.uuid4().hex[:6]}",
            tags=tags,
            placement_policy=placement_policy,
        )
        vm_ids.append(vm_id)
        return (await client.get(f"/vms/{vm_id}"))["host_id"]

    try:
        await _set_reservation_class(client, host1_id, reservation_class)
        await _set_reservation_class(client, host2_id, "general")

        host_id = await placed_vm(
            "reserved",
            [anti_affinity_tag],
            {"reservation_class": reservation_class},
        )
        assert host_id == host1_id, (
            "reservation_class should pin placement to the matching host"
        )

        host_id = await placed_vm(
            "anti", [anti_affinity_tag], {"anti_affinity_tags": [anti_affinity_tag]}
        )
        assert host_id == host2_id, (
            "anti-affinity should avoid the host that already carries the tag"
        )

        await client.patch(f"/hosts/{host2_id}", json={"status": "maintenance"})
        await wait_for_host_status(client, host2_id, "maintenance")

        for _ in range(2):
            host_id = await placed_vm("spread-seed", [spread_tag])
            assert host_id == host1_id, (
                "maintenance host should be excluded from new placement"
            )

        await client.patch(f"/hosts/{host2_id}", json={"status": "up"})
        await wait_for_host_status(client, host2_id, "up")

        host_id = await placed_vm("spread", [spread_tag], {"spread_tags": [spread_tag]})
        assert host_id == host2_id, (
            "spread policy should pick the less-populated host once it is schedulable"
        )
    finally:
        for host_id in (host1_id, host2_id):
            await client.patch(f"/hosts/{host_id}", json={"status": "up"})
            await _set_reservation_class(client, host_id, None)
        for vm_id in vm_ids:
            await client.delete(f"/vms/{vm_id}")


@pytest.mark.parametrize("persistent_upper", [False, True], ids=["tmpfs", "nfs-upper"])
async def test_live_migration_erofs_vm(
    client, two_hosts, bootable_oci_image_ref, persistent_upper
):
    """Cloud Hypervisor EROFS VMs live-migrate between two hosts with either a
    tmpfs upper or a persistent ext4 upper on a shared NFS pool."""
    host1_id, host2_id = two_hosts
    pool_id = None
    vm_id = None
    try:
        extra = {}
        if persistent_upper:
            pool_id = await client.post(
                "/storage-pools",
                json={
                    "name": f"e2e-erofs-mig-nfs-{uuid.uuid4().hex[:6]}",
                    "pool_type": "nfs",
                    "config": {"url": f"{NFS_SERVER_HOST}:{NFS_EXPORT_PATH}"},
                },
                expect=201,
            )
            for host_id in (host1_id, host2_id):
                await client.post(
                    f"/storage-pools/{pool_id}/hosts",
                    json={"host_id": host_id},
                    expect=204,
                )
            extra["persistent_upper_pool_id"] = pool_id
            extra["image_upper_size_bytes"] = 64 * MIB

        created = await client.post(
            "/vms",
            json={
                "name": f"e2e-erofs-mig-{uuid.uuid4().hex[:6]}",
                "hypervisor": "cloud_hv",
                "boot_vcpus": 1,
                "max_vcpus": 1,
                "memory_size": 256 * MIB,
                "image_ref": bootable_oci_image_ref,
                "image_boot": "erofs",
                "guest_agent": True,
                **extra,
            },
            expect=202,
        )
        vm_id = created["vm_id"]
        await wait_for_job(client, created["job_id"], timeout=MIGRATION_TIMEOUT)

        vm = await start_vm(client, vm_id, timeout=VM_OPERATION_TIMEOUT)
        source_host_id = vm["host_id"]
        target_host_id = host2_id if source_host_id == host1_id else host1_id

        marker = f"erofs-migrated-{uuid.uuid4().hex[:8]}"
        write = await exec_when_ready(client, vm_id, f"echo {marker} > /etc/e2e-mig")
        assert write["exit_code"] == 0, write["output"]["text"]

        job_id = await _migrate(client, vm_id, target_host_id)
        await wait_for_job(client, job_id, timeout=MIGRATION_TIMEOUT)

        vm = await client.get(f"/vms/{vm_id}")
        assert vm["status"] == "running", vm
        assert vm["host_id"] == target_host_id, vm

        read = await exec_when_ready(client, vm_id, "cat /etc/e2e-mig")
        assert read["exit_code"] == 0, read["output"]["text"]
        assert read["output"]["text"].strip() == marker
    finally:
        if vm_id is not None:
            await client.delete(f"/vms/{vm_id}")
        if pool_id is not None:
            for obj in (await client.get(f"/storage-objects?pool_id={pool_id}"))[
                "items"
            ]:
                await client.delete(f"/storage-objects/{obj['id']}")
            await client.delete(f"/storage-pools/{pool_id}")
