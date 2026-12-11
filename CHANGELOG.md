# Changelog

Notable changes to qarax, by release. Versions follow [Semantic
Versioning](https://semver.org): before 1.0, a minor release (0.x) may change
the REST API, the control plane to node protocol and the database schema in
ways that need action on upgrade, and its notes say what. See "Upgrading" in
[docs/INSTALL.md](docs/INSTALL.md).

## [0.1.0] - Unreleased

The first release.

### What's in it

- VMs on Cloud Hypervisor and Firecracker: create, start, stop, pause, resume,
  resize (CPU, memory, disks), hot-plug disks and NICs, console, processes
  through the guest agent (below), cloud-init. On Cloud Hypervisor, a VM's
  CPU topology, Hyper-V enlightenments, KSM, huge page size, memory prefault
  and transparent huge pages (`cpu_topology`, `kvm_hyperv`,
  `memory_mergeable`, `memory_hugepage_size`, `memory_prefault`,
  `memory_thp`), from the request, its instance type or its template.
- Processes in a guest, through its guest agent (`POST /v1/vms/{id}/exec`,
  `GET /v1/vms/{id}/processes`; a sandbox's guest is its VM's, `vm_id`;
  `qarax vm|sandbox exec`, `ps`, `logs`, `kill`). A call to a sandbox's VM
  counts as the sandbox's activity. An
  exec's reply quotes the command's output, stdout and stderr together, up to
  `max_output_bytes`: past that its start and its end, and where the whole of
  it is in the guest, for commands that search it. A command that outlasts
  `wait_secs` runs on, to wait for, read as it writes (`.../output?follow=true`)
  or signal along with what it started, and what a command leaves running in
  the background doesn't hold up its reply. The guest keeps the output on a
  tmpfs of at most 64 MiB (an eighth of the guest's memory when that's less),
  dropping the oldest first. Commands start in the image's working directory,
  as its entrypoint does.
- Files in a guest, through its guest agent: `GET`, `HEAD` and
  `PUT /v1/vms/{id}/files?path=...` read a file raw, describe what is at a path, and write
  a file of any size or content, making its parent directories; `qarax
  vm|sandbox cp` copies one in or out (`NAME:PATH` on one side, `-` for
  standard input or output). A write replaces the file only once all of it
  has arrived, keeping the replaced file's mode and owner unless given a
  `mode`; a symlink at the path is followed.
- Images: OCI images booted lazily through OverlayBD (on Cloud Hypervisor and
  Firecracker), cloud and disk images, kernel boot sources, instance types and
  VM templates. A VM can instead boot its OCI image from a read-only EROFS
  image its host makes from it, with no OverlayBD pool or local registry
  (`image_boot: erofs`, `qarax vm create --image-boot erofs`): the guest maps
  it through virtio-pmem with DAX under an overlay whose writes stay in guest
  memory. It needs erofs-utils 1.9.4 or later on the node and a guest kernel
  with EROFS, virtio-pmem and DAX, which the node images ship, and only
  hosts whose node has them get such VMs; they can't have a persistent upper
  layer, be committed or be live-migrated yet
  ([docs/OCI_IMAGES.md](docs/OCI_IMAGES.md#booting-from-erofs)). A template
  says it for its VMs, sandboxes and sandbox pools (`qarax vm-template create
  --image-boot erofs`), and a sandbox booted that way forks with nothing of
  its image copied: each fork maps the image its source maps. Whatever an
  image's `/etc/resolv.conf` and `/etc/hosts` hold, its guest resolves names
  through its network's DNS server, and localhost
  ([docs/OCI_IMAGES.md](docs/OCI_IMAGES.md#name-resolution-in-the-guest)).
- Storage pools: local, NFS, OverlayBD and iSCSI block, with capacity
  accounting and durable cleanup of the files qarax provisions. A storage
  object a VM makes for itself, such as the image object of a VM booted from
  an OCI image, is deleted with the VM unless something still uses it.
- Networking: bridged and isolated networks with IPAM, DHCP and DNS,
  VPC-style isolation with VXLAN overlays across hosts, per-NIC security
  groups, and disk and NIC rate limits. A guest booted from a kernel with a
  NIC on such a network is named after its VM.
- Hosts: deployment and upgrades as bootc appliances over SSH, maintenance and
  evacuation, placement policies (labels, affinity, spread), GPU passthrough
  and NUMA placement.
- Live migration (TLS, postcopy), HA failover of VMs from dead hosts.
- Snapshots and backups of VMs, which capture the VM's writable disks with
  its memory and put them back on restore, and backups of the control-plane
  database. A VM backup can be copied to another storage pool, such as one on
  another host, so that it outlives the host it was taken on: the node that has
  it offers its files over NBD with TLS between the nodes, and a node attached
  to the target pool copies them, their holes left as holes
  (`qarax backup copy`, `POST /v1/backups/{id}/copy`).
- Sandboxes: short-lived VMs with idle reaping and prewarmed pools, of
  templates booting a kernel or an OCI image, which can make their sandboxes
  by forking booted VMs of the template, on one host or several, ahead of time
  or on request, each from a snapshot of it that its node keeps, so that a
  seed's sandboxes share one memory image, and forks of a running Firecracker
  or Cloud Hypervisor sandbox, its OCI image disk, data disks, network
  interfaces and cloud-init included, that continue from its state; forking a
  Firecracker sandbox again writes only the memory it changed since, and a
  fork counts against its host's memory for what it holds of its own, not its
  memory size. Forking is a VM's (`POST /v1/vms/{id}/fork`, `qarax vm fork`):
  a fork is a running VM with its source's idle timeout
  (`idle_timeout_secs`), and a running VM past its idle timeout is deleted,
  sandbox or not
  ([docs/SANDBOX_FORKING.md](docs/SANDBOX_FORKING.md)).
- Lifecycle hooks (webhooks), a Server-Sent Events stream of VM changes, an
  audit log of API mutations, OpenTelemetry traces and metrics.
- A CLI (`qarax`) and a generated Python SDK.
- A web UI at `/ui`: the fleet at a glance; VMs, hosts (each with its VMs,
  capacity, placement, NUMA nodes and GPUs, and maintenance and evacuation),
  networks (their hosts and the addresses VMs hold) and storage pools (their
  hosts, objects and transfers), each created, attached to hosts and detached,
  and deleted there, VM templates (creating a VM or a sandbox from one,
  deleting one) and sandboxes (their pools; creating one from
  a template, running commands in it, forking it, keeping it alive and
  deleting it); creating a VM from an OCI image, a kernel or a disk, sized by
  vCPUs and memory or an instance type, on a network with security groups; a
  VM's details and actions (start, stop, pause, resume, force stop, delete),
  its disks and snapshots (taking one, restoring the VM from one, deleting
  one), live charts of its disk and network throughput, and its serial console
  in the browser, all kept current from the event stream. For clients that
  can't set the Authorization header on a WebSocket, as browsers can't, the
  console also takes the API token as the subprotocol
  `qarax.bearer.<the token, hex-encoded>`.

### Changed since pre-release builds of master

These need action if you ran a build from before them:

- The REST API is under `/v1` (`/v1/vms`, ...). Only `/`, `/swagger-ui` and
  `/api-docs/openapi.json` stay at the root.
- Lists that grow with use return `{"items": [...], "next_cursor": ...}` and
  take `limit` (1-1000, default 100) and `cursor`, instead of a bare array.
  The audit log's `limit` now refuses values above 1000.
- qarax-node serves gRPC only over mutual TLS: each node needs its
  certificates in `--tls-dir` and the control plane its client certificate in
  `node_tls_dir` (`scripts/gen-node-tls.sh`, see the README). Neither
  starts without them.
- The database migrations are squashed into one: a database created by an
  earlier build won't start, so recreate it.
- Deleting a VM deletes its snapshots and VM backups, with their data.
  `DELETE /v1/vms/{id}/snapshots/{snapshot_id}` deletes a single snapshot.
- Restoring a database backup keeps the database backups' records as they
  were before the restore.
- A VM snapshot or backup captures the VM's writable disks along with its
  memory, copied while the VM is paused (a reflink where the filesystem has
  them), and a restore puts them back. Earlier builds restored the memory over
  the disks as they were at the restore, which a guest's page cache and
  filesystems don't match. A VM with a writable disk that can't be copied
  whole while it runs (qcow2, an OCI image's, or one on an iSCSI pool) can't
  be snapshotted for now (422). A snapshot taken by an earlier build restores
  the memory only, as before.
- Each node has a client certificate (`client-cert.pem` and `client-key.pem`
  in its TLS directory), which it presents to other nodes, and serves NBD on
  port 10809, which the other nodes must reach, to copy backups between hosts.
  Run `scripts/gen-node-tls.sh` again on your certificate directory with the
  same nodes: it adds their client certificates and leaves the rest alone.
  Then copy each node's two new files to its TLS directory.
- An OverlayBD import names the converted image by the manifest digest the
  image's tag resolves to (`sha256-<hex>_overlaybd`, beside its mirror
  `sha256-<hex>`) and skips the copy and conversion when the local registry
  has that conversion already: creating a VM from an image imported before
  costs a manifest lookup, not a pull and a conversion (about 5 s for
  `python:3.13-slim`). The image object's `image_ref` pins the conversion by
  the digest of its manifest (`...@sha256:<hex>`), which its `digest` holds
  (it was empty), so a VM's disk keeps the layers it was created with.
  Earlier builds converted the mirror in place, so
  importing it again gave an empty disk. An image you pushed to the local
  registry that an earlier build imported holds OverlayBD layers under its
  own tag now: push it again before importing it.
- The control plane's database pool follows `database.max_connections` (50
  in `production.yaml`) and `database_name`. It was 10 connections whatever
  the setting said, on the database named after the user. Postgres's own
  `max_connections` (100 unless changed) has to allow the pool's.
- A BLOCK pool's portal is an IP address, optionally with a port (3260 when
  left out); a hostname is refused. A VM opens a LUN by the device name udev
  gives it, which holds the address and port the node logged in to. A LUN of
  a pool created with a hostname portal can't be used: create the pool again
  with the target's address and register its LUNs again.
- A sandbox pool that forks keeps its seed with `min_ready` 0, and forks a
  sandbox from it on each request, where it used to keep nothing.
- A sandbox pool that forks lists its seeds in `seeds` (each one's VM, host
  and status), in place of `seed_vm_id` and `seed_status`.
- A forking sandbox pool's members, and the sandboxes it forks on request,
  continue from a snapshot of the seed its node took at the seed's first
  fork, not from the seed's state when each was made: what the seed does
  after that reaches none of them. The node keeps the snapshot while the seed
  runs, and forks the seed with a call (`ForkSeed`) that older nodes don't
  answer: upgrade the nodes with the control plane.
- `exec` (`POST /v1/vms/{id}/exec`) takes a
  shell command line in `command` or a program and its arguments in `argv`,
  with `wait_secs` and `kill_after_secs`, in place of an argv in `command` and
  `timeout_secs`, and returns the process, with its stdout and stderr together
  in `output.text`, in place of `stdout` and `stderr`. A guest agent that
  isn't up yet answers 503 (it was 422), and `qarax vm|sandbox exec` exits
  with the command's exit code. The guest agent speaks a new protocol, and
  nodes call it with a new call (`GuestCall`): upgrade the nodes with the
  control plane. A VM or sandbox booted by an earlier build answers 409 until
  it is restarted or recreated, a sandbox whose agent is older doesn't become
  ready, and the upgrade replaces the sandbox pools' members.
