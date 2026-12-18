"""
E2E tests for Firecracker VMM backend.

These tests verify:
- Hosts report their Firecracker and node versions
- Full FC lifecycle: create → start → pause → resume → stop → delete
- Force-stopping a running FC VM
- Cloud-init seed disk generation and cleanup for FC VMs
- Snapshot/restore for FC VMs
- Hot-attaching a disk to a running FC VM fails without leaving a disk behind

Prerequisites:
- The Firecracker binary must be present at /usr/local/bin/firecracker on the
  qarax-node host (installed in the e2e Dockerfile).
- The same vmlinux and test-initramfs used by Cloud Hypervisor tests are reused.
"""

import time
import uuid

import pytest
import pytest_asyncio

from helpers import (
    Api,
    MIB,
    NODE_CONTAINER_PREFIX,
    NODE_RUNTIME_DIR,
    compose_container,
    create_vm,
    docker,
    exec_when_ready,
    get_host,
    local_pool,
    path_exists_in_any,
    start_vm,
    up_hosts,
    vm_status,
    wait_for_status,
)

# qarax-node's --graceful-stop-timeout-secs default.
GRACEFUL_STOP_TIMEOUT_SECS = 30
# create_vm fields of a Firecracker VM: 128 MiB, FC is lightweight.
FC_VM = {"hypervisor": "firecracker", "memory_size": 128 * MIB}


@pytest_asyncio.fixture(scope="module", loop_scope="module")
async def fc_snapshot_storage_pool():
    """Create a local storage pool for FC snapshot tests and attach it to a UP host."""
    async with Api() as client:
        hosts = await up_hosts(client)
        assert hosts, "No UP hosts registered"
        pool_id = await local_pool(
            client,
            f"e2e-fc-snapshot-pool-{uuid.uuid4().hex[:8]}",
            "/var/lib/qarax/snapshots",
            [hosts[0]["id"]],
        )
        yield pool_id
        await client.delete(f"/storage-pools/{pool_id}")


async def test_host_reports_firecracker_version(client, two_hosts):
    """Initialized e2e hosts report their Firecracker and node versions through the REST API."""
    for host_id in two_hosts:
        host = await get_host(client, host_id)
        assert host.get("firecracker_version"), (
            f"Host {host['name']} should report a Firecracker version"
        )
        assert host.get("node_version"), (
            f"Host {host['name']} should report node_version after init"
        )
        # The e2e nodes are built from the same tree as the control plane.
        assert host["update_available"] is False, (
            f"Host {host['name']} runs node {host['node_version']}, which the control "
            "plane considers out of date"
        )


async def test_fc_vm_full_lifecycle(client):
    """Full Firecracker lifecycle: create → start → pause → resume → stop → start → delete.

    A microVM can't boot twice, so the second start runs on a fresh Firecracker process.
    """
    vm_id = await create_vm(client, "e2e-fc-lifecycle", **FC_VM)
    try:
        vm = await client.get(f"/vms/{vm_id}")
        assert vm["hypervisor"] == "firecracker"
        assert vm["status"] == "created"

        await start_vm(client, vm_id)

        await client.post(f"/vms/{vm_id}/pause")
        await wait_for_status(client, vm_id, "paused")

        await client.post(f"/vms/{vm_id}/resume")
        await wait_for_status(client, vm_id, "running")

        # Stop (soft)
        await client.post(f"/vms/{vm_id}/stop")
        assert await vm_status(client, vm_id) == "shutdown"

        # Start again
        await start_vm(client, vm_id)
    finally:
        await client.delete(f"/vms/{vm_id}")


def _firecracker_processes(container, vm_id):
    """Command lines of the Firecracker processes for vm_id in container."""
    cmdlines = docker(
        "exec",
        container,
        "sh",
        "-c",
        'for p in /proc/[0-9]*; do tr "\\0" " " < "$p/cmdline"; echo; done 2>/dev/null',
    ).stdout.splitlines()
    return [c for c in cmdlines if "firecracker" in c and f"{vm_id}.fc.sock" in c]


@pytest.mark.parametrize("guest_agent", [True, False], ids=["agent", "no-agent"])
async def test_fc_stop_ends_the_vm(client, guest_agent):
    """Stopping a Firecracker VM ends it: no Firecracker process is left.

    With the guest agent the guest shuts itself down, well inside the graceful
    stop timeout; without it the VMM is killed. Stop used to send Ctrl+Alt+Del,
    which the guest kernel has no driver for, and report the VM stopped while
    it kept running.
    """
    vm_id = await create_vm(
        client, f"e2e-fc-stop-{uuid.uuid4().hex[:6]}", guest_agent=guest_agent, **FC_VM
    )
    try:
        vm = await start_vm(client, vm_id)
        if guest_agent:
            # Up, so it can take the shutdown request.
            await exec_when_ready(client, vm_id, "true")
        container = compose_container(
            (await get_host(client, vm["host_id"]))["address"]
        )
        assert _firecracker_processes(container, vm_id), "no Firecracker process"

        started = time.monotonic()
        await client.post(f"/vms/{vm_id}/stop")
        elapsed = time.monotonic() - started

        assert await vm_status(client, vm_id) == "shutdown"
        assert not _firecracker_processes(container, vm_id), (
            "the VM's Firecracker process outlived its stop"
        )
        assert elapsed < GRACEFUL_STOP_TIMEOUT_SECS - 10, f"stop took {elapsed:.1f}s"
        if guest_agent:
            logs = docker("logs", container, check=False)
            assert f"FC: VM {vm_id} guest shut down" in logs.stdout + logs.stderr, (
                "the guest was killed, not shut down"
            )
    finally:
        await client.delete(f"/vms/{vm_id}")


async def test_fc_disk_rate_limit_throttles_reads(client):
    """A Firecracker drive attached with a bandwidth limit is throttled:
    reading 4 MiB at 1 MiB/s takes seconds, where it otherwise takes
    milliseconds (the bucket starts full, so the first MiB is free)."""
    test_id = uuid.uuid4().hex[:8]
    vm_id = await create_vm(client, f"e2e-fc-rl-{test_id}", guest_agent=True, **FC_VM)
    pool_id = disk_id = None
    try:
        vm = await client.get(f"/vms/{vm_id}")
        pool_id = await local_pool(
            client,
            f"e2e-fc-rl-pool-{test_id}",
            f"/var/lib/qarax/e2e-fc-rl-{test_id}",
            [vm["host_id"]],
        )
        disk = await client.post(
            f"/storage-pools/{pool_id}/disks",
            json={"name": f"e2e-fc-rl-disk-{test_id}", "size_bytes": 16 * MIB},
            expect=201,
        )
        disk_id = disk["storage_object_id"]
        # Firecracker drives can't be hotplugged: attached before the start.
        await client.post(
            f"/vms/{vm_id}/disks",
            json={
                "storage_object_id": disk_id,
                "rate_limiter": {"bandwidth": {"size": MIB, "refill_time": 1000}},
            },
            expect=201,
        )
        await start_vm(client, vm_id)
        result = await exec_when_ready(client, vm_id, "[ -e /dev/vda ]")
        assert result["exit_code"] == 0, "the guest doesn't see the drive"

        started = time.monotonic()
        result = await exec_when_ready(
            client, vm_id, "busybox dd if=/dev/vda of=/dev/null bs=1M count=4"
        )
        elapsed = time.monotonic() - started
        assert result["exit_code"] == 0, f"dd failed: {result['output']['text']!r}"
        assert elapsed >= 2, f"read 4 MiB at 1 MiB/s in {elapsed:.2f}s"
    finally:
        await client.delete(f"/vms/{vm_id}")
        if disk_id:
            await client.delete(f"/storage-objects/{disk_id}")
        if pool_id:
            await client.delete(f"/storage-pools/{pool_id}")


async def test_fc_vm_force_stop(client):
    """Force-stop a running Firecracker VM, then start it again."""
    vm_id = await create_vm(client, "e2e-fc-force-stop", **FC_VM)
    try:
        await start_vm(client, vm_id)
        await client.post(f"/vms/{vm_id}/force-stop")
        assert await vm_status(client, vm_id) == "shutdown"
        await start_vm(client, vm_id)
    finally:
        await client.delete(f"/vms/{vm_id}")


async def test_fc_cloud_init(client):
    """The node writes a cloud-init seed image for the FC VM and removes it with the VM."""
    user_data = """\
#cloud-config
runcmd:
  - echo "fc cloud-init e2e test" > /tmp/fc-cloud-init-ran
"""
    meta_data = "instance-id: e2e-fc-cloud-init\nlocal-hostname: e2e-fc-vm\n"

    vm_id = await create_vm(
        client,
        "e2e-fc-cloud-init",
        cloud_init_user_data=user_data,
        cloud_init_meta_data=meta_data,
        **FC_VM,
    )
    # qarax-node/src/firecracker/helpers.rs: cloud_init_seed_path
    seed_path = f"{NODE_RUNTIME_DIR}/{vm_id}-fc-cidata.img"

    try:
        # Start the VM — it should boot with the cidata seed attached
        await start_vm(client, vm_id)
        assert path_exists_in_any(NODE_CONTAINER_PREFIX, seed_path), (
            f"cloud-init seed image {seed_path} not found on any node"
        )
    finally:
        await client.delete(f"/vms/{vm_id}")

    assert not path_exists_in_any(NODE_CONTAINER_PREFIX, seed_path), (
        f"cloud-init seed image {seed_path} should be removed with the VM"
    )


async def test_fc_vm_snapshot_restore(client, fc_snapshot_storage_pool):
    """Snapshot a paused FC VM and restore it."""
    vm_id = await create_vm(client, "e2e-fc-snapshot", **FC_VM)
    try:
        # Start and pause (FC requires paused state for snapshot)
        await start_vm(client, vm_id)
        await client.post(f"/vms/{vm_id}/pause")
        await wait_for_status(client, vm_id, "paused")

        snapshot = await client.post(f"/vms/{vm_id}/snapshots", json={}, expect=201)

        # Stop, then restore from created snapshot
        await client.post(f"/vms/{vm_id}/stop")
        await wait_for_status(client, vm_id, "shutdown")

        restored_vm = await client.post(
            f"/vms/{vm_id}/restore", json={"snapshot_id": snapshot["id"]}
        )
        assert restored_vm["status"] == "running"
    finally:
        await client.delete(f"/vms/{vm_id}")


async def test_fc_unsupported_hotplug_returns_error(client):
    """Hot-attaching a real disk to a running FC VM fails and leaves no disk behind."""
    test_id = uuid.uuid4().hex[:8]
    vm_id = await create_vm(client, f"e2e-fc-no-hotplug-{test_id}", **FC_VM)
    pool_id = disk_id = None
    try:
        vm = await start_vm(client, vm_id)

        # A real disk in a local pool on the VM's host, so the request
        # passes the control plane's checks and reaches the node.
        pool_id = await local_pool(
            client,
            f"e2e-fc-hotplug-pool-{test_id}",
            f"/var/lib/qarax/e2e-fc-hotplug-{test_id}",
            [vm["host_id"]],
        )
        disk = await client.post(
            f"/storage-pools/{pool_id}/disks",
            json={"name": f"e2e-fc-hotplug-disk-{test_id}", "size_bytes": MIB},
            expect=201,
        )
        disk_id = disk["storage_object_id"]

        response = await client.http.post(
            f"/vms/{vm_id}/disks", json={"storage_object_id": disk_id}
        )
        assert response.status_code >= 400, (
            f"Expected FC disk hotplug to fail, got {response.status_code}: "
            f"{response.text}"
        )

        # The failed hotplug must not leave a disk record on the VM.
        await client.delete(f"/vms/{vm_id}/disks/disk0", expect=404)
        assert await vm_status(client, vm_id) == "running"
    finally:
        await client.delete(f"/vms/{vm_id}")
        if disk_id:
            await client.delete(f"/storage-objects/{disk_id}")
        if pool_id:
            await client.delete(f"/storage-pools/{pool_id}")
