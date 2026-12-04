"""Shared helpers for qarax e2e tests."""

import asyncio
import contextlib
import os
import shlex
import subprocess
import time
import uuid
from pathlib import Path
from uuid import UUID

from qarax_api_client.api.hosts import init as init_host
from qarax_api_client.api.hosts import list_ as list_hosts
from qarax_api_client.api.networks import attach_host as attach_network_host
from qarax_api_client.api.networks import create as create_network
from qarax_api_client.api.networks import delete as delete_network
from qarax_api_client.api.networks import detach_host as detach_network_host
from qarax_api_client.api.storage_objects import create as create_storage_object
from qarax_api_client.api.storage_objects import delete as delete_storage_object
from qarax_api_client.api.storage_pools import attach_host as attach_pool_host
from qarax_api_client.api.storage_pools import create as create_pool
from qarax_api_client.api.storage_pools import delete as delete_pool
from qarax_api_client.api.jobs import get as get_job
from qarax_api_client.api.vms import attach_disk
from qarax_api_client.api.vms import create as create_vm
from qarax_api_client.api.vms import delete as delete_vm
from qarax_api_client.api.vms import exec_ as exec_vm
from qarax_api_client.api.vms import get as get_vm
from qarax_api_client.api.vms import start as start_vm
from qarax_api_client.models import (
    ExecRequest,
    HostStatus,
    JobStatus,
    NewNetwork,
    NewStoragePool,
    NewVm,
    StoragePoolType,
    VmStatus,
)
from qarax_api_client.models.attach_disk_request import AttachDiskRequest
from qarax_api_client.models.attach_host_request import AttachHostRequest
from qarax_api_client.models.attach_pool_host_request import AttachPoolHostRequest
from qarax_api_client.models.new_storage_object import NewStorageObject
from qarax_api_client.models.storage_object_type import StorageObjectType

QARAX_URL = os.getenv("QARAX_URL", "http://localhost:8000")
QARAX_TEST_TOKEN = os.getenv("QARAX_TEST_TOKEN", "e2e-test-token")
AUTH_HEADERS = {"Authorization": f"Bearer {QARAX_TEST_TOKEN}"}
VM_OPERATION_TIMEOUT = 30

COMPOSE_PROJECT = os.getenv("QARAX_COMPOSE_PROJECT", "e2e")
# Every qarax-node container of the compose project (qarax-node, qarax-node-2).
NODE_CONTAINER_PREFIX = f"{COMPOSE_PROJECT}-qarax-node"
# Upper bound for a single docker CLI call made by a test.
DOCKER_TIMEOUT = 120
E2E_DIR = Path(__file__).parent
# The CLI the release build made, unless QARAX_CLI names another.
QARAX_CLI = os.getenv(
    "QARAX_CLI", str(E2E_DIR.parent / "target/x86_64-unknown-linux-musl/release/qarax")
)
# How long a restarted qarax-node may take to accept gRPC again.
NODE_RESTART_TIMEOUT = 120
# qarax-node --runtime-dir default: VM sockets, logs and cloud-init seed images.
NODE_RUNTIME_DIR = "/var/lib/qarax/vms"
# The test registry as seen from the test runner (host-side port mapping), and
# from inside the docker network.
REGISTRY_PUSH_URL = os.getenv("REGISTRY_PUSH_URL", "localhost:5001")
REGISTRY_INTERNAL_URL = os.getenv("REGISTRY_INTERNAL_URL", "registry:5000")
# The bootc node VM (compose service bootc-vm) as the control plane reaches
# it. run_e2e_tests.sh starts it, and sets ENABLE_BOOTC_UPGRADE_E2E, for the
# tests that use it (fixture bootc_host_id).
BOOTC_NODE_HOST = os.getenv("UPGRADE_TEST_NODE_HOST", "bootc-vm")
BOOTC_NODE_PORT = int(os.getenv("UPGRADE_TEST_NODE_PORT", "50051"))
# How long to wait for the bootc VM to become reachable after compose up.
BOOTC_NODE_BOOT_TIMEOUT_SECONDS = 600
# The placement label of the bootc node's host: VMs that require it run there.
BOOTC_NODE_LABEL = {"e2e-node": "bootc-vm"}


async def call_api(endpoint_module, **kwargs):
    """Call a generated SDK endpoint and return its parsed body.

    Raises AssertionError with the HTTP status and body on any status >= 400.
    Use call_api_detailed when the test expects an error status.
    """
    response = await endpoint_module.asyncio_detailed(**kwargs)
    if response.status_code >= 400:
        raise AssertionError(
            f"{endpoint_module.__name__} failed with HTTP {response.status_code.value}: "
            f"{response.content.decode(errors='replace')}"
        )
    return response.parsed


async def call_api_detailed(endpoint_module, **kwargs):
    """Call a generated SDK endpoint and return the full response, whatever its status."""
    return await endpoint_module.asyncio_detailed(**kwargs)


def shell(script, timeout=15):
    """An exec request for a /bin/sh script, which waits for it and stops it
    after timeout seconds."""
    return ExecRequest(command=script, wait_secs=timeout + 5, kill_after_secs=timeout)


def program(*argv, timeout=15):
    """An exec request for a program and its arguments, which waits for it and
    stops it after timeout seconds."""
    return ExecRequest(argv=list(argv), wait_secs=timeout + 5, kill_after_secs=timeout)


async def exec_when_ready(client, vm_id, script, timeout=60):
    """Run a shell script in the guest once its agent answers, within timeout
    seconds, and return the process, with its output in output.text."""
    deadline = time.monotonic() + timeout
    while True:
        response = await call_api_detailed(
            exec_vm, client=client, vm_id=vm_id, body=shell(script, timeout=20)
        )
        if response.status_code == 200:
            return response.parsed
        # 503 until the guest agent is up.
        assert response.status_code == 503, response.content.decode()
        assert time.monotonic() < deadline, "the guest agent never answered"
        await asyncio.sleep(1)


async def attach_overlaybd_pool(c, hosts, pool_id):
    """Attach an OverlayBD pool to every UP host whose node accepts it.

    A node refuses OverlayBD without an overlaybd-tcmu daemon, which the
    compose stack runs on qarax-node only (two daemons can't share a kernel's
    TCMU handler). The scheduler then places image VMs on a host that has it.
    """
    accepted = []
    for host in up_hosts(hosts):
        resp = await call_api_detailed(
            attach_pool_host,
            client=c,
            pool_id=pool_id,
            body=AttachPoolHostRequest(host_id=host.id),
        )
        if resp.status_code == 204:
            accepted.append(host.name)
        else:
            assert resp.status_code == 422 and b"overlaybd-tcmu" in resp.content, (
                f"attaching OverlayBD pool to {host.name}: {resp.status_code} {resp.content}"
            )
    assert accepted, "no host accepted the OverlayBD pool"


@contextlib.asynccontextmanager
async def isolated_network(c, test_id, hosts, octet):
    """An isolated 10.<octet>.0.0/24 network, gateway .1, on every one of
    `hosts`, since a VM may land on any of them. Yields its UUID; deleted on
    exit, once the test has deleted the VMs on it."""
    net_id_raw = await call_api(
        create_network,
        client=c,
        body=NewNetwork(
            name=f"e2e-net-{octet}-{test_id}",
            subnet=f"10.{octet}.0.0/24",
            gateway=f"10.{octet}.0.1",
            type_="isolated",
        ),
    )
    net_id = UUID(str(net_id_raw).strip('"'))
    attached_host_ids = []
    try:
        for host in hosts:
            await call_api(
                attach_network_host,
                client=c,
                network_id=net_id,
                body=AttachHostRequest(
                    host_id=host.id,
                    bridge_name=f"br-10-{octet}-{test_id[:4]}",
                ),
            )
            attached_host_ids.append(host.id)
        yield net_id
    finally:
        for host_id in attached_host_ids:
            await call_api(
                detach_network_host, client=c, network_id=net_id, host_id=host_id
            )
        await call_api(delete_network, client=c, network_id=net_id)


def up_hosts(hosts):
    """Return only hosts in UP state."""
    return [h for h in (hosts or []) if h.status == HostStatus.UP]


async def wait_for_status(
    client,
    vm_id,
    expected_status: VmStatus,
    timeout: int = VM_OPERATION_TIMEOUT,
):
    """Poll until a VM reaches the expected status or the timeout expires."""
    deadline = time.time() + timeout
    while time.time() < deadline:
        vm = await call_api(get_vm, client=client, vm_id=vm_id)
        if vm.status == expected_status:
            return vm
        await asyncio.sleep(0.5)

    vm = await call_api(get_vm, client=client, vm_id=vm_id)
    raise TimeoutError(
        f"VM {vm_id} did not reach {expected_status} within {timeout}s. Current: {vm.status}"
    )


async def wait_for_start(
    client, vm_id, start_job_id, timeout: int = VM_OPERATION_TIMEOUT
):
    """Wait for a started VM to reach RUNNING; on timeout, say how its start job ended."""
    try:
        return await wait_for_status(client, vm_id, VmStatus.RUNNING, timeout)
    except TimeoutError as e:
        job = await call_api(get_job, client=client, job_id=start_job_id)
        raise TimeoutError(f"{e}. Start job {job.status}: {job.error}") from e


async def wait_for_host_status(
    client,
    host_id,
    expected_status: HostStatus,
    timeout: int = 120,
):
    """Poll until a host reaches the expected status or the timeout expires."""
    deadline = time.time() + timeout
    while True:
        hosts = (await call_api(list_hosts, client=client)).items
        host = next((h for h in hosts if h.id == host_id), None)
        assert host is not None, f"Host {host_id} is not registered"
        if host.status == expected_status:
            return host
        if time.time() >= deadline:
            raise TimeoutError(
                f"Host {host_id} did not reach {expected_status} within {timeout}s. "
                f"Current: {host.status}"
            )
        await asyncio.sleep(1)


def qarax_cli(*args, timeout=60) -> subprocess.CompletedProcess:
    """Run the qarax CLI against the stack and return its captured output,
    failing the test, with what it printed, if it fails."""
    result = subprocess.run(
        [QARAX_CLI, "--server", QARAX_URL, "--token", QARAX_TEST_TOKEN, *args],
        capture_output=True,
        text=True,
        timeout=timeout,
    )
    assert result.returncode == 0, (
        f"qarax {shlex.join(args)}: exit {result.returncode}\n{result.stdout}{result.stderr}"
    )
    return result


def docker(*args, check=True) -> subprocess.CompletedProcess:
    """Run a docker CLI command with a deadline and return its captured output."""
    return subprocess.run(
        ["docker", *args],
        check=check,
        capture_output=True,
        text=True,
        timeout=DOCKER_TIMEOUT,
    )


def compose(*args):
    """Run a docker compose command against the e2e stack."""
    subprocess.run(
        ["docker", "compose", *args],
        cwd=E2E_DIR,
        check=True,
        capture_output=True,
        timeout=DOCKER_TIMEOUT,
    )


async def reinit_host(c, host_id, timeout=NODE_RESTART_TIMEOUT):
    """Initialize a host whose node was restarted, retrying until its gRPC port is back.

    Init probes the node and only then marks the host UP; a status PATCH would
    only write the database.
    """
    deadline = time.time() + timeout
    while True:
        resp = await call_api_detailed(init_host, client=c, host_id=host_id)
        if resp.status_code == 200:
            return
        if time.time() >= deadline:
            raise TimeoutError(
                f"init of host {host_id} still failing after {timeout}s: "
                f"HTTP {resp.status_code.value} {resp.content.decode(errors='replace')}"
            )
        await asyncio.sleep(2)


def containers(prefix):
    """Names of the running containers whose name starts with prefix."""
    names = docker("ps", "--format", "{{.Names}}").stdout.splitlines()
    matching = [name for name in names if name.startswith(prefix)]
    assert matching, f"no running containers matching {prefix}"
    return matching


def compose_container(service):
    """ID of the running container of a compose service.

    The e2e hosts are registered with their compose service name as address.
    """
    container = docker(
        "ps",
        "-q",
        "--filter",
        f"label=com.docker.compose.project={COMPOSE_PROJECT}",
        "--filter",
        f"label=com.docker.compose.service={service}",
    ).stdout.strip()
    assert container, f"no running container for compose service {service}"
    return container


def vm_diagnostics(vm_id, max_bytes=6000):
    """What a node knows of a VM, for a failure message: the end of its serial
    console (Cloud Hypervisor writes <vm>.console.log, Firecracker <vm>.fc.log)
    and the node's log lines that mention it."""
    for container in containers(NODE_CONTAINER_PREFIX):
        for name in (f"{vm_id}.console.log", f"{vm_id}.fc.log"):
            console = docker(
                "exec", container, "tail", "-c", str(max_bytes), f"/var/lib/qarax/vms/{name}",
                check=False,
            )
            if console.returncode == 0:
                logs = docker("logs", container, check=False)
                mentions = [
                    line
                    for line in (logs.stdout + logs.stderr).splitlines()
                    if str(vm_id) in line
                ]
                return (
                    f"--- {name} on {container} ---\n{console.stdout}\n"
                    f"--- {container} log lines for the VM ---\n" + "\n".join(mentions[-40:])
                )
    return f"(no console log for VM {vm_id} on any node)"


def node_storage_diagnostics(max_lines=80):
    """The state of OverlayBD on every node, for a failure message: whether
    overlaybd-tcmu runs, the end of its log, the kernel's, and the SCSI disks."""
    script = (
        "pgrep -a overlaybd-tcmu || echo 'overlaybd-tcmu is not running'; "
        f"echo '--- overlaybd.log'; tail -n {max_lines} /var/log/overlaybd.log 2>&1; "
        f"echo '--- dmesg'; dmesg 2>&1 | tail -n {max_lines}; "
        "echo '--- disks'; for d in /sys/block/sd*; do [ -e \"$d\" ] || continue; "
        "echo \"$d wwid=$(cat $d/device/wwid 2>/dev/null) holders=$(ls $d/holders)\"; done"
    )
    return "\n".join(
        f"=== {container} ===\n" + docker("exec", container, "sh", "-c", script, check=False).stdout
        for container in containers(NODE_CONTAINER_PREFIX)
    )


def overlaybd_disk_wwids():
    """The SCSI identity (wwid) of each OverlayBD (TCMU, vendor LIO-ORG) disk,
    by disk. The node containers share the host's kernel, so each sees them all."""
    script = (
        'for d in /sys/block/sd*; do grep -qs LIO-ORG "$d/device/vendor" '
        '&& echo "$d $(cat "$d/device/wwid")"; done; true'
    )
    wwids = {}
    for container in containers(NODE_CONTAINER_PREFIX):
        for line in docker("exec", container, "sh", "-c", script).stdout.splitlines():
            disk, _, wwid = line.partition(" ")
            wwids[disk] = wwid
    return wwids


def path_exists_in_any(prefix, path):
    """True if `path` exists in any running container whose name starts with prefix."""
    return any(
        docker("exec", c, "test", "-e", path, check=False).returncode == 0
        for c in containers(prefix)
    )


def create_sparse_file_on_nodes(path, size_bytes):
    """Create a sparse file at `path` on every qarax-node container.

    Gives a test its own raw disk wherever the scheduler places its VM.
    """
    quoted = shlex.quote(path)
    command = f"mkdir -p $(dirname {quoted}) && truncate -s {size_bytes} {quoted}"
    for container in containers(NODE_CONTAINER_PREFIX):
        docker("exec", container, "sh", "-c", command)


def create_image_on_nodes(path, size_bytes, image_format):
    """Create an empty disk image (`raw` or `qcow2`) at `path` on every
    qarax-node container."""
    quoted = shlex.quote(path)
    command = (
        f"mkdir -p $(dirname {quoted}) && "
        f"qemu-img create -q -f {shlex.quote(image_format)} {quoted} {size_bytes}"
    )
    for container in containers(NODE_CONTAINER_PREFIX):
        docker("exec", container, "sh", "-c", command)


def remove_file_from_nodes(path):
    """Remove `path` from every qarax-node container."""
    for container in containers(NODE_CONTAINER_PREFIX):
        docker("exec", container, "rm", "-f", path)


MIB = 1024 * 1024


async def wait_for_job(client, job_id, timeout=300):
    """Wait for a job to complete, failing the test if it fails or takes longer than timeout seconds."""
    deadline = time.monotonic() + timeout
    while True:
        job = await call_api(get_job, client=client, job_id=UUID(str(job_id)))
        if job.status == JobStatus.COMPLETED:
            return job
        assert job.status != JobStatus.FAILED, f"job {job_id} failed: {job.error}"
        assert time.monotonic() < deadline, f"job {job_id} didn't finish in {timeout}s"
        await asyncio.sleep(2)


async def local_pool(client, name, path, host_id):
    """A Local storage pool at path, attached to host_id."""
    pool_id = UUID(
        str(
            await call_api(
                create_pool,
                client=client,
                body=NewStoragePool(name=name, pool_type=StoragePoolType.LOCAL, config={"path": path}),
            )
        ).strip('"')
    )
    await call_api(
        attach_pool_host,
        client=client,
        pool_id=pool_id,
        body=AttachPoolHostRequest(host_id=host_id),
    )
    return pool_id


@contextlib.asynccontextmanager
async def running_vm_with_disk(client, hypervisor, image_format):
    """A running VM with the guest agent and a 64 MiB image of its own
    (`raw` or `qcow2`) as its only disk, /dev/vda, in a local pool of its own
    on the VM's host. Deleting the VM deletes its snapshots and backups."""
    test_id = uuid.uuid4().hex[:8]
    pool_path = f"/var/lib/qarax/e2e-vmdisk-{test_id}"
    disk_path = f"{pool_path}/disk.img"
    vm_id = pool_id = disk_id = None
    try:
        vm_id = UUID(
            str(
                await call_api(
                    create_vm,
                    client=client,
                    body=NewVm(
                        name=f"e2e-vmdisk-{test_id}",
                        hypervisor=hypervisor,
                        boot_vcpus=1,
                        max_vcpus=1,
                        memory_size=256 * MIB,
                        guest_agent=True,
                    ),
                )
            ).strip('"')
        )
        vm = await call_api(get_vm, client=client, vm_id=vm_id)
        pool_id = await local_pool(client, f"e2e-vmdisk-{test_id}", pool_path, vm.host_id)
        create_image_on_nodes(disk_path, 64 * MIB, image_format)
        disk_id = UUID(
            str(
                await call_api(
                    create_storage_object,
                    client=client,
                    body=NewStorageObject(
                        name=f"e2e-vmdisk-{test_id}",
                        storage_pool_id=str(pool_id),
                        object_type=StorageObjectType.DISK,
                        size_bytes=64 * MIB,
                        config={"path": disk_path},
                    ),
                )
            ).strip('"')
        )
        # Before the start: Firecracker drives can't be hotplugged.
        await call_api(
            attach_disk,
            client=client,
            vm_id=vm_id,
            body=AttachDiskRequest(storage_object_id=disk_id),
        )
        await call_api(start_vm, client=client, vm_id=vm_id)
        await wait_for_status(client, vm_id, VmStatus.RUNNING, timeout=60)
        yield vm_id
    finally:
        if vm_id:
            await call_api(delete_vm, client=client, vm_id=vm_id)
        if disk_id:
            await call_api(delete_storage_object, client=client, object_id=disk_id)
        if pool_id:
            await call_api(delete_pool, client=client, pool_id=pool_id)
        remove_file_from_nodes(disk_path)


def write_disk_marker(marker):
    """A guest script that writes marker at the start of /dev/vda."""
    return f"printf {marker} | busybox dd of=/dev/vda conv=notrunc 2>/dev/null && busybox sync"


def read_disk_marker(length):
    """A guest script that prints the first length bytes of /dev/vda, read
    from the disk past the guest's page cache."""
    return f"echo 3 > /proc/sys/vm/drop_caches; busybox dd if=/dev/vda bs={length} count=1 2>/dev/null"
