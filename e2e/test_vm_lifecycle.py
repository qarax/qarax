"""VM lifecycle on Cloud Hypervisor (create, start, pause, resume, stop,
delete), exec in the guest, and the status changes GET /events streams; and,
on both hypervisors, a VM whose hypervisor process dies."""

import asyncio
import contextlib
import json
import time
import uuid

import pytest
from helpers import (
    MIB,
    VM_OPERATION_TIMEOUT,
    compose_container,
    create_vm,
    docker,
    exec_when_ready,
    get_host,
    start_vm,
    up_hosts,
    vm_status,
    wait_for_status,
)
from test_vm_run import (
    cleanup_bootable_template,
    create_bootable_template,
)

# vm_monitor ticks every 30s (qarax/src/vm_monitor.rs).
VM_MONITOR_TICK_SECS = 30
# qarax-node's --graceful-stop-timeout-secs default: how long a stop waits for
# the guest to power off after its power button before forcing it off.
GRACEFUL_STOP_TIMEOUT_SECS = 30


async def test_vm_full_lifecycle(client):
    """Test the complete VM lifecycle with real Cloud Hypervisor VMs."""
    vm_id = await create_vm(client, "test-vm-e2e-lifecycle")
    try:
        assert await vm_status(client, vm_id) == "created"
        # Start is async: 202 with a job, and the VM reaches running after.
        await start_vm(client, vm_id)
        await client.post(f"/vms/{vm_id}/pause")
        assert await vm_status(client, vm_id) == "paused"
        await client.post(f"/vms/{vm_id}/resume")
        assert await vm_status(client, vm_id) == "running"
        await client.post(f"/vms/{vm_id}/stop")
        assert await vm_status(client, vm_id) == "shutdown"
    finally:
        # Delete (also the cleanup path)
        await client.delete(f"/vms/{vm_id}")
    await client.get(f"/vms/{vm_id}", expect=404)


async def test_created_vm_survives_monitor_tick_and_starts(client):
    """A never-started VM is not defined on its node yet; the monitor must not
    mark it unknown (which made start fail with NotFound)."""
    vm_id = await create_vm(client, f"test-vm-e2e-idle-created-{int(time.time())}")
    try:
        await asyncio.sleep(VM_MONITOR_TICK_SECS + 5)
        assert await vm_status(client, vm_id) == "created"
        await start_vm(client, vm_id)
    finally:
        await client.post(f"/vms/{vm_id}/force-stop")
        await client.delete(f"/vms/{vm_id}")


async def test_vm_exec_runs_command(client):
    """VM exec runs a command inside a guest-agent-enabled VM."""
    hosts = await up_hosts(client)
    assert hosts, "Expected at least one UP host"
    parked_hosts = hosts[1:]
    resources = None
    vm_id = None
    try:
        for host in parked_hosts:
            await client.patch(f"/hosts/{host['id']}", json={"status": "maintenance"})

        template_id, resources = await create_bootable_template(client, "cloud_hv")
        vm_id = await client.post(
            "/vms",
            json={
                "name": "test-vm-e2e-exec",
                "vm_template_id": template_id,
                "guest_agent": True,
            },
            expect=201,
        )
        vm = await start_vm(client, vm_id)
        assert vm["guest_agent"] is True

        result = await exec_when_ready(
            client, vm_id, "printf vm-exec && uname -s", timeout=VM_OPERATION_TIMEOUT
        )
        assert result["exit_code"] == 0, result["output"]["text"]
        assert result["timed_out"] is False
        assert result["output"]["text"] == "vm-execLinux\n"
    finally:
        if vm_id is not None:
            await client.delete(f"/vms/{vm_id}")
        if resources is not None:
            await cleanup_bootable_template(client, resources)
        for host in parked_hosts:
            await client.patch(f"/hosts/{host['id']}", json={"status": "up"})


async def test_vm_boots_with_its_cpu_topology(client):
    """A guest sees the CPU topology its VM was given, and Cloud Hypervisor
    boots the VM with the memory tuning sent along."""
    hosts = await up_hosts(client)
    assert hosts, "Expected at least one UP host"
    parked_hosts = hosts[1:]
    resources = None
    vm_id = None
    try:
        for host in parked_hosts:
            await client.patch(f"/hosts/{host['id']}", json={"status": "maintenance"})

        template_id, resources = await create_bootable_template(client, "cloud_hv")
        vm_id = await client.post(
            "/vms",
            json={
                "name": "test-vm-e2e-topology",
                "vm_template_id": template_id,
                "guest_agent": True,
                "boot_vcpus": 2,
                "max_vcpus": 2,
                # One core of two threads; by default a vCPU is a core.
                "cpu_topology": {
                    "threads_per_core": 2,
                    "cores_per_die": 1,
                    "dies_per_package": 1,
                    "packages": 1,
                },
                "memory_mergeable": True,
                "memory_prefault": True,
                "memory_thp": False,
            },
            expect=201,
        )
        await start_vm(client, vm_id)

        result = await exec_when_ready(
            client,
            vm_id,
            "cat /sys/devices/system/cpu/cpu0/topology/thread_siblings_list",
            timeout=VM_OPERATION_TIMEOUT,
        )
        assert result["exit_code"] == 0, result["output"]["text"]
        assert result["output"]["text"] == "0-1\n"
    finally:
        if vm_id is not None:
            await client.delete(f"/vms/{vm_id}")
        if resources is not None:
            await cleanup_bootable_template(client, resources)
        for host in parked_hosts:
            await client.patch(f"/hosts/{host['id']}", json={"status": "up"})


async def test_vm_start_stop_cycle(client):
    """Stop lets the guest power itself off, and the VM starts again after it.

    qarax-init (the test guest's init) powers off on the power button that a
    stop presses. A guest that ignored it would hold the stop for the whole
    graceful stop timeout before being forced off.
    """
    vm_id = await create_vm(client, "test-vm-e2e-start-stop")
    try:
        for i in range(2):
            await start_vm(client, vm_id)
            started = time.monotonic()
            await client.post(f"/vms/{vm_id}/stop")
            elapsed = time.monotonic() - started
            assert elapsed < GRACEFUL_STOP_TIMEOUT_SECS - 10, (
                f"Cycle {i}: stop took {elapsed:.1f}s; the guest did not power "
                "off on its power button"
            )
            assert await vm_status(client, vm_id) == "shutdown", (
                f"Cycle {i}: Expected SHUTDOWN after stop"
            )
    finally:
        await client.delete(f"/vms/{vm_id}")


async def test_guest_power_off_leaves_vm_restartable(client):
    """A guest that powers itself off reads as SHUTDOWN and starts again.

    Cloud Hypervisor used to exit with such a guest, which left the VM
    reported as RUNNING and unable to start.
    """
    vm_id = await create_vm(
        client, f"test-vm-e2e-guest-power-off-{int(time.time())}", guest_agent=True
    )
    try:
        await start_vm(client, vm_id)
        # Detached, so the exec call returns before the guest is gone.
        await exec_when_ready(
            client, vm_id, "(sleep 1; echo o > /proc/sysrq-trigger) >/dev/null 2>&1 &"
        )
        # Only the VM monitor notices a guest-initiated power-off.
        await wait_for_status(
            client, vm_id, "shutdown", timeout=VM_MONITOR_TICK_SECS + 15
        )
        await start_vm(client, vm_id)
    finally:
        await client.delete(f"/vms/{vm_id}")


async def test_vm_force_stop(client):
    """A force stop (hard power-off) kills a running VM's Cloud Hypervisor,
    and the VM starts again on a new one (it used to fail, the node asking
    the dead one to boot it)."""
    vm_id = await create_vm(client, "test-vm-e2e-force-stop", guest_agent=True)
    try:
        await start_vm(client, vm_id)
        await client.post(f"/vms/{vm_id}/force-stop")
        assert await vm_status(client, vm_id) == "shutdown"
        await start_vm(client, vm_id)
        await exec_when_ready(client, vm_id, "true")
    finally:
        await client.delete(f"/vms/{vm_id}")


def _kill_vmm(container, vm_id):
    """SIGKILL vm_id's hypervisor process in container, as a crash would, and
    return how many were killed."""
    script = r"""
for p in /proc/[0-9]*; do
    case "$(cat "$p/comm" 2>/dev/null)" in
        cloud-hyperviso | firecracker) ;;
        *) continue ;;
    esac
    case "$(tr '\0' ' ' < "$p/cmdline" 2>/dev/null)" in
        *"$1"*) kill -9 "${p#/proc/}" && echo killed ;;
    esac
done
"""
    out = docker("exec", container, "sh", "-c", script, "sh", vm_id).stdout
    return out.split().count("killed")


@pytest.mark.parametrize("hypervisor", ["cloud_hv", "firecracker"])
async def test_vm_whose_vmm_dies_is_shutdown_and_starts_again(client, hypervisor):
    """A VM whose hypervisor process dies, as one does when KVM can't enter its
    guest, is shutdown once the monitor next asks its node (it stayed running,
    charged to its host), and it starts again on a new one."""
    vm_id = await create_vm(
        client,
        f"e2e-vmm-dies-{uuid.uuid4().hex[:6]}",
        hypervisor=hypervisor,
        memory_size=128 * MIB,
        guest_agent=True,
    )
    try:
        vm = await start_vm(client, vm_id)
        await exec_when_ready(client, vm_id, "true")
        container = compose_container(
            (await get_host(client, vm["host_id"]))["address"]
        )
        assert _kill_vmm(container, vm_id) == 1

        await wait_for_status(
            client, vm_id, "shutdown", timeout=2 * VM_MONITOR_TICK_SECS
        )
        await start_vm(client, vm_id)
        await exec_when_ready(client, vm_id, "true")
    finally:
        await client.delete(f"/vms/{vm_id}")


@contextlib.asynccontextmanager
async def streamed_transitions(client, vm_name, query=""):
    """The status changes of the VM named vm_name, as "previous→new", that
    GET /events{query} streams, appended as they arrive. The server subscribes
    the client before it answers, so every later change arrives."""
    transitions = []
    async with client.http.stream("GET", f"/events{query}") as response:
        assert response.status_code == 200

        async def read():
            async for line in response.aiter_lines():
                if line.startswith("data:"):
                    event = json.loads(line.removeprefix("data:"))
                    if event["vm_name"] == vm_name:
                        transitions.append(
                            f"{event['previous_status']}→{event['new_status']}"
                        )

        reader = asyncio.create_task(read())
        try:
            yield transitions
        finally:
            reader.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await reader


async def test_events_stream_each_status_change(client):
    """GET /events streams each status change of a VM as a server-sent event,
    and ?status=running only the changes to running. Creating a VM is not a
    status change."""
    name = f"e2e-events-{uuid.uuid4().hex[:8]}"
    async with (
        streamed_transitions(client, name) as every,
        streamed_transitions(client, name, "?status=running") as to_running,
    ):
        vm_id = await create_vm(client, name)
        try:
            expected = []
            for action, status, transitions in (
                ("start", 202, ["created→pending", "pending→running"]),
                ("pause", 200, ["running→paused"]),
                ("resume", 200, ["paused→running"]),
                ("stop", 200, ["running→shutdown"]),
            ):
                await client.post(f"/vms/{vm_id}/{action}", expect=status)
                expected += transitions
                expected_running = [t for t in expected if t.endswith("→running")]
                deadline = time.monotonic() + VM_OPERATION_TIMEOUT
                while (every, to_running) != (expected, expected_running):
                    assert time.monotonic() < deadline, (
                        f"after {action}: streamed {every} and, to running, {to_running}; "
                        f"expected {expected}"
                    )
                    await asyncio.sleep(0.2)
        finally:
            await client.delete(f"/vms/{vm_id}")
