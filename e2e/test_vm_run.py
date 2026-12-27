"""E2E tests for VMs run from a template: guest commands and files, forks,
pools, the idle timeout and suspend."""

import asyncio
import contextlib
import json
import os
import re
import time
import uuid

import pytest
import pytest_asyncio

from helpers import (
    MIB,
    NODE_CONTAINER_PREFIX,
    REGISTRY_INTERNAL_URL,
    REGISTRY_PUSH_URL,
    Api,
    containers,
    create_disk,
    create_sparse_file_on_nodes,
    docker,
    exec_when_ready,
    get_from_guest,
    isolated_network,
    local_pool,
    program,
    qarax_cli,
    remove_file_from_nodes,
    shell,
    snapshot_pool,
    start_vm,
    up_hosts,
    vm_diagnostics,
    wait_for_job,
    wait_for_status,
)

RUN_READY_TIMEOUT = int(os.getenv("RUN_READY_TIMEOUT", "120"))
# Idle timeout + reaper interval (10s) + slack for the VM's suspend.
REAPER_GRACE_SECS = 60
TRANSFER_TIMEOUT = 30


async def create_template(client, prefix, hypervisor, **fields):
    """Create a template of 1 vCPU, 256 MiB VMs on hypervisor (None for the
    default), named prefix and a random suffix, and return its id."""
    template = {"name": f"{prefix}-{uuid.uuid4().hex[:8]}", "hypervisor": hypervisor}
    template |= {"boot_vcpus": 1, "max_vcpus": 1, "memory_size": 256 * MIB}
    return await client.post("/vm-templates", json=template | fields, expect=201)


async def transfer_object(client, pool_id, name, source, object_type):
    """Transfer the node's file at source into pool_id as a storage object
    named name, and return the object's id once it is there."""
    transfer = await client.post(
        f"/storage-pools/{pool_id}/transfers",
        json={"name": name, "source": source, "object_type": object_type},
        expect=202,
    )
    path = f"/storage-pools/{pool_id}/transfers/{transfer['id']}"
    deadline = time.monotonic() + TRANSFER_TIMEOUT
    while (transfer := await client.get(path))["status"] != "completed":
        assert transfer["status"] != "failed", (
            f"{object_type} transfer failed: {transfer.get('error_message')}"
        )
        assert time.monotonic() < deadline, (
            f"{object_type} transfer did not complete in time"
        )
        await asyncio.sleep(0.5)
    assert transfer["storage_object_id"], transfer
    return transfer["storage_object_id"]


async def create_bootable_template(
    client,
    hypervisor,
    *,
    cloud_init_user_data=None,
    root_disk_bytes=None,
    kernel_params="console=ttyS0",
):
    """Create a bootable template and return (template_id, cleanup_resources).

    With `root_disk_bytes`, its VMs get a blank raw disk of that size, /dev/vda,
    in the template's local pool: they still boot the test initramfs."""
    test_id = uuid.uuid4().hex[:8]
    hosts = await up_hosts(client)
    assert hosts, "Expected at least one UP host"

    # A local pool lives on one host.
    pool_path = f"/var/lib/qarax/e2e-run-{test_id}"
    pool_id = await local_pool(
        client, f"e2e-run-pool-{test_id}", pool_path, [hosts[0]["id"]]
    )
    kernel_name = f"e2e-run-kernel-{test_id}"
    kernel_id = await transfer_object(
        client, pool_id, kernel_name, "/var/lib/qarax/images/vmlinux", "kernel"
    )
    kernels = (await client.get(f"/storage-objects?name={kernel_name}"))["items"]
    assert kernel_id in [kernel["id"] for kernel in kernels], (
        "Expected transferred kernel storage object"
    )
    initrd_id = await transfer_object(
        client,
        pool_id,
        f"e2e-run-initrd-{test_id}",
        "/var/lib/qarax/images/test-initramfs.gz",
        "initrd",
    )
    object_ids, files = [kernel_id, initrd_id], []
    template = {"boot_mode": "kernel", "cloud_init_user_data": cloud_init_user_data}

    if root_disk_bytes is not None:
        root_disk_path = f"{pool_path}/e2e-root-{test_id}.raw"
        create_sparse_file_on_nodes(root_disk_path, root_disk_bytes)
        files.append(root_disk_path)
        root_disk_id = await create_disk(
            client,
            f"e2e-run-root-{test_id}",
            pool_id,
            root_disk_path,
            root_disk_bytes,
        )
        object_ids.insert(0, root_disk_id)
        template["root_disk_object_id"] = root_disk_id

    boot_source_id = await client.post(
        "/boot-sources",
        json={
            "name": f"e2e-run-boot-{uuid.uuid4().hex[:8]}",
            "kernel_image_id": kernel_id,
            "kernel_params": kernel_params,
            "initrd_image_id": initrd_id,
        },
        expect=201,
    )
    template_id = await create_template(
        client,
        "e2e-run-template",
        hypervisor,
        boot_source_id=boot_source_id,
        **template,
    )
    return template_id, {
        "pool_id": pool_id,
        # Each after what refers to it.
        "paths": [
            f"/vm-templates/{template_id}",
            f"/boot-sources/{boot_source_id}",
            *(f"/storage-objects/{object_id}" for object_id in object_ids),
            f"/storage-pools/{pool_id}",
        ],
        "files": files,
    }


async def delete_tolerating_404(client, path):
    """Delete a resource; a 404 means a test already removed it, anything else fails."""
    response = await client.http.delete(path)
    assert response.status_code in (204, 404), (
        f"DELETE {path}: HTTP {response.status_code}: {response.text}"
    )


async def cleanup_bootable_template(client, resources):
    for path in resources["paths"]:
        await delete_tolerating_404(client, path)
    for path in resources["files"]:
        remove_file_from_nodes(path)


@contextlib.asynccontextmanager
async def bootable_template(client, hypervisor, **options):
    """create_bootable_template as a context manager: yields the
    template's id, and cleans up after the test's own cleanup."""
    template_id, resources = await create_bootable_template(
        client, hypervisor, **options
    )
    try:
        yield template_id
    finally:
        await cleanup_bootable_template(client, resources)


@contextlib.asynccontextmanager
async def vm_template(client, prefix, hypervisor, **fields):
    """create_template as a context manager: yields the template's id, and
    deletes it after the test's own cleanup."""
    template_id = await create_template(client, prefix, hypervisor, **fields)
    try:
        yield template_id
    finally:
        await client.delete(f"/vm-templates/{template_id}")


@contextlib.asynccontextmanager
async def template_pool(client, template_id, **config):
    """Give a template a pool of config. Yields the pool as
    configured; deletes it, which destroys its seeds and members, after the
    test's own cleanup."""
    path = f"/vm-templates/{template_id}/pool"
    pool = await client.put(path, json=config)
    try:
        yield pool
    finally:
        await client.delete(path)


@contextlib.asynccontextmanager
async def vm_cleanup(client):
    """Yields a list for the API paths of the VMs a test runs and of those it
    forks from them, which are deleted, newest first, when it ends:
    synchronously, so what they used can go next."""
    made = []
    try:
        yield made
    finally:
        for path in reversed(made):
            await client.delete(path)


@pytest_asyncio.fixture(scope="module", loop_scope="module")
async def run_template():
    """Create an explicitly bootable Cloud Hypervisor template for these tests.

    Shared by the module: tests only create VMs from it, and the pool
    test removes the pool it configures.
    """
    async with (
        Api() as client,
        bootable_template(client, "cloud_hv") as template_id,
    ):
        yield template_id


async def run_vm(client, name, template_id, **fields):
    """Run a VM of a template; returns its id (vm_id) and that of the job
    (job_id) that completes once its guest agent answers."""
    return await client.post(
        f"/vm-templates/{template_id}/run", json={"name": name} | fields, expect=202
    )


async def wait_until_ready(client, created, timeout=RUN_READY_TIMEOUT):
    """Wait until a VM run_vm made takes commands, failing with why if it
    never does."""
    await wait_for_job(client, created["job_id"], timeout)


async def ready_vm(client, made, name, template_id, **fields):
    """Run a VM of a template, idle for at most 300 s unless fields say
    otherwise, add it to made, and wait until it is ready; returns what
    run_vm does."""
    fields = {"idle_timeout_secs": 300} | fields
    created = await run_vm(client, name, template_id, **fields)
    made.append(f"/vms/{created['vm_id']}")
    await wait_until_ready(client, created)
    return created


async def claim(client, made, name, template_id):
    """Run a VM of a template whose pool has one to hand out or a seed to
    fork, so it is ready at once, and add it to made; returns what run_vm
    does."""
    created = await run_vm(client, name, template_id, idle_timeout_secs=300)
    made.append(f"/vms/{created['vm_id']}")
    job = await client.get(f"/jobs/{created['job_id']}")
    assert job["status"] == "completed", job
    return created


async def fork_vm(client, made, source, count, **request):
    """Fork the VM run_vm made count times and add the forks to made; returns
    the forks, running VMs. A failure shows what the source's node knows of
    its VM."""
    response = await client.http.post(
        f"/vms/{source['vm_id']}/fork", json={"count": count, **request}
    )
    assert response.status_code == 201, (
        f"{response.text}\n{vm_diagnostics(source['vm_id'])}"
    )
    forks = response.json()
    made.extend(f"/vms/{fork['id']}" for fork in forks)
    return forks


async def run(client, exec_path, request):
    """Run an exec request (shell() or program()) at a VM's exec_path,
    failing unless it exits 0; returns its output, stripped."""
    result = await client.post(exec_path, json=request)
    assert result["exit_code"] == 0, f"{request}: {result['output']['text']}"
    return result["output"]["text"].strip()


async def sh(client, vm_id, script):
    """Run a shell script in a VM's guest, failing unless it exits 0; returns
    its output, stripped."""
    return await run(client, f"/vms/{vm_id}/exec", shell(script))


async def root_fstype(client, vm_id):
    """The type of the filesystem a VM's guest has at /."""
    return await sh(client, vm_id, "awk '$2 == \"/\" { print $3 }' /proc/mounts")


async def guest_file(client, vm_id, path, timeout=30):
    """A file in a VM's guest, stripped, once it is there and not empty."""
    deadline = time.monotonic() + timeout
    while not (text := await sh(client, vm_id, f"cat {path} 2>/dev/null || true")):
        assert time.monotonic() < deadline, f"{path} never appeared in VM {vm_id}"
        await asyncio.sleep(0.5)
    return text


async def fork_env(client, vm_id):
    """The QARAX_ variables the workload of a fork of a fork_point_image_ref
    VM went on with."""
    text = await guest_file(client, vm_id, "/root/fork-env")
    return dict(line.split("=", 1) for line in text.splitlines())


def push_image(name, setup, *changes):
    """Push alpine with the shell script setup run in it, and changes made to
    its config (Dockerfile instructions), to the test registry as test/{name};
    returns its internal ref."""
    builder = f"e2e-{name}-{uuid.uuid4().hex[:8]}"
    tag = f"{REGISTRY_PUSH_URL}/test/{name}:latest"
    docker("pull", "alpine:latest")
    try:
        docker("run", "--name", builder, "alpine:latest", "sh", "-ec", setup)
        options = [option for change in changes for option in ("--change", change)]
        docker("commit", *options, builder, tag)
    finally:
        docker("rm", builder, check=False)
    docker("push", tag)
    return f"{REGISTRY_INTERNAL_URL}/test/{name}:latest"


@pytest.fixture(scope="module")
def user_image_ref():
    """An image whose User is app, uid 1234 of group 2345 and also in group
    3456. Its workload opens its console anew, then writes who it runs as to
    /home/app/workload."""
    workload = (
        "echo up > /dev/stdout && echo $(id -u) $(id -g) $HOME > /home/app/workload;"
        " exec sleep 1000000"
    )
    return push_image(
        "user",
        "addgroup -g 2345 app; addgroup -g 3456 extra;"
        " adduser -D -u 1234 -G app app; addgroup app extra",
        "USER app",
        f"CMD {json.dumps(['sh', '-c', workload])}",
    )


@pytest.fixture(scope="module")
def fork_point_image_ref():
    """An image whose workload warms up, writing /root/warm, and waits at its
    fork point; in a fork it goes on, writing the QARAX_ variables and the
    hostname it finds to /root/fork-env and /root/fork-hostname. It has a
    machine ID and an SSH host key for each fork to replace."""
    workload = (
        "echo warm > /root/warm; exec /run/qarax/bin/qarax-fork-point -- sh -c "
        "'env | grep ^QARAX_ | sort > /root/fork-env; "
        "hostname > /root/fork-hostname; exec sleep 1000000'"
    )
    return push_image(
        "fork-point",
        "apk add --no-cache openssh-keygen; mkdir -p /etc/ssh;"
        " ssh-keygen -q -t ed25519 -N '' -f /etc/ssh/ssh_host_ed25519_key;"
        " head -c 16 /dev/urandom | md5sum | cut -c 1-32 > /etc/machine-id",
        f"CMD {json.dumps(['sh', '-c', workload])}",
    )


async def wait_for_pool(client, template_id, done, what):
    """Poll the template's pool until done(pool) holds, and return it;
    `what` names the condition for the timeout's message."""
    path = f"/vm-templates/{template_id}/pool"
    deadline = time.monotonic() + RUN_READY_TIMEOUT
    while not done(pool := await client.get(path)):
        assert time.monotonic() < deadline, (
            f"Pool for template {template_id} did not reach {what}: {pool}"
        )
        await asyncio.sleep(2)
    return pool


async def wait_for_pool_ready(client, template_id, min_ready=1):
    """Poll the pool endpoint until the requested number of warm members are ready."""
    return await wait_for_pool(
        client,
        template_id,
        lambda pool: pool["current_ready"] >= min_ready,
        f"{min_ready} ready member(s)",
    )


async def wait_for_ready_seeds(client, template_id, count=1):
    """Poll the pool until it has count seeds, all ready."""
    return await wait_for_pool(
        client,
        template_id,
        lambda pool: [seed["status"] for seed in pool["seeds"]] == ["ready"] * count,
        f"{count} ready seed(s)",
    )


async def test_a_vm_run_of_a_template_is_ready_when_its_job_completes(
    client, run_template
):
    """Running a VM of a template that has no pool boots one of the name
    asked for: its job, a vm_run job of the VM, completes once the VM runs
    and takes commands, and its idle timeout counts only from then."""
    name = f"e2e-run-{uuid.uuid4().hex[:8]}"
    created = await run_vm(client, name, run_template, idle_timeout_secs=600)
    path = f"/vms/{created['vm_id']}"
    try:
        booting = await client.get(path)
        assert booting["name"] == name
        job = await client.get(f"/jobs/{created['job_id']}")
        assert (job["job_type"], job["resource_id"]) == ("vm_run", created["vm_id"])
        if job["status"] != "completed":
            # Without one, a VM that takes long to boot isn't deleted as idle.
            assert booting["idle_timeout_secs"] is None, booting

        await wait_until_ready(client, created)
        vm = await client.get(path)
        assert vm["status"] == "running", vm["status"]
        assert vm["idle_timeout_secs"] == 600
        assert await sh(client, created["vm_id"], "echo ready") == "ready"
    finally:
        await client.delete(path)


async def test_deleting_a_vm_as_it_boots_fails_its_run_job(client, run_template):
    """A VM deleted before it was ready is gone, and its run job ends failed
    rather than waiting for it."""
    created = await run_vm(client, f"e2e-run-del-{uuid.uuid4().hex[:8]}", run_template)
    await client.delete(f"/vms/{created['vm_id']}")
    await client.get(f"/vms/{created['vm_id']}", expect=404)

    deadline = time.monotonic() + RUN_READY_TIMEOUT
    path = f"/jobs/{created['job_id']}"
    while (job := await client.get(path))["status"] in ("pending", "running"):
        assert time.monotonic() < deadline, f"the run job never ended: {job}"
        await asyncio.sleep(1)
    assert job["status"] == "failed", job


async def test_a_run_defaults_to_firecracker_when_its_template_omits_the_hypervisor(
    client,
):
    """A VM run from a template that leaves its hypervisor unset is on Firecracker."""
    async with (
        bootable_template(client, None) as template_id,
        vm_cleanup(client) as made,
    ):
        created = await ready_vm(
            client,
            made,
            f"e2e-run-fc-default-{uuid.uuid4().hex[:8]}",
            template_id,
            idle_timeout_secs=120,
        )
        vm = await client.get(f"/vms/{created['vm_id']}")
        assert vm["hypervisor"] == "firecracker"

        result = await client.post(
            f"/vms/{created['vm_id']}/exec",
            json=shell("printf run-fc-default && uname -s"),
        )
        assert result["exit_code"] == 0
        assert result["timed_out"] is False
        assert "run-fc-default" in result["output"]["text"]
        assert "Linux" in result["output"]["text"]


@pytest.mark.parametrize("hypervisor", ["firecracker", "cloud_hv"])
async def test_vm_fork_continues_from_its_source(client, hypervisor):
    """A fork continues from its source's state, files and running processes
    included, with a random generator of its own; afterwards each one's
    changes are its own."""
    # The test initramfs symlinks only some busybox applets.
    random_bytes = "/bin/busybox head -c 16 /dev/urandom | /bin/busybox md5sum"
    counter = (
        "/bin/busybox setsid /bin/sh -c "
        "'i=0; while :; do i=$((i+1)); echo $i > /root/counter; sleep 0.1; done' "
        "</dev/null >/dev/null 2>&1 &"
    )

    async with (
        bootable_template(client, hypervisor) as template_id,
        vm_cleanup(client) as made,
    ):
        source = await ready_vm(
            client, made, f"e2e-run-fork-{uuid.uuid4().hex[:8]}", template_id
        )
        await sh(client, source["vm_id"], f"echo source > /root/state && {counter}")

        forks = await fork_vm(client, made, source, 2)
        assert len(forks) == 2
        steps = (await client.get(f"/vms/{source['vm_id']}/journal"))["items"]
        for fork in forks:
            assert fork["status"] == "running", fork["status"]
            assert fork["forked_from"] == source["vm_id"]
            assert fork["forked_at_step"] == steps[-1]["step"]
            journal = await client.get(f"/vms/{fork['id']}/journal")
            assert journal["items"] == steps

        randoms = set()
        for fork in forks:
            assert await sh(client, fork["id"], "cat /root/state") == "source"
            before = int(await sh(client, fork["id"], "cat /root/counter"))
            await asyncio.sleep(1)
            after = int(await sh(client, fork["id"], "cat /root/counter"))
            assert after > before, (
                "the source's counting process didn't continue in the fork"
            )
            randoms.add(await sh(client, fork["id"], random_bytes))
            await sh(client, fork["id"], f"echo {fork['id']} > /root/state")
        randoms.add(await sh(client, source["vm_id"], random_bytes))
        assert len(randoms) == 3, "forks share their source's random generator"

        assert await sh(client, source["vm_id"], "cat /root/state") == "source"
        for fork in forks:
            assert await sh(client, fork["id"], "cat /root/state") == fork["id"]


@pytest.mark.parametrize("hypervisor", ["firecracker", "cloud_hv"])
async def test_vm_fork_is_charged_the_memory_it_holds(client, hypervisor):
    """A fork shares its source's memory: its host is charged what it holds,
    as its node measures it, not its memory size. What its guest frees it
    gives back."""
    # scheduling.unmeasured_memory_ratio of the template's 256 MiB.
    unmeasured = 64 * MIB

    async def allocated(host_id):
        resources = await client.get(f"/hosts/{host_id}/resources")
        return resources["allocated_memory_bytes"]

    async with (
        bootable_template(client, hypervisor) as template_id,
        vm_cleanup(client) as made,
    ):
        # Without an idle timeout, the source is charged its memory size: the
        # host's charge moves with the forks' alone.
        source = await ready_vm(
            client,
            made,
            f"e2e-run-fork-mem-{uuid.uuid4().hex[:8]}",
            template_id,
            idle_timeout_secs=None,
        )
        host_id = (await client.get(f"/vms/{source['vm_id']}"))["host_id"]

        before = await allocated(host_id)
        forks = await fork_vm(client, made, source, 2)
        # A quarter of their memory each until their node has measured them
        # (the resource monitor polls every 30 s), then what they hold: a few
        # MiB each, not 256.
        deadline = time.time() + 75
        while (forked := await allocated(host_id)) - before >= 2 * unmeasured:
            assert time.time() < deadline, (
                f"the forks are still charged {(forked - before) // MIB} MiB"
            )
            await asyncio.sleep(2)
        assert forked - before < 2 * 32 * MIB, forked - before

        # What a fork writes is its own, and charged once its node has
        # measured it.
        await run(
            client,
            f"/vms/{forks[0]['id']}/exec",
            program(
                "/bin/busybox",
                "dd",
                "if=/dev/zero",
                "of=/root/fill",
                "bs=1M",
                "count=96",
                timeout=30,
            ),
        )
        deadline = time.time() + 75
        while (grown := await allocated(host_id) - forked) < 90 * MIB:
            assert time.time() < deadline, (
                f"the fork's charge grew by {grown // MIB} MiB, not by what it wrote"
            )
            await asyncio.sleep(2)

        # Its guest reports the pages it frees through its balloon, and its
        # hypervisor drops them: half or more of what it wrote comes off its
        # charge.
        await run(
            client,
            f"/vms/{forks[0]['id']}/exec",
            program("/bin/busybox", "rm", "/root/fill"),
        )
        deadline = time.time() + 75
        while grown - (kept := await allocated(host_id) - forked) < 48 * MIB:
            assert time.time() < deadline, (
                f"the fork's charge is still up {kept // MIB} MiB "
                f"of {grown // MIB} MiB after it deleted what it wrote"
            )
            await asyncio.sleep(2)


@pytest.mark.parametrize("hypervisor", ["firecracker", "cloud_hv"])
async def test_a_vm_booted_from_erofs_forks_with_its_files_and_processes(
    client, bootable_oci_image_ref, hypervisor
):
    """A VM that boots its image from EROFS forks on either hypervisor:
    each fork runs on its source's pinned image under an overlay root, with
    the files its source wrote there and the processes it ran as they were at
    the fork, since those writes are in guest memory. Its forks outlive it,
    and forked again it forks from where it is then, or from a snapshot, which
    its forks outlive too."""
    test_id = uuid.uuid4().hex[:8]
    # Each count is renamed into place, so a reader never sees it half written.
    counter = (
        "setsid sh -c 'i=0; while :; do i=$((i+1)); echo $i > /root/counter.new; "
        "mv /root/counter.new /root/counter; sleep 0.1; done' </dev/null >/dev/null 2>&1 &"
    )

    # The pool is the snapshot's: the image is an EROFS one its host makes.
    async with (
        snapshot_pool(client) as pool_id,
        vm_template(
            client,
            "e2e-run-erofs",
            hypervisor,
            image_ref=bootable_oci_image_ref,
        ) as template_id,
        vm_cleanup(client) as made,
    ):
        source = await ready_vm(client, made, f"e2e-fork-erofs-{test_id}", template_id)
        source_vm = await client.get(f"/vms/{source['vm_id']}")
        assert await root_fstype(client, source["vm_id"]) == "overlay"
        await sh(client, source["vm_id"], f"echo source > /root/state && {counter}")

        forks = await fork_vm(client, made, source, 2)
        # After the fork point: no fork may see it.
        await sh(client, source["vm_id"], "echo after > /root/after")

        for fork in forks:
            vm = await client.get(f"/vms/{fork['id']}")
            assert vm["image_resolved_ref"] == source_vm["image_resolved_ref"]
            assert await root_fstype(client, fork["id"]) == "overlay"
            assert await sh(client, fork["id"], "cat /root/state") == "source"
            assert (
                await sh(
                    client, fork["id"], "[ -e /root/after ] && echo yes || echo no"
                )
                == "no"
            )
            before = int(await sh(client, fork["id"], "cat /root/counter"))
            deadline = time.monotonic() + 10
            while int(await sh(client, fork["id"], "cat /root/counter")) <= before:
                assert time.monotonic() < deadline, (
                    "the source's counting process didn't continue in the fork"
                )
                await asyncio.sleep(0.2)
            await sh(client, fork["id"], f"echo {fork['id']} > /root/state")

        assert await sh(client, source["vm_id"], "cat /root/state") == "source"
        for fork in forks:
            assert await sh(client, fork["id"], "cat /root/state") == fork["id"]

        # Forked again, it forks from where it is now: on Firecracker,
        # from its memory as it has changed since the first round.
        [again] = await fork_vm(client, made, source, 1)
        assert await sh(client, again["id"], "cat /root/after") == "after"

        snapshots = f"/vms/{source['vm_id']}/snapshots"
        snapshot = await client.post(
            snapshots, json={"storage_pool_id": pool_id}, expect=201
        )
        await sh(client, source["vm_id"], "echo since > /root/after")
        [past] = await fork_vm(client, made, source, 1, snapshot_id=snapshot["id"])
        await client.delete(f"{snapshots}/{snapshot['id']}")
        assert await sh(client, past["id"], "cat /root/after") == "after"
        before = int(await sh(client, past["id"], "cat /root/counter"))
        await asyncio.sleep(1)
        assert int(await sh(client, past["id"], "cat /root/counter")) > before
        await sh(client, past["id"], f"echo {past['id']} > /root/state")
        forks.append(past)

        await client.delete(f"/vms/{source['vm_id']}")
        made.remove(f"/vms/{source['vm_id']}")
        for fork in forks:
            assert await sh(client, fork["id"], "cat /root/state") == fork["id"]


@pytest.mark.parametrize("hypervisor", ["firecracker", "cloud_hv"])
async def test_each_fork_goes_on_from_the_fork_point_as_itself(
    client, fork_point_image_ref, hypervisor
):
    """A VM of a template with a fork point is ready once its workload, warmed
    up, waits there, and it stays there. Each fork's workload goes on from it
    with the fork's identity in its environment and under the fork's name as
    hostname; each fork has a machine ID and an SSH host key of its own."""
    machine_id = "cat /etc/machine-id"
    host_key = "cut -d ' ' -f 2 /etc/ssh/ssh_host_ed25519_key.pub"
    async with (
        vm_template(
            client,
            "e2e-fork-point",
            hypervisor,
            image_ref=fork_point_image_ref,
            fork_point=True,
        ) as template_id,
        vm_cleanup(client) as made,
    ):
        source = await ready_vm(
            client, made, f"e2e-fork-point-{uuid.uuid4().hex[:8]}", template_id
        )
        assert await sh(client, source["vm_id"], "cat /root/warm") == "warm"
        machine_ids = {await sh(client, source["vm_id"], machine_id)}
        host_keys = {await sh(client, source["vm_id"], host_key)}

        forks = await fork_vm(client, made, source, 2)
        indexes = set()
        for fork in forks:
            env = await fork_env(client, fork["id"])
            assert env["QARAX_VM_ID"] == fork["id"]
            assert env["QARAX_FORK_COUNT"] == "2"
            indexes.add(env["QARAX_FORK_INDEX"])
            assert (
                await guest_file(client, fork["id"], "/root/fork-hostname")
                == fork["name"]
            )
            machine_ids.add(await sh(client, fork["id"], machine_id))
            host_keys.add(await sh(client, fork["id"], host_key))
        assert indexes == {"0", "1"}
        assert len(machine_ids) == 3, "a fork kept its source's machine ID"
        assert len(host_keys) == 3, "a fork kept its source's SSH host key"

        assert (
            await sh(
                client,
                source["vm_id"],
                "[ -e /root/fork-env ] && echo going || echo waiting",
            )
            == "waiting"
        )


@pytest.mark.parametrize("hypervisor", ["firecracker", "cloud_hv"])
async def test_vm_fork_on_a_network_gets_addresses_of_its_own(client, hypervisor):
    """Each fork of a VM on a network has a NIC of its own there: its
    guest takes the fork's MAC and address in place of its source's, keeps its
    default route, and the source reaches it."""
    test_id = uuid.uuid4().hex[:8]
    gateway = "10.95.0.1"

    async def guest_nic(vm_id):
        """eth0's MAC, IPv4 address and default gateway, in the guest."""
        out = await sh(
            client,
            vm_id,
            "cat /sys/class/net/eth0/address; ip addr show dev eth0; ip route",
        )
        address = re.search(r"inet (\d+\.\d+\.\d+\.\d+)/", out)
        default = re.search(r"default via (\S+)", out)
        return (
            out.splitlines()[0].strip(),
            address and address.group(1),
            default and default.group(1),
        )

    async def api_address(vm_id):
        nics = await client.get(f"/vms/{vm_id}/nics")
        assert len(nics) == 1, nics
        return nics[0]["ip_address"].split("/")[0]

    async with (
        isolated_network(client, test_id, await up_hosts(client), 95) as network_id,
        bootable_template(client, hypervisor) as template_id,
        vm_cleanup(client) as made,
    ):
        source = await ready_vm(
            client,
            made,
            f"e2e-fork-nic-{test_id}",
            template_id,
            network_id=network_id,
        )
        source_mac, source_address, source_gateway = await guest_nic(source["vm_id"])
        assert (source_address, source_gateway) == (
            await api_address(source["vm_id"]),
            gateway,
        )

        forks = await fork_vm(client, made, source, 2)
        macs, addresses = [source_mac], [source_address]
        for fork in forks:
            mac, address, default = await guest_nic(fork["id"])
            assert address == await api_address(fork["id"]), (fork["id"], address)
            assert default == gateway, (fork["id"], default)
            macs.append(mac)
            addresses.append(address)
        assert len(set(macs)) == 3 and len(set(addresses)) == 3, (macs, addresses)

        # On the network as themselves: the source reaches each fork,
        # each fork its gateway.
        for fork, address in zip(forks, addresses[1:]):
            await sh(client, source["vm_id"], f"ping -c 1 -W 3 {address}")
            await sh(client, fork["id"], f"ping -c 1 -W 3 {gateway}")


async def test_vm_fork_with_cloud_init_has_a_seed_of_its_own(client):
    """A fork of a VM with cloud-init gets a seed image of its own: it
    boots again after its source, and the source's seed, are gone."""
    async with (
        bootable_template(
            client, "firecracker", cloud_init_user_data="#cloud-config\n"
        ) as template_id,
        vm_cleanup(client) as made,
    ):
        source = await ready_vm(
            client, made, f"e2e-fork-ci-{uuid.uuid4().hex[:8]}", template_id
        )
        [fork] = await fork_vm(client, made, source, 1)

        await client.delete(f"/vms/{source['vm_id']}")
        made.remove(f"/vms/{source['vm_id']}")

        # A cold boot opens the seed again: the fork's own.
        await client.post(f"/vms/{fork['id']}/stop")
        await start_vm(client, fork["id"])
        result = await exec_when_ready(client, fork["id"], "cat /sys/block/vda/size")
        assert result["exit_code"] == 0 and int(result["output"]["text"]) > 0, result


async def test_vm_fork_copies_its_data_disk(client):
    """Each fork of a VM with a writable disk gets a copy of it as it was,
    its own: what the source writes after the fork, or a fork writes, the
    others don't see. The copies go with the forks."""
    read = "echo 3 > /proc/sys/vm/drop_caches; /bin/busybox dd if=/dev/vda bs=8 count=1 2>/dev/null"

    def write(text):
        return f"printf {text} | /bin/busybox dd of=/dev/vda bs=8 count=1 conv=fsync 2>/dev/null"

    template_id, resources = await create_bootable_template(
        client, "firecracker", root_disk_bytes=64 * MIB
    )

    async def disks_owned_by(vm_ids):
        objects = await client.get(f"/storage-objects?pool_id={resources['pool_id']}")
        owners = [obj["owner_vm_id"] for obj in objects["items"]]
        return sorted(owner for owner in owners if owner in vm_ids)

    try:
        async with vm_cleanup(client) as made:
            source = await ready_vm(
                client,
                made,
                f"e2e-fork-disk-{uuid.uuid4().hex[:8]}",
                template_id,
            )
            await sh(client, source["vm_id"], write("source--"))

            forks = await fork_vm(client, made, source, 2)
            await sh(client, source["vm_id"], write("after---"))
            for i, fork in enumerate(forks):
                assert await sh(client, fork["id"], read) == "source--"
                await sh(client, fork["id"], write(f"fork-{i}--"))
            assert await sh(client, source["vm_id"], read) == "after---"
            for i, fork in enumerate(forks):
                assert await sh(client, fork["id"], read) == f"fork-{i}--"

            fork_vm_ids = [fork["id"] for fork in forks]
            assert await disks_owned_by(fork_vm_ids) == sorted(fork_vm_ids)
            for fork in forks:
                await client.delete(f"/vms/{fork['id']}")
                made.remove(f"/vms/{fork['id']}")
            assert await disks_owned_by(fork_vm_ids) == []
    finally:
        await cleanup_bootable_template(client, resources)


async def test_a_vm_forked_again_forks_from_a_diff(client):
    """Forking a VM again writes only the memory it dirtied since its last
    fork: the second round's fork has what the source did in between, the
    first round's doesn't."""
    async with (
        bootable_template(client, "firecracker") as template_id,
        vm_cleanup(client) as made,
    ):
        source = await ready_vm(
            client, made, f"e2e-fork-diff-{uuid.uuid4().hex[:8]}", template_id
        )
        await sh(client, source["vm_id"], "echo one > /root/state")
        [first] = await fork_vm(client, made, source, 1)
        await sh(client, source["vm_id"], "echo two > /root/state")
        [second] = await fork_vm(client, made, source, 1)

        assert await sh(client, first["id"], "cat /root/state") == "one"
        assert await sh(client, second["id"], "cat /root/state") == "two"
        assert await sh(client, source["vm_id"], "cat /root/state") == "two"
        logs = "".join(
            docker("logs", container, check=False).stdout
            for container in containers(NODE_CONTAINER_PREFIX)
        )
        assert f"Forking VM {source['vm_id']} from a diff snapshot" in logs


async def test_a_vm_runs_processes_through_its_guest_agent(client, run_template):
    """A VM's processes, through its guest agent: a command's output and
    exit code, what it leaves running in the background, one that outlasts
    its wait and its output as it comes, signals and time limits."""
    created = await run_vm(
        client,
        f"e2e-run-processes-{uuid.uuid4().hex[:8]}",
        run_template,
        idle_timeout_secs=120,
    )
    guest = f"/vms/{created['vm_id']}"
    try:
        await wait_until_ready(client, created)

        # Ready means exec works, at once.
        first = await client.post(
            f"{guest}/exec", json=shell("printf guest-exec && uname -s")
        )
        assert (first["state"], first["exit_code"]) == ("exited", 0), first
        assert first["timed_out"] is False
        assert first["output"]["text"] == "guest-execLinux\n"

        # What a command leaves running doesn't hold up its reply.
        started = time.monotonic()
        background = await client.post(
            f"{guest}/exec", json=shell("sleep 60 & echo started", timeout=30)
        )
        assert time.monotonic() - started < 10
        assert (background["exit_code"], background["output"]["text"]) == (
            0,
            "started\n",
        ), background

        # One that outlasts its wait runs on, and its output comes as it
        # writes it.
        slow = await client.post(
            f"{guest}/exec",
            json={"command": "echo one; sleep 2; echo two", "wait_secs": 0},
        )
        assert slow["state"] == "running", slow
        async with client.http.stream(
            "GET", f"{guest}/processes/{slow['id']}/output", params={"follow": "true"}
        ) as response:
            assert response.status_code == 200
            output = b"".join([chunk async for chunk in response.aiter_bytes()])
        assert output == b"one\ntwo\n"
        slow = await client.get(f"{guest}/processes/{slow['id']}?wait_secs=10")
        assert (slow["state"], slow["exit_code"]) == ("exited", 0), slow

        # A signal ends it, and a time limit, SIGTERM first.
        sleeper = await client.post(
            f"{guest}/exec", json={"argv": ["sleep", "300"], "wait_secs": 0}
        )
        await client.post(
            f"{guest}/processes/{sleeper['id']}/signal", json={"signal": "SIGKILL"}
        )
        sleeper = await client.get(f"{guest}/processes/{sleeper['id']}?wait_secs=10")
        assert (sleeper["exit_code"], sleeper["signal"]) == (137, "SIGKILL"), sleeper
        limited = await client.post(
            f"{guest}/exec",
            json={"argv": ["sleep", "300"], "wait_secs": 15, "kill_after_secs": 1},
        )
        assert (limited["exit_code"], limited["signal"], limited["timed_out"]) == (
            143,
            "SIGTERM",
            True,
        ), limited

        processes = (await client.get(f"{guest}/processes"))["items"]
        assert [process["id"] for process in processes] == [
            limited["id"],
            sleeper["id"],
            slow["id"],
            background["id"],
            first["id"],
        ]
        # The background command exited, whatever it left running.
        assert (await client.get(f"{guest}/processes?running=true"))["items"] == []

        # The journal has them in order, each with its exit, whether its exec
        # saw it or a later look at the process did.
        steps = (await client.get(f"{guest}/journal"))["items"][-6:]
        assert [step["call"]["kind"] for step in steps] == [
            *["exec"] * 4,
            "signal",
            "exec",
        ], steps
        exits = [
            (outcome["process_id"], outcome["exit_code"])
            for step in steps
            if (outcome := step["outcome"])["state"] == "exited"
        ]
        assert exits == [
            (process["id"], process["exit_code"])
            for process in (first, background, slow, sleeper, limited)
        ], steps
    finally:
        await client.delete(guest)


async def test_an_image_runs_as_the_user_it_names(client, user_image_ref):
    """The workload of an image with a User runs as that user, and so do the
    commands run in its VM, unless they name another; the files written to the
    VM are the user's to change."""
    who = "echo $(id -u) $(id -g) $HOME"
    async with (
        vm_template(
            client, "e2e-run-user", "cloud_hv", image_ref=user_image_ref
        ) as template_id,
        vm_cleanup(client) as made,
    ):
        created = await ready_vm(
            client, made, f"e2e-user-{uuid.uuid4().hex[:8]}", template_id
        )
        vm_id = created["vm_id"]
        exec_path = f"/vms/{vm_id}/exec"

        app = "1234 2345 /home/app"
        assert await guest_file(client, vm_id, "/home/app/workload") == app
        assert await sh(client, vm_id, who) == app
        groups = await sh(client, vm_id, "id -G")
        assert set(groups.split()) == {"2345", "3456"}
        assert await sh(client, vm_id, "echo reopened > /dev/stdout") == "reopened"

        for user, runs_as in [("root", "0 0 /root"), ("4321:app", "4321 2345 /")]:
            assert await run(client, exec_path, shell(who) | {"user": user}) == runs_as
        await client.post(
            exec_path, json=shell("true") | {"user": "no-such-user"}, expect=422
        )

        response = await client.http.put(
            f"/vms/{vm_id}/files",
            params={"path": "/home/app/new/notes"},
            content=b"written\n",
        )
        assert response.status_code == 200, response.text
        await sh(
            client,
            vm_id,
            "echo changed >> /home/app/new/notes && touch /home/app/new/other",
        )


async def test_a_vm_keeps_the_files_written_to_it(client, run_template, tmp_path):
    """A VM's files, through its guest agent: a binary file far past what
    a command line holds, written with its mode and read back whole, copies
    in and out with the CLI, and what isn't a file refused."""
    name = f"e2e-run-files-{uuid.uuid4().hex[:8]}"
    created = await run_vm(client, name, run_template, idle_timeout_secs=120)
    guest = f"/vms/{created['vm_id']}"
    try:
        await wait_until_ready(client, created)

        # Every byte value, 1 MiB of them, into directories that don't
        # exist yet.
        data = bytes(range(256)) * 4096
        response = await client.http.put(
            f"{guest}/files",
            params={"path": "/work/e2e/data.bin", "mode": "755"},
            content=data,
            headers={"Content-Type": "application/octet-stream"},
        )
        assert response.status_code == 200, response.text
        written = response.json()
        assert (written["kind"], written["size"], written["mode"]) == (
            "file",
            len(data),
            "0755",
        ), written
        listing = await run(client, f"{guest}/exec", program("ls", "-l", "/work/e2e"))
        [entry] = listing.splitlines()[-1:]
        assert entry.split()[0] == "-rwxr-xr-x", listing
        assert entry.split()[4] == str(len(data)), listing

        response = await client.http.get(
            f"{guest}/files", params={"path": "/work/e2e/data.bin"}
        )
        assert response.status_code == 200, response.content[:200]
        assert response.content == data, "the file read back differs"
        assert response.headers["x-qarax-file-mode"] == "0755"

        # The CLI copies a script in, under its own name, keeping its
        # mode, and the file out again.
        script = tmp_path / "hello.sh"
        script.write_text("#!/bin/sh\necho copied-in\n")
        script.chmod(0o755)
        await asyncio.to_thread(
            qarax_cli, "vm", "cp", str(script), f"{name}:/work/e2e/"
        )
        ran = await client.post(f"{guest}/exec", json=program("/work/e2e/hello.sh"))
        assert (ran["exit_code"], ran["output"]["text"]) == (0, "copied-in\n"), ran
        await asyncio.to_thread(
            qarax_cli, "vm", "cp", f"{name}:/work/e2e/data.bin", str(tmp_path)
        )
        copied = tmp_path / "data.bin"
        assert copied.read_bytes() == data, "the file copied out differs"
        assert copied.stat().st_mode & 0o7777 == 0o755

        # A directory is described, but not read as a file; nothing at a
        # path is not found.
        stat = await client.http.head(f"{guest}/files", params={"path": "/work/e2e"})
        assert stat.status_code == 200
        assert stat.headers["x-qarax-file-kind"] == "directory"
        await client.get(f"{guest}/files?path=/work/e2e", expect=409)
        await client.get(f"{guest}/files?path=/work/e2e/missing", expect=404)
    finally:
        await client.delete(guest)


async def test_a_run_hands_out_a_ready_pool_member(client, run_template):
    """Running a VM of a template whose pool has one ready hands that one out:
    its job is complete in the answer, and the VM takes commands at once."""
    # The template is shared by the module: leave it without a pool.
    async with (
        template_pool(client, run_template, min_ready=1) as configured,
        vm_cleanup(client) as made,
    ):
        assert configured["min_ready"] == 1
        await wait_for_pool_ready(client, run_template)

        name = f"e2e-run-pool-claim-{uuid.uuid4().hex[:8]}"
        created = await run_vm(client, name, run_template, idle_timeout_secs=120)
        made.append(f"/vms/{created['vm_id']}")
        job = await client.get(f"/jobs/{created['job_id']}")
        assert job["status"] == "completed"
        assert job["job_type"] == "vm_run"
        vm = await client.get(f"/vms/{created['vm_id']}")
        assert (vm["name"], vm["idle_timeout_secs"]) == (name, 120), vm
        assert await sh(client, created["vm_id"], "echo claimed") == "claimed"


async def test_an_oci_pool_hands_out_members_that_booted_its_image(
    client, bootable_oci_image_ref
):
    """A pool of a template that boots an OCI image keeps members that pulled
    and booted it: a claim gets one that runs the image at once."""
    async with (
        vm_template(
            client, "e2e-run-oci", "firecracker", image_ref=bootable_oci_image_ref
        ) as template_id,
        template_pool(client, template_id, min_ready=1),
        vm_cleanup(client) as made,
    ):
        await wait_for_pool_ready(client, template_id)
        created = await claim(
            client, made, f"e2e-oci-pool-{uuid.uuid4().hex[:8]}", template_id
        )
        os_release = await run(
            client,
            f"/vms/{created['vm_id']}/exec",
            program("cat", "/etc/os-release"),
        )
        assert "Alpine" in os_release, os_release


@pytest.mark.parametrize(
    "image, hypervisor",
    [(False, "firecracker"), (True, "firecracker"), (True, "cloud_hv")],
    ids=["kernel-firecracker", "oci-firecracker", "oci-cloud_hv"],
)
async def test_a_forking_pool_fills_with_forks_of_its_seed(
    client, bootable_oci_image_ref, image, hypervisor
):
    """A pool that forks keeps one booted VM of its template, its seed, and
    makes its members by forking it from the snapshot of it its node took at
    the seed's first fork: every member continues from the seed's state then,
    its files included, not as it was when the member was made, and the seed
    is never handed out."""
    template = (
        vm_template(client, "e2e-run-oci", hypervisor, image_ref=bootable_oci_image_ref)
        if image
        else bootable_template(client, hypervisor)
    )
    read_marker = "cat /root/marker 2>/dev/null || echo none"
    async with (
        template as template_id,
        template_pool(client, template_id, min_ready=1, fork=True) as configured,
        vm_cleanup(client) as made,
    ):
        assert configured["fork"] is True
        pool = await wait_for_pool_ready(client, template_id)
        [seed] = pool["seeds"]
        assert seed["status"] == "ready", pool
        seed_vm_id = seed["vm_id"]

        # The pool has made a member, so the seed's snapshot is from
        # before this: neither that member nor the next has it.
        await run(
            client, f"/vms/{seed_vm_id}/exec", shell("echo seeded > /root/marker")
        )

        first = await claim(
            client, made, f"e2e-fork-pool-{uuid.uuid4().hex[:8]}", template_id
        )
        assert first["vm_id"] != seed_vm_id
        assert await sh(client, first["vm_id"], read_marker) == "none"

        await wait_for_pool_ready(client, template_id)
        second = await claim(
            client, made, f"e2e-fork-pool-{uuid.uuid4().hex[:8]}", template_id
        )
        assert second["vm_id"] != seed_vm_id
        assert await sh(client, second["vm_id"], read_marker) == "none"

        seed = await client.get(f"/vms/{seed_vm_id}")
        assert seed["status"] == "running", seed["status"]
        marker = await run(
            client, f"/vms/{seed_vm_id}/exec", program("cat", "/root/marker")
        )
        assert marker == "seeded"


async def test_a_pool_that_keeps_only_its_seed_forks_it_for_each_run(client):
    """A forking pool with min_ready 0 keeps its seed and nothing else: each
    VM asked for is forked from the seed on its request, from the
    snapshot of the seed its node took for the first, and the seed keeps
    running."""
    async with (
        bootable_template(client, "firecracker") as template_id,
        template_pool(client, template_id, min_ready=0, fork=True),
        vm_cleanup(client) as made,
    ):
        pool = await wait_for_ready_seeds(client, template_id)
        seed_vm_id = pool["seeds"][0]["vm_id"]

        for marker in ("first", "second"):
            await run(
                client,
                f"/vms/{seed_vm_id}/exec",
                shell(f"echo {marker} > /root/marker"),
            )
            created = await claim(
                client,
                made,
                f"e2e-seed-only-{uuid.uuid4().hex[:8]}",
                template_id,
            )
            assert created["vm_id"] != seed_vm_id
            seen = await run(
                client,
                f"/vms/{created['vm_id']}/exec",
                program("cat", "/root/marker"),
            )
            # The first took the seed's snapshot; the second loads it.
            assert seen == "first"

        # It kept nothing ready, and the same seed.
        pool = await client.get(f"/vm-templates/{template_id}/pool")
        assert pool["current_ready"] == 0, pool
        assert [seed["vm_id"] for seed in pool["seeds"]] == [seed_vm_id], pool
        seed = await client.get(f"/vms/{seed_vm_id}")
        assert seed["status"] == "running", seed["status"]


async def test_a_forking_pool_of_erofs_vms_hands_out_forks_of_its_seed(
    client, bootable_oci_image_ref
):
    """A forking pool whose template boots its image from EROFS keeps a seed
    booted from the image on its host, and each VM asked for is a fork
    of the seed that maps the image as the seed does."""
    async with (
        vm_template(
            client,
            "e2e-run-erofs",
            "firecracker",
            image_ref=bootable_oci_image_ref,
        ) as template_id,
        template_pool(client, template_id, min_ready=0, fork=True),
        vm_cleanup(client) as made,
    ):
        pool = await wait_for_ready_seeds(client, template_id)
        seed_vm_id = pool["seeds"][0]["vm_id"]
        await run(client, f"/vms/{seed_vm_id}/exec", shell("echo seed > /root/marker"))

        created = await run_vm(
            client,
            f"e2e-erofs-pool-{uuid.uuid4().hex[:8]}",
            template_id,
            idle_timeout_secs=300,
        )
        made.append(f"/vms/{created['vm_id']}")
        assert created["vm_id"] != seed_vm_id
        assert await root_fstype(client, created["vm_id"]) == "overlay"
        marker = await run(
            client, f"/vms/{created['vm_id']}/exec", program("cat", "/root/marker")
        )
        assert marker == "seed"


async def test_a_forking_pool_hands_out_forks_that_go_on_from_the_fork_point(
    client, fork_point_image_ref
):
    """The seed of a forking pool of a template with a fork point is ready
    once its workload waits there, and each VM asked for is a fork whose
    workload goes on from it, under the name asked for."""
    async with (
        vm_template(
            client,
            "e2e-fork-point",
            "firecracker",
            image_ref=fork_point_image_ref,
            fork_point=True,
        ) as template_id,
        template_pool(client, template_id, min_ready=0, fork=True),
        vm_cleanup(client) as made,
    ):
        pool = await wait_for_ready_seeds(client, template_id)
        seed_vm_id = pool["seeds"][0]["vm_id"]
        assert await sh(client, seed_vm_id, "cat /root/warm") == "warm"

        name = f"e2e-fork-point-pool-{uuid.uuid4().hex[:8]}"
        created = await claim(client, made, name, template_id)
        env = await fork_env(client, created["vm_id"])
        assert env["QARAX_VM_ID"] == created["vm_id"]
        assert (env["QARAX_FORK_INDEX"], env["QARAX_FORK_COUNT"]) == ("0", "1")
        assert await guest_file(client, created["vm_id"], "/root/fork-hostname") == name


async def test_a_forking_pool_keeps_a_seed_on_each_of_its_seed_hosts(client):
    """A forking pool with seed_hosts 2 keeps a seed on each of two hosts and
    spreads its members across them, each a fork of its own host's seed."""
    if len(await up_hosts(client)) < 2:
        pytest.skip("A seed per host needs two UP hosts")

    async def new_vm():
        created = await run_vm(
            client,
            f"e2e-seed-hosts-{uuid.uuid4().hex[:8]}",
            template_id,
            idle_timeout_secs=300,
        )
        made.append(f"/vms/{created['vm_id']}")
        return created

    async def host_of(created):
        return (await client.get(f"/vms/{created['vm_id']}"))["host_id"]

    # The seeds first: a member made while only one runs would go to its host.
    config = {"min_ready": 0, "fork": True, "seed_hosts": 2}
    # Its VMs boot the nodes' default kernel and initramfs (VM_KERNEL,
    # VM_INITRAMFS), which every node has, so they run on any host: a boot
    # source's files are on one host's local pool.
    async with (
        vm_template(
            client, "e2e-run-default-boot", "firecracker", boot_mode="kernel"
        ) as template_id,
        template_pool(client, template_id, **config),
        vm_cleanup(client) as made,
    ):
        pool = await wait_for_ready_seeds(client, template_id, 2)
        seeds = {seed["host_id"]: seed["vm_id"] for seed in pool["seeds"]}
        assert len(seeds) == 2, f"two seeds on one host: {pool}"
        # Each seed marks the snapshot its first fork takes, so every
        # member forked from it has its host's mark.
        for host_id, seed_vm_id in seeds.items():
            await run(
                client,
                f"/vms/{seed_vm_id}/exec",
                shell(f"echo {host_id} > /root/marker"),
            )

        await client.put(
            f"/vm-templates/{template_id}/pool", json=config | {"min_ready": 2}
        )
        await wait_for_pool_ready(client, template_id, min_ready=2)

        # The two members made first, one on each host; then the two
        # the pool makes up for them, one on each host too: each
        # forked from that host's seed.
        before = [await new_vm(), await new_vm()]
        assert {await host_of(created) for created in before} == set(seeds)
        await wait_for_pool_ready(client, template_id, min_ready=2)
        after = [await new_vm(), await new_vm()]
        after_hosts = [await host_of(created) for created in after]
        assert set(after_hosts) == set(seeds), after_hosts
        for created in before + after:
            marker = await sh(
                client, created["vm_id"], "cat /root/marker 2>/dev/null || echo none"
            )
            assert marker == await host_of(created)

        for seed_vm_id in seeds.values():
            seed = await client.get(f"/vms/{seed_vm_id}")
            assert seed["status"] == "running", seed["status"]


async def test_a_running_vm_goes_on_from_each_of_its_checkpoints(client):
    """A VM checkpointed twice runs on each time, its processes and files as
    they were and its next changes its own. Each checkpoint forks as the VM was
    when it was taken: the later one after the earlier one is deleted, which
    the VM's memory was restored from in between, and a fork of a checkpoint is
    checkpointed in turn."""
    counter = (
        "/bin/busybox setsid /bin/sh -c "
        "'i=0; while :; do i=$((i+1)); echo $i > /root/counter; sleep 0.1; done' "
        "</dev/null >/dev/null 2>&1 &"
    )

    async def checkpoint(vm_id, name):
        """Write name to the VM's state and checkpoint it as that."""
        await sh(client, vm_id, f"echo {name} > /root/state")
        taken = await client.post(
            f"/vms/{vm_id}/checkpoint",
            json={"name": name, "storage_pool_id": pool_id},
            expect=201,
        )
        assert (taken["name"], taken["status"]) == (name, "ready")
        assert (await client.get(f"/vms/{vm_id}"))["status"] == "running"
        return taken["id"]

    async with (
        snapshot_pool(client) as pool_id,
        bootable_template(client, "cloud_hv") as template_id,
        vm_cleanup(client) as made,
    ):
        source = await ready_vm(
            client, made, f"e2e-checkpoint-{uuid.uuid4().hex[:8]}", template_id
        )
        vm_id = source["vm_id"]
        await sh(client, vm_id, counter)

        first = await checkpoint(vm_id, "first")
        assert await sh(client, vm_id, "cat /root/state") == "first"
        before = int(await sh(client, vm_id, "cat /root/counter"))
        await asyncio.sleep(1)
        assert int(await sh(client, vm_id, "cat /root/counter")) > before, (
            "the VM's counting process didn't continue from its checkpoint"
        )

        second = await checkpoint(vm_id, "second")
        await sh(client, vm_id, "echo since > /root/state")

        [early] = await fork_vm(client, made, source, 1, snapshot_id=first)
        assert await sh(client, early["id"], "cat /root/state") == "first"
        await client.delete(f"/vms/{vm_id}/snapshots/{first}")
        [late] = await fork_vm(client, made, source, 1, snapshot_id=second)
        assert await sh(client, late["id"], "cat /root/state") == "second"

        branch = await checkpoint(early["id"], "branch")
        [leaf] = await fork_vm(
            client, made, {"vm_id": early["id"]}, 1, snapshot_id=branch
        )
        assert await sh(client, leaf["id"], "cat /root/state") == "branch"
        assert await sh(client, vm_id, "cat /root/state") == "since"


async def test_an_idle_vm_is_suspended(client, run_template):
    """A VM run with an idle timeout of 1 second is suspended once it has been
    ready, and unused, for that long; a keepalive wakes it."""
    created = await run_vm(
        client,
        f"e2e-run-reap-{uuid.uuid4().hex[:8]}",
        run_template,
        idle_timeout_secs=1,
    )
    path = f"/vms/{created['vm_id']}"
    try:
        # Its timeout counts from when it is ready, so it gets there first.
        await wait_until_ready(client, created)
        await wait_for_status(client, created["vm_id"], "suspended", REAPER_GRACE_SECS)
        await client.post(f"{path}/keepalive", expect=204)
        assert (await client.get(path))["status"] == "running"
    finally:
        await delete_tolerating_404(client, path)


@pytest.mark.parametrize("hypervisor", ["firecracker", "cloud_hv"])
async def test_a_suspended_vm_wakes_where_it_left_off(client, hypervisor):
    """A suspended VM is saved to its host's disk and stopped there. A call to
    its guest wakes it where it left off, its files and running processes as
    they were and its clock set to now, and so does an HTTP request to a server
    on its guest's loopback; deleted while suspended, it goes."""
    counter = (
        "/bin/busybox setsid /bin/sh -c "
        "'i=0; while :; do i=$((i+1)); echo $i > /root/counter; sleep 0.1; done' "
        "</dev/null >/dev/null 2>&1 &"
    )

    async with (
        bootable_template(client, hypervisor) as template_id,
        vm_cleanup(client) as made,
    ):
        created = await ready_vm(
            client, made, f"e2e-run-suspend-{uuid.uuid4().hex[:8]}", template_id
        )
        vm_id = created["vm_id"]
        path = f"/vms/{vm_id}"
        await sh(client, vm_id, f"echo kept > /root/state && {counter}")

        await client.post(f"{path}/suspend", expect=204)
        assert (await client.get(path))["status"] == "suspended"
        # Long enough for a clock that stood still while it slept to show it.
        await asyncio.sleep(5)

        assert await sh(client, vm_id, "cat /root/state") == "kept"
        assert (await client.get(path))["status"] == "running"
        guest_now = int(await sh(client, vm_id, "/bin/busybox date +%s"))
        assert abs(guest_now - time.time()) < 3, "the woken VM's clock wasn't set"
        before = int(await sh(client, vm_id, "cat /root/counter"))
        await asyncio.sleep(1)
        after = int(await sh(client, vm_id, "cat /root/counter"))
        assert after > before, "the VM's counting process didn't continue"

        await sh(client, vm_id, "/bin/busybox httpd -p 127.0.0.1:8080 -h /root")
        await client.post(f"{path}/suspend", expect=204)
        assert await get_from_guest(vm_id, 8080, "/state") == "kept\n"
        assert (await client.get(path))["status"] == "running"

        await client.post(f"{path}/suspend", expect=204)
        await client.delete(path)
        made.remove(path)
        await client.get(path, expect=404)
