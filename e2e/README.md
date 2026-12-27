# Qarax E2E Tests

End-to-end tests for the Qarax VM management platform, run with pytest against
a Docker Compose stack.

They own what the Rust suites cannot prove: real Cloud Hypervisor and
Firecracker VMs under KVM, guest networking, storage on real nodes, and the
control plane to node gRPC path. REST status codes, validation errors and
persistence round trips belong in `qarax/tests/api/*.rs`, which run on every PR.

## Stack

`run_e2e_tests.sh` starts these compose services and registers both nodes as
UP hosts (`setup_host.sh`) before pytest runs. `nfs-server`, `qarax-node-2`,
`bootc-vm`, `iscsi-target` and `nvme-target` sit behind compose profiles, so
`make run-local` (same compose project) leaves them out; the runner names them, which enables
them:

- **qarax**: control plane on `:8000`, with API token auth enabled, and its
  ingress for `*.vms.localhost` on `:8001`
- **qarax-node** and **qarax-node-2**: data plane nodes with `/dev/kvm`,
  Cloud Hypervisor and Firecracker (versions from `../versions/`)
- **postgres**: database (internal to the compose network)
- **nfs-server**: shared NFS export for shared-storage tests
- **registry**: local OCI registry for the OCI image tests
- **bootc-vm** (with `ENABLE_BOOTC_UPGRADE_E2E=1`): the appliance image as a
  Cloud Hypervisor microVM node for `test_node_upgrade.py` and
  `test_block_storage.py`, built by `build-bootc-node.sh` (see
  `docs/DEVELOPMENT.md`)
- **iscsi-target** (with `bootc-vm`): a LIO iSCSI target for BLOCK storage
  pools. Only `bootc-vm` can log in to it: the kernel's iSCSI initiator works
  only in the host network namespace, not in the node containers'
- **nvme-target** (with `bootc-vm`): an NVMe/TCP target for BLOCK storage pools,
  from the host kernel's `nvmet`. The node containers have no udev to name its
  namespaces, so only `bootc-vm` uses it

VMs boot the Cloud Hypervisor test kernel with a BusyBox initramfs that runs
`qarax-init` and dropbear, built in `Dockerfile.qarax-node`.

## Prerequisites

- Docker with Compose v2
- `/dev/kvm` readable and writable by your user
- [uv](https://docs.astral.sh/uv/)
- Rust toolchain (the runner builds the release musl binaries on every run;
  cargo is a no-op when they're current)

## Running

```bash
cd e2e
./run_e2e_tests.sh                       # whole suite
./run_e2e_tests.sh test_vm_lifecycle.py  # one file
./run_e2e_tests.sh -k live_migration     # by expression
```

If a stack is already running on `:8000` (e.g. from `make run-local`), the
runner reuses the compose project and leaves the stack up afterwards, as with
`KEEP=1`.

| Variable | Description |
|----------|-------------|
| `REBUILD` | Rebuild the Docker images without cache |
| `KEEP` | Keep services running after the tests |
| `SKIP_BUILD` | Use the existing release binaries (CI downloads them) |
| `ENABLE_OTEL` | Build with `otel` and run the telemetry test against a local OTLP receiver |
| `ENABLE_BOOTC_UPGRADE_E2E` | Build a bootc VM and run `test_node_upgrade.py` and `test_block_storage.py` (naming either file also does) |
| `E2E_SHARD` | Run one CI shard: `bootc` for the tests on the bootc VM (and build it), `k/n` for the k-th of n groups of the other tests |

Every test has a 600 s pytest-timeout (`pyproject.toml`), and skip reasons are
printed in the summary (`-rs`).

CI runs the suite as six shards on separate runners, each with a stack of
its own (`.github/workflows/e2e.yml`): `E2E_SHARD=bootc` runs the tests on the
bootc VM, the only shard that builds it, and `E2E_SHARD=1/5` to `5/5` split
the other tests between them, balanced by `SHARD_SECONDS` in `conftest.py`.
A module stays whole, so its fixtures and test order are those of a full run,
except for the long tests named there, which run apart from it: name a test
there only if it shares no module fixture or state with its module's other
tests. A module missing there weighs the average. To rerun one CI shard
locally: `E2E_SHARD=2/5 ./run_e2e_tests.sh`.

## Test Overview

| File | Covers |
|------|--------|
| `test_auth.py` | The deployed API rejects requests without a token |
| `test_backups.py` | VM and database backups: create, restore, delete removes stored data |
| `test_block_storage.py` | A BLOCK pool, over iSCSI and over NVMe/TCP, attaches to the bootc microVM node, a VM there boots with one of its disks, and detaching the pool takes the disk from the node (`ENABLE_BOOTC_UPGRADE_E2E=1`; CI's `bootc` shard) |
| `test_console.py` | A VM's console connection, with the token as a WebSocket subprotocol as a browser sends it, reaches its serial console, or its virtio console when the guest's console is hvc0 |
| `test_cloud_init.py` | Cloud-init seed image written on start and removed on delete (Cloud Hypervisor) |
| `test_disk_resize.py` | Disk resize on a Shutdown VM grows the backing file on the node |
| `test_firecracker.py` | Firecracker lifecycle, force stop, cloud-init, snapshot/restore, unsupported disk hotplug, host versions |
| `test_gpu_scheduling.py` | A VM requesting a GPU is rejected when no host has one |
| `test_ha_failover.py` | HA VMs restart on the surviving host once a dead node is confirmed fenced, not before; non-HA VMs stay |
| `test_guest_networking.py` | DHCP, DNS, security groups between guests, and isolation between VPCs |
| `test_hotplug.py` | Disk and NIC hotplug on running and Shutdown VMs |
| `test_lifecycle_hooks.py` | Webhooks fire for a VM's status transitions; tag-scoped hooks sign each one, deletion included |
| `test_live_migration.py` | Live migration with a shared NFS disk, host evacuation, placement policies |
| `test_network.py` | Isolated networks, guest connectivity, cross-host VPC routing and security groups |
| `test_node_upgrade.py` | bootc deploy and upgrade of the appliance as a Cloud Hypervisor microVM node, which never upgrades itself, has no root password and has the files production boots VMs with (`ENABLE_BOOTC_UPGRADE_E2E=1`; CI's `bootc` shard) |
| `test_numa.py` | NUMA topology discovery and NUMA-pinned VM boot |
| `test_resize.py` | vCPU and memory hotplug on a running VM |
| `test_vm_run.py` | VMs run from a template: exec, files, forks, warm pools and idle reaping |
| `test_snapshots.py` | Snapshot a running VM and restore it |
| `test_storage_safety.py` | Pool capacity accounting and node file cleanup for local and NFS pools |
| `test_storage_types.py` | OCI images from EROFS: boot, sharing between hosts, lazy loading, upper layers, preflight, commit |
| `test_telemetry.py` | OTLP trace propagation and metrics (needs `ENABLE_OTEL=1`) |
| `test_transfers.py` | Local copy transfer into a storage pool |
| `test_vm_lifecycle.py` | VM lifecycle, start/stop cycles, force stop, guest exec, monitor tick, the `/v1/events` stream of status changes |

## Writing Tests

- Call the API through the `client` fixture (`helpers.Api`): `get`, `post`,
  `put`, `patch` and `delete` assert the status given as `expect` (200, or 204
  for a delete) and return the decoded body. `client.http` is the plain httpx
  client, for a status a test waits through, headers and streams.
- Wait for states with `helpers.wait_for_status` / `wait_for_host_status`,
  never a fixed sleep. Never `pytest.skip` on a product failure.
- A module-scoped fixture opens its own `Api()` (`async with Api() as client:`)
  on a module-scoped event loop (`loop_scope="module"`).
- Run `docker compose` commands from `e2e/`.
- Lint and check formatting with `make check-e2e-lint`.

## Debugging

```bash
KEEP=1 ./run_e2e_tests.sh
docker compose logs qarax-node
docker compose exec qarax-node sh
curl -H "Authorization: Bearer e2e-test-token" http://localhost:8000/v1/vms
docker compose --profile '*' down -v
```
