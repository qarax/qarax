"""
E2E tests for NUMA topology discovery and VM NUMA pinning.

These tests work on single-NUMA machines (the common dev/CI case).
They verify:
  - After host init/probe, at least one NUMA node is discovered and stored
  - Creating a VM with --numa-node 0 (explicit pin) boots successfully
"""

from helpers import create_vm, start_vm, up_hosts

VM_OPERATION_TIMEOUT = 60


async def test_host_numa_topology_discovered(client):
    """After host init the control plane should have at least one NUMA node stored."""
    hosts = await up_hosts(client)
    assert hosts, "No UP hosts registered — run conftest ensure_host_registered first"

    host_id = hosts[0]["id"]
    nodes = await client.get(f"/hosts/{host_id}/numa")
    assert len(nodes) >= 1, (
        f"Expected at least one NUMA node for host {host_id}, got {len(nodes)}"
    )

    node0 = next((n for n in nodes if n["node_id"] == 0), None)
    assert node0 is not None, "NUMA node 0 not found"
    assert node0["cpu_list"], f"NUMA node 0 has empty cpu_list: {node0}"


async def test_vm_start_with_explicit_numa_pin(client):
    """
    A VM created with numa_config={'numa_node': 0} should boot successfully.

    On a single-NUMA machine the pinning maps all vCPUs to node 0 CPUs, which
    is valid and Cloud Hypervisor accepts it without error.
    """
    vm_id = await create_vm(client, "test-vm-numa-pin", numa_config={"numa_node": 0})
    try:
        await start_vm(client, vm_id, timeout=VM_OPERATION_TIMEOUT)
    finally:
        await client.delete(f"/vms/{vm_id}")
