"""
E2E tests for OCI image storage (OverlayBD).

These tests verify:
- Creating VMs with an OCI image_ref (async job path)
- Booting an OCI image on each hypervisor
- Booting an OCI image from its EROFS image (no OverlayBD) on each hypervisor
- Hosts sharing the EROFS images they build through the image registry
- A host serving an image from the registry over ublk while it downloads
- A lazy boot's trace, which the next host to serve the image fetches first
- Image preflight marks the test image bootable
- Persistent OverlayBD upper layers and their resize/delete guards
- Committing an OCI-backed VM to a raw disk
"""

import asyncio
import contextlib
import json
import os
import time
import urllib.error
import urllib.request
import uuid
from uuid import UUID

import pytest
from qarax_api_client import Client
from qarax_api_client.api.hosts import list_ as list_hosts
from qarax_api_client.api.jobs import get as get_job
from qarax_api_client.api.storage_objects import (
    delete as delete_storage_object,
)
from qarax_api_client.api.storage_objects import (
    list_ as list_storage_objects,
)
from qarax_api_client.api.storage_pools import (
    attach_host as attach_pool_host,
)
from qarax_api_client.api.storage_pools import (
    create as create_pool,
)
from qarax_api_client.api.storage_pools import (
    delete as delete_pool,
)
from qarax_api_client.api.vms import (
    create as create_vm,
)
from qarax_api_client.api.vms import (
    delete as delete_vm,
)
from qarax_api_client.api.vms import (
    get as get_vm,
)
from qarax_api_client.api.vms import (
    resize_disk,
)
from qarax_api_client.api.vms import start as start_vm
from qarax_api_client.models import (
    Hypervisor,
    ImageBoot,
    NewStoragePool,
    NewVm,
    PlacementPolicy,
    StoragePoolType,
)
from qarax_api_client.models.attach_pool_host_request import AttachPoolHostRequest
from qarax_api_client.models.create_vm_response import CreateVmResponse
from qarax_api_client.models.disk_resize_request import DiskResizeRequest
from qarax_api_client.models.job_status import JobStatus
from qarax_api_client.models.storage_object_type import StorageObjectType

QARAX_URL = os.getenv("QARAX_URL", "http://localhost:8000")

JOB_TIMEOUT = 120  # OCI image pull can take a while


@pytest.fixture
def client():
    return Client(base_url=QARAX_URL, headers=AUTH_HEADERS)


async def wait_for_job(c, job_id, timeout=JOB_TIMEOUT):
    """Poll GET /jobs/{job_id} until COMPLETED or FAILED."""
    start = time.time()
    while time.time() - start < timeout:
        job = await get_job.asyncio(client=c, job_id=UUID(str(job_id)))
        if job is None:
            raise RuntimeError(f"Job {job_id} not found")
        if job.status == JobStatus.COMPLETED:
            return job
        if job.status == JobStatus.FAILED:
            error = getattr(job, "error", None) or getattr(job, "message", "unknown")
            raise RuntimeError(f"Job {job_id} failed: {error}")
        await asyncio.sleep(2)
    raise TimeoutError(f"Job {job_id} did not complete within {timeout}s")


from helpers import (
    AUTH_HEADERS,
    NODE_CONTAINER_PREFIX,
    REGISTRY_INTERNAL_URL,
    REGISTRY_PUSH_URL,
    call_api,
    compose_container,
    containers,
    docker,
    exec_when_ready,
    node_storage_diagnostics,
    vm_diagnostics,
    wait_for_start,
)
from helpers import attach_overlaybd_pool as _attach_overlaybd_pool
from helpers import up_hosts as _up_hosts


async def _create_pool(c, name, pool_type, config):
    """Create a storage pool and return its UUID."""
    raw = await create_pool.asyncio(
        client=c, body=NewStoragePool(name=name, pool_type=pool_type, config=config)
    )
    return UUID(str(raw).strip('"'))


async def _attach_pools_to_hosts(c, hosts, pool_ids):
    """Attach pools to all UP hosts so VM host placement never breaks pool locality checks."""
    up_hosts = _up_hosts(hosts)
    assert up_hosts, "No UP hosts available"

    for host in up_hosts:
        for pool_id in pool_ids:
            await call_api(
                attach_pool_host,
                client=c,
                pool_id=pool_id,
                body=AttachPoolHostRequest(host_id=host.id),
            )


async def _cleanup(c, vm_id, object_name_prefixes, pool_ids):
    """Delete VM, storage objects by name prefix, and pools."""
    if vm_id is not None:
        await delete_vm.asyncio_detailed(client=c, vm_id=vm_id)
    for prefix in object_name_prefixes:
        objects = await list_storage_objects.asyncio(client=c, name=prefix)
        for obj in objects.items if objects else []:
            await delete_storage_object.asyncio_detailed(client=c, object_id=obj.id)
    for pool_id in pool_ids:
        await delete_pool.asyncio_detailed(client=c, pool_id=pool_id)


@pytest.fixture(scope="session")
def oci_image_ref():
    """Push a minimal image to the local test registry; return its internal ref."""
    tag = f"{REGISTRY_PUSH_URL}/test/busybox:latest"
    docker("pull", "busybox:latest")
    docker("tag", "busybox:latest", tag)
    docker("push", tag)
    return f"{REGISTRY_INTERNAL_URL}/test/busybox:latest"


# OCI image tests


@pytest.mark.asyncio
async def test_create_vm_with_oci_image(client, oci_image_ref):
    """VM created with image_ref should trigger an async job and reach CREATED state."""
    test_id = str(uuid.uuid4())[:8]
    async with client as c:
        hosts = _up_hosts((await list_hosts.asyncio(client=c)).items)
        assert hosts, "No UP hosts registered"

        overlaybd_pool_id = await _create_pool(
            c,
            f"e2e-oci-obd-{test_id}",
            StoragePoolType.OVERLAY_BD,
            {"url": f"http://{REGISTRY_INTERNAL_URL}"},
        )

        vm_id = None
        try:
            await _attach_overlaybd_pool(c, hosts, overlaybd_pool_id)

            new_vm = NewVm(
                name=f"e2e-oci-image-vm-{test_id}",
                hypervisor=Hypervisor.CLOUD_HV,
                boot_vcpus=1,
                max_vcpus=1,
                memory_size=268435456,
                image_ref=oci_image_ref,
            )
            result = await create_vm.asyncio(client=c, body=new_vm)
            assert result is not None
            assert isinstance(result, CreateVmResponse), (
                f"Expected CreateVmResponse (202) for OCI VM, got {type(result)}"
            )
            job_id = result.job_id
            vm_id = UUID(str(result.vm_id))

            await wait_for_job(c, job_id)

            vm = await get_vm.asyncio(client=c, vm_id=vm_id)
            assert vm is not None
            assert vm.status.value == "created", f"Expected 'created', got {vm.status}"
        finally:
            await _cleanup(
                c,
                vm_id,
                [f"overlaybd-{vm_id}"] if vm_id else [],
                [overlaybd_pool_id],
            )


@pytest.mark.parametrize("hypervisor", [Hypervisor.CLOUD_HV, Hypervisor.FIRECRACKER])
@pytest.mark.asyncio
async def test_vm_boots_an_oci_image(client, bootable_oci_image_ref, hypervisor):
    """A VM boots an OCI image on either hypervisor: its root disk is the
    image through OverlayBD, with qarax-init, the guest agent, injected."""
    test_id = str(uuid.uuid4())[:8]
    async with client as c:
        hosts = _up_hosts((await list_hosts.asyncio(client=c)).items)
        assert hosts, "No UP hosts registered"

        overlaybd_pool_id = await _create_pool(
            c,
            f"e2e-oci-boot-obd-{test_id}",
            StoragePoolType.OVERLAY_BD,
            {"url": f"http://{REGISTRY_INTERNAL_URL}"},
        )

        vm_id = None
        try:
            await _attach_overlaybd_pool(c, hosts, overlaybd_pool_id)

            result = await call_api(
                create_vm,
                client=c,
                body=NewVm(
                    name=f"e2e-oci-boot-{hypervisor.value}-{test_id}",
                    hypervisor=hypervisor,
                    boot_vcpus=1,
                    max_vcpus=1,
                    memory_size=268435456,
                    image_ref=bootable_oci_image_ref,
                    guest_agent=True,
                ),
            )
            assert isinstance(result, CreateVmResponse), type(result)
            vm_id = UUID(str(result.vm_id))
            await wait_for_job(c, result.job_id)

            started = await call_api(start_vm, client=c, vm_id=vm_id)
            try:
                await wait_for_start(c, vm_id, started.job_id)
            except TimeoutError as e:
                raise TimeoutError(f"{e}\n{node_storage_diagnostics()}") from e

            try:
                os_release = await exec_when_ready(c, vm_id, "cat /etc/os-release")
            except AssertionError as e:
                raise AssertionError(f"{e}\n{vm_diagnostics(vm_id)}") from e
            assert os_release.exit_code == 0, os_release.output.text
            assert "Alpine" in os_release.output.text, os_release.output.text
        finally:
            await _cleanup(
                c,
                vm_id,
                [f"overlaybd-{vm_id}"] if vm_id else [],
                [overlaybd_pool_id],
            )


@pytest.mark.parametrize("hypervisor", [Hypervisor.CLOUD_HV, Hypervisor.FIRECRACKER])
@pytest.mark.asyncio
async def test_vm_boots_an_oci_image_from_erofs(client, bootable_oci_image_ref, hypervisor):
    """A VM boots an OCI image from its EROFS image on either hypervisor, with
    no OverlayBD pool: its host pins and flattens the image, which the guest
    maps read-only as /dev/pmem0 with DAX, under an overlay root it can write."""
    test_id = str(uuid.uuid4())[:8]
    async with client as c:
        hosts = _up_hosts((await list_hosts.asyncio(client=c)).items)
        assert hosts, "No UP hosts registered"

        vm_id = None
        try:
            result = await call_api(
                create_vm,
                client=c,
                body=NewVm(
                    name=f"e2e-erofs-boot-{hypervisor.value}-{test_id}",
                    hypervisor=hypervisor,
                    boot_vcpus=1,
                    max_vcpus=1,
                    memory_size=268435456,
                    image_ref=bootable_oci_image_ref,
                    image_boot=ImageBoot.EROFS,
                    guest_agent=True,
                ),
            )
            assert isinstance(result, CreateVmResponse), type(result)
            vm_id = UUID(str(result.vm_id))
            await wait_for_job(c, result.job_id)

            vm = await call_api(get_vm, client=c, vm_id=vm_id)
            assert vm.image_boot == ImageBoot.EROFS, vm.image_boot
            assert "@sha256:" in str(vm.image_resolved_ref), vm.image_resolved_ref

            started = await call_api(start_vm, client=c, vm_id=vm_id)
            try:
                await wait_for_start(c, vm_id, started.job_id)
            except TimeoutError as e:
                raise TimeoutError(f"{e}\n{vm_diagnostics(vm_id)}") from e

            try:
                root = await exec_when_ready(
                    c, vm_id, "awk '$2 == \"/\" { print $3 }' /proc/mounts"
                )
            except AssertionError as e:
                raise AssertionError(f"{e}\n{vm_diagnostics(vm_id)}") from e
            assert root.exit_code == 0, root.output.text
            assert root.output.text.split() == ["overlay"], root.output.text

            # qarax-init mounted /dev/pmem0 before it switched to the overlay,
            # so that mount is outside the guest's root and /proc/mounts leaves
            # it out. Mounting the device again shares its superblock, whose
            # options /proc/mounts lists for the new mount.
            image = await exec_when_ready(
                c,
                vm_id,
                "mkdir -p /tmp/image && mount -t erofs -o ro /dev/pmem0 /tmp/image "
                "&& awk '$1 == \"/dev/pmem0\" { print $3, $4 }' /proc/mounts",
            )
            assert image.exit_code == 0, image.output.text
            fstype, options = image.output.text.split()
            assert fstype == "erofs", image.output.text
            assert "dax=always" in options.split(","), image.output.text

            written = await exec_when_ready(
                c, vm_id, "echo written > /etc/e2e-erofs && cat /etc/e2e-erofs"
            )
            assert written.exit_code == 0, written.output.text
            assert written.output.text.strip() == "written", written.output.text
        finally:
            await _cleanup(c, vm_id, [], [])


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


@pytest.mark.asyncio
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
    async with client as c:
        vm_ids = []

        async def import_on_a_host(**placement):
            result = await call_api(
                create_vm,
                client=c,
                body=NewVm(
                    name=f"{tag}-{len(vm_ids)}",
                    hypervisor=Hypervisor.CLOUD_HV,
                    boot_vcpus=1,
                    max_vcpus=1,
                    memory_size=268435456,
                    image_ref=image_ref,
                    image_boot=ImageBoot.EROFS,
                    tags=[tag],
                    **placement,
                ),
            )
            vm_ids.append(UUID(str(result.vm_id)))
            await wait_for_job(c, result.job_id)
            return await call_api(get_vm, client=c, vm_id=vm_ids[-1])

        try:
            first = await import_on_a_host()
            second = await import_on_a_host(
                placement_policy=PlacementPolicy(anti_affinity_tags=[tag])
            )
            assert second.host_id != first.host_id, first.host_id
            assert second.image_resolved_ref == first.image_resolved_ref
            digest = str(first.image_resolved_ref).split("@sha256:")[1]

            repository = image_ref.removeprefix(f"{REGISTRY_INTERNAL_URL}/").rsplit(":", 1)[0]
            request = urllib.request.Request(
                f"http://{REGISTRY_PUSH_URL}/v2/{repository}/manifests/sha256-{digest}.erofs",
                headers={"Accept": "application/vnd.oci.image.manifest.v1+json"},
            )
            with urllib.request.urlopen(request, timeout=30) as response:
                manifest = json.load(response)
            assert manifest["artifactType"] == "application/vnd.qarax.erofs.v1", manifest
            (pushed,) = [
                layer["digest"]
                for layer in manifest["layers"]
                if layer["mediaType"] == "application/vnd.qarax.erofs.image.v1"
            ]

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
        finally:
            for vm_id in vm_ids:
                await delete_vm.asyncio_detailed(client=c, vm_id=vm_id)


def _mapped_images(container, vm_id, digest):
    """The image files and ublk devices the processes of VM vm_id map, on
    the node in container."""
    script = (
        f"for p in $(pgrep -f {vm_id}); do "
        f"grep -h -o -e '/[^ ]*ublkb[0-9]*$' -e '/[^ ]*sha256-{digest}[.]erofs$' "
        "/proc/$p/maps; done | sort -u"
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
    with urllib.request.urlopen(_registry_url(image_ref, "blobs", digest), timeout=30) as response:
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
                "exec", node, "sh", "-c", _REGISTRY_ROUTE + "tc qdisc del dev $dev root", check=False
            )


async def _wait_until(predicate, what, timeout=120):
    """Poll predicate until it returns something true, and return that."""
    deadline = time.monotonic() + timeout
    while not (value := predicate()):
        assert time.monotonic() < deadline, f"{what} within {timeout}s"
        await asyncio.sleep(2)
    return value


async def _create_image_vm(c, vm_ids, image_ref, hypervisor, tag, **placement):
    """Create a VM tagged tag that boots image_ref from EROFS, add it to
    vm_ids, and return it once its host has the image."""
    result = await call_api(
        create_vm,
        client=c,
        body=NewVm(
            name=f"{tag}-{uuid.uuid4().hex[:6]}",
            hypervisor=hypervisor,
            boot_vcpus=1,
            max_vcpus=1,
            memory_size=268435456,
            image_ref=image_ref,
            image_boot=ImageBoot.EROFS,
            guest_agent=True,
            tags=[tag],
            **placement,
        ),
    )
    vm_ids.append(UUID(str(result.vm_id)))
    await wait_for_job(c, result.job_id)
    return await call_api(get_vm, client=c, vm_id=vm_ids[-1])


async def _host_container(c, host_id):
    """The node container of the host host_id."""
    (host,) = [
        host for host in (await list_hosts.asyncio(client=c)).items if str(host.id) == str(host_id)
    ]
    return compose_container(host.address)


async def _boot(c, vm_id):
    """Start VM vm_id and wait until its guest runs a command."""
    started = await call_api(start_vm, client=c, vm_id=vm_id)
    try:
        await wait_for_start(c, vm_id, started.job_id)
        booted = await exec_when_ready(c, vm_id, "cat /etc/os-release", timeout=120)
    except (TimeoutError, AssertionError) as e:
        raise AssertionError(f"{e}\n{vm_diagnostics(vm_id)}") from e
    assert booted.exit_code == 0, booted.output.text


@pytest.mark.parametrize("hypervisor", [Hypervisor.CLOUD_HV, Hypervisor.FIRECRACKER])
@pytest.mark.asyncio
async def test_a_host_boots_an_image_from_the_registry_before_it_has_it(
    client, two_hosts, bootable_oci_image_ref, hypervisor
):
    """A host that gets an image from the image registry serves it over a
    ublk device while it downloads, and the image ends up whole in its file,
    as pushed. The registry is made slow, so the download outlasts the VM's
    start: Cloud Hypervisor boots from the device, Firecracker (which can't
    map a device) once the file is whole. The VM runs on across the switch,
    and the device goes once no VM maps it."""
    image_ref = _push_image_copy(bootable_oci_image_ref)
    tag = f"e2e-erofs-lazy-{uuid.uuid4().hex[:8]}"
    async with client as c:
        vm_ids = []
        try:
            # The first host builds the image and pushes it.
            await _create_image_vm(c, vm_ids, image_ref, hypervisor, tag)
            with _registry_delayed(containers(NODE_CONTAINER_PREFIX), 2000):
                lazy = await _create_image_vm(
                    c,
                    vm_ids,
                    image_ref,
                    hypervisor,
                    tag,
                    placement_policy=PlacementPolicy(anti_affinity_tags=[tag]),
                )
                digest = str(lazy.image_resolved_ref).split("@sha256:")[1]
                node = await _host_container(c, lazy.host_id)
                image = f"/var/lib/qarax/erofs/sha256-{digest}.erofs"
                assert _served_lazily(node, digest), f"{node} didn't serve {digest} lazily"
                await _boot(c, lazy.id)

            mapped = _mapped_images(node, lazy.id, digest)
            if hypervisor == Hypervisor.CLOUD_HV:
                assert len(mapped) == 1 and "ublkb" in mapped[0], mapped
            else:
                assert mapped == [image], mapped

            def whole():
                found = docker(
                    "exec", node, "sh", "-c", f"test -f {image} && ! test -L {image}", check=False
                )
                return found.returncode == 0

            await _wait_until(whole, f"{image} became a whole file")
            manifest = _registry_manifest(image_ref, f"sha256-{digest}.erofs")
            (pushed,) = [
                layer["digest"]
                for layer in manifest["layers"]
                if layer["mediaType"] == "application/vnd.qarax.erofs.image.v1"
            ]
            summed = docker("exec", node, "sha256sum", image).stdout.split()[0]
            assert f"sha256:{summed}" == pushed

            again = await exec_when_ready(c, lazy.id, "cat /etc/os-release")
            assert again.exit_code == 0, again.output.text

            await delete_vm.asyncio_detailed(client=c, vm_id=lazy.id)
            vm_ids.remove(lazy.id)

            def no_device():
                records = docker(
                    "exec", node, "sh", "-c", f"grep -l {digest} /run/ublksrvd/*.json", check=False
                )
                return records.stdout.strip() == ""

            await _wait_until(no_device, f"the ublk device of {digest} was removed")
        finally:
            for vm_id in vm_ids:
                await delete_vm.asyncio_detailed(client=c, vm_id=vm_id)


@pytest.mark.asyncio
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
    elsewhere = PlacementPolicy(anti_affinity_tags=[tag])
    async with client as c:
        vm_ids = []
        try:
            # The first host builds the image; the second serves it lazily.
            builder = await _create_image_vm(c, vm_ids, image_ref, Hypervisor.CLOUD_HV, tag)
            with _registry_delayed(nodes, 2000):
                first = await _create_image_vm(
                    c, vm_ids, image_ref, Hypervisor.CLOUD_HV, tag, placement_policy=elsewhere
                )
                await _boot(c, first.id)
            digest = str(first.image_resolved_ref).split("@sha256:")[1]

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
            node = await _host_container(c, builder.host_id)
            await delete_vm.asyncio_detailed(client=c, vm_id=builder.id)
            vm_ids.remove(builder.id)
            docker("exec", node, "sh", "-c", f"rm -f /var/lib/qarax/erofs/sha256-{digest}.*")
            with _registry_delayed(nodes, 2000):
                second = await _create_image_vm(
                    c, vm_ids, image_ref, Hypervisor.CLOUD_HV, tag, placement_policy=elsewhere
                )
                assert second.host_id == builder.host_id, second.host_id
                await _boot(c, second.id)
            log = _node_log(node)
            assert _served_lazily(node, digest), f"{node} didn't serve {digest} lazily"
            assert (
                f"the boot trace of /var/lib/qarax/erofs/sha256-{digest}.erofs names first" in log
            ), f"{node} didn't fetch the boot trace of {digest}"
        finally:
            for vm_id in vm_ids:
                await delete_vm.asyncio_detailed(client=c, vm_id=vm_id)


@pytest.mark.asyncio
async def test_preflight_oci_image(client, oci_image_ref):
    """Preflight should mark the test image bootable via OverlayBD."""
    test_id = str(uuid.uuid4())[:8]
    async with client as c:
        hosts = _up_hosts((await list_hosts.asyncio(client=c)).items)
        assert hosts, "No UP hosts registered"

        overlaybd_pool_id = await _create_pool(
            c,
            f"e2e-preflight-obd-{test_id}",
            StoragePoolType.OVERLAY_BD,
            {"url": f"http://{REGISTRY_INTERNAL_URL}"},
        )

        try:
            await _attach_overlaybd_pool(c, hosts, overlaybd_pool_id)

            response = await c.get_async_httpx_client().post(
                f"{QARAX_URL}/v1/vms/preflight",
                json={
                    "image_ref": oci_image_ref,
                    "boot_mode": "kernel",
                },
            )
            assert response.status_code == 200, response.text

            body = response.json()
            assert body["architecture"]
            assert body["checks"], "expected preflight checks"

            failing_checks = [
                f"{check['name']}: {check['detail']}"
                for check in body["checks"]
                if not check["ok"]
            ]
            assert body["bootable"] is True, (
                f"Image preflight marked the test image non-bootable: {failing_checks}"
            )
            assert any(
                check["name"] == "guest_command" and check["ok"] for check in body["checks"]
            )
        finally:
            await _cleanup(c, None, [], [overlaybd_pool_id])


@pytest.mark.asyncio
async def test_create_vm_with_persistent_overlaybd_upper_has_storage_object(
    client, oci_image_ref
):
    """Persistent OverlayBD upper layers should be provisioned on the requested pool and resize should fail explicitly."""
    test_id = str(uuid.uuid4())[:8]
    async with client as c:
        hosts = _up_hosts((await list_hosts.asyncio(client=c)).items)
        assert hosts, "No UP hosts registered"

        upper_pool_id = await _create_pool(
            c,
            f"e2e-overlaybd-upper-{test_id}",
            StoragePoolType.LOCAL,
            {"path": f"/var/lib/qarax/e2e-overlaybd-upper-{test_id}"},
        )
        overlaybd_pool_id = await _create_pool(
            c,
            f"e2e-overlaybd-{test_id}",
            StoragePoolType.OVERLAY_BD,
            {"url": f"http://{REGISTRY_INTERNAL_URL}"},
        )

        vm_id = None
        try:
            await _attach_pools_to_hosts(c, hosts, [upper_pool_id])
            await _attach_overlaybd_pool(c, hosts, overlaybd_pool_id)

            new_vm = NewVm(
                name=f"e2e-oci-persistent-upper-{test_id}",
                hypervisor=Hypervisor.CLOUD_HV,
                boot_vcpus=1,
                max_vcpus=1,
                memory_size=268435456,
                image_ref=oci_image_ref,
                persistent_upper_pool_id=upper_pool_id,
            )
            result = await create_vm.asyncio(client=c, body=new_vm)
            assert isinstance(result, CreateVmResponse), (
                f"Expected CreateVmResponse (202) for OCI VM, got {type(result)}"
            )
            vm_id = UUID(str(result.vm_id))
            await wait_for_job(c, result.job_id)

            upper_name = f"overlaybd-upper-{vm_id}"
            upper_objects = (
                await call_api(list_storage_objects, client=c, name=upper_name)
            ).items
            assert len(upper_objects) == 1, (
                f"Expected one persistent upper storage object named {upper_name}"
            )
            upper_object = upper_objects[0]
            assert upper_object.object_type == StorageObjectType.OVERLAYBD_UPPER
            assert upper_object.config["upper_data"].endswith(".upper.data")
            assert upper_object.config["upper_index"].endswith(".upper.index")
            assert upper_object.config["upper_data"].startswith(
                f"/var/lib/qarax/e2e-overlaybd-upper-{test_id}/"
            )

            delete_resp = await delete_storage_object.asyncio_detailed(
                client=c, object_id=upper_object.id
            )
            assert delete_resp.status_code == 409, delete_resp.content.decode()
            remaining = (
                await call_api(list_storage_objects, client=c, name=upper_name)
            ).items
            assert remaining and remaining[0].id == upper_object.id

            resize_resp = await resize_disk.asyncio_detailed(
                client=c,
                vm_id=vm_id,
                disk_id="disk0",
                body=DiskResizeRequest(new_size_bytes=512 * 1024 * 1024),
            )
            assert resize_resp.status_code == 422, (
                f"Expected 422 for persistent OverlayBD resize, got {resize_resp.status_code}"
            )
            assert "OverlayBD" in resize_resp.content.decode(), (
                resize_resp.content.decode()
            )
        finally:
            await _cleanup(
                c,
                vm_id,
                [f"overlaybd-upper-{vm_id}", f"overlaybd-{vm_id}"] if vm_id else [],
                [overlaybd_pool_id, upper_pool_id],
            )


# VM commit tests


@pytest.mark.asyncio
async def test_vm_commit_converts_oci_to_raw_disk(client, oci_image_ref):
    """Commit should convert an OCI image VM to a standalone raw disk VM."""
    test_id = str(uuid.uuid4())[:8]
    async with client as c:
        hosts = _up_hosts((await list_hosts.asyncio(client=c)).items)
        assert hosts, "No UP hosts registered"

        overlaybd_pool_id = await _create_pool(
            c,
            f"e2e-commit-obd-{test_id}",
            StoragePoolType.OVERLAY_BD,
            {"url": f"http://{REGISTRY_INTERNAL_URL}"},
        )
        commit_pool_id = await _create_pool(
            c,
            f"e2e-commit-local-{test_id}",
            StoragePoolType.LOCAL,
            {"path": f"/var/lib/qarax/e2e-commit-{test_id}"},
        )

        vm_id = None
        try:
            await _attach_pools_to_hosts(c, hosts, [commit_pool_id])
            await _attach_overlaybd_pool(c, hosts, overlaybd_pool_id)

            # Create the OCI-backed VM
            new_vm = NewVm(
                name=f"e2e-commit-vm-{test_id}",
                hypervisor=Hypervisor.CLOUD_HV,
                boot_vcpus=1,
                max_vcpus=1,
                memory_size=268435456,
                image_ref=oci_image_ref,
            )
            result = await create_vm.asyncio(client=c, body=new_vm)
            assert isinstance(result, CreateVmResponse)
            vm_id = UUID(str(result.vm_id))
            await wait_for_job(c, result.job_id)

            # Verify VM has image_ref set before commit
            vm = await get_vm.asyncio(client=c, vm_id=vm_id)
            assert vm.image_ref is not None, "VM should have image_ref before commit"

            # Commit the VM (raw httpx since SDK not regenerated yet)
            httpx_client = c.get_async_httpx_client()
            commit_resp = await httpx_client.post(
                f"{QARAX_URL}/v1/vms/{vm_id}/commit",
                json={
                    "storage_pool_id": str(commit_pool_id),
                    "size_bytes": 1073741824,  # 1 GiB
                },
            )
            assert commit_resp.status_code == 202, (
                f"Expected 202, got {commit_resp.status_code}: {commit_resp.text}"
            )
            commit_body = commit_resp.json()
            commit_job_id = commit_body["job_id"]

            await wait_for_job(c, commit_job_id)

            # Verify VM no longer has image_ref
            vm_after = await get_vm.asyncio(client=c, vm_id=vm_id)
            assert vm_after.image_ref is None, (
                f"VM image_ref should be cleared after commit, got {vm_after.image_ref}"
            )

            # Verify a Disk storage object exists on the commit pool
            disks_resp = await httpx_client.get(
                f"{QARAX_URL}/v1/storage-objects",
                params={"name": f"committed-{vm_id}"},
            )
            assert disks_resp.status_code == 200
            disk_objects = disks_resp.json()["items"]
            assert len(disk_objects) == 1, (
                f"Expected exactly one committed disk object, got {len(disk_objects)}"
            )
            assert disk_objects[0]["object_type"] == "disk"
            assert disk_objects[0]["storage_pool_id"] == str(commit_pool_id)
        finally:
            await _cleanup(
                c,
                vm_id,
                [f"committed-{vm_id}", f"overlaybd-{vm_id}"] if vm_id else [],
                [commit_pool_id, overlaybd_pool_id],
            )
