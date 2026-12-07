"""E2E tests for sandbox lifecycle."""

import asyncio
import contextlib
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
    Api,
    attach_overlaybd_pool,
    containers,
    create_disk,
    create_sparse_file_on_nodes,
    docker,
    exec_when_ready,
    isolated_network,
    local_pool,
    node_storage_diagnostics,
    overlaybd_disk_wwids,
    program,
    qarax_cli,
    remove_file_from_nodes,
    shell,
    start_vm,
    up_hosts,
    vm_diagnostics,
)

SANDBOX_READY_TIMEOUT = int(os.getenv("SANDBOX_READY_TIMEOUT", "120"))
# Idle timeout + reaper interval (10s) + slack for the VM teardown.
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


async def create_bootable_sandbox_template(
    client, hypervisor, *, cloud_init_user_data=None, root_disk_bytes=None
):
    """Create a bootable sandbox template and return (template_id, cleanup_resources).

    With `root_disk_bytes`, its VMs get a blank raw disk of that size, /dev/vda,
    in the template's local pool: they still boot the test initramfs."""
    test_id = uuid.uuid4().hex[:8]
    hosts = await up_hosts(client)
    assert hosts, "Expected at least one UP host"

    # A local pool lives on one host.
    pool_path = f"/var/lib/qarax/e2e-sandbox-{test_id}"
    pool_id = await local_pool(
        client, f"e2e-sandbox-pool-{test_id}", pool_path, [hosts[0]["id"]]
    )
    kernel_name = f"e2e-sandbox-kernel-{test_id}"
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
        f"e2e-sandbox-initrd-{test_id}",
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
            f"e2e-sandbox-root-{test_id}",
            pool_id,
            root_disk_path,
            root_disk_bytes,
        )
        object_ids.insert(0, root_disk_id)
        template["root_disk_object_id"] = root_disk_id

    boot_source_id = await client.post(
        "/boot-sources",
        json={
            "name": f"e2e-sandbox-boot-{uuid.uuid4().hex[:8]}",
            "kernel_image_id": kernel_id,
            "kernel_params": "console=ttyS0",
            "initrd_image_id": initrd_id,
        },
        expect=201,
    )
    template_id = await create_template(
        client,
        "e2e-sandbox-template",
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


async def cleanup_bootable_sandbox_template(client, resources):
    for path in resources["paths"]:
        await delete_tolerating_404(client, path)
    for path in resources["files"]:
        remove_file_from_nodes(path)


@contextlib.asynccontextmanager
async def bootable_sandbox_template(client, hypervisor, **options):
    """create_bootable_sandbox_template as a context manager: yields the
    template's id, and cleans up after the test's own cleanup."""
    template_id, resources = await create_bootable_sandbox_template(
        client, hypervisor, **options
    )
    try:
        yield template_id
    finally:
        await cleanup_bootable_sandbox_template(client, resources)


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
async def oci_sandbox_template(client, hypervisor, image_ref):
    """A template of sandboxes that boot `image_ref` on `hypervisor`, with an
    OverlayBD storage pool on each UP host that takes one. Yields the
    template's id; deletes it and the pool after the test's own cleanup."""
    pool_id = await client.post(
        "/storage-pools",
        json={
            "name": f"e2e-sandbox-obd-{uuid.uuid4().hex[:8]}",
            "pool_type": "overlay_bd",
            "config": {"url": f"http://{REGISTRY_INTERNAL_URL}"},
        },
        expect=201,
    )
    try:
        await attach_overlaybd_pool(client, pool_id)
        async with vm_template(
            client, "e2e-sandbox-oci", hypervisor, image_ref=image_ref
        ) as template_id:
            yield template_id
    finally:
        # Unchecked, as before: an image object whose node cleanup is still
        # pending keeps the pool (409).
        await client.http.delete(f"/storage-pools/{pool_id}")


@contextlib.asynccontextmanager
async def sandbox_pool(client, template_id, **config):
    """Give a template a sandbox pool of config. Yields the pool as
    configured; deletes it, which destroys its seeds and members, after the
    test's own cleanup."""
    path = f"/vm-templates/{template_id}/sandbox-pool"
    pool = await client.put(path, json=config)
    try:
        yield pool
    finally:
        await client.delete(path)


@contextlib.asynccontextmanager
async def sandbox_cleanup(client):
    """Yields a list for the ids of the sandboxes a test makes, which are
    deleted, newest first, when it ends: synchronously, so what they used can
    go next."""
    sandbox_ids = []
    try:
        yield sandbox_ids
    finally:
        for sandbox_id in reversed(sandbox_ids):
            await client.delete(f"/sandboxes/{sandbox_id}")


@pytest_asyncio.fixture(scope="module", loop_scope="module")
async def sandbox_template():
    """Create an explicitly bootable Cloud Hypervisor template for sandbox tests.

    Shared by the module: tests only create sandboxes from it, and the pool
    test removes the sandbox pool it configures.
    """
    async with (
        Api() as client,
        bootable_sandbox_template(client, "cloud_hv") as template_id,
    ):
        yield template_id


async def create_sandbox(client, name, template_id, **fields):
    """Create a sandbox of a template; returns its id, its VM's and its job's."""
    sandbox = {"name": name, "vm_template_id": template_id}
    return await client.post("/sandboxes", json=sandbox | fields, expect=202)


async def ready_sandbox(client, sandbox_ids, name, template_id, **fields):
    """Create a sandbox of a template, idle for at most 300 s unless fields
    say otherwise, add its id to sandbox_ids, and wait until it is ready;
    returns what create_sandbox does."""
    fields = {"idle_timeout_secs": 300} | fields
    created = await create_sandbox(client, name, template_id, **fields)
    sandbox_ids.append(created["id"])
    await wait_for_sandbox_ready(client, created["id"])
    return created


async def claim(client, sandbox_ids, name, template_id):
    """Take a sandbox from a template's pool, ready at once, and add its id
    to sandbox_ids; returns what create_sandbox does."""
    created = await create_sandbox(client, name, template_id, idle_timeout_secs=300)
    sandbox_ids.append(created["id"])
    sandbox = await client.get(f"/sandboxes/{created['id']}")
    assert sandbox["status"] == "ready", sandbox["status"]
    return created


async def fork_sandbox(client, sandbox_ids, source, count):
    """Fork a sandbox count times and add the forks' ids to sandbox_ids;
    returns the forks, ready. A failure shows what the source's node knows of
    its VM."""
    response = await client.http.post(
        f"/sandboxes/{source['id']}/fork", json={"count": count}
    )
    assert response.status_code == 201, (
        f"{response.text}\n{vm_diagnostics(source['vm_id'])}"
    )
    forks = response.json()
    sandbox_ids.extend(fork["id"] for fork in forks)
    return forks


async def run(client, exec_path, request):
    """Run an exec request (shell() or program()) at a sandbox's or a VM's
    exec_path, failing unless it exits 0; returns its output, stripped."""
    result = await client.post(exec_path, json=request)
    assert result["exit_code"] == 0, f"{request}: {result['output']['text']}"
    return result["output"]["text"].strip()


async def sh(client, sandbox_id, script):
    """Run a shell script in a sandbox, failing unless it exits 0; returns
    its output, stripped."""
    return await run(client, f"/sandboxes/{sandbox_id}/exec", shell(script))


async def root_fstype(client, sandbox_id):
    """The type of the filesystem a sandbox's guest has at /."""
    return await sh(client, sandbox_id, "awk '$2 == \"/\" { print $3 }' /proc/mounts")


async def wait_for_sandbox_ready(client, sandbox_id, timeout=SANDBOX_READY_TIMEOUT):
    """Poll until a sandbox is ready, failing at once if it errs; returns it."""
    path = f"/sandboxes/{sandbox_id}"
    deadline = time.monotonic() + timeout
    while (sandbox := await client.get(path))["status"] != "ready":
        assert sandbox["status"] != "error", (
            f"Sandbox {sandbox_id} entered ERROR state while waiting for ready: "
            f"{sandbox.get('error_message')}"
        )
        assert time.monotonic() < deadline, (
            f"Sandbox {sandbox_id} did not reach ready within {timeout}s. "
            f"Current status: {sandbox['status']}"
        )
        await asyncio.sleep(1)
    return sandbox


async def wait_for_sandbox_pool(client, template_id, done, what):
    """Poll the template's sandbox pool until done(pool) holds, and return it;
    `what` names the condition for the timeout's message."""
    path = f"/vm-templates/{template_id}/sandbox-pool"
    deadline = time.monotonic() + SANDBOX_READY_TIMEOUT
    while not done(pool := await client.get(path)):
        assert time.monotonic() < deadline, (
            f"Sandbox pool for template {template_id} did not reach {what}: {pool}"
        )
        await asyncio.sleep(2)
    return pool


async def wait_for_sandbox_pool_ready(client, template_id, min_ready=1):
    """Poll the sandbox pool endpoint until the requested number of warm members are ready."""
    return await wait_for_sandbox_pool(
        client,
        template_id,
        lambda pool: pool["current_ready"] >= min_ready,
        f"{min_ready} ready member(s)",
    )


async def wait_for_ready_seeds(client, template_id, count=1):
    """Poll the sandbox pool until it has count seeds, all ready."""
    return await wait_for_sandbox_pool(
        client,
        template_id,
        lambda pool: [seed["status"] for seed in pool["seeds"]] == ["ready"] * count,
        f"{count} ready seed(s)",
    )


async def test_sandbox_get_returns_details(client, sandbox_template):
    """POST /sandboxes returns ids and a job; GET and list return the new sandbox."""
    created = await create_sandbox(
        client,
        f"e2e-sandbox-get-{uuid.uuid4().hex[:8]}",
        sandbox_template,
        idle_timeout_secs=600,
    )
    assert created["job_id"]
    try:
        sandbox = await client.get(f"/sandboxes/{created['id']}")
        assert sandbox["id"] == created["id"]
        assert sandbox["vm_id"] == created["vm_id"]
        assert sandbox["vm_template_id"] == sandbox_template
        assert sandbox["idle_timeout_secs"] == 600
        assert sandbox["status"] in ("provisioning", "ready")

        ids = [s["id"] for s in (await client.get("/sandboxes"))["items"]]
        assert created["id"] in ids, f"Sandbox {created['id']} not found in list: {ids}"
    finally:
        await client.delete(f"/sandboxes/{created['id']}")


async def test_sandbox_delete_removes_vm(client, sandbox_template):
    """DELETE /sandboxes/{id} removes the sandbox and its underlying VM."""
    created = await create_sandbox(
        client, f"e2e-sandbox-del-{uuid.uuid4().hex[:8]}", sandbox_template
    )
    await client.delete(f"/sandboxes/{created['id']}")
    await client.get(f"/sandboxes/{created['id']}", expect=404)
    # Underlying VM should be gone too
    await client.get(f"/vms/{created['vm_id']}", expect=404)


async def test_sandbox_defaults_to_firecracker_when_template_omits_hypervisor(client):
    """Sandbox VMs default to Firecracker when the template leaves hypervisor unset."""
    async with (
        bootable_sandbox_template(client, None) as template_id,
        sandbox_cleanup(client) as sandbox_ids,
    ):
        created = await ready_sandbox(
            client,
            sandbox_ids,
            f"e2e-sandbox-fc-default-{uuid.uuid4().hex[:8]}",
            template_id,
            idle_timeout_secs=120,
        )
        vm = await client.get(f"/vms/{created['vm_id']}")
        assert vm["hypervisor"] == "firecracker"

        result = await client.post(
            f"/sandboxes/{created['id']}/exec",
            json=shell("printf sandbox-fc-default && uname -s"),
        )
        assert result["exit_code"] == 0
        assert result["timed_out"] is False
        assert "sandbox-fc-default" in result["output"]["text"]
        assert "Linux" in result["output"]["text"]


@pytest.mark.parametrize("hypervisor", ["firecracker", "cloud_hv"])
async def test_sandbox_fork_continues_from_its_source(client, hypervisor):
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
        bootable_sandbox_template(client, hypervisor) as template_id,
        sandbox_cleanup(client) as sandbox_ids,
    ):
        source = await ready_sandbox(
            client, sandbox_ids, f"e2e-sandbox-fork-{uuid.uuid4().hex[:8]}", template_id
        )
        await sh(client, source["id"], f"echo source > /root/state && {counter}")

        forks = await fork_sandbox(client, sandbox_ids, source, 2)
        assert len(forks) == 2
        for fork in forks:
            assert fork["status"] == "ready", fork["status"]
            assert fork["vm_status"] == "running", fork["vm_status"]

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
        randoms.add(await sh(client, source["id"], random_bytes))
        assert len(randoms) == 3, "forks share their source's random generator"

        assert await sh(client, source["id"], "cat /root/state") == "source"
        for fork in forks:
            assert await sh(client, fork["id"], "cat /root/state") == fork["id"]


@pytest.mark.parametrize("hypervisor", ["firecracker", "cloud_hv"])
async def test_sandbox_fork_is_charged_the_memory_it_holds_of_its_own(
    client, hypervisor
):
    """A fork shares its source's memory: its host is charged what it holds of
    its own, as its node measures it, plus headroom, not its memory size."""
    # scheduling.fork_memory_headroom_ratio of the template's 256 MiB.
    headroom = 64 * MIB

    async def allocated(host_id):
        resources = await client.get(f"/hosts/{host_id}/resources")
        return resources["allocated_memory_bytes"]

    async with (
        bootable_sandbox_template(client, hypervisor) as template_id,
        sandbox_cleanup(client) as sandbox_ids,
    ):
        source = await ready_sandbox(
            client,
            sandbox_ids,
            f"e2e-sandbox-fork-mem-{uuid.uuid4().hex[:8]}",
            template_id,
        )
        host_id = (await client.get(f"/vms/{source['vm_id']}"))["host_id"]

        before = await allocated(host_id)
        forks = await fork_sandbox(client, sandbox_ids, source, 2)
        # The forks' headroom, and what their node may have measured of
        # them since: a few MiB each, not 256.
        forked = await allocated(host_id)
        assert 2 * headroom <= forked - before < 2 * (headroom + 32 * MIB), (
            forked - before
        )

        # What a fork writes is its own, and charged once its node has
        # measured it (the resource monitor polls every 30 s).
        await run(
            client,
            f"/sandboxes/{forks[0]['id']}/exec",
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


async def test_sandbox_fork_of_an_oci_sandbox_forks_its_disk(
    client, bootable_oci_image_ref
):
    """A fork of a sandbox booted from an OCI image gets the image with the
    sandbox's changes as they were at the fork: synced files, a write still in
    the page cache, a running process. Afterwards each one's disk is its own."""
    test_id = uuid.uuid4().hex[:8]
    counter = (
        "setsid sh -c 'i=0; while :; do i=$((i+1)); echo $i > /root/counter; sleep 0.1; done' "
        "</dev/null >/dev/null 2>&1 &"
    )

    async with (
        oci_sandbox_template(
            client, "firecracker", bootable_oci_image_ref
        ) as template_id,
        sandbox_cleanup(client) as sandbox_ids,
    ):
        source = await ready_sandbox(
            client, sandbox_ids, f"e2e-fork-oci-{test_id}", template_id
        )
        # READY means its guest agent answers, however long the image's
        # guest takes to start it: exec works at once.
        await sh(
            client,
            source["id"],
            f"echo source > /root/state && sync && echo unsynced > /root/unsynced && {counter}",
        )

        forks = await fork_sandbox(client, sandbox_ids, source, 2)
        # Each disk has a SCSI identity of its own, or the host's
        # multipathd takes them for paths to one LUN and holds them.
        wwids = overlaybd_disk_wwids()
        assert len(wwids) >= 3 and len(set(wwids.values())) == len(wwids), (
            f"{wwids}\n{node_storage_diagnostics()}"
        )
        # After the fork point: no fork may see it.
        await sh(client, source["id"], "echo after > /root/after && sync")

        for fork in forks:
            # Read from the disk, not the page cache the fork inherited.
            await sh(client, fork["id"], "echo 3 > /proc/sys/vm/drop_caches")
            assert await sh(client, fork["id"], "cat /root/state") == "source"
            assert await sh(client, fork["id"], "cat /root/unsynced") == "unsynced"
            assert (
                await sh(
                    client, fork["id"], "[ -e /root/after ] && echo yes || echo no"
                )
                == "no"
            )
            before = int(await sh(client, fork["id"], "cat /root/counter"))
            await asyncio.sleep(1)
            assert int(await sh(client, fork["id"], "cat /root/counter")) > before, (
                "the source's counting process didn't continue in the fork"
            )
            await sh(client, fork["id"], f"echo {fork['id']} > /root/state && sync")

        assert await sh(client, source["id"], "cat /root/state") == "source"
        for fork in forks:
            await sh(client, fork["id"], "echo 3 > /proc/sys/vm/drop_caches")
            assert await sh(client, fork["id"], "cat /root/state") == fork["id"]

        # Each sandbox has an image object of its own, which goes with it.
        vm_ids = [source["vm_id"]] + [fork["vm_id"] for fork in forks]
        for vm_id in vm_ids:
            objects = await client.get(f"/storage-objects?name=overlaybd-{vm_id}")
            owners = [obj["owner_vm_id"] for obj in objects["items"]]
            assert owners == [vm_id], objects
        for sandbox_id in reversed(sandbox_ids):
            await client.delete(f"/sandboxes/{sandbox_id}")
        sandbox_ids.clear()
        for vm_id in vm_ids:
            objects = await client.get(f"/storage-objects?name=overlaybd-{vm_id}")
            assert not objects["items"], f"VM {vm_id}'s image object outlived it"


@pytest.mark.parametrize("hypervisor", ["firecracker", "cloud_hv"])
async def test_a_sandbox_booted_from_erofs_forks_with_its_files_and_processes(
    client, bootable_oci_image_ref, hypervisor
):
    """A sandbox that boots its image from EROFS forks on either hypervisor:
    each fork runs on its source's pinned image under an overlay root, with
    the files its source wrote there and the processes it ran as they were at
    the fork, since those writes are in guest memory. Its forks outlive it,
    and forked again it forks from where it is then."""
    test_id = uuid.uuid4().hex[:8]
    # Each count is renamed into place, so a reader never sees it half written.
    counter = (
        "setsid sh -c 'i=0; while :; do i=$((i+1)); echo $i > /root/counter.new; "
        "mv /root/counter.new /root/counter; sleep 0.1; done' </dev/null >/dev/null 2>&1 &"
    )

    # From its EROFS image, which its host makes: no storage pool.
    async with (
        vm_template(
            client,
            "e2e-sandbox-erofs",
            hypervisor,
            image_ref=bootable_oci_image_ref,
            image_boot="erofs",
        ) as template_id,
        sandbox_cleanup(client) as sandbox_ids,
    ):
        source = await ready_sandbox(
            client, sandbox_ids, f"e2e-fork-erofs-{test_id}", template_id
        )
        source_vm = await client.get(f"/vms/{source['vm_id']}")
        assert source_vm["image_boot"] == "erofs", source_vm["image_boot"]
        assert await root_fstype(client, source["id"]) == "overlay"
        await sh(client, source["id"], f"echo source > /root/state && {counter}")

        forks = await fork_sandbox(client, sandbox_ids, source, 2)
        # After the fork point: no fork may see it.
        await sh(client, source["id"], "echo after > /root/after")

        for fork in forks:
            vm = await client.get(f"/vms/{fork['vm_id']}")
            assert vm["image_boot"] == "erofs", vm["image_boot"]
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

        assert await sh(client, source["id"], "cat /root/state") == "source"
        for fork in forks:
            assert await sh(client, fork["id"], "cat /root/state") == fork["id"]

        # Forked again, it forks from where it is now: on Firecracker,
        # from its memory as it has changed since the first round.
        [again] = await fork_sandbox(client, sandbox_ids, source, 1)
        assert await sh(client, again["id"], "cat /root/after") == "after"

        await client.delete(f"/sandboxes/{source['id']}")
        sandbox_ids.remove(source["id"])
        for fork in forks:
            assert await sh(client, fork["id"], "cat /root/state") == fork["id"]


@pytest.mark.parametrize("hypervisor", ["firecracker", "cloud_hv"])
async def test_sandbox_fork_on_a_network_gets_addresses_of_its_own(client, hypervisor):
    """Each fork of a sandbox on a network has a NIC of its own there: its
    guest takes the fork's MAC and address in place of its source's, keeps its
    default route, and the source reaches it."""
    test_id = uuid.uuid4().hex[:8]
    gateway = "10.95.0.1"

    async def guest_nic(sandbox_id):
        """eth0's MAC, IPv4 address and default gateway, in the guest."""
        out = await sh(
            client,
            sandbox_id,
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
        bootable_sandbox_template(client, hypervisor) as template_id,
        sandbox_cleanup(client) as sandbox_ids,
    ):
        source = await ready_sandbox(
            client,
            sandbox_ids,
            f"e2e-fork-nic-{test_id}",
            template_id,
            network_id=network_id,
        )
        source_mac, source_address, source_gateway = await guest_nic(source["id"])
        assert (source_address, source_gateway) == (
            await api_address(source["vm_id"]),
            gateway,
        )

        forks = await fork_sandbox(client, sandbox_ids, source, 2)
        macs, addresses = [source_mac], [source_address]
        for fork in forks:
            mac, address, default = await guest_nic(fork["id"])
            assert address == await api_address(fork["vm_id"]), (fork["id"], address)
            assert default == gateway, (fork["id"], default)
            macs.append(mac)
            addresses.append(address)
        assert len(set(macs)) == 3 and len(set(addresses)) == 3, (macs, addresses)

        # On the network as themselves: the source reaches each fork,
        # each fork its gateway.
        for fork, address in zip(forks, addresses[1:]):
            await sh(client, source["id"], f"ping -c 1 -W 3 {address}")
            await sh(client, fork["id"], f"ping -c 1 -W 3 {gateway}")


async def test_sandbox_fork_with_cloud_init_has_a_seed_of_its_own(client):
    """A fork of a sandbox with cloud-init gets a seed image of its own: it
    boots again after its source, and the source's seed, are gone."""
    async with (
        bootable_sandbox_template(
            client, "firecracker", cloud_init_user_data="#cloud-config\n"
        ) as template_id,
        sandbox_cleanup(client) as sandbox_ids,
    ):
        source = await ready_sandbox(
            client, sandbox_ids, f"e2e-fork-ci-{uuid.uuid4().hex[:8]}", template_id
        )
        [fork] = await fork_sandbox(client, sandbox_ids, source, 1)

        await client.delete(f"/sandboxes/{source['id']}")
        sandbox_ids.remove(source["id"])

        # A cold boot opens the seed again: the fork's own.
        await client.post(f"/vms/{fork['vm_id']}/stop")
        await start_vm(client, fork["vm_id"])
        result = await exec_when_ready(client, fork["vm_id"], "cat /sys/block/vda/size")
        assert result["exit_code"] == 0 and int(result["output"]["text"]) > 0, result


async def test_sandbox_fork_copies_its_data_disk(client):
    """Each fork of a sandbox with a writable disk gets a copy of it as it was,
    its own: what the source writes after the fork, or a fork writes, the
    others don't see. The copies go with the forks."""
    read = "echo 3 > /proc/sys/vm/drop_caches; /bin/busybox dd if=/dev/vda bs=8 count=1 2>/dev/null"

    def write(text):
        return f"printf {text} | /bin/busybox dd of=/dev/vda bs=8 count=1 conv=fsync 2>/dev/null"

    template_id, resources = await create_bootable_sandbox_template(
        client, "firecracker", root_disk_bytes=64 * MIB
    )

    async def disks_owned_by(vm_ids):
        objects = await client.get(f"/storage-objects?pool_id={resources['pool_id']}")
        owners = [obj["owner_vm_id"] for obj in objects["items"]]
        return sorted(owner for owner in owners if owner in vm_ids)

    try:
        async with sandbox_cleanup(client) as sandbox_ids:
            source = await ready_sandbox(
                client,
                sandbox_ids,
                f"e2e-fork-disk-{uuid.uuid4().hex[:8]}",
                template_id,
            )
            await sh(client, source["id"], write("source--"))

            forks = await fork_sandbox(client, sandbox_ids, source, 2)
            await sh(client, source["id"], write("after---"))
            for i, fork in enumerate(forks):
                assert await sh(client, fork["id"], read) == "source--"
                await sh(client, fork["id"], write(f"fork-{i}--"))
            assert await sh(client, source["id"], read) == "after---"
            for i, fork in enumerate(forks):
                assert await sh(client, fork["id"], read) == f"fork-{i}--"

            fork_vm_ids = [fork["vm_id"] for fork in forks]
            assert await disks_owned_by(fork_vm_ids) == sorted(fork_vm_ids)
            for fork in forks:
                await client.delete(f"/sandboxes/{fork['id']}")
                sandbox_ids.remove(fork["id"])
            assert await disks_owned_by(fork_vm_ids) == []
    finally:
        await cleanup_bootable_sandbox_template(client, resources)


async def test_a_sandbox_forked_again_forks_from_a_diff(client):
    """Forking a sandbox again writes only the memory it dirtied since its last
    fork: the second round's fork has what the source did in between, the
    first round's doesn't."""
    async with (
        bootable_sandbox_template(client, "firecracker") as template_id,
        sandbox_cleanup(client) as sandbox_ids,
    ):
        source = await ready_sandbox(
            client, sandbox_ids, f"e2e-fork-diff-{uuid.uuid4().hex[:8]}", template_id
        )
        await sh(client, source["id"], "echo one > /root/state")
        [first] = await fork_sandbox(client, sandbox_ids, source, 1)
        await sh(client, source["id"], "echo two > /root/state")
        [second] = await fork_sandbox(client, sandbox_ids, source, 1)

        assert await sh(client, first["id"], "cat /root/state") == "one"
        assert await sh(client, second["id"], "cat /root/state") == "two"
        assert await sh(client, source["id"], "cat /root/state") == "two"
        logs = "".join(
            docker("logs", container, check=False).stdout
            for container in containers(NODE_CONTAINER_PREFIX)
        )
        assert f"Forking VM {source['vm_id']} from a diff snapshot" in logs


async def test_a_sandbox_runs_processes_through_its_guest_agent(
    client, sandbox_template
):
    """A sandbox's processes, through its guest agent: a command's output and
    exit code, what it leaves running in the background, one that outlasts
    its wait and its output as it comes, signals and time limits."""
    created = await create_sandbox(
        client,
        f"e2e-sandbox-processes-{uuid.uuid4().hex[:8]}",
        sandbox_template,
        idle_timeout_secs=120,
    )
    sandbox = f"/sandboxes/{created['id']}"
    try:
        ready = await wait_for_sandbox_ready(client, created["id"])
        assert ready["vm_status"] == "running", ready["vm_status"]

        # Ready means exec works, at once.
        first = await client.post(
            f"{sandbox}/exec", json=shell("printf sandbox-exec && uname -s")
        )
        assert (first["state"], first["exit_code"]) == ("exited", 0), first
        assert first["timed_out"] is False
        assert first["output"]["text"] == "sandbox-execLinux\n"

        # What a command leaves running doesn't hold up its reply.
        started = time.monotonic()
        background = await client.post(
            f"{sandbox}/exec", json=shell("sleep 60 & echo started", timeout=30)
        )
        assert time.monotonic() - started < 10
        assert (background["exit_code"], background["output"]["text"]) == (
            0,
            "started\n",
        ), background

        # One that outlasts its wait runs on, and its output comes as it
        # writes it.
        slow = await client.post(
            f"{sandbox}/exec",
            json={"command": "echo one; sleep 2; echo two", "wait_secs": 0},
        )
        assert slow["state"] == "running", slow
        async with client.http.stream(
            "GET", f"{sandbox}/processes/{slow['id']}/output", params={"follow": "true"}
        ) as response:
            assert response.status_code == 200
            output = b"".join([chunk async for chunk in response.aiter_bytes()])
        assert output == b"one\ntwo\n"
        slow = await client.get(f"{sandbox}/processes/{slow['id']}?wait_secs=10")
        assert (slow["state"], slow["exit_code"]) == ("exited", 0), slow

        # A signal ends it, and a time limit, SIGTERM first.
        sleeper = await client.post(
            f"{sandbox}/exec", json={"argv": ["sleep", "300"], "wait_secs": 0}
        )
        await client.post(
            f"{sandbox}/processes/{sleeper['id']}/signal", json={"signal": "SIGKILL"}
        )
        sleeper = await client.get(f"{sandbox}/processes/{sleeper['id']}?wait_secs=10")
        assert (sleeper["exit_code"], sleeper["signal"]) == (137, "SIGKILL"), sleeper
        limited = await client.post(
            f"{sandbox}/exec",
            json={"argv": ["sleep", "300"], "wait_secs": 15, "kill_after_secs": 1},
        )
        assert (limited["exit_code"], limited["signal"], limited["timed_out"]) == (
            143,
            "SIGTERM",
            True,
        ), limited

        processes = (await client.get(f"{sandbox}/processes"))["items"]
        assert [process["id"] for process in processes] == [
            limited["id"],
            sleeper["id"],
            slow["id"],
            background["id"],
            first["id"],
        ]
        # The background command exited, whatever it left running.
        assert (await client.get(f"{sandbox}/processes?running=true"))["items"] == []
    finally:
        await client.delete(sandbox)


async def test_a_sandbox_keeps_the_files_written_to_it(
    client, sandbox_template, tmp_path
):
    """A sandbox's files, through its guest agent: a binary file far past what
    a command line holds, written with its mode and read back whole, copies
    in and out with the CLI, and what isn't a file refused."""
    name = f"e2e-sandbox-files-{uuid.uuid4().hex[:8]}"
    created = await create_sandbox(
        client, name, sandbox_template, idle_timeout_secs=120
    )
    sandbox = f"/sandboxes/{created['id']}"
    try:
        await wait_for_sandbox_ready(client, created["id"])

        # Every byte value, 1 MiB of them, into directories that don't
        # exist yet.
        data = bytes(range(256)) * 4096
        response = await client.http.put(
            f"{sandbox}/files",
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
        listing = await run(client, f"{sandbox}/exec", program("ls", "-l", "/work/e2e"))
        [entry] = listing.splitlines()[-1:]
        assert entry.split()[0] == "-rwxr-xr-x", listing
        assert entry.split()[4] == str(len(data)), listing

        response = await client.http.get(
            f"{sandbox}/files", params={"path": "/work/e2e/data.bin"}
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
            qarax_cli, "sandbox", "cp", str(script), f"{name}:/work/e2e/"
        )
        ran = await client.post(f"{sandbox}/exec", json=program("/work/e2e/hello.sh"))
        assert (ran["exit_code"], ran["output"]["text"]) == (0, "copied-in\n"), ran
        await asyncio.to_thread(
            qarax_cli, "sandbox", "cp", f"{name}:/work/e2e/data.bin", str(tmp_path)
        )
        copied = tmp_path / "data.bin"
        assert copied.read_bytes() == data, "the file copied out differs"
        assert copied.stat().st_mode & 0o7777 == 0o755

        # A directory is described, but not read as a file; nothing at a
        # path is not found.
        stat = await client.http.head(f"{sandbox}/files", params={"path": "/work/e2e"})
        assert stat.status_code == 200
        assert stat.headers["x-qarax-file-kind"] == "directory"
        await client.get(f"{sandbox}/files?path=/work/e2e", expect=409)
        await client.get(f"{sandbox}/files?path=/work/e2e/missing", expect=404)
    finally:
        await client.delete(sandbox)


async def test_sandbox_pool_claim_returns_completed_claim_job(client, sandbox_template):
    """Configured sandbox pools hand out a ready sandbox via the warm-claim path."""
    # The template is shared by the module: leave it without a pool.
    async with (
        sandbox_pool(client, sandbox_template, min_ready=1) as configured,
        sandbox_cleanup(client) as sandbox_ids,
    ):
        assert configured["min_ready"] == 1
        await wait_for_sandbox_pool_ready(client, sandbox_template)

        created = await create_sandbox(
            client,
            f"e2e-sandbox-pool-claim-{uuid.uuid4().hex[:8]}",
            sandbox_template,
            idle_timeout_secs=120,
        )
        sandbox_ids.append(created["id"])
        job = await client.get(f"/jobs/{created['job_id']}")
        assert job["status"] == "completed"
        assert job["job_type"] == "sandbox_claim"
        await wait_for_sandbox_ready(client, created["id"], timeout=10)


async def test_an_oci_sandbox_pool_hands_out_members_that_booted_its_image(
    client, bootable_oci_image_ref
):
    """A pool of a template that boots an OCI image keeps members that pulled
    and booted it: a claim gets one that runs the image at once."""
    async with (
        oci_sandbox_template(
            client, "firecracker", bootable_oci_image_ref
        ) as template_id,
        sandbox_pool(client, template_id, min_ready=1),
        sandbox_cleanup(client) as sandbox_ids,
    ):
        await wait_for_sandbox_pool_ready(client, template_id)
        created = await claim(
            client, sandbox_ids, f"e2e-oci-pool-{uuid.uuid4().hex[:8]}", template_id
        )
        os_release = await run(
            client,
            f"/sandboxes/{created['id']}/exec",
            program("cat", "/etc/os-release"),
        )
        assert "Alpine" in os_release, os_release


@pytest.mark.parametrize(
    "image, hypervisor",
    [(False, "firecracker"), (True, "firecracker"), (True, "cloud_hv")],
    ids=["kernel-firecracker", "oci-firecracker", "oci-cloud_hv"],
)
async def test_a_forking_sandbox_pool_fills_with_forks_of_its_seed(
    client, bootable_oci_image_ref, image, hypervisor
):
    """A pool that forks keeps one booted VM of its template, its seed, and
    makes its members by forking it from the snapshot of it its node took at
    the seed's first fork: every member continues from the seed's state then,
    files on its image's disk included, not as it was when the member was
    made, and the seed is never handed out."""
    template = (
        oci_sandbox_template(client, hypervisor, bootable_oci_image_ref)
        if image
        else bootable_sandbox_template(client, hypervisor)
    )
    # From the member's disk, not the page cache it inherited.
    read_marker = (
        "echo 3 > /proc/sys/vm/drop_caches; cat /root/marker 2>/dev/null || echo none"
    )
    async with (
        template as template_id,
        sandbox_pool(client, template_id, min_ready=1, fork=True) as configured,
        sandbox_cleanup(client) as sandbox_ids,
    ):
        assert configured["fork"] is True
        pool = await wait_for_sandbox_pool_ready(client, template_id)
        [seed] = pool["seeds"]
        assert seed["status"] == "ready", pool
        seed_vm_id = seed["vm_id"]

        # The pool has made a member, so the seed's snapshot is from
        # before this: neither that member nor the next has it. Synced,
        # so that a member would read it from its image's disk rather
        # than from the page cache it inherits (a kernel template's root
        # is in memory, and its initramfs has no sync).
        write = "echo seeded > /root/marker" + (" && sync" if image else "")
        await run(client, f"/vms/{seed_vm_id}/exec", shell(write))

        first = await claim(
            client, sandbox_ids, f"e2e-fork-pool-{uuid.uuid4().hex[:8]}", template_id
        )
        assert first["vm_id"] != seed_vm_id
        assert await sh(client, first["id"], read_marker) == "none"

        await wait_for_sandbox_pool_ready(client, template_id)
        second = await claim(
            client, sandbox_ids, f"e2e-fork-pool-{uuid.uuid4().hex[:8]}", template_id
        )
        assert second["vm_id"] != seed_vm_id
        assert await sh(client, second["id"], read_marker) == "none"

        seed = await client.get(f"/vms/{seed_vm_id}")
        assert seed["status"] == "running", seed["status"]
        marker = await run(
            client, f"/vms/{seed_vm_id}/exec", program("cat", "/root/marker")
        )
        assert marker == "seeded"


async def test_a_pool_that_keeps_only_its_seed_forks_it_for_each_sandbox(client):
    """A forking pool with min_ready 0 keeps its seed and nothing else: each
    sandbox asked for is forked from the seed on its request, from the
    snapshot of the seed its node took for the first, and the seed keeps
    running."""
    async with (
        bootable_sandbox_template(client, "firecracker") as template_id,
        sandbox_pool(client, template_id, min_ready=0, fork=True),
        sandbox_cleanup(client) as sandbox_ids,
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
                sandbox_ids,
                f"e2e-seed-only-{uuid.uuid4().hex[:8]}",
                template_id,
            )
            assert created["vm_id"] != seed_vm_id
            seen = await run(
                client,
                f"/sandboxes/{created['id']}/exec",
                program("cat", "/root/marker"),
            )
            # The first took the seed's snapshot; the second loads it.
            assert seen == "first"

        # It kept nothing ready, and the same seed.
        pool = await client.get(f"/vm-templates/{template_id}/sandbox-pool")
        assert pool["current_ready"] == 0, pool
        assert [seed["vm_id"] for seed in pool["seeds"]] == [seed_vm_id], pool
        seed = await client.get(f"/vms/{seed_vm_id}")
        assert seed["status"] == "running", seed["status"]


async def test_a_forking_pool_of_erofs_sandboxes_hands_out_forks_of_its_seed(
    client, bootable_oci_image_ref
):
    """A forking pool whose template boots its image from EROFS keeps a seed
    booted from the image on its host, and each sandbox asked for is a fork
    of the seed that maps the image as the seed does."""
    async with (
        vm_template(
            client,
            "e2e-sandbox-erofs",
            "firecracker",
            image_ref=bootable_oci_image_ref,
            image_boot="erofs",
        ) as template_id,
        sandbox_pool(client, template_id, min_ready=0, fork=True),
        sandbox_cleanup(client) as sandbox_ids,
    ):
        pool = await wait_for_ready_seeds(client, template_id)
        seed_vm_id = pool["seeds"][0]["vm_id"]
        await run(client, f"/vms/{seed_vm_id}/exec", shell("echo seed > /root/marker"))

        created = await create_sandbox(
            client,
            f"e2e-erofs-pool-{uuid.uuid4().hex[:8]}",
            template_id,
            idle_timeout_secs=300,
        )
        sandbox_ids.append(created["id"])
        assert created["vm_id"] != seed_vm_id
        vm = await client.get(f"/vms/{created['vm_id']}")
        assert vm["image_boot"] == "erofs", vm["image_boot"]
        assert await root_fstype(client, created["id"]) == "overlay"
        marker = await run(
            client, f"/sandboxes/{created['id']}/exec", program("cat", "/root/marker")
        )
        assert marker == "seed"


async def test_a_forking_pool_keeps_a_seed_on_each_of_its_seed_hosts(client):
    """A forking pool with seed_hosts 2 keeps a seed on each of two hosts and
    spreads its members across them, each a fork of its own host's seed."""
    if len(await up_hosts(client)) < 2:
        pytest.skip("A seed per host needs two UP hosts")

    async def new_sandbox():
        created = await create_sandbox(
            client,
            f"e2e-seed-hosts-{uuid.uuid4().hex[:8]}",
            template_id,
            idle_timeout_secs=300,
        )
        sandbox_ids.append(created["id"])
        return created

    async def host_of(created):
        return (await client.get(f"/vms/{created['vm_id']}"))["host_id"]

    # The seeds first: a member made while only one runs would go to its host.
    config = {"min_ready": 0, "fork": True, "seed_hosts": 2}
    # Its sandboxes boot the nodes' default kernel and initramfs (VM_KERNEL,
    # VM_INITRAMFS), which every node has, so they run on any host: a boot
    # source's files are on one host's local pool.
    async with (
        vm_template(
            client, "e2e-sandbox-default-boot", "firecracker", boot_mode="kernel"
        ) as template_id,
        sandbox_pool(client, template_id, **config),
        sandbox_cleanup(client) as sandbox_ids,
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
            f"/vm-templates/{template_id}/sandbox-pool", json=config | {"min_ready": 2}
        )
        await wait_for_sandbox_pool_ready(client, template_id, min_ready=2)

        # The two members made first, one on each host; then the two
        # the pool makes up for them, one on each host too: each
        # forked from that host's seed.
        before = [await new_sandbox(), await new_sandbox()]
        assert {await host_of(created) for created in before} == set(seeds)
        await wait_for_sandbox_pool_ready(client, template_id, min_ready=2)
        after = [await new_sandbox(), await new_sandbox()]
        after_hosts = [await host_of(created) for created in after]
        assert set(after_hosts) == set(seeds), after_hosts
        for created in before + after:
            marker = await sh(
                client, created["id"], "cat /root/marker 2>/dev/null || echo none"
            )
            assert marker == await host_of(created)

        for seed_vm_id in seeds.values():
            seed = await client.get(f"/vms/{seed_vm_id}")
            assert seed["status"] == "running", seed["status"]


async def test_sandbox_idle_timeout_reaping(client, sandbox_template):
    """Sandbox with a 1-second idle timeout is reaped by the background reaper."""
    created = await create_sandbox(
        client,
        f"e2e-sandbox-reap-{uuid.uuid4().hex[:8]}",
        sandbox_template,
        idle_timeout_secs=1,
    )
    sandbox_id = created["id"]

    # The reaper (every 10s) deletes READY sandboxes past their idle time,
    # so the sandbox can vanish before a poll ever sees READY. Wait for it
    # to be gone; only ERROR or a timeout fails.
    deadline = time.time() + SANDBOX_READY_TIMEOUT + REAPER_GRACE_SECS
    path = f"/sandboxes/{sandbox_id}"
    while (response := await client.http.get(path)).status_code != 404:
        assert response.status_code == 200, (
            f"GET sandbox {sandbox_id}: HTTP {response.status_code} {response.text}"
        )
        sandbox = response.json()
        assert sandbox["status"] != "error", (
            f"Sandbox {sandbox_id} entered ERROR: {sandbox.get('error_message')}"
        )
        if time.time() >= deadline:
            await delete_tolerating_404(client, path)
            raise AssertionError(
                f"Sandbox {sandbox_id} was not reaped within "
                f"{SANDBOX_READY_TIMEOUT + REAPER_GRACE_SECS}s; last status {sandbox['status']}"
            )
        await asyncio.sleep(1)

    await client.get(f"/vms/{created['vm_id']}", expect=404)
