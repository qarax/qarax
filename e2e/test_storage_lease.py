"""
E2E tests for HA failover fenced by the storage lease.

On an NFSv4 pool, the NFS server holds the lock Cloud Hypervisor takes on a
VM's writable disk for the VM's host only while that host renews its NFS lease
(15 s on the e2e server, nfs-entrypoint.sh). So the HA monitor fails such a VM
over from a host it can't reach without anyone confirming the host fenced:
- A host cut off from the control plane alone still runs the VM: its disk stays
  locked, and the VM is left alone.
- A host cut off from its storage too loses its lease: its node kills the VM,
  whose disk is locked no more, and the VM starts on the other host.

The tests cut host1 off with iptables rules in its node container's network
namespace, so they must run against the standard e2e compose project.
"""

import asyncio
import contextlib
import os
import time
import uuid

from helpers import (
    MIB,
    compose_container,
    create_vm,
    docker,
    node_has_vm,
    start_vm,
    streamed_transitions,
    wait_for_host_status,
    wait_for_status,
)

NFS_URL = (
    f"{os.getenv('NFS_SERVER_HOST', 'nfs-server')}:{os.getenv('NFS_EXPORT_PATH', '/')}"
)
# The resource monitor marks an unreachable host DOWN on its next 30s tick, so
# waiting exactly one period can miss it.
HOST_DOWN_TIMEOUT = 60
# And back up on the tick after it answers, its NFS pool still mounted.
HOST_UP_TIMEOUT = 60
# The HA grace period and tick (5 s each in docker-compose.yml), the NFS
# server's lease, and a start.
FAILOVER_TIMEOUT = 60
# The HA grace period and three HA ticks: long enough for a failover that
# didn't look at the lock to have started.
LOCKED_WAIT = 20
# The VM monitor's tick (30 s), which brings a VM back from unknown.
VM_MONITOR_TIMEOUT = 60
# Drops what the control plane sends the node's gRPC port, but not the
# container's own health check of it.
FROM_CONTROL_PLANE = (
    "INPUT",
    "!",
    "-i",
    "lo",
    "-p",
    "tcp",
    "--dport",
    "50051",
    "-j",
    "DROP",
)
TO_STORAGE = ("OUTPUT", "-d", os.getenv("NFS_SERVER_HOST", "nfs-server"), "-j", "DROP")


def running_vcpus(container, vm_id):
    """How many vCPU threads the Cloud Hypervisor of vm_id runs in container:
    none once it is killed, even while a thread of it waits on an NFS server
    that doesn't answer to exit."""
    threads = docker(
        "exec",
        container,
        "sh",
        "-c",
        f'for p in /proc/[0-9]*; do tr "\\0" " " < "$p/cmdline" | grep -q "{vm_id}.sock"'
        ' && cat "$p"/task/*/comm; done 2>/dev/null',
        check=False,
    ).stdout.split()
    return sum(1 for comm in threads if comm.startswith("vcpu"))


@contextlib.contextmanager
def cut_off(container, *rules):
    """The node in container cut off by iptables rules, until the block ends."""
    added = []
    try:
        for rule in rules:
            docker("exec", container, "iptables", "-I", *rule)
            added.append(rule)
        yield
    finally:
        for rule in added:
            docker("exec", container, "iptables", "-D", *rule, check=False)


async def until(condition, timeout, message):
    """Poll condition() until it holds, failing with message() past timeout."""
    deadline = time.monotonic() + timeout
    while not await condition():
        assert time.monotonic() < deadline, message()
        await asyncio.sleep(1)


@contextlib.asynccontextmanager
async def leased_vm(client, two_hosts):
    """A running HA VM on host1 with a writable disk on an NFS pool that both
    hosts have, as (id, name). Deleted, with its disk and pool, on exit."""
    host1_id, host2_id = two_hosts
    name = f"e2e-lease-{uuid.uuid4().hex[:6]}"
    pool_id = disk_id = vm_id = None
    host2_in_maintenance = False
    try:
        pool_id = await client.post(
            "/storage-pools",
            json={"name": name, "pool_type": "nfs", "config": {"url": NFS_URL}},
            expect=201,
        )
        for host_id in two_hosts:
            await client.post(
                f"/storage-pools/{pool_id}/hosts", json={"host_id": host_id}, expect=204
            )
        disk = await client.post(
            f"/storage-pools/{pool_id}/disks",
            json={"name": name, "size_bytes": 64 * MIB},
            expect=201,
        )
        disk_id = disk["storage_object_id"]
        # On host1: host2 is in maintenance while the VM is created, which is
        # when it gets its host.
        await client.patch(f"/hosts/{host2_id}", json={"status": "maintenance"})
        host2_in_maintenance = True
        vm_id = await create_vm(client, name, ha_enabled=True)
        await client.patch(f"/hosts/{host2_id}", json={"status": "up"})
        host2_in_maintenance = False
        await client.post(
            f"/vms/{vm_id}/disks", json={"storage_object_id": disk_id}, expect=201
        )
        vm = await start_vm(client, vm_id)
        assert vm["host_id"] == host1_id, f"VM {vm_id} started on {vm['host_id']}"
        yield vm_id, name
    finally:
        if host2_in_maintenance:
            await client.patch(f"/hosts/{host2_id}", json={"status": "up"})
        if vm_id is not None:
            await client.delete(f"/vms/{vm_id}")
        if disk_id is not None:
            await client.delete(f"/storage-objects/{disk_id}")
        if pool_id is not None:
            await client.delete(f"/storage-pools/{pool_id}")


async def test_a_vm_whose_host_is_cut_off_from_the_control_plane_alone_stays(
    client, two_hosts
):
    """
    Host1 still runs the VM and renews its NFS lease, so the VM's disk stays
    locked: the VM isn't touched, and runs on throughout.
    """
    host1_id, _ = two_hosts
    node1 = compose_container("qarax-node")
    node2 = compose_container("qarax-node-2")
    async with leased_vm(client, two_hosts) as (vm_id, name):
        async with streamed_transitions(client, name) as transitions:
            with cut_off(node1, FROM_CONTROL_PLANE):
                await wait_for_host_status(
                    client, host1_id, "down", timeout=HOST_DOWN_TIMEOUT
                )
                # This checks that nothing happens, so it sleeps rather than
                # polls for a state.
                await asyncio.sleep(LOCKED_WAIT)
                assert not [t for t in transitions if t.endswith("→created")], (
                    f"a failover was tried: {transitions}"
                )
                vm = await client.get(f"/vms/{vm_id}")
                assert vm["host_id"] == host1_id, vm
                assert running_vcpus(node1, vm_id), "the VM stopped on host1"
                assert not running_vcpus(node2, vm_id), "the VM runs on host2"

        await wait_for_host_status(client, host1_id, "up", timeout=HOST_UP_TIMEOUT)
        await wait_for_status(client, vm_id, "running", timeout=VM_MONITOR_TIMEOUT)
        assert running_vcpus(node1, vm_id), "the VM stopped on host1"


async def test_a_vm_whose_host_is_cut_off_from_its_storage_too_moves(client, two_hosts):
    """
    Host1's NFS lease runs out: its node kills the VM, the VM starts on host2,
    and once host1 is back, what the VM left there is removed.
    """
    host1_id, host2_id = two_hosts
    node1 = compose_container("qarax-node")
    async with leased_vm(client, two_hosts) as (vm_id, _):
        assert node_has_vm(node1, vm_id)
        with cut_off(node1, FROM_CONTROL_PLANE, TO_STORAGE):
            await wait_for_host_status(
                client, host1_id, "down", timeout=HOST_DOWN_TIMEOUT
            )

            async def runs_on_host2():
                vm = await client.get(f"/vms/{vm_id}")
                return vm["status"] == "running" and vm["host_id"] == host2_id

            await until(
                runs_on_host2,
                FAILOVER_TIMEOUT,
                lambda: f"VM {vm_id} did not fail over to host2",
            )
            # Killed by host1's node once its lease had run out, which was
            # before the lock was free.
            assert not running_vcpus(node1, vm_id), "the VM still runs on host1"

        # Host1 answers again.
        async def stale_copy_removed():
            return not node_has_vm(node1, vm_id)

        await until(
            stale_copy_removed,
            FAILOVER_TIMEOUT,
            lambda: f"host1 still has its stale copy of VM {vm_id}",
        )
        await wait_for_host_status(client, host1_id, "up", timeout=HOST_UP_TIMEOUT)
        vm = await client.get(f"/vms/{vm_id}")
        assert (vm["status"], vm["host_id"]) == ("running", host2_id), vm
