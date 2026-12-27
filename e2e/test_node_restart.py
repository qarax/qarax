"""
E2E tests for qarax-node itself: VMs whose node restarted, and the limits the
node runs with.

A node that restarts the way a host reboot leaves it has lost its VM
processes, and forgets the VMs it doesn't find running. Starting one of them
again, stopped or killed while running, defines it on the node from its
record first. The host needs nobody to bring it back: its networks are attached
again once its node answers.

The test restarts qarax-node containers, so it must run against the standard
e2e compose project.
"""

import asyncio
import time
import uuid

from helpers import (
    MIB,
    bridge_exists,
    compose,
    compose_container,
    create_vm,
    docker,
    get_host,
    isolated_network,
    start_vm,
    up_hosts,
    wait_for_host_status,
    wait_for_job,
    wait_for_status,
)

VM_OPERATION_TIMEOUT = 60
# The VM monitor finds a VM gone from its node on its next 30 s tick.
VM_MONITOR_TIMEOUT = 90
# The resource monitor finds a node restarted, or its host down and on the tick
# after that back, every 30 s. The node takes a few seconds to start.
HOST_RECOVERY_TIMEOUT = 90


async def test_a_node_may_open_as_many_files_as_its_hard_limit_allows(client):
    """A node holds a few files for each VM, so the soft limit of 1024 its
    container gives it stopped it at ~500 VMs ("No file descriptors
    available"): it raises its soft limit to the hard one."""
    for host in await up_hosts(client):
        container = compose_container(host["address"])
        # The entrypoint execs qarax-node: it is the container's process 1.
        comm = docker("exec", container, "cat", "/proc/1/comm").stdout.strip()
        assert comm == "qarax-node", comm
        limits = docker("exec", container, "cat", "/proc/1/limits").stdout.splitlines()
        [line] = [row for row in limits if row.startswith("Max open files")]
        soft, hard = line.split()[3:5]
        assert soft == hard, line


async def test_vms_start_again_after_their_node_restarts(
    client, bootable_oci_image_ref
):
    """A stopped Cloud Hypervisor VM, a running Firecracker VM and a running
    VM booted from an OCI image, all lost when their nodes restart, start
    again."""
    suffix = uuid.uuid4().hex[:6]
    vm_ids = []
    try:
        stopped_id = await create_vm(client, f"e2e-restart-stopped-{suffix}")
        vm_ids.append(stopped_id)
        await start_vm(client, stopped_id, timeout=VM_OPERATION_TIMEOUT)
        await client.post(f"/vms/{stopped_id}/stop")
        await wait_for_status(
            client, stopped_id, "shutdown", timeout=VM_OPERATION_TIMEOUT
        )

        firecracker_id = await create_vm(
            client, f"e2e-restart-fc-{suffix}", hypervisor="firecracker"
        )
        vm_ids.append(firecracker_id)
        await start_vm(client, firecracker_id, timeout=VM_OPERATION_TIMEOUT)

        image = await client.post(
            "/vms",
            json={
                "name": f"e2e-restart-image-{suffix}",
                "hypervisor": "cloud_hv",
                "boot_vcpus": 1,
                "max_vcpus": 1,
                "memory_size": 256 * MIB,
                "image_ref": bootable_oci_image_ref,
            },
            expect=202,
        )
        image_id = image["vm_id"]
        vm_ids.append(image_id)
        # An OCI image pull can take a while.
        await wait_for_job(client, image["job_id"], timeout=120)
        await start_vm(client, image_id, timeout=VM_OPERATION_TIMEOUT)

        # The e2e hosts are registered with their compose service as address.
        vm_hosts = {(await client.get(f"/vms/{vm_id}"))["host_id"] for vm_id in vm_ids}
        hosts = [await get_host(client, host_id) for host_id in vm_hosts]
        async with isolated_network(client, suffix, hosts, 85):
            # A container that restarts gets a new network namespace, so the
            # node loses its bridges as in a reboot.
            for host in hosts:
                compose("restart", host["address"])
            deadline = time.monotonic() + HOST_RECOVERY_TIMEOUT
            for host in hosts:
                bridge_name = f"br-10-85-{suffix[:4]}"
                while not bridge_exists(
                    compose_container(host["address"]), bridge_name
                ):
                    assert time.monotonic() < deadline, (
                        f"{host['name']} didn't get its network back"
                    )
                    await asyncio.sleep(1)
                await wait_for_host_status(client, host["id"], "up")

            # The VM monitor finds the running VMs gone from their node. It
            # doesn't ask about stopped ones, so that one stays shutdown.
            for vm_id in (firecracker_id, image_id):
                await wait_for_status(
                    client, vm_id, "unknown", timeout=VM_MONITOR_TIMEOUT
                )
            for vm_id in vm_ids:
                await start_vm(client, vm_id, timeout=VM_OPERATION_TIMEOUT)
    finally:
        for vm_id in vm_ids:
            await client.delete(f"/vms/{vm_id}")
