# qarax CLI

Command-line interface for the qarax VM management API.

## Install

The CLI runs on Linux (x86_64) and on Macs with Apple silicon. Every push to
master publishes both builds in the
[latest release](https://github.com/qarax/qarax/releases/tag/latest). On a Mac:

```bash
curl -fLo qarax https://github.com/qarax/qarax/releases/download/latest/qarax-aarch64-apple-darwin
sudo install -d /usr/local/bin
sudo install -m 0755 qarax /usr/local/bin/
```

The binary isn't notarized by Apple, so macOS blocks a copy that a browser
downloaded. `curl` doesn't mark its downloads; for one that is marked, run
`xattr -d com.apple.quarantine qarax`.

From source, on Linux and on a Mac:

```bash
cargo build -p cli --release
# binary: target/x86_64-unknown-linux-musl/release/qarax

cargo build -p cli --release --target aarch64-apple-darwin
# binary: target/aarch64-apple-darwin/release/qarax
```

## Configure

```bash
qarax configure --server http://192.168.1.10:8000
```

The server URL is resolved in this order:

1. `--server` flag or `QARAX_SERVER` env var
2. `~/.config/qarax/config.toml`, on a Mac too (under `$XDG_CONFIG_HOME` if
   it's set)
3. `http://localhost:8000`

Use `-o json` or `-o yaml` to change output format.

## Names or IDs

All commands accept resource names or UUIDs interchangeably:

```bash
qarax vm start my-vm
qarax vm start 3f6c2b1a-0000-0000-0000-000000000001
```

## Commands

| Command | Description |
|---|---|
| `qarax backup` | VM and control-plane database backups |
| `qarax vm` | Virtual machine operations |
| `qarax host` | Hypervisor host operations |
| `qarax storage-pool` | Storage pool operations |
| `qarax storage-object` | Storage object operations |
| `qarax boot-source` | Boot source operations |
| `qarax network` | Network operations |
| `qarax security-group` | Security group operations |
| `qarax instance-type` | Instance type operations |
| `qarax vm-template` | VM template operations |
| `qarax hook` | Lifecycle webhook operations |
| `qarax transfer` | File transfer operations |
| `qarax job` | Async job status |
| `qarax audit-log` | Audit log inspection |

Run `qarax <command> --help` for full usage of any command.

### Running a VM of a template

`qarax vm run` makes a VM of a template with the guest agent, starts it, and returns once it takes commands. With `--idle-timeout`, qarax suspends it once nothing has called its guest (`exec`, `cp`, `keepalive`...) for that many seconds: saved to its host's disk, it holds none of the host's memory or CPUs, and the next call wakes it where it left off. `qarax vm suspend` suspends one at once, and `qarax vm resume` wakes it (see [docs/VM_FORKING.md](../docs/VM_FORKING.md#suspended-vms)):

```bash
qarax vm run --template ubuntu-base --name scratch --idle-timeout 600
qarax vm exec scratch -- uname -a
qarax vm keepalive scratch
qarax vm suspend scratch
qarax vm exec scratch -- uptime
qarax vm delete scratch
```

A template's pool keeps VMs of it booted, so that `vm run` hands one out at once:

```bash
qarax vm-template pool set ubuntu-base --min-ready 1
qarax vm-template pool get ubuntu-base
qarax vm-template pool list
qarax vm-template pool delete ubuntu-base
```

The pool serves a run that takes the template as it is; one that changes it, with `--network` say, boots a VM of its own.

With `--fork`, the pool makes its standbys by forking one booted VM of the template, its seed, and `vm run` forks the seed when no standby is ready. `--min-ready 0 --fork` keeps only the seed, so nothing else idles (see [docs/VM_FORKING.md](../docs/VM_FORKING.md)):

```bash
qarax vm-template pool set ubuntu-base --min-ready 0 --fork
```

With `--secret`, a VM uses an API key, say, that it can't read: its environment has a placeholder, which its host replaces in requests to the hosts given (see [docs/SECRETS.md](../docs/SECRETS.md)):

```bash
qarax vm create --name agent --image-ref docker.io/library/python:3.13 --vcpus 1 --memory 1GiB --network sandbox \
  --secret 'API_KEY=env://API_KEY@api.example.com'
qarax vm list-secrets agent
```

A template that boots an OCI image takes a pool too: its standbys have pulled and booted the image, so a run skips both. With `--fork`, the pool pulls the image once, for its seed.

## Provisioning a VM

### Scheduling

When creating a VM, qarax picks a host in `up` state. Hosts in `maintenance` stay manageable but are excluded from new scheduling. You can now steer placement with host reservation classes and labels plus VM reservation, affinity, anti-affinity, and spread policies. Subsequent operations route to whichever host the VM was scheduled on. Add and initialize a host first to make scheduling work.

For a full explanation of how reservation classes, labels, affinity,
anti-affinity, spread, and maintenance-aware placement interact, see
[`docs/PLACEMENT_POLICIES.md`](../docs/PLACEMENT_POLICIES.md).

### Hosts

```bash
# Add a host using an external password reference
export NODE_01_SSH_PASSWORD='...'
qarax host add --name node-01 --address 192.168.1.10 --user root --credential-ref env://NODE_01_SSH_PASSWORD

# Add a host with placement metadata
qarax host add --name node-02 --address 192.168.1.11 --user root \
  --reservation-class reserved --label zone=west --label rack=r1

# Add a host (SSH key auth, no password needed)
qarax host add --name node-01 --address 192.168.1.10 --user root

# Initialize (connects via gRPC, marks it UP)
qarax host init node-01

# Deploy a bootc image
qarax host deploy node-01 --image ghcr.io/example/qarax-node:latest --ssh-key ~/.ssh/id_ed25519

# Keep a host out of new placement
qarax host maintenance enter node-01
qarax host maintenance exit node-01

# Update placement metadata later
qarax host placement set node-01 --reservation-class reserved --label zone=west

# Live-evacuate running/paused VMs and leave the host in maintenance
qarax host evacuate node-01

# Power the host off when it stops answering, for its HA VMs to start elsewhere (docs/HA.md)
qarax host power set node-01 --redfish-url https://10.0.0.5/redfish/v1/Systems/1 \
  --user qarax --credential-ref file:///etc/qarax/bmc/node-01

# Inspect
qarax host list
qarax host get node-01
qarax host gpus node-01
```

### Storage pools

Storage pools group directories where images live on hypervisor hosts.

Pool types: `local`, `nfs`, and `block`, which is an iSCSI target (`create iscsi`) or an
NVMe/TCP subsystem (`create nvme-tcp`)

```bash
# Local pool (host-specific, must specify --host)
qarax storage-pool create local --name local-images \
  --path /var/lib/qarax/local-images --host node-01

# Shared pools (nfs, block) auto-attach all UP hosts
qarax storage-pool create nfs --name shared-pool \
  --url nfs://10.0.0.5/export/vms
qarax storage-pool create nvme-tcp --name fast-pool \
  --portal 10.0.0.5 --nqn nqn.2024-01.com.example:vms

# A block pool's disks are made on its target, then registered: a LUN by its
# number, a namespace by its ID
qarax storage-pool register-lun --pool fast-pool --name db-disk --lun 1 --size 100GiB
```

### Networks

```bash
# A network, then its bridge on a host (with DHCP and NAT)
qarax network create --name my-network --subnet 192.168.100.0/24 --gateway 192.168.100.1
qarax network attach-host --network my-network --host node-01 --bridge-name qbr0
```

### Storage objects and transfers

Each object points to a file in a pool. Transfers download remote files into a pool.

```bash
# Transfer a kernel
qarax transfer create --pool local-images --name vmlinux \
  --source https://example.com/vmlinux --object-type kernel

# Transfer an initramfs
qarax transfer create --pool local-images --name test-initramfs \
  --source https://example.com/initramfs.gz --object-type initrd

# Or create a storage object directly (file must already exist on the host)
qarax storage-object create --name my-disk --pool local-images --object-type disk --size 10737418240
```

Object types: `disk`, `kernel`, `initrd`, `iso`, `snapshot`, `oci_image`

### Boot sources

A boot source links a kernel, optional initramfs, and kernel command line.

```bash
qarax boot-source create --name linux-6.1 --kernel vmlinux \
  --initrd test-initramfs --params "console=ttyS0 reboot=k panic=1 nomodules"
```

If you omit `--boot-source` when creating a VM, the server falls back to `vm_defaults` from the YAML config.

### Placement policies

Use VM tags plus placement flags to keep replicas apart, bias them toward existing peers, or reserve classes of hosts:

```bash
# Place only on hosts from the "reserved" class
qarax vm create --name api-0 --vcpus 2 --memory 2GiB \
  --reservation-class reserved

# Keep replicas off hosts already carrying the same tag
qarax vm create --name api-1 --tag app=api --vcpus 2 --memory 2GiB \
  --anti-affinity-tag app=api

# Prefer the least-populated host for a replica set, but only inside zone=west
qarax vm create --name api-2 --tag app=api --vcpus 2 --memory 2GiB \
  --require-host-label zone=west \
  --spread-tag app=api
```

### Instance types and VM templates

Instance types provide reusable sizing presets:

```bash
qarax instance-type create --name gpu-small --vcpus 4 --max-vcpus 8 --memory 1073741824
```

VM templates provide reusable VM blueprints:

```bash
# From an OCI image
qarax vm-template create --name ubuntu-base --image-ref docker.io/library/ubuntu:22.04

# From an existing VM
qarax vm-template create --name golden-ubuntu --from-vm my-vm
```

When creating a VM, field precedence is:
1. Fields supplied directly in `qarax vm create`
2. The selected `--instance-type` for sizing
3. The selected `--template` for defaults
4. Server-side `vm_defaults` as fallback

### Creating VMs

```bash
# Minimal
qarax vm create --name my-vm --vcpus 2 --memory 536870912 --boot-source linux-6.1

# With a network
qarax vm create --name my-vm --vcpus 2 --memory 536870912 \
  --boot-source linux-6.1 --network my-network

# With a static IP
qarax vm create --name my-vm --vcpus 2 --memory 536870912 \
  --boot-source linux-6.1 --network my-network --ip 192.168.100.10

# With a storage-backed root disk
qarax vm create --name my-vm --vcpus 2 --memory 536870912 \
  --boot-source linux-6.1 --root-disk my-disk-object

# Disk-backed cloud image (UEFI/firmware boot)
qarax vm create --name jammy-vm --vcpus 2 --memory 1073741824 \
  --boot-mode firmware --root-disk ubuntu-22.04-cloud \
  --network lan-vms --cloud-init-user-data ./user-data.yaml

# OCI image (async, polls until ready)
qarax vm create --name my-oci-vm --vcpus 2 --memory 536870912 \
  --image-ref public.ecr.aws/docker/library/ubuntu:22.04

# With cloud-init
qarax vm create --name my-vm --vcpus 2 --memory 536870912 \
  --boot-source linux-6.1 --network my-network --cloud-init-user-data ./user-data.yaml

# With guest exec enabled
qarax vm create --name my-vm --vcpus 2 --memory 536870912 \
  --boot-source linux-6.1 --guest-agent

# Using a template + instance type
qarax vm create --name my-ai-vm --template ubuntu-base --instance-type gpu-small

# With tags
qarax vm create --name my-vm --vcpus 2 --memory 536870912 \
  --boot-source linux-6.1 --tag dev --tag ci
```

`--memory` takes a size with a unit (`512MiB`, `2GiB`) or a number of bytes.

### VM lifecycle

```bash
qarax vm start my-vm
qarax vm stop my-vm
qarax vm force-stop my-vm
qarax vm pause my-vm
qarax vm resume my-vm
qarax vm delete my-vm

# Console
qarax vm console my-vm      # print stored serial log
qarax vm attach my-vm       # interactive WebSocket console (Ctrl-C to exit)

# Guest exec (requires --guest-agent at create time and a compatible guest init/agent)
qarax vm exec my-vm -- /bin/sh -c 'printf vm-exec && uname -s'
qarax vm exec my-vm --user root -- id    # as root, not the image's user
qarax vm journal my-vm      # what was done in its guest: commands, file writes, signals, restores
```

### Audit logs

```bash
qarax audit-log list --resource-type vm --action create
qarax audit-log get 3f6c2b1a-0000-0000-0000-000000000001
```

### Disk and NIC hotplug

```bash
qarax vm attach-disk my-vm --object my-disk-object
qarax vm remove-disk my-vm --device-id disk0
qarax vm add-nic my-vm --network my-network
qarax vm remove-nic my-vm --device-id net1
```

`attach-disk` and `add-nic` take `--bandwidth-limit` (bytes per second, e.g. `50MiB`) and `--ops-limit` (disk requests or NIC packets per second). A NIC's limits apply to each direction separately. For bursts or other refill periods, set `rate_limiter` token buckets through the API.

`vm create --disk-bandwidth-limit 200MiB --disk-ops-limit 5000` (Cloud Hypervisor only) sets one limit that all of the VM's disks share, rather than one each. Disks attached with a limit of their own keep theirs.

### Live resize

```bash
qarax vm resize my-vm --vcpus 4
qarax vm resize my-vm --ram 1073741824
```

### Snapshots

```bash
qarax vm snapshot create my-vm --name snap-1
qarax vm snapshot list my-vm
qarax vm snapshot restore my-vm --snapshot snap-1
qarax vm fork my-vm --snapshot snap-1    # new VMs from it; my-vm stays as it is
qarax vm snapshot delete my-vm --snapshot snap-1
qarax vm checkpoint my-vm --name step-1  # a snapshot my-vm goes on from: the next stores only what changed
```

Every snapshot but a checkpoint is also recorded as a VM backup (`qarax backup list --type vm`):
deleting either removes both, with the snapshot's data on the node. Deleting a
VM deletes its snapshots and VM backups too, since they can't be restored
without it.

The legacy `vm snapshot` surface remains available, but new top-level backups are
available under `qarax backup`.

### Backups

```bash
# VM backups
qarax backup create vm --vm my-vm --name nightly-vm-backup --pool local-pool
qarax backup list --type vm
qarax backup restore nightly-vm-backup

# Control-plane database backups
qarax backup create database --name nightly-db-backup --pool local-pool
qarax backup list --type database
qarax backup restore nightly-db-backup
```

Database backups currently require a **local** storage pool whose configured
path is writable from the qarax control-plane process.

Restoring a database backup rewinds everything in the control-plane database
except the database backups themselves: their dumps are files outside it, so
the list of database backups stays as it was before the restore.

### Live migration

```bash
qarax vm migrate my-vm --host node-02
qarax vm migrate my-vm --host node-02 --connections 4 --max-downtime-ms 500 --timeout-secs 600
qarax vm migrate my-vm --host node-02 --memory-mode postcopy
```

Requires shared storage (NFS) between both hosts. The migration uses TLS when both hosts' nodes run with `--migration-tls-dir`. A migration between a node with it and one without is refused.

By default a migration copies memory while the guest runs, then pauses it for up to `--max-downtime-ms` to switch over, and cancels at `--timeout-secs` (`--on-timeout finish` switches over anyway). `--memory-mode postcopy` switches over first and moves memory afterwards. That always finishes, even for a guest that writes memory faster than it can be copied, but the VM is lost if the source host or the network fails before all of its memory has moved.

## Lifecycle hooks

```bash
# Global hook
qarax hook create --name notify-all \
  --url https://hooks.example.com/qarax --secret my-hmac-secret

# VM-scoped hook
qarax hook create --name notify-my-vm \
  --url https://hooks.example.com/qarax \
  --scope vm --scope-value <vm-uuid> --events vm.started,vm.stopped

# Tag-scoped hook
qarax hook create --name notify-prod \
  --url https://hooks.example.com/qarax --scope tag --scope-value prod

# Inspect executions
qarax hook executions notify-all
```

## Jobs

Long-running operations (like OCI image pulls) run as async jobs.
`vm create` and `vm start` poll automatically, but you can check manually:

```bash
qarax job get <job-uuid>
```

## End-to-end example

```bash
qarax configure --server http://localhost:8000

# 1. Add and initialize a host
qarax host add --name node-01 --address 192.168.1.10 --user root --credential-ref file:///run/secrets/node-01-password
qarax host init node-01

# 2. Create a local storage pool on the host
qarax storage-pool create local --name local-pool \
  --path /var/lib/qarax/local-pool --host node-01

# 3. Transfer a kernel and initrd
qarax transfer create --pool local-pool --name vmlinux \
  --source https://cloud-hypervisor.azureedge.net/vmlinux --object-type kernel
qarax transfer create --pool local-pool --name test-initramfs \
  --source https://example.com/test-initramfs.gz --object-type initrd

# 4. Create a boot source
qarax boot-source create --name my-bs --kernel vmlinux \
  --initrd test-initramfs --params "console=ttyS0 reboot=k panic=1 pci=off"

# 5. Create and start a VM
qarax vm create --name my-vm --vcpus 2 --memory 1073741824 --boot-source my-bs
qarax vm start my-vm

# 6. Attach console
qarax vm attach my-vm
```
