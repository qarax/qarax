"""
E2E tests for qarax-node itself: VMs whose node restarted, and the limits the
node runs with.

A node that restarts the way a host reboot leaves it has lost its VM
processes, and forgets the VMs it doesn't find running. Starting one of them
again defines it on the node from its record first. The host needs nobody to
bring it back: once its node answers, its networks are attached again, and then
the VMs that ran start again. A reboot of a real host is in
test_node_upgrade.py.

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
    streamed_transitions,
    up_hosts,
    vm_status,
    wait_for_host_status,
    wait_for_job,
    wait_for_restart,
    wait_for_status,
)

VM_OPERATION_TIMEOUT = 60
# The resource monitor brings the host up, the VM monitor finds the VM gone from
# its node, and the resource monitor starts it, each on a tick 30 s apart.
VM_RESTART_TIMEOUT = 150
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
    """Of the VMs lost when their nodes restart, a running Firecracker VM and a
    running VM booted from an OCI image start again by themselves. A stopped
    Cloud Hypervisor VM stays stopped, and starts when it's told to."""
    suffix = uuid.uuid4().hex[:6]
    firecracker_name = f"e2e-restart-fc-{suffix}"
    image_name = f"e2e-restart-image-{suffix}"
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
            client, firecracker_name, hypervisor="firecracker"
        )
        vm_ids.append(firecracker_id)
        await start_vm(client, firecracker_id, timeout=VM_OPERATION_TIMEOUT)

        image = await client.post(
            "/vms",
            json={
                "name": image_name,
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
        async with (
            isolated_network(client, suffix, hosts, 85),
            streamed_transitions(client, firecracker_name) as firecracker_changes,
            streamed_transitions(client, image_name) as image_changes,
        ):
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

            await wait_for_restart(firecracker_changes, VM_RESTART_TIMEOUT)
            await wait_for_restart(image_changes, VM_RESTART_TIMEOUT)
            assert await vm_status(client, stopped_id) == "shutdown"
            await start_vm(client, stopped_id, timeout=VM_OPERATION_TIMEOUT)
    finally:
        for vm_id in vm_ids:
            await client.delete(f"/vms/{vm_id}")
