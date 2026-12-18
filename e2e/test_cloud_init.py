"""
E2E tests for cloud-init NoCloud seed disk support.

A VM created with cloud-init data boots with a NoCloud seed image that the
node writes next to the VM's runtime files, and the seed image is removed
when the VM is deleted.
"""

from helpers import (
    NODE_CONTAINER_PREFIX,
    NODE_RUNTIME_DIR,
    create_vm,
    path_exists_in_any,
    start_vm,
)

MINIMAL_USER_DATA = """\
#cloud-config
# Minimal cloud-init user-data for e2e testing.
# The test kernel/initramfs may not have cloud-init installed;
# the important thing is that the VM boots with the cidata disk present.
runcmd:
  - echo "cloud-init e2e test" > /tmp/cloud-init-ran
"""

MINIMAL_META_DATA = """\
instance-id: e2e-cloud-init-test
local-hostname: e2e-cloud-init-vm
"""


async def test_cloud_init_vm_boots(client):
    """VM with cloud-init data boots with a seed image that is removed with the VM."""
    vm_id = await create_vm(
        client,
        "e2e-cloud-init-boot",
        cloud_init_user_data=MINIMAL_USER_DATA,
        cloud_init_meta_data=MINIMAL_META_DATA,
    )
    # qarax-node/src/cloud_hypervisor/manager/helpers.rs: cloud_init_seed_path
    seed_path = f"{NODE_RUNTIME_DIR}/{vm_id}-cidata.img"

    try:
        await start_vm(client, vm_id)
        assert path_exists_in_any(NODE_CONTAINER_PREFIX, seed_path), (
            f"cloud-init seed image {seed_path} not found on any node"
        )

        await client.post(f"/vms/{vm_id}/stop")
        vm = await client.get(f"/vms/{vm_id}")
        assert vm["status"] == "shutdown"
    finally:
        await client.delete(f"/vms/{vm_id}")

    assert not path_exists_in_any(NODE_CONTAINER_PREFIX, seed_path), (
        f"cloud-init seed image {seed_path} should be removed with the VM"
    )
