"""
E2E tests for automatic HA failover.

These tests verify that when a host dies and an operator confirms it fenced,
VMs created with ha_enabled are restarted on another host, while non-HA VMs
stay put:
- Both VMs are pinned to one host (the other is put in maintenance during
  creation), then that host's qarax-node container is stopped.
- The control plane marks the host DOWN. Past the HA grace period
  (HA_FAILOVER_GRACE_SECONDS, set low in docker-compose.yml) the HA VM still
  stays: nobody has confirmed that the host runs none of its VMs, and it has no
  disk on an NFS pool, whose lease would fence it (test_storage_lease.py).
- Once the host is confirmed fenced, the HA monitor cold-restarts the HA VM
  on the surviving host.
- The non-HA VM must not be rescheduled.

Prerequisites (provided by docker-compose.yml):
- Two qarax-node instances: qarax-node (host1) and qarax-node-2 (host2)
- HA_FAILOVER_GRACE_SECONDS / HA_CHECK_INTERVAL_SECONDS set to a few seconds

The test manipulates the docker compose stack (stop/start of a node
service), so it must run against the standard e2e compose project.
"""

import asyncio
import time
import uuid

from helpers import compose, create_vm, init_host, start_vm, wait_for_host_status

VM_OPERATION_TIMEOUT = 60
# Host-down detection (resource monitor tick, 30s) + HA grace + HA tick + boot
FAILOVER_TIMEOUT = 180
# The resource monitor marks an unreachable host DOWN on its next 30s tick, so
# waiting exactly one period can miss it.
HOST_DOWN_TIMEOUT = 60
# The HA grace period and three HA ticks (both 5 s in docker-compose.yml):
# long enough for a failover that didn't wait for the fence to have started.
UNFENCED_WAIT = 20


async def _wait_for_failover(client, vm_id, source_host_id, timeout=FAILOVER_TIMEOUT):
    """Wait until the VM is RUNNING on a host other than source_host_id."""
    deadline = time.monotonic() + timeout
    while True:
        vm = await client.get(f"/vms/{vm_id}")
        if vm["status"] == "running" and vm["host_id"] != source_host_id:
            return vm
        if time.monotonic() >= deadline:
            raise TimeoutError(
                f"VM {vm_id} did not fail over within {timeout}s. "
                f"Current: status={vm['status']} host_id={vm['host_id']}"
            )
        await asyncio.sleep(2)


async def test_ha_failover_on_host_failure(client, two_hosts):
    """
    Full HA failover lifecycle:
    - Pin one HA VM and one non-HA VM to host A (host B in maintenance)
    - Stop host A's qarax-node container
    - Assert the HA VM stays on host A until host A is confirmed fenced
    - Assert the HA VM is then restarted RUNNING on host B
    - Assert the non-HA VM is not rescheduled
    """
    # host1 is the qarax-node service, host2 qarax-node-2.
    host1_id, host2_id = two_hosts
    vm_ids = []
    host2_in_maintenance = False
    host1_stopped = False
    try:
        # Pin both VMs to host1 by putting host2 in maintenance.
        await client.patch(f"/hosts/{host2_id}", json={"status": "maintenance"})
        host2_in_maintenance = True
        await wait_for_host_status(client, host2_id, "maintenance")

        for name, ha_enabled in (("failover", True), ("plain", False)):
            vm_id = await create_vm(
                client, f"e2e-ha-{name}-{uuid.uuid4().hex[:6]}", ha_enabled=ha_enabled
            )
            vm_ids.append(vm_id)
            vm = await start_vm(client, vm_id, timeout=VM_OPERATION_TIMEOUT)
            assert vm["host_id"] == host1_id, (
                f"VM {vm_id} should be pinned to host1, got {vm['host_id']}"
            )
        ha_vm_id, plain_vm_id = vm_ids

        # Make host2 schedulable again so failover has a destination.
        await client.patch(f"/hosts/{host2_id}", json={"status": "up"})
        host2_in_maintenance = False
        await wait_for_host_status(client, host2_id, "up")

        # Kill host1's node.
        host1_stopped = True
        compose("stop", "qarax-node")

        # The dead host must be marked DOWN before failover can start.
        await wait_for_host_status(client, host1_id, "down", timeout=HOST_DOWN_TIMEOUT)

        # A down host may only be cut off from the control plane, still running
        # the VM: it stays until someone confirms the host is off. This checks
        # that nothing happens, so it sleeps rather than polls for a state.
        await asyncio.sleep(UNFENCED_WAIT)
        vm = await client.get(f"/vms/{ha_vm_id}")
        assert vm["host_id"] == host1_id, "HA VM failed over from an unfenced host"

        await client.patch(f"/hosts/{host1_id}", json={"status": "fenced"})

        # The HA VM must come back RUNNING on the surviving host.
        vm = await _wait_for_failover(client, ha_vm_id, host1_id)
        assert vm["host_id"] == host2_id, (
            f"Expected HA VM on host2 after failover, got {vm['host_id']}"
        )

        # The non-HA VM must not have been rescheduled.
        plain_vm = await client.get(f"/vms/{plain_vm_id}")
        assert plain_vm["host_id"] == host1_id, "non-HA VM should not be failed over"
    finally:
        if host2_in_maintenance:
            await client.patch(f"/hosts/{host2_id}", json={"status": "up"})
        if host1_stopped:
            compose("start", "qarax-node")
            await init_host(client, host1_id)
        # Delete tolerates node errors, so it also cleans up the VM left
        # on the restarted node.
        for vm_id in vm_ids:
            await client.delete(f"/vms/{vm_id}")
