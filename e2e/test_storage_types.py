"""
E2E tests for OCI images, which VMs boot from EROFS.

These tests verify:
- Booting an OCI image from its EROFS image on each hypervisor
- Hosts sharing the EROFS images they build through the image registry
- A host serving an image from the registry over ublk while it downloads
- A lazy boot's trace, which the next host to serve the image fetches first
- A persistent upper disk that keeps the root's writes across a restart
- An ephemeral upper disk, and the virtio-blk transport
- Image preflight, and committing an image VM to a raw disk
"""

import asyncio
import contextlib
import json
import time
import urllib.error
import urllib.request
import uuid

import pytest

from helpers import (
    MIB,
    NODE_CONTAINER_PREFIX,
    REGISTRY_INTERNAL_URL,
    REGISTRY_PUSH_URL,
    compose_container,
    containers,
    docker,
    exec_when_ready,
    get_host,
    snapshot_pool,
    start_vm,
    up_hosts,
    vm_diagnostics,
    wait_for_job,
    wait_for_status,
)

JOB_TIMEOUT = 120  # OCI image pull can take a while


@contextlib.asynccontextmanager
async def _pool(client, name, pool_type, config):
    """A storage pool; deleted on exit, with the storage objects left in it,
    once the test has deleted its VMs."""
    pool_id = await client.post(
        "/storage-pools",
        json={"name": name, "pool_type": pool_type, "config": config},
        expect=201,
    )
    try:
        yield pool_id
    finally:
        for obj in (await client.get(f"/storage-objects?pool_id={pool_id}"))["items"]:
            await client.delete(f"/storage-objects/{obj['id']}")
        await client.delete(f"/storage-pools/{pool_id}")


@contextlib.asynccontextmanager
async def _local_pool(client, name, path):
    """A Local pool at path, attached to all UP hosts so VM host placement
    never breaks pool locality checks."""
    async with _pool(client, name, "local", {"path": path}) as pool_id:
        for host in await up_hosts(client):
            await client.post(
                f"/storage-pools/{pool_id}/hosts",
                json={"host_id": host["id"]},
                expect=204,
            )
        yield pool_id


@contextlib.asynccontextmanager
async def _vms(client):
    """A list for the ids of the VMs a test makes: those still in it are
    deleted on exit."""
    vm_ids = []
    try:
        yield vm_ids
    finally:
        for vm_id in vm_ids:
            await client.delete(f"/vms/{vm_id}")


async def _create_image_vm(client, vm_ids, name, image_ref, **fields):
    """Create a VM from image_ref, 1 vCPU and 256 MiB on Cloud Hypervisor
    unless fields say otherwise, add it to vm_ids, and return it once its
    image is imported."""
    vm = {"name": name, "hypervisor": "cloud_hv", "boot_vcpus": 1, "max_vcpus": 1}
    created = await client.post(
        "/vms",
        json=vm | {"memory_size": 256 * MIB, "image_ref": image_ref} | fields,
        expect=202,
    )
    vm_ids.append(created["vm_id"])
    await wait_for_job(client, created["job_id"], timeout=JOB_TIMEOUT)
    return await client.get(f"/vms/{created['vm_id']}")


async def _create_erofs_vm(client, vm_ids, image_ref, hypervisor, tag, **placement):
    """Create a VM tagged tag that boots image_ref from EROFS, add it to
    vm_ids, and return it once its host has the image."""
    return await _create_image_vm(
        client,
        vm_ids,
        f"{tag}-{uuid.uuid4().hex[:6]}",
        image_ref,
        hypervisor=hypervisor,
        guest_agent=True,
        tags=[tag],
        **placement,
    )


# OCI image tests

# Uses each filesystem container runtimes mount for a container, since a bare
# directory in its place would pass a look at the path: opens a
# pseudo-terminal, shares memory as a user other than root, makes a message
# queue, and moves itself into a cgroup of its own.
USE_CONTAINER_FILESYSTEMS = """set -ex
exec 3<>/dev/ptmx
[ -c /dev/pts/0 ]
su nobody -s /bin/sh -c 'echo shared > /dev/shm/e2e'
: > /dev/mqueue/e2e
grep QSIZE: /dev/mqueue/e2e
mkdir /sys/fs/cgroup/e2e
echo $$ > /sys/fs/cgroup/e2e/cgroup.procs
grep ':/e2e$' /proc/self/cgroup
"""


@pytest.mark.parametrize("hypervisor", ["cloud_hv", "firecracker"])
async def test_vm_boots_an_oci_image_from_erofs(
    client, bootable_oci_image_ref, hypervisor
):
    """A VM boots an OCI image from its EROFS image on either hypervisor: its
    host pins and flattens the image, which the guest maps read-only as
    /dev/pmem0 with DAX, under an overlay root it can write, with the
    filesystems a container runtime would mount."""
    test_id = str(uuid.uuid4())[:8]
    async with _vms(client) as vm_ids:
        vm = await _create_erofs_vm(
            client,
            vm_ids,
            bootable_oci_image_ref,
            hypervisor,
            f"e2e-erofs-boot-{hypervisor}-{test_id}",
        )
        assert "@sha256:" in str(vm["image_resolved_ref"]), vm["image_resolved_ref"]

        await _boot(client, vm["id"])
        root = await exec_when_ready(
            client, vm["id"], "awk '$2 == \"/\" { print $3 }' /proc/mounts"
        )
        assert root["exit_code"] == 0, root["output"]["text"]
        assert root["output"]["text"].split() == ["overlay"], root["output"]["text"]

        # qarax-init mounted /dev/pmem0 before it switched to the overlay,
        # so that mount is outside the guest's root and /proc/mounts leaves
        # it out. Mounting the device again shares its superblock, whose
        # options /proc/mounts lists for the new mount.
        image = await exec_when_ready(
            client,
            vm["id"],
            "mkdir -p /tmp/image && mount -t erofs -o ro /dev/pmem0 /tmp/image "
            "&& awk '$1 == \"/dev/pmem0\" { print $3, $4 }' /proc/mounts",
        )
        assert image["exit_code"] == 0, image["output"]["text"]
        fstype, options = image["output"]["text"].split()
        assert fstype == "erofs", image["output"]["text"]
        assert "dax=always" in options.split(","), image["output"]["text"]

        written = await exec_when_ready(
            client, vm["id"], "echo written > /etc/e2e-erofs && cat /etc/e2e-erofs"
        )
        assert written["exit_code"] == 0, written["output"]["text"]
        assert written["output"]["text"].strip() == "written", written["output"]["text"]

        used = await exec_when_ready(client, vm["id"], USE_CONTAINER_FILESYSTEMS)
        assert used["exit_code"] == 0, used["output"]["text"]


def _push_image_copy(image_ref):
    """Push a copy of a test registry image under a new tag, with a label of
    its own, so its manifest digest is new to every host. Returns its ref."""
    source = image_ref.replace(REGISTRY_INTERNAL_URL, REGISTRY_PUSH_URL, 1)
    copy_id = uuid.uuid4().hex[:12]
    copy = f"{source.rsplit(':', 1)[0]}:copy-{copy_id}"
    container = docker("create", source).stdout.strip()
    try:
        docker("commit", "--change", f"LABEL qarax.e2e.copy={copy_id}", container, copy)
    finally:
        docker("rm", container, check=False)
    docker("push", copy)
    return copy.replace(REGISTRY_PUSH_URL, REGISTRY_INTERNAL_URL, 1)


async def test_hosts_share_the_erofs_images_they_build(
    client, two_hosts, bootable_oci_image_ref
):
    """The first host to import an image builds its EROFS image and pushes it
    to the image registry (images.registry_url: the test registry here); the
    next host downloads it instead of building its own. mkfs.erofs writes a
    random UUID and the time into every image it builds, so the two hosts'
    files match only if one is a copy of the other."""
    image_ref = _push_image_copy(bootable_oci_image_ref)
    tag = f"e2e-erofs-share-{uuid.uuid4().hex[:8]}"
    async with _vms(client) as vm_ids:
        first = await _create_erofs_vm(client, vm_ids, image_ref, "cloud_hv", tag)
        elsewhere = {"anti_affinity_tags": [tag]}
        second = await _create_erofs_vm(
            client, vm_ids, image_ref, "cloud_hv", tag, placement_policy=elsewhere
        )
        assert second["host_id"] != first["host_id"], first["host_id"]
        assert second["image_resolved_ref"] == first["image_resolved_ref"]
        digest = first["image_resolved_ref"].split("@sha256:")[1]
        pushed = _pushed_erofs_image(image_ref, digest)

        # Each host's copy, from the node containers that have one.
        sums = [
            found.stdout.split()[0]
            for found in (
                docker(
                    "exec",
                    node,
                    "sha256sum",
                    f"/var/lib/qarax/erofs/sha256-{digest}.erofs",
                    check=False,
                )
                for node in containers(NODE_CONTAINER_PREFIX)
            )
            if found.returncode == 0
        ]
        assert sums == [pushed.removeprefix("sha256:")] * 2, (pushed, sums)


def _images_in_use(container, vm_id, digest):
    """The image files and ublk devices the processes of VM vm_id map (a
    pmem device) or hold open (a disk), on the node in container."""
    image = f"-e '/[^ ]*ublkb[0-9]*$' -e '/[^ ]*sha256-{digest}[.]erofs$'"
    script = (
        f"for p in $(pgrep -f {vm_id}); do "
        f"grep -h -o {image} /proc/$p/maps; "
        f"for fd in /proc/$p/fd/*; do readlink $fd; done | grep -o {image}; "
        "done | sort -u"
    )
    return docker("exec", container, "sh", "-c", script, check=False).stdout.split()


def _node_log(container):
    logs = docker("logs", container, check=False)
    return logs.stdout + logs.stderr


def _served_lazily(container, digest):
    """Whether the node in container served the image of the manifest
    sha256:digest from a ublk device. It may have all of the image (a small
    one, from a registry nearby) before a VM maps it, and the device goes
    once no VM maps it, so the node's word for it is what lasts."""
    return f"sha256-{digest}.erofs lazily from /dev/ublkb" in _node_log(container)


def _registry_url(image_ref, kind, name):
    repository = image_ref.removeprefix(f"{REGISTRY_INTERNAL_URL}/").rsplit(":", 1)[0]
    return f"http://{REGISTRY_PUSH_URL}/v2/{repository}/{kind}/{name}"


def _registry_manifest(image_ref, tag):
    """The manifest of tag in the test registry repository of image_ref, or
    None if it has none."""
    request = urllib.request.Request(
        _registry_url(image_ref, "manifests", tag),
        headers={"Accept": "application/vnd.oci.image.manifest.v1+json"},
    )
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            return json.load(response)
    except urllib.error.HTTPError as e:
        if e.code == 404:
            return None
        raise


def _registry_blob(image_ref, digest):
    with urllib.request.urlopen(
        _registry_url(image_ref, "blobs", digest), timeout=30
    ) as response:
        return response.read()


_REGISTRY_ROUTE = (
    "addr=$(getent hosts registry | cut -d' ' -f1); "
    "set -- $(ip -o route get $addr); dev=$3; "
)


@contextlib.contextmanager
def _registry_delayed(nodes, delay_ms):
    """Delay the packets the node containers nodes send the registry by
    delay_ms, as a registry far away would, so that an image downloads for
    longer than a VM takes to start."""
    try:
        for node in nodes:
            docker(
                "exec",
                node,
                "sh",
                "-ec",
                _REGISTRY_ROUTE + "tc qdisc add dev $dev root handle 1: prio; "
                f"tc qdisc add dev $dev parent 1:3 handle 30: netem delay {delay_ms}ms; "
                "tc filter add dev $dev parent 1:0 protocol ip u32 match ip dst $addr/32 flowid 1:3",
            )
        yield
    finally:
        for node in nodes:
            docker(
                "exec",
                node,
                "sh",
                "-c",
                _REGISTRY_ROUTE + "tc qdisc del dev $dev root",
                check=False,
            )


async def _wait_until(predicate, what, timeout=120):
    """Poll predicate until it returns something true, and return that."""
    deadline = time.monotonic() + timeout
    while not (value := predicate()):
        assert time.monotonic() < deadline, f"{what} within {timeout}s"
        await asyncio.sleep(2)
    return value


def _pushed_erofs_image(image_ref, digest):
    """The digest of the EROFS image the test registry has for the manifest
    sha256:digest of image_ref's repository. Its layer is compressed: the
    image's own digest is in the table of its chunks."""
    manifest = _registry_manifest(image_ref, f"sha256-{digest}.erofs")
    assert manifest["artifactType"] == "application/vnd.qarax.erofs.v1", manifest
    (table,) = [
        layer["digest"]
        for layer in manifest["layers"]
        if layer["mediaType"] == "application/vnd.qarax.erofs.chunk-table.v1+json"
    ]
    return json.loads(_registry_blob(image_ref, table))["sha256"]


async def _boot(client, vm_id):
    """Start VM vm_id and wait until its guest runs a command."""
    try:
        await start_vm(client, vm_id)
        booted = await exec_when_ready(
            client, vm_id, "cat /etc/os-release", timeout=120
        )
    except (TimeoutError, AssertionError) as e:
        raise AssertionError(f"{e}\n{vm_diagnostics(vm_id)}") from e
    assert booted["exit_code"] == 0, booted["output"]["text"]


@pytest.mark.parametrize("hypervisor", ["cloud_hv", "firecracker"])
async def test_a_host_boots_an_image_from_the_registry_before_it_has_it(
    client, two_hosts, bootable_oci_image_ref, hypervisor
):
    """A host that gets an image from the image registry serves it over a
    ublk device while it downloads, and the image ends up whole in its file,
    as pushed. The registry is made slow, so the download outlasts the VM's
    start, and the VM boots from the device: Cloud Hypervisor maps it,
    Firecracker (which can't map a device) opens it as a disk. The VM runs
    on once the file is whole, and the device goes once no VM uses it."""
    image_ref = _push_image_copy(bootable_oci_image_ref)
    tag = f"e2e-erofs-lazy-{uuid.uuid4().hex[:8]}"
    async with _vms(client) as vm_ids:
        # The first host builds the image and pushes it.
        await _create_erofs_vm(client, vm_ids, image_ref, hypervisor, tag)
        with _registry_delayed(containers(NODE_CONTAINER_PREFIX), 2000):
            lazy = await _create_erofs_vm(
                client,
                vm_ids,
                image_ref,
                hypervisor,
                tag,
                placement_policy={"anti_affinity_tags": [tag]},
            )
            digest = lazy["image_resolved_ref"].split("@sha256:")[1]
            node = compose_container(
                (await get_host(client, lazy["host_id"]))["address"]
            )
            image = f"/var/lib/qarax/erofs/sha256-{digest}.erofs"
            assert _served_lazily(node, digest), f"{node} didn't serve {digest} lazily"
            await _boot(client, lazy["id"])

        in_use = _images_in_use(node, lazy["id"], digest)
        assert len(in_use) == 1 and "ublkb" in in_use[0], in_use

        def whole():
            found = docker(
                "exec",
                node,
                "sh",
                "-c",
                f"test -f {image} && ! test -L {image}",
                check=False,
            )
            return found.returncode == 0

        await _wait_until(whole, f"{image} became a whole file")
        summed = docker("exec", node, "sha256sum", image).stdout.split()[0]
        assert f"sha256:{summed}" == _pushed_erofs_image(image_ref, digest)

        again = await exec_when_ready(client, lazy["id"], "cat /etc/os-release")
        assert again["exit_code"] == 0, again["output"]["text"]

        await client.delete(f"/vms/{lazy['id']}")
        vm_ids.remove(lazy["id"])

        def no_device():
            records = docker(
                "exec",
                node,
                "sh",
                "-c",
                f"grep -l {digest} /run/ublksrvd/*.json",
                check=False,
            )
            return records.stdout.strip() == ""

        await _wait_until(no_device, f"the ublk device of {digest} was removed")


async def test_the_next_lazy_host_fetches_first_what_a_lazy_boot_read(
    client, two_hosts, bootable_oci_image_ref
):
    """A host that boots a Cloud Hypervisor VM from an image it serves
    lazily notes the chunks the boot reads, and once it has the whole image
    pushes them beside it as its boot trace. The next host that serves the
    image lazily fetches those chunks first."""
    image_ref = _push_image_copy(bootable_oci_image_ref)
    tag = f"e2e-erofs-trace-{uuid.uuid4().hex[:8]}"
    nodes = containers(NODE_CONTAINER_PREFIX)
    elsewhere = {"anti_affinity_tags": [tag]}
    async with _vms(client) as vm_ids:
        # The first host builds the image; the second serves it lazily.
        builder = await _create_erofs_vm(client, vm_ids, image_ref, "cloud_hv", tag)
        with _registry_delayed(nodes, 2000):
            first = await _create_erofs_vm(
                client, vm_ids, image_ref, "cloud_hv", tag, placement_policy=elsewhere
            )
            await _boot(client, first["id"])
        digest = first["image_resolved_ref"].split("@sha256:")[1]

        # Once the host has the whole image and the boot's window is over.
        manifest = await _wait_until(
            lambda: _registry_manifest(image_ref, f"sha256-{digest}.boot-trace"),
            "the boot trace was pushed",
            timeout=180,
        )
        assert manifest["artifactType"] == "application/vnd.qarax.erofs.boot-trace.v1"
        (layer,) = manifest["layers"]
        assert layer["mediaType"] == "application/vnd.qarax.erofs.boot-trace.v1+json"
        trace = json.loads(_registry_blob(image_ref, layer["digest"]))
        assert trace["chunk_size"] == 256 * 1024, trace
        # The superblock, which the guest reads to mount the image.
        assert 0 in trace["chunks"], trace

        # The builder's host forgets the image and serves it lazily too.
        node = compose_container(
            (await get_host(client, builder["host_id"]))["address"]
        )
        await client.delete(f"/vms/{builder['id']}")
        vm_ids.remove(builder["id"])
        docker(
            "exec", node, "sh", "-c", f"rm -f /var/lib/qarax/erofs/sha256-{digest}.*"
        )
        with _registry_delayed(nodes, 2000):
            second = await _create_erofs_vm(
                client, vm_ids, image_ref, "cloud_hv", tag, placement_policy=elsewhere
            )
            assert second["host_id"] == builder["host_id"], second["host_id"]
            await _boot(client, second["id"])
        log = _node_log(node)
        assert _served_lazily(node, digest), f"{node} didn't serve {digest} lazily"
        assert (
            f"the boot trace of /var/lib/qarax/erofs/sha256-{digest}.erofs names first"
            in log
        ), f"{node} didn't fetch the boot trace of {digest}"


async def test_erofs_persistent_upper_survives_restart(client, bootable_oci_image_ref):
    """An EROFS VM with persistent_upper_pool_id writes its rootfs changes to an
    ext4 upper disk that survives stop and restart."""
    test_id = str(uuid.uuid4())[:8]
    upper_path = f"/var/lib/qarax/e2e-erofs-upper-{test_id}"
    async with (
        _local_pool(client, f"e2e-erofs-upper-{test_id}", upper_path) as upper_pool_id,
        _vms(client) as vm_ids,
    ):
        vm = await _create_erofs_vm(
            client,
            vm_ids,
            bootable_oci_image_ref,
            "cloud_hv",
            f"e2e-erofs-pers-{test_id}",
            persistent_upper_pool_id=upper_pool_id,
            image_upper_size_bytes=64 * MIB,
        )
        await _boot(client, vm["id"])

        write = await exec_when_ready(
            client, vm["id"], "echo persisted-erofs > /etc/e2e-persisted && sync"
        )
        assert write["exit_code"] == 0, write["output"]["text"]

        await client.post(f"/vms/{vm['id']}/stop", expect=200)
        await wait_for_status(client, vm["id"], "shutdown")

        await _boot(client, vm["id"])
        read = await exec_when_ready(client, vm["id"], "cat /etc/e2e-persisted")
        assert read["exit_code"] == 0, read["output"]["text"]
        assert read["output"]["text"].strip() == "persisted-erofs"


@pytest.mark.parametrize("hypervisor", ["cloud_hv", "firecracker"])
async def test_erofs_ephemeral_disk_upper_and_virtio_blk_transport(
    client, bootable_oci_image_ref, hypervisor
):
    """An EROFS VM with image_transport=virtio_blk and image_upper_size_bytes
    writes to a node-local ephemeral ext4 upper disk, /dev/vda, without
    consuming guest RAM tmpfs, and boots its read-only EROFS root from the
    disk after it, /dev/vdb: the image comes last, so that the other disks
    keep their names whichever way the image is attached. A snapshot has the
    upper disk, and a fork from it gets a copy of its own."""
    test_id = str(uuid.uuid4())[:8]
    async with snapshot_pool(client) as pool_id, _vms(client) as vm_ids:
        vm = await _create_erofs_vm(
            client,
            vm_ids,
            bootable_oci_image_ref,
            hypervisor,
            f"e2e-erofs-vblk-{hypervisor}-{test_id}",
            image_transport="virtio_blk",
            image_upper_size_bytes=64 * MIB,
        )
        await _boot(client, vm["id"])

        cmdline = await exec_when_ready(client, vm["id"], "cat /proc/cmdline")
        assert cmdline["exit_code"] == 0, cmdline["output"]["text"]
        params = cmdline["output"]["text"].split()
        assert "root=/dev/vdb" in params, cmdline["output"]["text"]
        assert "rootfstype=erofs" in params, cmdline["output"]["text"]
        assert "qarax.upper=/dev/vda" in params, cmdline["output"]["text"]

        written = await exec_when_ready(
            client, vm["id"], "echo disk-upper > /etc/e2e-vblk && cat /etc/e2e-vblk"
        )
        assert written["exit_code"] == 0, written["output"]["text"]
        assert written["output"]["text"].strip() == "disk-upper"

        snapshot = await client.post(
            f"/vms/{vm['id']}/snapshots",
            json={"storage_pool_id": pool_id},
            expect=201,
        )
        [fork] = await client.post(
            f"/vms/{vm['id']}/fork", json={"snapshot_id": snapshot["id"]}, expect=201
        )
        vm_ids.append(fork["id"])
        # Read off the disk, past the page cache the fork continues with.
        read = "echo 3 > /proc/sys/vm/drop_caches; cat /etc/e2e-vblk"
        for vm_id, wrote in [(fork["id"], "fork"), (vm["id"], "source")]:
            result = await exec_when_ready(client, vm_id, read)
            assert result["output"]["text"].strip() == "disk-upper", result
            result = await exec_when_ready(
                client, vm_id, f"echo {wrote} > /etc/e2e-vblk && sync"
            )
            assert result["exit_code"] == 0, result
        result = await exec_when_ready(client, fork["id"], read)
        assert result["output"]["text"].strip() == "fork", result


async def test_erofs_preflight_and_commit(client, bootable_oci_image_ref):
    """Userspace EROFS preflight marks the image bootable, and EROFS commit
    flattens the EROFS lower + persistent ext4 upper into a standalone raw disk
    completely in userspace."""
    test_id = str(uuid.uuid4())[:8]
    pool_path = f"/var/lib/qarax/e2e-erofs-commit-{test_id}"

    preflight = await client.post(
        "/vms/preflight",
        json={"image_ref": bootable_oci_image_ref},
        expect=200,
    )
    assert preflight["bootable"] is True, preflight
    checks = {c["name"]: c for c in preflight["checks"]}
    assert checks["erofs_import"]["ok"] is True, preflight
    assert checks["guest_command"]["ok"] is True, preflight

    async with (
        _local_pool(client, f"e2e-erofs-commit-{test_id}", pool_path) as pool_id,
        _vms(client) as vm_ids,
    ):
        vm = await _create_erofs_vm(
            client,
            vm_ids,
            bootable_oci_image_ref,
            "cloud_hv",
            f"e2e-erofs-commit-{test_id}",
            persistent_upper_pool_id=pool_id,
            image_upper_size_bytes=64 * MIB,
        )
        await _boot(client, vm["id"])
        write = await exec_when_ready(
            client, vm["id"], "echo committed-from-erofs > /etc/e2e-committed && sync"
        )
        assert write["exit_code"] == 0, write["output"]["text"]
        await client.post(f"/vms/{vm['id']}/stop", expect=200)
        await wait_for_status(client, vm["id"], "shutdown")

        commit = await client.post(
            f"/vms/{vm['id']}/commit",
            json={"storage_pool_id": pool_id, "size_bytes": 512 * MIB},
            expect=202,
        )
        await wait_for_job(client, commit["job_id"], timeout=JOB_TIMEOUT)

        vm_after = await client.get(f"/vms/{vm['id']}")
        assert vm_after.get("image_ref") is None, vm_after
        disk_objects = (
            await client.get(f"/storage-objects?name=committed-{vm['id']}")
        )["items"]
        assert len(disk_objects) == 1, disk_objects
        assert disk_objects[0]["object_type"] == "disk"
        assert disk_objects[0]["storage_pool_id"] == pool_id
