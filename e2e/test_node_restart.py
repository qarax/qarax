"""
E2E tests for VMs whose node restarted.

A node that restarts the way a host reboot leaves it has lost its VM
processes, and forgets the VMs it doesn't find running. Starting one of them
again, stopped or killed while running, defines it on the node from its
record first.

The test restarts qarax-node containers, so it must run against the standard
e2e compose project. A container restart, unlike a host reboot, also leaves
an image VM's OverlayBD device in the host kernel's configfs, which its new
definition has to replace.
"""

import uuid

from helpers import (
    MIB,
    REGISTRY_INTERNAL_URL,
    attach_overlaybd_pool,
    compose,
    create_vm,
    get_host,
    init_host,
    start_vm,
    wait_for_job,
    wait_for_status,
)

VM_OPERATION_TIMEOUT = 60
# The VM monitor finds a VM gone from its node on its next 30 s tick.
VM_MONITOR_TIMEOUT = 90


async def test_vms_start_again_after_their_node_restarts(
    client, bootable_oci_image_ref
):
    """A stopped Cloud Hypervisor VM, a running Firecracker VM and a running
    VM booted from an OCI image, all lost when their nodes restart, start
    again."""
    suffix = uuid.uuid4().hex[:6]
    vm_ids = []
    pool_id = None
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

        pool_id = await client.post(
            "/storage-pools",
            json={
                "name": f"e2e-restart-obd-{suffix}",
                "pool_type": "overlay_bd",
                "config": {"url": f"http://{REGISTRY_INTERNAL_URL}"},
            },
            expect=201,
        )
        await attach_overlaybd_pool(client, pool_id)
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
        for host_id in vm_hosts:
            compose("restart", (await get_host(client, host_id))["address"])
        for host_id in vm_hosts:
            await init_host(client, host_id)

        # The VM monitor finds the running VMs gone from their node. It
        # doesn't ask about stopped ones, so that one stays shutdown.
        for vm_id in (firecracker_id, image_id):
            await wait_for_status(client, vm_id, "unknown", timeout=VM_MONITOR_TIMEOUT)
        for vm_id in vm_ids:
            await start_vm(client, vm_id, timeout=VM_OPERATION_TIMEOUT)
    finally:
        for vm_id in vm_ids:
            await client.delete(f"/vms/{vm_id}")
        if pool_id is not None:
            await client.delete(f"/storage-pools/{pool_id}")
