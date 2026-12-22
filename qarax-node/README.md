# qarax-node

Data plane gRPC service for the qarax VM management platform. Runs on hypervisor hosts and manages VM lifecycle via Cloud Hypervisor.

## What it does

- Manages Cloud Hypervisor processes (create, start, stop, pause, resume, delete, snapshot, migrate)
- Boots OCI images from EROFS, built here or got from the cluster's image registry, which a host with
  `ublk_drv` serves over a ublk device while it downloads (see [docs/OCI_IMAGES.md](../docs/OCI_IMAGES.md))
- Creates and manages Linux bridges, TAP devices, in-process DHCP, and NAT rules
- Serves file transfers (HTTP download and local copy) into storage pools
- Reports host info (CPU, memory, disk, GPUs, NUMA topology) to the control plane
- Recovers running VMs on restart by reconnecting to surviving Cloud Hypervisor sockets

## Building

```bash
cargo build -p qarax-node --release --target x86_64-unknown-linux-musl
```

## Configuration

All flags can also be set as env vars.

| Flag | Default | Description |
|------|---------|-------------|
| `-p, --port` | `50051` | gRPC listen port |
| `--runtime-dir` | `/var/lib/qarax/vms` | VM sockets, logs, persisted config |
| `--cloud-hypervisor-binary` | `/usr/local/bin/cloud-hypervisor` | Path to CH binary |
| `--qarax-init-binary` | `/usr/local/bin/qarax-init` | PID 1 init for OCI VMs (disabled if absent) |
| `--insecure-registry` | unset | A registry (`host[:port]`) to pull images from over plain HTTP; repeatable. Registries on localhost and 127.0.0.1 always are |
| `--graceful-stop-timeout-secs` | `30` | How long a stop waits for a Cloud Hypervisor guest to power off after pressing its ACPI power button, before forcing it off |
| `--tls-dir` | `/etc/qarax-node/tls` | Directory with this node's gRPC certificate (`server-cert.pem`, `server-key.pem`), valid for the address the node is registered under, and `ca-cert.pem`, the CA that issued the control plane's client certificate. The gRPC API only serves clients with a certificate from that CA, and qarax-node won't start without these files. `scripts/gen-node-tls.sh` makes them (see the top-level README) |
| `--migration-tls-dir` | unset | Directory with the migration CA (`ca-cert.pem`), this node's server certificate (`server-cert.pem`, `server-key.pem`), valid for the address the node is registered under, and a client certificate (`client-cert.pem`, `client-key.pem`). Live migrations in and out use TLS when set. Every node needs it, or none: the control plane refuses migrations between a node with it and one without |

Env vars: `RUST_LOG` (tracing filter), `INSECURE_REGISTRIES` (`--insecure-registry`, comma-separated).

## Runtime dependencies

| Dependency | Required | Purpose |
|---|---|---|
| `cloud-hypervisor` | Yes | VMM binary (one process per VM) |
| `/dev/kvm` | Yes | Hardware virtualization |
| `qarax-init` | No | PID 1 init for OCI VMs |
| `mkfs.erofs`, `dump.erofs`, `fsck.erofs` (erofs-utils 1.9.4 or later) | For OCI images | Flatten an image into EROFS, preflight and commit it |
| `iptables`, `nft`, `ip` | For networking | NAT, VPC isolation and VM firewall rules; TAP and VXLAN devices |

Kernel modules: `kvm`, `kvm_intel` (or `kvm_amd`), `vhost_net`, `tap`, `tun`. For lazy OCI images: `ublk_drv`. For NVMe/TCP storage pools: `nvme_tcp`.

## Storage backends

Three pool types, each implementing attach/detach:

- **local** -- Creates a directory at the configured path or `/var/lib/qarax/pools/{pool_id}`. Files are served directly.
- **nfs** -- Mounts an NFS share at `/var/lib/qarax/pools/{pool_id}`.
- **block** -- Connects to a target, whose disks VMs open as block devices. The pool's config has its `transport`:
  - `iscsi`: `iscsiadm` logs in to the target. VMs open its LUNs by the `/dev/disk/by-path` links udev makes.
  - `nvme_tcp`: the kernel connects to the subsystem, without `nvme-cli`. VMs open its namespaces by `/dev/disk/by-nqn` links, which take the udev rule [`nvme-namespaces.rules`](../deployments/nvme-namespaces.rules): the appliance image has it, install it on any other host. When the target goes away, the guests' I/O waits until it is back. For a target that lists the hosts it lets in, the node logs its host NQN when it attaches the pool: it is made from `/etc/machine-id`, and stays the same.

## Networking

- Creates Linux bridges via rtnetlink (isolated or bridged to a physical NIC)
- TAP devices are created per VM NIC and attached to the bridge, also for NICs
  hotplugged into a running VM. A NIC without a configured MAC gets one derived
  from the VM and device IDs.
- Runs an in-process DHCP server per bridge that answers only this node's VM
  NICs, each with its IPAM address and the network's mask; other clients (on a
  LAN the bridge is attached to) get no reply
- Runs a DNS forwarder on each isolated bridge's gateway address, relaying to
  the resolvers in the host's `/etc/resolv.conf`
- Sets up NAT via iptables MASQUERADE + FORWARD rules
- Filters every VM NIC at its bridge port, in the nftables table `bridge
  qarax`: the NIC may only send from its MAC and address, and the VM's
  security groups apply to all of its traffic, including traffic from VMs on
  the same bridge. Traffic to and from the host itself (DHCP, DNS, the node's
  own connections) isn't filtered by security groups.
- Sizes VPC overlay (VXLAN) devices from the underlay MTU, and accepts VXLAN
  traffic only from overlay peers (table `inet qarax_vxlan`)

## Deployment

qarax-node is packaged as a bootc container image (see `deployments/Containerfile.qarax-vmm`). The image includes Cloud Hypervisor, Firecracker, erofs-utils, and all dependencies. Deploy to a host with:

```bash
make appliance-build
make appliance-push
qarax host deploy node-01 --image ghcr.io/yourorg/qarax-vmm-host:latest
```

Or run it directly from the Docker Compose stack via `make run-local`.
