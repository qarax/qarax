"""Shared helpers for qarax e2e tests."""

import asyncio
import contextlib
import json
import os
import shlex
import subprocess
import time
import uuid
from pathlib import Path

import httpx2

QARAX_URL = os.getenv("QARAX_URL", "http://localhost:8000")
# The ingress, and the domain docker-compose.yml gives it (INGRESS_DOMAIN).
INGRESS_URL = os.getenv("QARAX_INGRESS_URL", "http://localhost:8001")
INGRESS_DOMAIN = "vms.localhost"
QARAX_TEST_TOKEN = os.getenv("QARAX_TEST_TOKEN", "e2e-test-token")
AUTH_HEADERS = {"Authorization": f"Bearer {QARAX_TEST_TOKEN}"}
VM_OPERATION_TIMEOUT = 30
MIB = 1024 * 1024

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


class Api:
    """The qarax REST API under /v1, for `async with`.

    Each call asserts the response status, showing the body when it differs,
    and returns the decoded body: JSON, the plain-text id most creates return,
    or bytes (a file, a process's output, an empty body). `http` is the
    underlying client, for a status a test waits through (503 until a guest
    agent answers), headers, streams and raw bodies.
    """

    def __init__(self):
        # No timeout, as with the generated client before it: a graceful stop
        # or a migration holds its call for many seconds, and pytest-timeout
        # bounds each test.
        self.http = httpx2.AsyncClient(
            base_url=f"{QARAX_URL}/v1", headers=AUTH_HEADERS, timeout=None
        )

    async def __aenter__(self):
        return self

    async def __aexit__(self, *exc_info):
        await self.http.aclose()

    async def call(self, method, path, json=None, expect=200):
        response = await self.http.request(method, path, json=json)
        assert response.status_code == expect, (
            f"{method} {path}: HTTP {response.status_code}, expected {expect}: {response.text}"
        )
        # A 204 has no body, though some handlers label it application/json.
        if response.status_code == 204:
            return None
        content_type = response.headers.get("content-type", "")
        if content_type.startswith("application/json"):
            return response.json()
        if content_type.startswith("text/"):
            return response.text
        return response.content

    async def get(self, path, expect=200):
        return await self.call("GET", path, expect=expect)

    async def post(self, path, json=None, expect=200):
        return await self.call("POST", path, json, expect)

    async def put(self, path, json=None, expect=200):
        return await self.call("PUT", path, json, expect)

    async def patch(self, path, json=None, expect=200):
        return await self.call("PATCH", path, json, expect)

    async def delete(self, path, expect=204):
        return await self.call("DELETE", path, expect=expect)


async def get_from_guest(vm, port, path):
    """GET path, through the ingress, from the server on a port of a VM's guest;
    returns the response's text. vm is the VM's name or id."""
    headers = {
        "Host": f"{port}-{vm}.{INGRESS_DOMAIN}",
        "X-Qarax-Token": QARAX_TEST_TOKEN,
    }
    async with httpx2.AsyncClient(timeout=VM_OPERATION_TIMEOUT) as http:
        response = await http.get(f"{INGRESS_URL}{path}", headers=headers)
    assert response.status_code == 200, f"{response.status_code}: {response.text}"
    return response.text


def shell(script, timeout=15):
    """An exec request for a /bin/sh script, which waits for it and stops it
    after timeout seconds."""
    return {"command": script, "wait_secs": timeout + 5, "kill_after_secs": timeout}


def program(*argv, timeout=15):
    """An exec request for a program and its arguments, which waits for it and
    stops it after timeout seconds."""
    return {"argv": list(argv), "wait_secs": timeout + 5, "kill_after_secs": timeout}


async def exec_when_ready(client, vm_id, script, timeout=60):
    """Run a shell script in the guest once its agent answers, within timeout
    seconds, and return the process, with its output in ["output"]["text"]."""
    deadline = time.monotonic() + timeout
    while True:
        response = await client.http.post(
            f"/vms/{vm_id}/exec", json=shell(script, timeout=20)
        )
        if response.status_code == 200:
            return response.json()
        # 503 until the guest agent is up.
        assert response.status_code == 503, response.text
        assert time.monotonic() < deadline, "the guest agent never answered"
        await asyncio.sleep(1)


async def up_hosts(client):
    """The hosts in UP state."""
    return [h for h in (await client.get("/hosts"))["items"] if h["status"] == "up"]


async def get_host(client, host_id):
    """Host host_id, from the host list: the API has no GET for one host."""
    [host] = [h for h in (await client.get("/hosts"))["items"] if h["id"] == host_id]
    return host


async def init_host(client, host_id, timeout=NODE_RESTART_TIMEOUT):
    """Initialize a host, retrying until its node answers gRPC (it may still be
    booting, or restarting).

    Init probes the node and only then marks the host UP; a status PATCH would
    only write the database.
    """
    deadline = time.monotonic() + timeout
    while (
        response := await client.http.post(f"/hosts/{host_id}/init")
    ).status_code != 200:
        assert time.monotonic() < deadline, (
            f"init of host {host_id} still failing after {timeout}s: "
            f"HTTP {response.status_code} {response.text}"
        )
        await asyncio.sleep(2)


async def register_host(client, name, address, port):
    """The id of the host at address, registered as name unless a host has
    that address already, once initialized."""
    hosts = (await client.get("/hosts"))["items"]
    host_id = next((h["id"] for h in hosts if h["address"] == address), None)
    if host_id is None:
        host_id = await client.post(
            "/hosts",
            json={"name": name, "address": address, "port": port, "host_user": "root"},
            expect=201,
        )
    await init_host(client, host_id)
    return host_id


async def wait_for_host_status(client, host_id, status, timeout=120):
    """Poll until a host reaches status, failing at once if its install failed."""
    deadline = time.monotonic() + timeout
    while (host := await get_host(client, host_id))["status"] != status:
        assert host["status"] != "installation_failed", (
            f"Host {host_id} reached installation_failed (expected {status}): "
            f"{host.get('installation_error')}"
        )
        if time.monotonic() >= deadline:
            raise TimeoutError(
                f"Host {host_id} did not reach {status} within {timeout}s. "
                f"Current: {host['status']}"
            )
        await asyncio.sleep(1)
    return host


@contextlib.asynccontextmanager
async def isolated_network(client, test_id, hosts, octet):
    """An isolated 10.<octet>.0.0/24 network, gateway .1, on every one of
    `hosts`, since a VM may land on any of them. Yields its id; deleted on
    exit, once the test has deleted the VMs on it."""
    net_id = await client.post(
        "/networks",
        json={
            "name": f"e2e-net-{octet}-{test_id}",
            "subnet": f"10.{octet}.0.0/24",
            "gateway": f"10.{octet}.0.1",
            "type": "isolated",
        },
        expect=201,
    )
    attached_host_ids = []
    try:
        for host in hosts:
            await client.post(
                f"/networks/{net_id}/hosts",
                json={
                    "host_id": host["id"],
                    "bridge_name": f"br-10-{octet}-{test_id[:4]}",
                },
                expect=204,
            )
            attached_host_ids.append(host["id"])
        yield net_id
    finally:
        for host_id in attached_host_ids:
            await client.delete(f"/networks/{net_id}/hosts/{host_id}")
        await client.delete(f"/networks/{net_id}")


async def create_vm(client, name, **fields):
    """Create a VM, 1 vCPU and 256 MiB on Cloud Hypervisor unless fields say
    otherwise, and return its id."""
    vm = {
        "hypervisor": "cloud_hv",
        "boot_vcpus": 1,
        "max_vcpus": 1,
        "memory_size": 256 * MIB,
    }
    return await client.post("/vms", json={"name": name, **vm, **fields}, expect=201)


async def wait_for_status(client, vm_id, status, timeout=VM_OPERATION_TIMEOUT):
    """Poll until a VM reaches status; return the VM."""
    deadline = time.monotonic() + timeout
    while (vm := await client.get(f"/vms/{vm_id}"))["status"] != status:
        if time.monotonic() >= deadline:
            raise TimeoutError(
                f"VM {vm_id} did not reach {status} within {timeout}s. Current: {vm['status']}"
            )
        await asyncio.sleep(0.5)
    return vm


async def vm_status(client, vm_id):
    return (await client.get(f"/vms/{vm_id}"))["status"]


async def start_vm(client, vm_id, timeout=VM_OPERATION_TIMEOUT):
    """Start a VM and wait until it runs; on timeout, say how its start job
    ended. Returns the VM."""
    job_id = (await client.post(f"/vms/{vm_id}/start", expect=202))["job_id"]
    try:
        return await wait_for_status(client, vm_id, "running", timeout)
    except TimeoutError as e:
        job = await client.get(f"/jobs/{job_id}")
        raise TimeoutError(f"{e}. Start job {job['status']}: {job.get('error')}") from e


async def wait_for_job(client, job_id, timeout=300):
    """Wait for a job to complete, failing the test if it fails or takes
    longer than timeout seconds. Returns the job."""
    deadline = time.monotonic() + timeout
    while (job := await client.get(f"/jobs/{job_id}"))["status"] != "completed":
        assert job["status"] != "failed", f"job {job_id} failed: {job.get('error')}"
        assert time.monotonic() < deadline, f"job {job_id} didn't finish in {timeout}s"
        await asyncio.sleep(2)
    return job


async def local_pool(client, name, path, host_ids):
    """A Local storage pool at path, attached to each of host_ids."""
    pool_id = await client.post(
        "/storage-pools",
        json={"name": name, "pool_type": "local", "config": {"path": path}},
        expect=201,
    )
    for host_id in host_ids:
        await client.post(
            f"/storage-pools/{pool_id}/hosts", json={"host_id": host_id}, expect=204
        )
    return pool_id


@contextlib.asynccontextmanager
async def snapshot_pool(client):
    """A Local storage pool of its own on every UP host, for snapshots of VMs
    that are gone when it ends."""
    name = f"e2e-snapshots-{uuid.uuid4().hex[:8]}"
    host_ids = [host["id"] for host in await up_hosts(client)]
    pool_id = await local_pool(client, name, f"/var/lib/qarax/{name}", host_ids)
    try:
        yield pool_id
    finally:
        await client.delete(f"/storage-pools/{pool_id}")


async def create_disk(client, name, pool_id, path, size_bytes):
    """A disk storage object for the image at path in pool_id; returns its id."""
    return await client.post(
        "/storage-objects",
        json={
            "name": name,
            "storage_pool_id": pool_id,
            "object_type": "disk",
            "size_bytes": size_bytes,
            "config": {"path": path},
        },
        expect=201,
    )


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


def bridge_exists(container, bridge_name):
    """Whether the node in container has the bridge of a network."""
    link = docker("exec", container, "ip", "link", "show", bridge_name, check=False)
    return link.returncode == 0


def node_has_vm(container, vm_id):
    """Whether the node in container has vm_id, running or not: it keeps the
    config of each of its VMs until the VM is deleted there."""
    files = docker("exec", container, "ls", NODE_RUNTIME_DIR).stdout.split()
    return f"{vm_id}.json" in files or f"{vm_id}.fc.json" in files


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


# What streamed_transitions lists of a VM that its host interrupted, once it
# runs again.
RESTARTED = ["running→interrupted", "interrupted→pending", "pending→running"]


async def wait_for_restart(transitions, timeout):
    """Wait until a VM's `streamed_transitions` say that its host interrupted it
    and that it runs again, and that nothing else happened to it."""
    deadline = time.monotonic() + timeout
    while len(transitions) < len(RESTARTED):
        assert time.monotonic() < deadline, f"didn't restart: {transitions}"
        await asyncio.sleep(1)
    assert transitions == RESTARTED


def compose(*args):
    """Run a docker compose command against the e2e stack."""
    subprocess.run(
        ["docker", "compose", *args],
        cwd=E2E_DIR,
        check=True,
        capture_output=True,
        timeout=DOCKER_TIMEOUT,
    )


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
                "exec",
                container,
                "tail",
                "-c",
                str(max_bytes),
                f"/var/lib/qarax/vms/{name}",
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
                    f"--- {container} log lines for the VM ---\n"
                    + "\n".join(mentions[-40:])
                )
    return f"(no console log for VM {vm_id} on any node)"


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
        vm_id = await create_vm(
            client, f"e2e-vmdisk-{test_id}", hypervisor=hypervisor, guest_agent=True
        )
        vm = await client.get(f"/vms/{vm_id}")
        pool_id = await local_pool(
            client, f"e2e-vmdisk-{test_id}", pool_path, [vm["host_id"]]
        )
        create_image_on_nodes(disk_path, 64 * MIB, image_format)
        disk_id = await create_disk(
            client, f"e2e-vmdisk-{test_id}", pool_id, disk_path, 64 * MIB
        )
        # Before the start: Firecracker drives can't be hotplugged.
        await client.post(
            f"/vms/{vm_id}/disks", json={"storage_object_id": disk_id}, expect=201
        )
        await start_vm(client, vm_id, timeout=60)
        yield vm_id
    finally:
        if vm_id:
            await client.delete(f"/vms/{vm_id}")
        if disk_id:
            await client.delete(f"/storage-objects/{disk_id}")
        if pool_id:
            await client.delete(f"/storage-pools/{pool_id}")
        remove_file_from_nodes(disk_path)


def write_disk_marker(marker):
    """A guest script that writes marker at the start of /dev/vda."""
    return f"printf {marker} | busybox dd of=/dev/vda conv=notrunc 2>/dev/null && busybox sync"


def read_disk_marker(length):
    """A guest script that prints the first length bytes of /dev/vda, read
    from the disk past the guest's page cache."""
    return f"echo 3 > /proc/sys/vm/drop_caches; busybox dd if=/dev/vda bs={length} count=1 2>/dev/null"
