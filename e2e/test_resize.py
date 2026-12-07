"""
E2E tests for CPU and memory hotplug (VM resize).

Covers:
  - Resize vCPUs on a running VM
  - Resize memory on a running VM
  - Resize both vCPUs and memory in one call

Prerequisites for running-VM tests:
  - A qarax-node instance reachable with KVM passthrough
  - VM must be created with max_vcpus > 1 and memory_hotplug_size > 0
"""

import uuid

from helpers import MIB, create_vm, start_vm

# VM config for resize tests: 1 boot vCPU, 4 max vCPUs, 256 MiB base + 256 MiB hotplug
MAX_VCPUS = 4
MEMORY_SIZE = 256 * MIB
MEMORY_HOTPLUG_SIZE = 256 * MIB


async def resize_running_vm(client, request, expected):
    """Resize a running VM that has hotplug capacity by request: the response
    and the VM then have the expected fields, and the VM is still running."""
    vm_id = await create_vm(
        client,
        f"e2e-resize-vm-{uuid.uuid4().hex[:8]}",
        max_vcpus=MAX_VCPUS,
        memory_size=MEMORY_SIZE,
        memory_hotplug_size=MEMORY_HOTPLUG_SIZE,
    )
    try:
        await start_vm(client, vm_id)
        updated = await client.put(f"/vms/{vm_id}/resize", json=request)
        assert {field: updated[field] for field in expected} == expected

        vm = await client.get(f"/vms/{vm_id}")
        assert vm["status"] == "running", f"VM should still be running after {request}"
        assert {field: vm[field] for field in expected} == expected
    finally:
        await client.delete(f"/vms/{vm_id}")


# Running-VM resize tests (require real Cloud Hypervisor)


async def test_resize_vcpus_running_vm(client):
    """
    Hotplug 2 additional vCPUs into a running VM, verify the response reflects
    the new count and the VM stays Running.
    """
    await resize_running_vm(client, {"desired_vcpus": 2}, {"boot_vcpus": 2})


async def test_resize_memory_running_vm(client):
    """
    Hotplug additional memory into a running VM, verify the response reflects
    the new size and the VM stays Running.
    """
    new_ram = MEMORY_SIZE + 128 * MIB
    await resize_running_vm(client, {"desired_ram": new_ram}, {"memory_size": new_ram})


async def test_resize_vcpus_and_memory_running_vm(client):
    """
    Resize both vCPUs and memory in a single call; verify both fields are updated.
    """
    new_ram = MEMORY_SIZE + 128 * MIB
    await resize_running_vm(
        client,
        {"desired_vcpus": 3, "desired_ram": new_ram},
        {"boot_vcpus": 3, "memory_size": new_ram},
    )
