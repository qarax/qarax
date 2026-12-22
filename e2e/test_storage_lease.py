"""
E2E tests for HA failover fenced by the storage lease.

On an NFSv4 pool, the NFS server holds the lock Cloud Hypervisor takes on a
VM's writable disk for the VM's host only while that host renews its NFS lease
(15 s on the e2e server, nfs-entrypoint.sh). So the HA monitor fails such a VM
over from a host it can't reach without anyone confirming the host fenced:
- A host cut off from the control plane alone still runs the VM: the VM's
  start on the other host fails on the lock, and the VM stays where it runs.
- A host cut off from its storage too loses its lease: its node kills the VM,
  and the start on the other host gets the lock.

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
    init_host,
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
# The HA grace period and tick (5 s each in docker-compose.yml), a start, and
# another after the retry cooldown (10 s) for one tried before the NFS server's
# lease ran out.
FAILOVER_TIMEOUT = 60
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
    Host1 still runs the VM and renews its NFS lease: the VM's failover to
    host2 is tried, fails on the disk's lock and puts the VM back, and the
    copy on host1 runs on throughout.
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

                # Moved to host2 (created there), and back as it was once its
                # start there failed.
                async def tried_and_put_back():
                    moved = False
                    for transition in transitions:
                        if transition.endswith("→created"):
                            moved = True
                        elif moved and transition in (
                            "created→running",
                            "created→unknown",
                        ):
                            return True
                    return False

                await until(
                    tried_and_put_back,
                    FAILOVER_TIMEOUT,
                    lambda: f"no failover tried and undone: {transitions}",
                )
                assert "pending→running" not in transitions, transitions
                vm = await client.get(f"/vms/{vm_id}")
                assert vm["host_id"] == host1_id, vm
                assert running_vcpus(node1, vm_id), "the VM stopped on host1"
                assert not running_vcpus(node2, vm_id), "the VM runs on host2"

        await init_host(client, host1_id)
        await wait_for_status(client, vm_id, "running", timeout=VM_MONITOR_TIMEOUT)
        assert running_vcpus(node1, vm_id), "the VM stopped on host1"


async def test_a_vm_whose_host_is_cut_off_from_its_storage_too_moves(client, two_hosts):
    """
    Host1's NFS lease runs out: its node kills the VM, the VM's start on host2
    gets the disk's lock, and once host1 is back, the stale copy's leftovers
    there are removed.
    """
    host1_id, host2_id = two_hosts
    node1 = compose_container("qarax-node")
    async with leased_vm(client, two_hosts) as (vm_id, _):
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
            # before host2's start could get the lock.
            assert not running_vcpus(node1, vm_id), "the VM still runs on host1"

        # Back, host1 is still down, and the HA monitor removes the stale copy
        # there before anything else.
        async def stale_copy_removed():
            vm = await client.get(f"/vms/{vm_id}")
            return "failed_over_from" not in vm["config"]

        await until(
            stale_copy_removed,
            FAILOVER_TIMEOUT,
            lambda: f"VM {vm_id} still waits for its stale copy on host1 to go",
        )
        await init_host(client, host1_id)
        vm = await client.get(f"/vms/{vm_id}")
        assert (vm["status"], vm["host_id"]) == ("running", host2_id), vm
