"""
E2E tests for GPU-aware scheduling.

The e2e hosts have no VFIO-bound GPUs, so a VM that requests one must be
rejected by the scheduler instead of landing on a host without GPUs.
"""

from helpers import MIB

# pick_host in qarax/src/handlers/vm/handler.rs: the GPU filter in the
# placement query leaves no eligible host.
NO_ELIGIBLE_HOST_MESSAGE = (
    "no hosts in UP state with sufficient resources available for scheduling"
)


async def test_vm_create_with_gpu_no_available_gpus(client):
    """Creating a VM that requests a GPU fails with 422 when no host has a free GPU."""
    response = await client.http.post(
        "/vms",
        json={
            "name": "test-vm-gpu-fail",
            "hypervisor": "cloud_hv",
            "boot_vcpus": 1,
            "max_vcpus": 1,
            "memory_size": 256 * MIB,
            "accelerator_config": {"gpu_count": 1, "gpu_vendor": "nvidia"},
        },
    )
    if response.status_code == 201:
        # Placed after all: fail below, without leaving the VM behind.
        await client.delete(f"/vms/{response.json()}")
    assert response.status_code == 422, (
        f"Expected 422 when no GPUs are available, got {response.status_code}: {response.text}"
    )
    assert NO_ELIGIBLE_HOST_MESSAGE in response.text, response.text
