"""
E2E tests for the reboot, deploy and upgrade of a real bootc node, on a Cloud
Hypervisor VM.

These tests exercise the full deploy/upgrade lifecycle against a real
bootc-managed system, the appliance image, booted as a microVM by the
bootc-vm service:

  1. POST /hosts/{id}/deploy  — SSH into the VM, run real bootc switch, reboot
  2. POST /hosts/{id}/upgrade — same flow using stored credentials

The bootc-vm container boots the appliance image plus a test layer
(Containerfile.bootc-node) with qarax-node running as a systemd service.

Version tracking works through the systemd EnvironmentFile mechanism:
  - 10.0.2.2:5000/qarax-node-test:0.1.0     sets QARAX_NODE_VERSION=0.1.0
  - 10.0.2.2:5000/qarax-node-test:0.2.0-test sets QARAX_NODE_VERSION=0.2.0-test

After a real bootc switch + systemctl reboot, the VM boots the new image and
qarax-node reports the version from the EnvironmentFile.

Prerequisites (handled by run_e2e_tests.sh):
  - bootc-vm-overlay.qcow2 over a `bootc install to-disk` of that image
    (build-bootc-node.sh)
  - registry:5000/qarax-node-test:0.1.0     pushed to local registry
  - registry:5000/qarax-node-test:0.2.0-test pushed to local registry
"""

import re
import uuid

import pytest

from helpers import (
    BOOTC_NODE_BOOT_TIMEOUT_SECONDS,
    BOOTC_NODE_HOST,
    BOOTC_NODE_LABEL,
    E2E_DIR,
    compose_container,
    create_vm,
    docker,
    get_host,
    init_host,
    start_vm,
    streamed_transitions,
    vm_status,
    wait_for_host_status,
    wait_for_restart,
)

# Registry address as seen from inside the VM (its gateway, where socat
# proxies the compose registry)
REGISTRY_INTERNAL = "10.0.2.2:5000"
NODE_IMAGE_V1 = f"{REGISTRY_INTERNAL}/qarax-node-test:0.1.0"
NODE_IMAGE_V2 = f"{REGISTRY_INTERNAL}/qarax-node-test:0.2.0-test"
EXPECTED_V2_VERSION = "0.2.0-test"

# The appliance without the node VM's test layer (build-bootc-node.sh)
APPLIANCE_IMAGE = "localhost:5001/qarax-vmm-host:e2e"

# Real VM operations (bootc switch + reboot) take significantly longer than
# the fake simulation — allow up to 10 minutes per status transition.
DEPLOY_TIMEOUT_SECONDS = 600

# A VM on the bootc node is nested twice on CI runners.
VM_START_TIMEOUT_SECONDS = 300

# A test may wait for the VM to boot and then for up to two deploy/upgrade
# cycles, well past the suite-wide pytest-timeout.
pytestmark = pytest.mark.timeout(
    BOOTC_NODE_BOOT_TIMEOUT_SECONDS + 2 * DEPLOY_TIMEOUT_SECONDS + 300
)


async def _deploy(client, host_id, image):
    """Deploy image to the bootc VM over SSH, rebooting into it, and wait
    until the host is UP again; return the host."""
    await client.post(
        f"/hosts/{host_id}/deploy",
        json={
            "image": image,
            "ssh_port": 22,
            "ssh_user": "root",
            "ssh_password": "testpassword",
            "install_bootc": False,  # real bootc is already present in the VM
            "reboot": True,
        },
        expect=202,
    )
    # Wait for the real reboot cycle to complete
    return await wait_for_host_status(
        client, host_id, "up", timeout=DEPLOY_TIMEOUT_SECONDS
    )


async def _reinit(client, host_id):
    """Re-init the host to capture the restarted node's version; return the host."""
    await init_host(client, host_id)
    return await get_host(client, host_id)


def _on_node(*command):
    """What a command on the node VM prints, whatever its exit status."""
    container = compose_container(BOOTC_NODE_HOST)
    return docker("exec", container, "node-ssh", *command, check=False).stdout


async def test_a_node_does_not_upgrade_itself(bootc_host_id):
    """The bootc base image upgrades and reboots on a timer, which would take
    a host's VMs down."""
    timer = _on_node("systemctl", "is-enabled", "bootc-fetch-apply-updates.timer")
    assert timer.strip() == "masked"


async def test_the_appliance_has_no_root_password(bootc_host_id):
    """The node VM's test layer sets one, so this asks the image under it."""
    status = docker(
        "run", "--rm", "--entrypoint", "passwd", APPLIANCE_IMAGE, "-S", "root"
    ).stdout
    assert status.split()[:2] == ["root", "L"], status


async def test_the_appliance_has_the_files_production_boots_vms_with(bootc_host_id):
    """The stack's own boot defaults come from its environment, so nothing else
    here uses those of configuration/production.yaml."""
    settings = {}
    for name in ("base.yaml", "production.yaml"):
        text = (E2E_DIR.parent / "configuration" / name).read_text()
        settings.update(
            re.findall(r'^  (kernel|initramfs|firmware): "(.*)"$', text, re.M)
        )
    paths = {path for path in settings.values() if path}
    assert settings["kernel"] in paths and settings["firmware"] in paths
    assert set(_on_node("ls", *paths).split()) == paths


async def test_vms_run_again_after_their_host_reboots(client, bootc_host_id):
    """A VM that ran when its host rebooted runs again once the host is back,
    and its guest shut down before the host did rather than being cut off. One
    that its user stopped stays off."""
    name = f"e2e-reboot-{uuid.uuid4().hex[:6]}"
    vm_ids = []
    try:
        for vm_name in (name, f"{name}-stopped"):
            vm_id = await create_vm(
                client,
                vm_name,
                placement_policy={"required_host_labels": BOOTC_NODE_LABEL},
            )
            vm_ids.append(vm_id)
            await start_vm(client, vm_id, timeout=VM_START_TIMEOUT_SECONDS)
        running_id, stopped_id = vm_ids
        await client.post(f"/vms/{stopped_id}/stop")

        async with streamed_transitions(client, name) as changes:
            _on_node("systemctl", "reboot")
            await wait_for_restart(
                changes, DEPLOY_TIMEOUT_SECONDS + VM_START_TIMEOUT_SECONDS
            )
        assert await vm_status(client, stopped_id) == "shutdown"
        before_reboot = _on_node("journalctl", "-b", "-1", "-u", "qarax-node")
        assert f"VM {running_id} guest powered off" in before_reboot, before_reboot[
            -4000:
        ]
    finally:
        for vm_id in vm_ids:
            await client.delete(f"/vms/{vm_id}")


async def test_deploy_sets_last_deployed_image_and_node_version(client, bootc_host_id):
    """
    Full deploy flow with v1 image using real bootc switch + systemctl reboot:
      - POST /hosts/{id}/deploy → 202 Accepted
      - bootc switch stages registry:5000/qarax-node-test:0.1.0 on the VM
      - systemctl reboot reboots the VM; Cloud Hypervisor resets the guest
      - VM boots the new ostree deployment; qarax-node starts with QARAX_NODE_VERSION=0.1.0
      - Host: installing → down → up, once its networks are attached again
      - last_deployed_image is recorded
      - After re-init, node_version == "0.1.0"
    """
    host = await _deploy(client, bootc_host_id, NODE_IMAGE_V1)
    assert host["last_deployed_image"] == NODE_IMAGE_V1, (
        f"Expected last_deployed_image={NODE_IMAGE_V1!r}, got {host['last_deployed_image']!r}"
    )

    host = await _reinit(client, bootc_host_id)
    assert host["node_version"] == "0.1.0", (
        f"Expected node_version=0.1.0 after v1 deploy, got {host['node_version']!r}"
    )
    assert not host["update_available"], (
        "update_available should be False when node matches control plane version"
    )


async def test_upgrade_uses_stored_credentials_and_updates_version(
    client, bootc_host_id
):
    """
    Full upgrade flow with real bootc switch + systemctl reboot:
      - Deploy v2 image to set last_deployed_image
      - Re-init: node_version = "0.2.0-test", update_available = True
      - POST /hosts/{id}/upgrade — no credentials in body (uses stored password)
      - Host: installing → down → up (real VM reboot occurs)
      - Re-init: node_version still "0.2.0-test" (same image re-deployed)
    """
    await _deploy(client, bootc_host_id, NODE_IMAGE_V2)

    host = await _reinit(client, bootc_host_id)
    assert host["node_version"] == EXPECTED_V2_VERSION, (
        f"Expected node_version={EXPECTED_V2_VERSION!r} after v2 deploy, "
        f"got {host['node_version']!r}"
    )
    assert host["update_available"], (
        "update_available should be True: node is 0.2.0-test, CP is 0.1.0"
    )
    assert host["last_deployed_image"] == NODE_IMAGE_V2

    # Upgrade — no explicit credentials; uses password stored in DB
    await client.post(f"/hosts/{bootc_host_id}/upgrade", expect=202)

    # Wait for the real reboot cycle to complete
    host = await wait_for_host_status(
        client, bootc_host_id, "up", timeout=DEPLOY_TIMEOUT_SECONDS
    )
    # last_deployed_image unchanged (same image re-deployed)
    assert host["last_deployed_image"] == NODE_IMAGE_V2

    host = await _reinit(client, bootc_host_id)
    assert host["node_version"] == EXPECTED_V2_VERSION, (
        f"node_version should still be {EXPECTED_V2_VERSION!r} after upgrade, "
        f"got {host['node_version']!r}"
    )
