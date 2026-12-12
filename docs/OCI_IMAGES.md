# OCI Images in Qarax

Qarax can boot VMs directly from OCI container images using OverlayBD, a lazy-loading
block device format. This document explains how it works end-to-end. A VM can also boot
its image from a flattened, read-only EROFS image instead; see
[Booting from EROFS](#booting-from-erofs).

## Architecture Overview

The key idea is **copy-on-write layering**:

```
OCI Registry (shared, read-only)
       │
       │  lazy block I/O (on-demand fetch)
       ▼
overlaybd-tcmu (kernel TCMU daemon)
       │
       ├── Lower layers: OCI image blobs from registry   ← shared across VMs
       └── Upper layers: writable .data + .index files   ← one set per VM
                  │
                  ▼
           /dev/vda  (presented to Cloud Hypervisor or Firecracker as a normal block device)
```

Multiple VMs can run from the same OCI image simultaneously. They share the read-only
lower layers from the registry, while each VM writes to its own independent upper layer.
The registry acts as the shared, immutable foundation; upper layers capture per-VM state.

---

## Lifecycle

### 1. Import

Before a VM can use an OCI image, it must be imported into an OverlayBD storage pool:

```bash
qarax storage-pool import --pool overlaybd-pool --image-ref alpine:latest --name alpine-obd
```

This triggers an async background job that:

1. Resolves the image reference to its manifest digest (for a multi-platform image, the
   node's platform's manifest). The conversion is named by that digest, as the tag
   `sha256-<hex>_overlaybd` in the image's repository in the pool's local OCI registry
   (`registry_url` from pool config). If that tag exists, the image was converted already
   and the next two steps are skipped: importing an image again, as each VM created from it
   does, costs a manifest lookup, and a tag that moved upstream gets a conversion of its own.
2. Copies the source image to the local registry as `sha256-<hex>` via `oci-client`. A request
   the source registry refuses for its rate limit (HTTP 429, as public.ecr.aws answers more
   than a few anonymous pulls a second) is made again after a pause, for up to 30 s.
3. Converts it to OverlayBD format using the `convertor` binary
   (from [accelerated-container-image](https://github.com/containerd/accelerated-container-image)),
   which writes the lazy-loadable OverlayBD layers to `sha256-<hex>_overlaybd`. Concurrent
   imports of one image on a node convert it once.
4. Stores a `StorageObject` of type `OciImage` in the database. Its `image_ref` names the
   conversion by its tag and by the digest of its manifest, which a pull resolves instead of
   the tag, so a VM's disk reads the layers it was created with, whatever is pushed under the
   tag later (another node's conversion of the same image, say):
   ```json
   {
     "image_ref": "registry:5000/docker/library/alpine:sha256-<hex>_overlaybd@sha256:<manifest digest>",
     "registry_url": "http://registry:5000",
     "digest": "sha256:<manifest digest>"
   }
   ```

No block device is created yet — the import just prepares the registry.

### 2. Create VM

When you create a VM and attach an OCI image as a disk, another async job runs:

1. Creates a `VmDisk` record linking the `OciImage` storage object to the VM. The
   object (`overlaybd-<vm id>`) is the VM's own (`owner_vm_id`): deleting the VM
   deletes it, unless something else, such as a template made from the VM,
   still uses it.
2. If `persistent_upper_pool_id` is specified, creates a `StorageObject` of type
   `OverlaybdUpper` in that pool. This object records the paths to the writable upper
   layer files for this VM:
   ```json
   {
     "upper_data": "/pools/nfs-pool/uuid.upper.data",
     "upper_index": "/pools/nfs-pool/uuid.upper.index"
   }
   ```
   The `VmDisk` record links to this upper object via `upper_storage_object_id`.
3. If no `persistent_upper_pool_id` is given, `upper_storage_object_id` is `NULL` —
   the VM is ephemeral (all writes lost on stop).

If the import fails, the job fails and the VM is left `unknown` with no disk of its image.
Starting it is refused (422), as it is for a VM whose image disk was removed: without the
disk it would boot the default kernel and initramfs. Delete it and create it again.

### 3. Start

When the VM starts, the control plane builds a `CreateVmRequest` proto with `DiskConfig`:

```protobuf
DiskConfig {
  id: "vda"
  oci_image_ref: "registry:5000/docker/library/alpine:sha256-<hex>_overlaybd@sha256:<manifest digest>"
  registry_url: "http://registry:5000"
  upper_data_path: "/pools/nfs-pool/uuid.upper.data"   // null if ephemeral
  upper_index_path: "/pools/nfs-pool/uuid.upper.index"  // null if ephemeral
}
```

The node's `OverlayBdManager::mount()` then:

1. **Creates the writable upper layer** by running `overlaybd-create`:
   - Produces sparse `upper.data` and `upper.index` files (64 GB sparse by default)
   - Stored on NFS/local pool if persistent, else in `/var/lib/qarax/overlaybd/{vm_id}/`

2. **Fetches layer descriptors** from the OverlayBD-converted manifest in the registry.
   Each layer is described by its digest, size, and fetch URL.

3. **Writes a TCMU config** at `/var/lib/qarax/overlaybd/{vm_id}/config.json`:
   ```json
   {
     "repoBlobUrl": "http://registry:5000/v2/docker/library/alpine/blobs/",
     "lowers": [
       { "digest": "sha256:...", "size": 12345, "dir": "" }
     ],
     "upper": {
       "index": "/pools/nfs-pool/uuid.upper.index",
       "data": "/pools/nfs-pool/uuid.upper.data"
     }
   }
   ```

4. **Creates a TCMU backstore** in configfs under
   `/sys/kernel/config/target/core/user_1/obd-{id}`. Writing `enable=1` signals the
   `overlaybd-tcmu` daemon, which reads the config and opens the backing files.

5. **Sets up a loopback SCSI fabric** via `tcm_loop`. A LUN symlink connects the fabric
   to the TCMU backstore. The kernel creates a `/dev/sd*` block device.

6. Returns the device path (`/dev/sdb`, etc.) to the VM's hypervisor, Cloud Hypervisor
   or Firecracker, which presents it to the VM as `/dev/vda`.

The kernel command line is set to:
```
console=hvc0 root=/dev/vda rw net.ifnames=0 biosdevname=0 init=/.qarax-init
```

On Cloud Hypervisor the kernel's console is the virtio console (`hvc0`) and the serial
port is off: the kernel's log through the emulated serial port takes a VM exit per byte,
several hundred milliseconds of a boot. Firecracker has no virtio console, so its VMs get
`console=ttyS0 quiet` instead, which keeps warnings and errors. `vm attach` reaches
whichever console the VM has.

`init=/.qarax-init` overrides the image's `/sbin/init`. `qarax-init` is injected into
the rootfs and executes the OCI entrypoint/cmd from the image config.

### 4. Running

While the VM is running:

- **Reads** that hit uncached blocks are fetched lazily from the registry by the
  `overlaybd-tcmu` daemon (block-level, not file-level).
- **Writes** go to `upper.data` / `upper.index` only. The registry content is never
  modified.
- Blocks fetched from the registry are **not cached locally** between restarts — they
  are re-fetched as needed from the registry on the next start.

### 5. Stop

When the VM stops, the node tears down:

1. The loopback fabric (LUN symlink, TPG, WWN configfs directories)
2. The TCMU backstore (`enable=0`, remove configfs directory)
3. The per-VM config directory (`/var/lib/qarax/overlaybd/{vm_id}/`)

If the upper layer is persistent, `upper.data` and `upper.index` on the NFS/local pool
are **left intact**. On next start, the same upper layer is reused, so the VM continues
from where it left off.

If the upper layer is ephemeral, it is deleted and all VM writes are discarded.

---

## Sharing the Same Image Across VMs

Multiple VMs can boot from the same OCI image at the same time:

```
Import once:
  alpine:latest → registry:5000/docker/library/alpine:latest (OverlayBD format)

VM1:
  DiskConfig { oci_image_ref: "registry:.../alpine:latest", upper_data: "/nfs/vm1.upper.data" }
  /dev/vda = lower layers (registry) + vm1.upper.data  ← VM1's writes

VM2:
  DiskConfig { oci_image_ref: "registry:.../alpine:latest", upper_data: "/nfs/vm2.upper.data" }
  /dev/vda = lower layers (registry) + vm2.upper.data  ← VM2's writes, completely isolated
```

The lower layers are identical — the registry serves the same blobs to both VMs.
The upper layers are independent — writes in VM1 are invisible to VM2 and vice versa.

The only shared resource is the registry, which is read-only from the VMs' perspective.

---

## Persistent vs. Ephemeral VMs

Controlled by `upper_storage_object_id` in the `vm_disks` table:

| `upper_storage_object_id` | Upper layer location | Survives stop? |
|--------------------------|----------------------|----------------|
| `NULL` | `/var/lib/qarax/overlaybd/{vm_id}/` (host-local temp) | No |
| `uuid` → `OverlaybdUpper` SO | NFS or local pool path from SO config | Yes |

Ephemeral is efficient for stateless workloads (e.g., batch jobs, CI runners). Persistent
is needed for VMs that accumulate state (e.g., databases, long-running services).

---

## Storage Pool Configuration

OverlayBD pools require an OCI registry:

```json
{
  "url": "http://registry:5000"
}
```

The pool is marked `shared = true` and `supports_live_migration = true` in the database,
meaning the same pool can be attached to multiple hosts and VMs can be live-migrated
between hosts (the registry is reachable from all hosts; the upper layer must be on a
shared pool like NFS for live migration to work).

---

## Booting from EROFS

A VM created with `image_boot: erofs` boots its image without OverlayBD:

```bash
qarax vm create --name web --image-ref docker.io/library/nginx:alpine --image-boot erofs \
  --vcpus 1 --memory 512MiB --guest-agent
```

(`"image_boot": "erofs"` beside `image_ref` in `POST /v1/vms`, or on the VM's template,
which the request's overrides; it defaults to `overlaybd`.)

- **Create**: the VM's image-pull job asks its host to import the image
  (`ImportErofsImage`). The node pulls it from the image's own registry (over HTTPS, or
  plain HTTP for one in its `--insecure-registry`), so no OverlayBD pool or local
  registry is involved, flattens its layers (uncompressed, gzip, or zstd tarballs) into
  one reproducible EROFS image (`mkfs.erofs -b4096 -Enoinline_data -T0 --mkfs-time -U clear`),
  and answers the image's reference pinned to its manifest digest, which the VM records as
  `image_resolved_ref` and boots from then on. The node keeps one EROFS image per image
  digest, shared read-only by every VM of it on that node. With `--erofs-cache-max-bytes`
  (`EROFS_CACHE_MAX_BYTES`), the node periodically evicts the oldest unreferenced cached
  `.erofs` images to stay within the configured disk budget. If the import fails, the job
  fails and the VM is left `unknown`; starting it is refused (422). Delete it and create
  it again.
- **Sharing**: with `images.registry_url` in the control plane's configuration
  (`IMAGES_REGISTRY_URL`), `http://host[:port]` or `https://host[:port]`, hosts share
  the EROFS images they make through that registry. The first host to import an image
  builds it and pushes it there, as an OCI artifact (`application/vnd.qarax.erofs.v1`)
  tagged `sha256-<manifest digest>.erofs` in the image's repository alongside per-chunk
  SHA-256 digests (`application/vnd.qarax.erofs.chunk-digests.v1`), before its job
  completes; every other host downloads it instead of building it. The registry has to
  take pulls and pushes without credentials, like an OverlayBD pool's. A host that can't
  download the image builds it, and one that can't push it keeps it to itself: both are
  logged, neither fails the import. Unset, every host builds its own.
- **Lazy loading**: a host with `ublk_drv` loaded (Linux 6.5 or later, or CentOS
  Stream 10) doesn't wait for an image from the registry to download. It serves the image
  at once from a read-only ublk device, which `sha256-<digest>.erofs` links to, and
  fetches it into a sparse file in 256 KiB chunks with HTTP range requests, 16 at a time:
  the chunks a VM reads first (waking ublk queues via `eventfd`, without busy polling),
  the rest in order. Each chunk is verified against the cached artifact's per-chunk
  SHA-256 digest before it is served to any guest. Once the file has it all and it hashes
  to the pushed layer's digest, the file takes the link's name, so VMs started after that
  map the file. The device serves the VMs that map or open it until none does, then goes.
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
    their reads until the next qarax-node takes it over, which refetches an image that
    was still downloading. After a host restart, an image that was still downloading
    is fetched again on a new device.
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
- **Start and transport (`image_transport`)**: the node attaches the EROFS image
  read-only and boots the VM's kernel with a per-VM initramfs holding `qarax-init` and
  the image's OCI config (keeping the console of [Start](#3-start), interface naming, and
  `ip=` parameters):
  - `auto` (default): uses `virtio-pmem` (`/dev/pmem0`, `rootflags=dax=always`) whenever
    supported so guests share the host page cache without copying image pages into guest
    RAM; automatically falls back to read-only `virtio-blk` (appended after user data and
    upper disks so existing `/dev/vdX` names stay stable across boots) on Firecracker when
    the image is a lazy `ublk` device or when the host CPU has fewer than 40 bits of
    physical address space (Firecracker places `virtio-pmem` above 512 GiB).
  - `pmem`: forces `virtio-pmem` DAX (rejected on Firecracker hosts with `<40`-bit PA).
  - `virtio_blk`: forces read-only `virtio-blk` on either hypervisor.
- **Writable upper layers**: `qarax-init` mounts the read-only EROFS image under an
  overlayfs whose writable upper layer is chosen per VM:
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
    in userspace (`mke2fs`), and attaches it as `image-upper`. Writes survive VM stops
    and restarts, can be live-resized (`PUT /v1/vms/{vm_id}/disks/image-upper/resize`),
    fork via reflink copies, and support HA failover and live migration when placed on a
    shared NFS pool.
- **Live migration**: Cloud Hypervisor EROFS VMs with a `tmpfs` upper or a persistent
  upper on a shared NFS pool support live migration (`POST /v1/vms/{vm_id}/migrate`) to
  any host with `erofs_image_boot`. Before starting `vm.receive-migration`, the control
  plane pre-imports the VM's pinned `image_resolved_ref` on the destination host and
  verifies that source and destination report the exact same EROFS byte SHA-256 and size
  so differing `erofs-utils` builds can never corrupt a migrated guest. VMs with
  host-local ephemeral upper disks or Local persistent upper pools are refused (422).
- **Preflight (`POST /v1/vms/preflight`)**: pass `"image_boot": "erofs"` (or omit it on
  hosts without an OverlayBD pool) to validate architecture, OS, EROFS import,
  `qarax-init`, and guest entrypoint/cmd completely in userspace using `dump.erofs`
  (no host kernel filesystem mount).
- **Commit (`POST /v1/vms/{vm_id}/commit`)**: stopped EROFS VMs (with or without a
  persistent `image-upper` disk) can be flattened into a standalone raw ext4 disk. The
  node replays any dirty upper ext4 journal (`e2fsck -E journal_only -p`), mounts the
  EROFS image and optional upper disk read-only, stacks them under a private
  `/.qarax-init` + `/.qarax-config.json` layer via a read-only kernel `overlay` mount
  (`redirect_dir=follow`), and populates the target disk directly with `mke2fs -d`
  (preserving ownership, timestamps, hard links, xattrs/capabilities, whiteouts, and
  renamed directories without extracting the image or writing into untrusted paths).

What it needs:

- On the node: `mkfs.erofs`, `dump.erofs`, and `fsck.erofs` from erofs-utils 1.9.4 or
  later, `mke2fs` and `e2fsck` (`e2fsprogs`), kernel `erofs` + `overlay` support (for
  VM commit), and `qarax-init`. A node reports whether it can boot EROFS images
  (`erofs_image_boot` on the host), and the scheduler places EROFS VMs only on hosts that
  do; with none up, create is refused (422).
- In the guest kernel: `CONFIG_EROFS_FS`, `CONFIG_OVERLAY_FS`, `CONFIG_EXT4_FS`,
  `CONFIG_VIRTIO_BLK`, and (for `virtio-pmem` DAX) `CONFIG_VIRTIO_PMEM`,
  `CONFIG_LIBNVDIMM`, `CONFIG_FS_DAX`, and `CONFIG_DAX`. The kernel the node images ship
  has them: until Cloud Hypervisor's kernel releases enable EROFS, it is a build of our
  fork, `qarax/linux` (`CH_KERNEL_REPO` in `versions/node-artifacts.env`). The appliance
  builds erofs-utils too, since CentOS Stream 10's is older.
- Boot mode `kernel` (the default): a firmware boot is refused (422).

### Templates and their pools

A template with `image_boot: erofs` makes the VMs created or run from it, and the seeds and
members of its pool, boot its image from EROFS:

```bash
qarax vm-template create --name py --image-ref docker.io/library/python:3.13-slim \
  --image-boot erofs --hypervisor firecracker --vcpus 1 --memory 536870912
```

Each host imports the image once, for the first VM of it there. A VM booted this way
forks with nothing of the image copied: every fork maps the image file its source maps, and
what the source wrote to its root is in its memory, so each fork has it
([docs/VM_FORKING.md](VM_FORKING.md#what-forks)). Those writes take guest memory,
up to half of it (the tmpfs default): give a VM that writes much, a package install or a
build, the memory for it, or a disk.

---

## Name resolution in the guest

An image's `/etc/resolv.conf` and `/etc/hosts` are whatever its build left there, since
container runtimes replace both when a container starts: images ship none (alpine), empty
ones (ubuntu), or a public resolver's address (python:*-slim). On both boot paths,
qarax-init does what a runtime would before it starts the workload:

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

---

## Limitations

- **No resize**: OverlayBD disks cannot be resized after creation.
- **Registry dependency**: VMs depend on the registry being reachable at boot time for
  blocks that are not yet in the upper layer. If the registry is unavailable, cold reads
  will stall.
- **Upper layer grows unboundedly**: Writes accumulate in `upper.data` indefinitely.
  There is no compaction or garbage collection.
