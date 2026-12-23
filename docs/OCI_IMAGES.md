# OCI Images in Qarax

Qarax boots VMs from OCI container images. A VM's host flattens its image into a
read-only EROFS image, maps it into the guest, and boots the VM's kernel with
`qarax-init`, which mounts the image under an overlay root the guest can write and runs
the image's entrypoint:

```bash
qarax vm create --name web --image-ref docker.io/library/nginx:alpine \
  --vcpus 1 --memory 512MiB --guest-agent
```

(`image_ref` in `POST /v1/vms`, or on the VM's template.)

## Create

The VM's image-pull job asks its host to import the image (`ImportErofsImage`). The
node pulls it from the image's own registry (over HTTPS, or plain HTTP for one in its
`--insecure-registry`), flattens its layers (uncompressed, gzip, or zstd tarballs) into
one reproducible EROFS image (`mkfs.erofs -b4096 -Enoinline_data -T0 --mkfs-time -U clear`),
and answers the image's reference pinned to its manifest digest, which the VM records as
`image_resolved_ref` and boots from then on. The node keeps one EROFS image per image
digest, shared read-only by every VM of it on that node. With `--erofs-cache-max-bytes`
(`EROFS_CACHE_MAX_BYTES`), the node periodically evicts the oldest unreferenced cached
`.erofs` images to stay within the configured disk budget. The images its VMs run from,
suspended ones too, stay whatever the budget. If the import fails, the job
fails and the VM is left `unknown`; starting it is refused (422). Delete it and create
it again.

## Sharing images between hosts

With `images.registry_url` in the control plane's configuration
(`IMAGES_REGISTRY_URL`), `http://host[:port]` or `https://host[:port]`, hosts share
the EROFS images they make through that registry. The first host to import an image
builds it and pushes it there, as an OCI artifact (`application/vnd.qarax.erofs.v1`)
tagged `sha256-<manifest digest>.erofs` in the image's repository, before its job
completes; every other host downloads it instead of building it. The image is compressed
in 256 KiB chunks, each a zstd frame of its own, and a table beside it
(`application/vnd.qarax.erofs.chunk-table.v1+json`) says where each chunk is and what
its SHA-256 digest is. The Python image takes 40 MiB there instead of 122. The registry has to
take pulls and pushes without credentials. A host that can't download the image builds
it, and one that can't push it keeps it to itself: both are logged, neither fails the
import. Unset, every host builds its own.

## Lazy loading

A host with `ublk_drv` loaded (Linux 6.5 or later, or CentOS Stream 10) doesn't wait for an image from the registry to download. It serves the image
at once from a read-only ublk device, which `sha256-<digest>.erofs` links to, and
fetches it into a sparse file a chunk at a time with HTTP range requests, 32 at once:
the chunks a VM reads first (waking ublk queues via `eventfd`, without busy polling),
the rest in order. Each chunk is decompressed and verified against its digest before it
is served to any guest. Once the file has it all, it takes the link's name, so VMs
started after that map the file. The device serves the VMs that map or open it until none does, then goes.
Cloud Hypervisor maps the device as the VM's `virtio-pmem`; Firecracker can't map a
block device over `virtio-pmem`, so under `image_transport: auto` Firecracker attaches
lazy `ublk` devices over read-only `virtio-blk` instead (or waits for completion when
`image_transport: pmem` is explicitly requested). The registry must answer range
requests, as the distribution registry (`registry:2`) does; a host whose registry
doesn't downloads the whole image first.

- The first VM to boot from an image's device has the chunks it reads in its first 30 s
  noted, in the order it reads them. Once the host has the whole image, it pushes them
  beside it in the registry as its boot trace
  (`<repository>:sha256-<digest>.boot-trace`). A host that serves the image lazily
  after that fetches those chunks first, after the ones its VMs wait for, and notes
  no trace of its own; one that can't get the trace fetches the image in order.
- A qarax-node restart doesn't stop the VMs that map or open a device: the device holds
  their reads until the next qarax-node takes it over, which goes on downloading an
  image that was still downloading. After a host restart it goes on on a new device.
  Either way, the chunks already on disk are checked against their digests and kept.
- The read of a chunk that doesn't come within 60 s (or fails SHA-256 verification)
  fails with `-EIO` from `ublk`. Over `virtio-blk`, the guest receives a standard block
  I/O error; over `virtio-pmem` DAX, an unrecoverable page fault raises host
  `VM_FAULT_SIGBUS` / KVM `-EFAULT` and terminates the VM (choose
  `image_transport: virtio_blk` if you want guest-contained `-EIO` semantics on
  untrusted or flaky cache registries). A chunk that keeps failing for 5 minutes fails
  the image: the host logs it, and its next import downloads or builds the image
  instead.
- To turn it on, `modprobe ublk_drv` (and add it to `/etc/modules-load.d`) before
  qarax-node starts; it says in its log whether it serves lazy images. On CentOS
  Stream 10, ublk_drv is a technology preview and taints the kernel when it loads, so
  the appliance doesn't load it.

## Start

The node attaches the EROFS image read-only (`image_transport`, below) and boots the VM's
kernel with a per-VM initramfs holding `qarax-init` and the image's OCI config, with
interface naming (`net.ifnames=0 biosdevname=0`) and the VM's `ip=` parameters.
`qarax-init` mounts the image, stacks the writable upper layer over it, switches to the
overlay, and runs the image's entrypoint/cmd in place of its `/sbin/init`.

On Cloud Hypervisor the kernel's console is the virtio console (`hvc0`) and the serial
port is off: the kernel's log through the emulated serial port takes a VM exit per byte,
several hundred milliseconds of a boot. Firecracker has no virtio console, so its VMs get
`console=ttyS0 quiet` instead, which keeps warnings and errors. `vm attach` reaches
whichever console the VM has.

### Transport (`image_transport`)

- `auto` (default): uses `virtio-pmem` (`/dev/pmem0`, `rootflags=dax=always`) whenever
  supported so guests share the host page cache without copying image pages into guest
  RAM; automatically falls back to read-only `virtio-blk` (appended after user data and
  upper disks so existing `/dev/vdX` names stay stable across boots) on Firecracker when
  the image is a lazy `ublk` device or when the host CPU has fewer than 40 bits of
  physical address space (Firecracker places `virtio-pmem` above 512 GiB).
- `pmem`: forces `virtio-pmem` DAX (rejected on Firecracker hosts with `<40`-bit PA).
- `virtio_blk`: forces read-only `virtio-blk` on either hypervisor.

## Writable upper layers

`qarax-init` mounts the read-only EROFS image under an overlayfs whose writable upper layer
is chosen per VM:

- **Guest memory (`tmpfs`, default)**: no disk is created; writes live in guest RAM and
  are discarded when the VM stops. Fast and memory-forked automatically.
- **Ephemeral disk upper (`image_upper_size_bytes` without `persistent_upper_pool_id`)**:
  the node creates a sparse ext4 file of that size (minimum 16 MiB) in its runtime
  directory, attaches it as a writable disk, and passes `qarax.upper=/dev/vdX` on the
  kernel command line. Writes spill to host disk instead of consuming guest RAM, fork
  via reflink copies, and are removed when the VM is deleted.
- **Persistent disk upper (`persistent_upper_pool_id`, optionally sized with
  `image_upper_size_bytes`, default 64 GiB sparse)**: the control plane provisions a
  managed `Disk` storage object on the specified Local or NFS pool, formats it as ext4
  in userspace (`mke2fs`), and attaches it as `image_upper`. Writes survive VM stops
  and restarts, can be live-resized (`PUT /v1/vms/{vm_id}/disks/image_upper/resize`),
  fork via reflink copies, and support HA failover and live migration when placed on a
  shared NFS pool.

## Live migration

Cloud Hypervisor VMs with a `tmpfs` upper or a persistent upper on a shared NFS pool
support live migration (`POST /v1/vms/{vm_id}/migrate`) to
any host with `erofs_image_boot`. Before starting `vm.receive-migration`, the control
plane pre-imports the VM's pinned `image_resolved_ref` on the destination host and
verifies that source and destination report the exact same EROFS byte SHA-256 and size
so differing `erofs-utils` builds can never corrupt a migrated guest. VMs with
host-local ephemeral upper disks or Local persistent upper pools are refused (422).

## Preflight

`POST /v1/vms/preflight` validates an image's architecture, OS, EROFS import,
`qarax-init`, and guest entrypoint/cmd completely in userspace using `dump.erofs` (no host
kernel filesystem mount).

## Commit

`POST /v1/vms/{vm_id}/commit` flattens a stopped VM (with or without a persistent
`image_upper` disk) into a standalone raw ext4 disk. The node replays any dirty upper ext4 journal (`e2fsck -E journal_only -p`), mounts the
EROFS image and optional upper disk read-only, stacks them under a private
`/.qarax-init` + `/.qarax-config.json` layer via a read-only kernel `overlay` mount
(`redirect_dir=follow`), and populates the target disk directly with `mke2fs -d`
(preserving ownership, timestamps, hard links, xattrs/capabilities, whiteouts, and
renamed directories without extracting the image or writing into untrusted paths).

## What it needs

- On the node: `mkfs.erofs`, `dump.erofs`, and `fsck.erofs` from erofs-utils 1.9.4 or
  later, `mke2fs` and `e2fsck` (`e2fsprogs`), kernel `erofs` + `overlay` support (for
  VM commit), and `qarax-init`. A node reports whether it can boot EROFS images
  (`erofs_image_boot` on the host), and the scheduler places VMs with an image only on
  hosts that do; with none up, create is refused (422).
- In the guest kernel: `CONFIG_EROFS_FS`, `CONFIG_OVERLAY_FS`, `CONFIG_EXT4_FS`,
  `CONFIG_VIRTIO_BLK`, and (for `virtio-pmem` DAX) `CONFIG_VIRTIO_PMEM`,
  `CONFIG_LIBNVDIMM`, `CONFIG_FS_DAX`, and `CONFIG_DAX`. The kernel the node images ship
  has them: until Cloud Hypervisor's kernel releases enable EROFS, it is a build of our
  fork, `qarax/linux` (`CH_KERNEL_REPO` in `versions/node-artifacts.env`). The appliance
  builds erofs-utils too, since CentOS Stream 10's is older.
- Boot mode `kernel` (the default): a firmware boot is refused (422).

## Templates and their pools

A template with an `image_ref` makes the VMs created or run from it, and the seeds and
members of its pool, boot its image:

```bash
qarax vm-template create --name py --image-ref docker.io/library/python:3.13-slim \
  --hypervisor firecracker --vcpus 1 --memory 536870912
```

Each host imports the image once, for the first VM of it there. A VM booted this way
forks with nothing of the image copied: every fork maps the image file its source maps, and
what the source wrote to its root is in its memory, so each fork has it
([docs/VM_FORKING.md](VM_FORKING.md#what-forks)). Those writes take guest memory,
up to half of it (the tmpfs default): give a VM that writes much, a package install or a
build, the memory for it, or a disk.

---

## Filesystems in the guest

Before it starts the workload, qarax-init mounts what container runtimes give a container
besides `/proc`, `/sys` and `/dev`:

- `/dev/pts`, for pseudo-terminals.
- `/dev/shm`, for POSIX shared memory and semaphores, which Python's `multiprocessing` and
  Chromium use. It takes guest memory, up to half of it, where Docker stops at 64 MiB.
- `/dev/mqueue`, for POSIX message queues.
- `/sys/fs/cgroup`, the cgroup v2 hierarchy, which the guest can write.

A VM whose kernel lacks one of them boots without it, with a warning on its console.

---

## The user in the guest

The workload runs as the image's `User`, or as root if it names none, looked up in the
image's `/etc/passwd` and `/etc/group` as container runtimes do: `user`, `uid`, `user:group`
or `uid:gid`. `HOME` is that user's home directory unless the image sets it. A name the image
has no entry for fails its preflight check and its boot.

- `qarax vm exec` runs commands as the same user. `--user root` runs one as root.
- New files that `qarax vm cp` writes are that user's, as are the directories made for them. A
  file that replaces another keeps its owner.
- Every user can bind ports below 1024 and ping, as in a container.

---

## Name resolution in the guest

An image's `/etc/resolv.conf` and `/etc/hosts` are whatever its build left there, since
container runtimes replace both when a container starts: images ship none (alpine), empty
ones (ubuntu), or a public resolver's address (python:*-slim). qarax-init does what a
runtime would before it starts the workload:

- `/etc/resolv.conf` names the DNS server from the VM's `ip=` kernel parameters: its
  network's `dns`, or else its gateway, which on an isolated network is the node, forwarding
  queries to its own resolvers. It is written at every boot, so edits to it don't last: set
  the network's `dns` instead. A VM without a managed network has no `ip=` parameters and
  keeps the image's file.
- `/etc/hosts` gets `127.0.0.1 localhost` when it doesn't name localhost, and keeps the rest.
  There is no `::1` entry: the guest kernel has no IPv6.

The guest's hostname is its VM's name, as one DNS label: characters a label can't have, dots
among them, become `-`, and it is cut to 63 characters. The control plane passes it in the `ip=`
parameters, for every VM booted from a kernel with a NIC on a bridged or isolated network.
Without it, the kernel would name the guest after its address, and resolvers would take
the address's tail (`142.0.2` of 10.142.0.2) for a domain to append to single-label names.
