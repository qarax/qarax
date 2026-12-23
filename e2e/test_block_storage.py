"""
E2E tests for BLOCK storage pools, on the bootc node VM.

The compose node containers can't use a BLOCK target: the kernel's iSCSI
initiator works only in the host network namespace, and no udev runs there to
name an NVMe namespace. bootc-vm runs a kernel of its own, so it covers the
node side: the pool attaches to it, and a VM there boots with one of the
target's disks, by the link udev makes for it.

The targets are the compose services iscsi-target and nvme-target, which
bootc-vm's guest reaches through its NAT to the compose network.
"""

import asyncio
import time
import uuid
from typing import NamedTuple

import pytest

from helpers import (
    BOOTC_NODE_BOOT_TIMEOUT_SECONDS,
    BOOTC_NODE_LABEL,
    compose_container,
    create_vm,
    docker,
    exec_when_ready,
    start_vm,
)

DISK_SIZE = 1024**3


class Target(NamedTuple):
    """A target of the stack, which exports one disk."""

    service: str
    # Its pool's config, but for the portal.
    config: dict
    lun: int
    # The link a node has for the disk, given the target's address.
    device: str
    # What the disk is in the service's container.
    file: str
    # Shows a node's side of it.
    state: str


TARGETS = {
    "iscsi": Target(
        service="iscsi-target",
        config={"transport": "iscsi", "iqn": "iqn.2024-01.io.qarax:e2e"},
        lun=0,
        device="/dev/disk/by-path/ip-{ip}:3260-iscsi-iqn.2024-01.io.qarax:e2e-lun-0",
        file="/var/lib/qarax-block/lun0.img",
        state="iscsiadm -m session; journalctl -u iscsid --no-pager | tail -n 20",
    ),
    "nvme_tcp": Target(
        service="nvme-target",
        config={"transport": "nvme_tcp", "nqn": "nqn.2024-01.io.qarax:e2e"},
        lun=1,
        device="/dev/disk/by-nqn/nqn.2024-01.io.qarax:e2e-ns-1",
        file="/var/lib/qarax-block/ns1.img",
        state="grep -s . /sys/class/nvme/*/address /sys/class/nvme/*/state; "
        "ls -l /dev/disk/by-nqn; dmesg | grep -i nvm | tail -n 20",
    ),
}
# A new pool attaches to every UP host in the background, one at a time; the
# node containers' attempts fail.
ATTACH_TIMEOUT_SECONDS = 300
# A VM on the bootc node is nested twice on CI runners.
VM_START_TIMEOUT_SECONDS = 300

pytestmark = pytest.mark.timeout(
    BOOTC_NODE_BOOT_TIMEOUT_SECONDS
    + ATTACH_TIMEOUT_SECONDS
    + 2 * VM_START_TIMEOUT_SECONDS
    + 300
)


def _target_ip(target):
    """The target's address on the compose network: portals are IPs."""
    ip = docker(
        "inspect",
        "-f",
        "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}",
        compose_container(target.service),
    ).stdout.strip()
    assert ip, f"the {target.service} container has no address"
    return ip


def _on_bootc_node(command):
    """Run a shell command on the bootc node VM, for a failure message."""
    out = docker(
        "exec", compose_container("bootc-vm"), "node-ssh", command, check=False
    )
    return f"--- bootc node: {command} ---\n{out.stdout}{out.stderr}"


async def _wait_for_device(device, there):
    """Wait until the bootc node has `device`, or no longer does."""
    test = f"test {'' if there else '!'} -e {device} && echo yes"
    deadline = time.monotonic() + 30
    while "yes" not in _on_bootc_node(test).splitlines():
        assert time.monotonic() < deadline, (
            f"the bootc node {'has no' if there else 'still has'} {device}\n"
            + _on_bootc_node(f"ls -l {device.rsplit('/', 1)[0]}")
        )
        await asyncio.sleep(1)


@pytest.mark.parametrize("transport", TARGETS)
async def test_vm_on_bootc_node_boots_with_a_block_pools_disk(
    client, bootc_host_id, transport
):
    """
    A BLOCK pool attaches to the bootc node, and a VM placed there starts with
    one of the target's disks: what the guest writes to it lands in the target's
    file. Detaching the pool takes the disk from the node.

    The pool's portal is given without a port, so qarax has to add the
    transport's.
    """
    target = TARGETS[transport]
    ip = _target_ip(target)
    device = target.device.format(ip=ip)
    test_id = uuid.uuid4().hex[:8]
    marker = f"qarax-e2e-{test_id}"
    pool_id = await client.post(
        "/storage-pools",
        json={
            "name": f"e2e-block-{test_id}",
            "pool_type": "block",
            "config": {"portal": ip, **target.config},
        },
        expect=201,
    )
    disk_id = vm_id = None
    try:
        deadline = time.monotonic() + ATTACH_TIMEOUT_SECONDS
        while not any(
            h["host_id"] == bootc_host_id
            for h in await client.get(f"/storage-pools/{pool_id}/hosts")
        ):
            assert time.monotonic() < deadline, (
                f"the BLOCK pool did not attach to the bootc node within "
                f"{ATTACH_TIMEOUT_SECONDS}s\n"
                + _on_bootc_node(
                    f"{target.state}; journalctl -u qarax-node --no-pager | tail -n 30"
                )
            )
            await asyncio.sleep(2)

        lun = await client.post(
            f"/storage-pools/{pool_id}/luns",
            json={
                "name": f"e2e-block-lun-{test_id}",
                "lun": target.lun,
                "size_bytes": DISK_SIZE,
            },
            expect=201,
        )
        disk_id = lun["storage_object_id"]
        await _wait_for_device(device, there=True)

        vm_id = await create_vm(
            client,
            f"e2e-block-vm-{test_id}",
            guest_agent=True,
            placement_policy={"required_host_labels": BOOTC_NODE_LABEL},
        )
        await client.post(
            f"/vms/{vm_id}/disks", json={"storage_object_id": disk_id}, expect=201
        )

        try:
            await start_vm(client, vm_id, timeout=VM_START_TIMEOUT_SECONDS)
        except TimeoutError as e:
            raise AssertionError(
                f"{e}\n"
                + _on_bootc_node(
                    f"tail -c 4000 /var/lib/qarax/vms/{vm_id}.console.log; "
                    f"journalctl -u qarax-node --no-pager | grep {vm_id} | tail -n 20"
                )
            ) from e

        # It is the guest's only disk: write the marker to it, then read it
        # from the target's file.
        result = await exec_when_ready(
            client,
            vm_id,
            "for d in /sys/block/vd*; do "
            f'  [ "$(cat $d/size)" = {DISK_SIZE // 512} ] && '
            f"    printf %s {marker} | busybox dd of=/dev/${{d##*/}} conv=fsync && exit 0; "
            "done; exit 1",
            timeout=VM_START_TIMEOUT_SECONDS,
        )
        assert result["exit_code"] == 0, (
            f"the guest did not write to a {DISK_SIZE}-byte disk: "
            f"{result['output']['text']!r}"
        )
        written = docker(
            "exec",
            compose_container(target.service),
            "head",
            "-c",
            str(len(marker)),
            target.file,
        ).stdout
        assert written == marker, (
            f"the target's file starts with {written!r}, not the guest's {marker!r}"
        )
    finally:
        if vm_id:
            await client.delete(f"/vms/{vm_id}")
        if disk_id:
            await client.delete(f"/storage-objects/{disk_id}")
        # Detaching disconnects the node from the target.
        for host in await client.get(f"/storage-pools/{pool_id}/hosts"):
            await client.delete(f"/storage-pools/{pool_id}/hosts/{host['host_id']}")
        await client.delete(f"/storage-pools/{pool_id}")
    await _wait_for_device(device, there=False)
