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
  `memory_thp`), from the request, its instance type or its template. A VM
  whose hypervisor process exits, as one does when KVM can't enter its guest,
  is reported `shutdown` within the monitor's next check, and starts again
  on a new one. A node raises its soft limit on open files to its hard limit
  as it starts: it holds a few for each VM, and the 1024 Docker and systemd
  give it stopped it at ~500 VMs.
- Processes in a guest, through its guest agent (`POST /v1/vms/{id}/exec`,
  `GET /v1/vms/{id}/processes`; `qarax vm exec`, `ps`, `logs`, `kill`). A
  call to a VM's guest counts as the VM's activity, for its idle timeout. An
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
  vm cp` copies one in or out (`NAME:PATH` on one side, `-` for
  standard input or output). A write replaces the file only once all of it
  has arrived, keeping the replaced file's mode and owner unless given a
  `mode`; a symlink at the path is followed.
- HTTP to the servers in VMs' guests: with `ingress.domain` set, the control
  plane passes requests to `http://<port>-<VM>.<domain>:8001/` on to that port
  on the guest's loopback, WebSockets and event streams included, through the
  guest agent, so the VM needs no NIC. A request to a suspended VM is held while
  the VM wakes, so an agent that serves HTTP or MCP can sleep until it is called.
  With API tokens on it needs one, unless the VM has the port open
  (`qarax vm open-port`, `PUT /v1/vms/{id}/open-ports/{port}`), as webhooks and
  browsers need ([docs/INGRESS.md](docs/INGRESS.md)).
- A journal of what was done in each VM's guest through the API
  (`GET /v1/vms/{id}/journal`, `qarax vm journal`): each command run, file
  written, signal sent and snapshot restored is a numbered step with what came
  of it, without the values of environment variables, standard input or file
  contents. A fork's journal starts with its source's, and a snapshot says which
  step it was taken after ([docs/GUEST_JOURNAL.md](docs/GUEST_JOURNAL.md)).
- Images: OCI images (on Cloud Hypervisor and Firecracker), cloud and disk
  images, kernel boot sources, instance types and VM templates. A VM boots
  its OCI image from a read-only EROFS image its host makes from it: the
  guest maps it through virtio-pmem with DAX (or virtio-blk) under an overlay
  whose writes stay in guest memory, or go to an ephemeral or persistent
  upper disk. It needs erofs-utils 1.9.4 or later on the node and a guest
  kernel with EROFS, virtio-pmem and DAX, which the node images ship, and
  only hosts whose node has them get such VMs
  ([docs/OCI_IMAGES.md](docs/OCI_IMAGES.md)). A template's image goes for its
  VMs and its pool, and a VM booted from an image forks with nothing of its
  image copied: each fork maps the image its source maps. Whatever an image's
  `/etc/resolv.conf` and `/etc/hosts` hold, its guest resolves names through
  its network's DNS server, and localhost
  ([docs/OCI_IMAGES.md](docs/OCI_IMAGES.md#name-resolution-in-the-guest)).
- Storage pools: local, NFS (NFSv4) and block (an iSCSI target or an NVMe/TCP
  subsystem), with capacity accounting and durable cleanup of the files qarax provisions. A storage object a VM makes
  for itself, such as the persistent upper disk of a VM booted from an OCI
  image, is deleted with the VM unless something still uses it.
- Networking: bridged and isolated networks with IPAM, DHCP and DNS,
  VPC-style isolation with VXLAN overlays across hosts, per-NIC security
  groups, and disk and NIC rate limits. A security group can limit the TCP
  connections a VM makes to hosts by name, `*.example.com` say, which its
  host's proxy checks, and its DNS lookups to those names
  ([docs/NETWORK_ISOLATION.md](docs/NETWORK_ISOLATION.md#egress-by-hostname)).
  A VM that boots an OCI image can use secrets it never sees, an API key say:
  it has a placeholder, which its host replaces in the headers of its HTTPS
  requests to the hosts the secret is for
  ([docs/SECRETS.md](docs/SECRETS.md)).
  A guest booted from a kernel with a NIC on such a network is named after its
  VM.
- Hosts: deployment and upgrades as bootc appliances over SSH, maintenance and
  evacuation, placement policies (labels, affinity, spread), GPU passthrough
  and NUMA placement. A host changes version, and reboots for it, only when it
  is deployed to: the appliance turns off bootc's own update timer. It sets no
  root password. A host that stopped answering, or whose node restarted, gets
  its storage pools and networks attached again once the node answers, and only
  then is `up`; one that can't have them is `down`. Only qarax sets `down`: to
  keep VMs off a host, put it into maintenance. The VMs that ran on a host that
  rebooted are `interrupted`, and start again once it is `up`. A host that
  shuts down powers their guests off first.
- Live migration (TLS, postcopy). HA failover of VMs from dead hosts. A down
  host may be cut off from the control plane alone, still running its VMs, so
  an HA VM starts on another host only once it can't run twice: once its host
  is fenced, when its host's other VMs can be stopped without the host too;
  or, for a VM on Cloud Hypervisor with a writable disk on an NFS pool, once
  its host has been down for `ha.failover_grace_seconds`. The NFS server
  holds such a VM's disk lock for its host only while the host renews its NFS
  lease: until the lock is free the VM is left alone, and a node kills the VMs
  with a disk on a pool whose lease ran out. What a VM that moved on, or was
  deleted meanwhile, left on its host goes once the host answers. An HA VM that
  doesn't start where it was failed over to goes back to its host as it was,
  and is tried again after `ha.retry_cooldown_seconds`. A host is fenced once
  an operator confirms that it is off or cut off from its shared storage
  (`qarax host confirm-fenced`), or by qarax itself: told how
  (`qarax host power set`, `PUT /v1/hosts/{id}/power`), it powers a host that
  has been down for the grace period off through the Redfish API of its
  management controller ([docs/HA.md](docs/HA.md)).
- Snapshots and backups of VMs, which capture the VM's writable disks with
  its memory and put them back on restore, and backups of the control-plane
  database. A VM backup can be copied to another storage pool, such as one on
  another host, so that it outlives the host it was taken on: the node that has
  it offers its files over NBD with TLS between the nodes, and a node attached
  to the target pool copies them, their holes left as holes
  (`qarax backup copy`, `POST /v1/backups/{id}/copy`).
- Short-lived VMs for running commands in, as an agent does: running a VM of
  a template (`POST /v1/vm-templates/{id}/run`, `qarax vm run --template`)
  makes one with the guest agent and starts it, and its job completes once it
  takes commands. With an idle timeout (`idle_timeout_secs`), a running VM is
  suspended once nothing has called its guest for that long (`POST
  /v1/vms/{id}/keepalive`, `qarax vm keepalive`, counts as a call): saved to
  its host's disk (the memory its guest uses, not all of its memory), it holds
  none of the host's memory or vCPUs, and the next
  call wakes it where it left off (`POST /v1/vms/{id}/suspend` and `.../resume`,
  `qarax vm suspend|resume`, do it by hand; see "Suspended VMs" in
  [docs/VM_FORKING.md](docs/VM_FORKING.md)). With an NFS pool for copies of
  suspended VMs (`suspend.copy_pool`), one whose host is down or full wakes on
  another. A
  template's pool (`qarax vm-template pool set`) keeps VMs of it booted for
  a run to hand out at once, of templates booting a kernel or an OCI image,
  and can make them by forking booted VMs of the template, on one host or
  several, ahead of time or on request, each from a snapshot of it that its
  node keeps, so that a seed's forks share one memory image. A running
  Firecracker or Cloud Hypervisor VM with the guest agent forks (`POST
  /v1/vms/{id}/fork`, `qarax vm fork`), its OCI image disk, data disks,
  network interfaces and cloud-init included: its forks are running VMs that
  continue from its state, with its idle timeout, and name it in
  `forked_from` (a pool's forks name their seed), also once it is deleted;
  a VM, running or not, also forks from a snapshot of it (`snapshot_id`,
  `--snapshot`), and a Cloud Hypervisor VM's checkpoints (`POST
  /v1/vms/{id}/checkpoint`, `qarax vm checkpoint`) are snapshots it goes on
  from, so that on a filesystem with reflinks each stores only what changed
  since the one before; forking a Firecracker VM
  again writes only the memory it changed since, and a fork counts against
  its host's memory for what it holds of its own, not its memory size
  ([docs/VM_FORKING.md](docs/VM_FORKING.md)). A run places a VM it boots
  with an idle timeout by its host's load too, as it does a fork, so that a
  host too loaded to fork a seed isn't given a booted VM instead.
- Lifecycle hooks (webhooks), a Server-Sent Events stream of VM changes, an
  audit log of API mutations, OpenTelemetry traces and metrics.
- A CLI (`qarax`), for Linux and for Macs with Apple silicon.
- A UI (`ui/`, built on GPUI), in the browser at `/ui` and as a desktop
  app: the fleet as a rack of hosts with their VMs; VMs with their actions
  (start, stop, pause, suspend, resume, force stop, fork, keep alive, delete),
  which VM each was forked from, and live charts of their disk and network
  throughput; sandboxes with their idle timeouts, and the template pools that
  hand them out. Its command palette (Ctrl-K, or ⌘K on macOS) finds any VM,
  host or pool by name and runs a VM's actions. It is kept current from the
  event stream. The desktop app connects like the CLI; in the browser it asks
  for an API token.
- For clients that can't set the Authorization header on a WebSocket, as
  browsers can't, a VM's console takes the API token as the subprotocol
  `qarax.bearer.<the token, hex-encoded>`.

### Changed since pre-release builds of master

These need action if you ran a build from before them:

- The web UI at `/ui` is the app in `ui/` now, with fewer pages than the one
  before: networks, storage and VM templates are left to the CLI.
- A VM idle past its timeout is suspended, no longer deleted, and its status
  is then `suspended` (a new `vm_status`, added by a migration). Nodes
  suspend and wake VMs with new calls (`SuspendVM`, `WakeVM`): upgrade the
  nodes with the control plane. A keepalive wakes a suspended VM, and answers
  409 for a VM that is neither running nor suspended (it was 204 whatever the
  VM's status).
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
  whole while it runs (qcow2, or one on an iSCSI pool) can't be snapshotted
  for now (422). A snapshot taken by an earlier build can't be restored.
- Each node has a client certificate (`client-cert.pem` and `client-key.pem`
  in its TLS directory), which it presents to other nodes, and serves NBD on
  port 10809, which the other nodes must reach, to copy backups between hosts.
  Make new certificates with `scripts/gen-node-tls.sh` in a new directory, and
  replace the control plane's and the nodes' with them.
- Backups have no `status` or `error_message`: one is only recorded once its
  data is stored. No host is `unknown` or `initializing`, so hosts no longer
  have those statuses.
- The control plane's database pool follows `database.max_connections` (50
  in `production.yaml`) and `database_name`. It was 10 connections whatever
  the setting said, on the database named after the user. Postgres's own
  `max_connections` (100 unless changed) has to allow the pool's.
- A BLOCK pool's portal is an IP address, optionally with a port (3260 when
  left out); a hostname is refused. A VM opens a LUN by the device name udev
  gives it, which holds the address and port the node logged in to. A LUN of
  a pool created with a hostname portal can't be used: create the pool again
  with the target's address and register its LUNs again.
- A BLOCK pool's config has a `transport`, `iscsi` or `nvme_tcp`. Create a pool
  made without one again, and register its LUNs again. In the CLI,
  `qarax storage-pool create block` is `create iscsi`.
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
  control plane, and recreate the VMs and sandboxes booted by an earlier
  build. The upgrade replaces the sandbox pools' members.
- Sandboxes are gone as objects of their own: a sandbox was a VM with the
  guest agent and an idle timeout, and is now just that VM. `/v1/sandboxes`
  and `qarax sandbox` are removed. In their place:
  - `POST /v1/vm-templates/{id}/run` (`qarax vm run --template T --name N`)
    does what creating a sandbox did (a VM from the template's pool, a fork of
    its seed, or a boot), and answers with the VM's id and a job of type
    `vm_run` (it was `sandbox_claim`) that completes once the VM takes
    commands, or fails with why it didn't. The VM's own status says the rest;
    a sandbox's `status` and `error_message` have no successor.
  - A VM run this way has no idle timeout unless the request gives one
    (`idle_timeout_secs`, `--idle-timeout`); sandboxes defaulted to 300 s.
    The settings `sandbox.default_idle_timeout_secs` and
    `sandbox.pool_member_idle_timeout_secs` are removed (the second did
    nothing). The timeout counts from when the VM is ready, and a VM whose run
    failed is kept, as a sandbox in `error` was.
  - `POST /v1/vms/{id}/keepalive` (`qarax vm keepalive`) replaces a
    sandbox's keepalive; `qarax vm exec|ps|logs|kill|cp|fork` and `DELETE
    /v1/vms/{id}` its other calls.
  - Pools are the templates' pools: set with `qarax vm-template pool
    list|get|set|delete TEMPLATE` (it was `qarax sandbox pool ... --template
    TEMPLATE`), at `/v1/vm-templates/{id}/pool` and `/v1/template-pools`
    (they were `.../sandbox-pool` and `/v1/sandbox-pools`). The VMs a pool
    makes from now on are named `pool-<template>-...`.
  - The control plane's settings for the idle check, the pools and the wait
    for a VM to be ready are under `vm_run` (it was `sandbox`).
  On upgrade, existing sandboxes stay as their VMs, with their idle timeouts
  if they were ready, and their jobs point at those VMs.
- Deleting a VM that is starting deletes it on its node too, where it could
  be left behind before.
