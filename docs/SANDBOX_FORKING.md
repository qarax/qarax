# Forking sandboxes

`POST /v1/vms/{id}/fork` (`qarax vm fork VM --count N`) makes new VMs that
continue from a running VM's current state: its memory, its running processes
and its files, whether in a RAM-backed root or on the disk of the OCI image it
booted. They run on the same host, each with addresses of its own on the
source's networks, and are running when the call returns; the source keeps
running. A sandbox is forked through its VM (`vm_id`): its forks are VMs, to
run commands in, fork again and delete as VMs. An agent can branch mid-task to try several approaches from the same
point, or fan out from a warmed sandbox (imports done, caches loaded) without
booting each copy.

```bash
qarax vm fork my-vm --count 3
```

## What forks

- Firecracker and Cloud Hypervisor sandboxes with the guest agent, no network interface but ones
  on a managed bridge or isolated network, and no writable disk but the OCI
  image they booted, their cloud-init seed and disks on local or NFS pools.
  Any other NIC would leave the forks with the source's addresses; any other
  writable disk (a persistent OverlayBD layer, an iSCSI LUN) would have them
  write to the same place. The image disk, the data disks, the NICs and the
  seed fork with the sandbox, and read-only disks are shared, see below.
- Up to 16 forks per request. The source's host must have room for them: the
  scheduler counts each fork at the source's vCPUs, and at the memory it holds
  of its own plus headroom rather than the source's memory size (see "What a
  fork counts against its host").
- A fork gets the source's VM configuration and idle timeout, after which it
  is deleted like a sandbox when nothing calls its guest, and the name
  `<source>-fork-<8 hex digits>`.

## How it works

1. The node pauses the source, writes a Firecracker snapshot of it (memory
   and device state) and resumes it. The first time, it writes all of the
   memory: the pause lasts as long as that does, about 0.1 s for 256 MiB on
   fast storage. The snapshot isn't synced to disk: the forks read it from the
   page cache on the same host.
2. Each fork is a new Firecracker process that loads the snapshot with the
   `File` memory backend, which maps the memory file `MAP_PRIVATE`: the forks
   share the source's pages until they write them. Each fork's vsock gets its
   own socket (`vsock_override`); the guest keeps the source's CID, which only
   it sees.
3. A fork resumes with its source's random generator state and clock. The
   node sends each fork's guest agent a fork notice with 64 bytes from the
   node's `/dev/urandom` and the time: qarax-init credits the bytes to the
   kernel's pool, reseeds the kernel's generator from it (`RNDADDENTROPY`,
   `RNDRESEEDCRNG`) and sets the clock. A qarax-init older than forking refuses
   the notice, and the fork fails. Random generators in guest processes
   (OpenSSL, numpy, ...) keep the state they had in the source: reseed them if
   the forks need their own.
4. The snapshot is deleted once the forks have loaded it: they keep the memory
   file mapped. A source with the guest agent keeps its memory image as its
   fork base, below.

A Cloud Hypervisor fork restores the snapshot copy-on-write
(`memory_restore_mode=copyonwrite`): its memory maps the snapshot's memory file
privately, as a Firecracker fork's does, so the forks share the source's pages
until they write them. The file has to stay as it is for as long as a fork
runs, so each fork restores from a directory of its own in the node's runtime
directory, with hard links to the snapshot's memory and device state and the
snapshot's config rewritten for the fork (its vsock socket, TAPs and disk
files); the directory goes with the fork. Copy-on-write needs plain private
guest memory: a VM with shared memory or huge pages (for vhost-user devices,
say) restores with a copy of its memory instead.

A Firecracker sandbox forked again writes only the memory it dirtied since its
last fork; a Cloud Hypervisor sandbox writes all of it each time.
Firecracker tracks the pages a VM with the guest agent dirties, from boot (or,
for a fork, from its load). The node keeps the memory image of a source's last
fork round, its fork base, in the node's runtime directory; the next round
takes a diff snapshot, the pages dirtied since, so the pause lasts as long as
writing those does. Once the source runs again, the node lays them over a copy
of the base (a reflink where the filesystem has them, a copy of the memory
otherwise) and the forks load that, the new base. The node starts writing
each new base back to disk as soon as it is made: a reflink of it has to wait
for what of it is still only in the page cache (all of a full snapshot's
memory, at first), so the next round finds less of it left. A base is never
written to:
the forks that loaded it map it, and keep it when it's replaced. One fork round
of a source runs at a time, and a snapshot of the source through the API or a
restart forgets the base, so its next fork takes a full snapshot again; so
does the first fork of a VM a restarted node recovered. A source forked once
keeps a file the size of its memory in the runtime directory until it stops.

Each new base is a new file, whose page cache starts empty: a reflink shares
the old base's blocks on disk, not its pages in memory, so a fork would wait on
the disk for each page of its memory it touched as it came up. So once a
round's first fork has answered the fork notice, the node notes the pages of
its memory it has touched, and the next round reads those into the new base's
page cache as soon as the base is made, while its forks load.

A source booted from an OCI image forks its disk too. The image is OverlayBD
read-only layers with a writable layer of the VM's own on top:

1. While the source runs, the node writes back the writable layer's dirty
   pages: overlaybd-tcmu leaves its writes in the page cache.
2. During the pause, after the memory snapshot: the node flushes the source's
   disk device, writes back what is left, and copies the writable layer, a
   reflink where the filesystem has them (XFS, btrfs), so the copy takes
   milliseconds whatever its size.
3. Once the source runs again, the copy is sealed into a read-only layer
   (`overlaybd-commit --seal`), and each fork gets a disk of its own: the
   image's layers, the sealed one, and an empty writable layer. Each fork's
   OverlayBD directory holds a hard link to the sealed layer, so it lasts as
   long as one of those forks does.
4. Each fork loads the snapshot paused, its drive is pointed at its own disk,
   and then it resumes. A write that was still in the source's page cache at
   the fork is in each fork's memory and reaches the fork's own disk.

A source's network interfaces fork too, each onto the same network with the
fork's own addresses:

1. The control plane gives each fork a copy of each of the source's NICs,
   with a new address from the network's pool, and the source's security
   groups. The node gives each fork's NIC its own MAC, as it does any VM's.
2. Each fork loads the snapshot paused onto TAPs of its own
   (`network_overrides`), attached to the source NICs' bridges. The node writes
   the forks' firewall (anti-spoofing for their own MAC and address, and their
   security groups), then resumes them.
3. A fork's guest still has the source's MAC and address, which the fork's
   firewall drops. After the fork notice, the node sends the guest agent the
   fork's addresses: for each NIC, the guest interface that has the source's
   MAC is taken down, gets the fork's MAC, address and netmask, comes up, and
   gets its default route back. A qarax-init older than this refuses, and the
   fork fails.

The guest's connections from before the fork carry the source's address in
the fork, so a fork's TCP connections to other machines break: it reconnects
from its own address. Only guests whose addresses come from the kernel
command line (`ip=`), as qarax sets them up, are re-addressed; a DHCP client or
network manager in the guest keeps its own idea of the source's lease, and a
sandbox whose network config comes from cloud-init doesn't fork with its NICs.

A source with cloud-init forks its seed image: each fork gets its own, with the
same content, so it boots again after its source and its source's seed are
gone. The guest doesn't run cloud-init again: it already ran in the source.

A source's writable disks on local and NFS pools are copied: each fork gets a
disk storage object of its own in the same pool, which goes with it when it's
deleted, its file with it. The node writes back the source's dirty pages
while it runs, copies each disk during the pause into the first fork's file,
and from that file into the other forks' once the source runs again. A copy is
a reflink where the filesystem has them (XFS, btrfs), and takes milliseconds;
elsewhere it copies the disk's data, its holes left out, and the pause lasts as
long as copying one disk's data does. Read-only disks, an ISO say, are shared.

A source that booted its image from EROFS (`image_boot: erofs` on its template,
see [OCI_IMAGES.md](OCI_IMAGES.md#booting-from-erofs)) has no image disk to fork.
The image is a read-only file on its host that the guest maps through
virtio-pmem, and each fork maps the same file, as every VM of the image on the
host does, sharing its pages in the host's page cache. What the source wrote to
its root is in its memory, on the overlay's tmpfs, so each fork has it with the
rest of the source's memory: no flush, write-back or copy in the pause, and no
OverlayBD device per fork. Each fork gets a copy of its source's initramfs
(qarax-init and the image's config, about 1 MiB), so a Cloud Hypervisor fork
whose guest reboots boots again after its source is gone.

Either every fork of a request starts or none does. Each fork of an OverlayBD
source has its own copy of the source's image storage object, which goes with
it when it's deleted.

## What it costs

Measured with Firecracker on a laptop with a 256 MiB guest, the node in a container capped at
2 CPUs ("bare") and in the bootc node microVM under Cloud Hypervisor with
2 vCPUs ("nested", as on a KubeVirt node):

| | bare | nested |
|---|---:|---:|
| Cold boot of the source, until the guest agent answers | 0.37 s | 1.5 s |
| Source paused for the snapshot (the first fork) | 116 ms | 130 ms |
| One fork, until its guest agent answers | 13–18 ms | 66–72 ms |
| A fork's own memory after it starts | ~7 MiB | ~7 MiB |
| Extra pause for an OCI disk (flush, write-back, reflink) | | 8–31 ms |
| Extra pause for a data disk without reflinks | | the time to copy its data |

The disk figure is from the prototype, on XFS; on a filesystem without
reflinks the copy takes as long as copying the source's writable layer. Each
fork's disk device costs overlaybd-tcmu about 7 MiB of memory.

A fork's memory grows by what it writes. Data it reads from a disk or
re-reads after its page cache drops also becomes its own; the page cache it
inherits stays shared.

## What a fork counts against its host

The scheduler charges each VM its memory size against its host's memory
(times `scheduling.memory_oversubscription_ratio`). A fork whose memory is its
source's, copy-on-write, is charged instead the memory it holds of its own, as
its node last measured it, plus `scheduling.fork_memory_headroom_ratio` (0.25
by default) of its memory size for what it writes before the next
measurement, and never more than its memory size. With the default, a host
with room for 10 more 1 GiB VMs takes 40 forks of one before any is measured,
and more once the measurements show how little each holds.
`GET /v1/hosts/{id}/resources` (`qarax host resources`) shows the total.

The node measures a VM's hypervisor process, found through its API socket:
its anonymous, shared memory and huge pages (`RssAnon`, `RssShmem` and
`HugetlbPages` in `/proc/<pid>/status`). The pages a fork hasn't written
are file pages of its source's memory image, which the kernel can drop and
read back from the node's runtime directory, and aren't counted. The control
plane's resource monitor records the measurements every 30 seconds.

This is overcommit: a fork that writes all of its memory holds all of it, and
nothing stops it from growing between measurements. What guards the host is
`scheduling.memory_health_floor_bytes`: no VM, fork or not, is placed on a
host whose available memory is below it. A `fork_memory_headroom_ratio` of 1
charges forks in full, as other VMs.

A fork stops sharing its source's memory when it moves on to a hypervisor
process of its own, started again after a stop, restored, migrated or failed
over, and is charged its memory size from then on. A fork of a Cloud
Hypervisor VM with shared memory or huge pages has a copy of its source's
memory, and is charged in full from the start.

## Pools that fork

A sandbox pool keeps `min_ready` sandboxes of a template ready for
`POST /v1/sandboxes` to hand out. A pool that forks makes them by forking
one VM of the template it keeps booted, its seed, instead of booting each:

```bash
qarax sandbox pool set --template agent-base --min-ready 8 --fork
```

- The pool keeps its seed booted, whatever its `min_ready`, and forks it, up
  to 16 at a time, for each member it is short of: a refill after a sandbox
  is claimed takes milliseconds, not a boot.
- A sandbox asked for when the pool has no member ready is forked from the
  seed on the request: it is ready when `POST /v1/sandboxes` returns, a
  fork's time later (see "What it costs"). With `min_ready` 0 the pool keeps
  nothing but its seed, and forks each sandbox when it is asked for:

  ```bash
  qarax sandbox pool set --template agent-base --min-ready 0 --fork
  ```

  Requests that fork a seed together load its snapshot side by side (see
  below); only the seed's first fork, which takes the snapshot, holds the
  others up. A seed that isn't running (booting, or being replaced) or can't
  be forked (its host has no room, say) leaves the request to boot a VM of
  its own, as a template without a pool does.
- Each member, and each sandbox forked on its request, shares the memory of
  its seed's snapshot until it writes it, and counts against the host as a
  fork does (see above); a seed counts in full. They run on their seed's host.
- A pool keeps one seed unless told otherwise, so one host's room caps it,
  and losing that host loses every member. With `seed_hosts`
  (`--seed-hosts`), it keeps a seed on each of that many hosts, never two on
  one:

  ```bash
  qarax sandbox pool set --template agent-base --min-ready 8 --fork --seed-hosts 2
  ```

  A member is forked from the seed whose host holds the fewest of the pool's
  members, so they spread across the hosts, or from the next when that host
  has no room; a sandbox forked on its request picks its seed the same way.
  With fewer up hosts than `seed_hosts`, the pool keeps a seed on each it
  has and boots the rest once there are more.
- A member continues from its seed's state when the seed's snapshot was
  taken (see below), not when the member was made. Seeds are never handed
  out; `GET /v1/vm-templates/{id}/sandbox-pool` lists them in `seeds`
  (each one's VM, host and status), and its counts are of the members alone.
- A seed that fails to boot, or whose VM stops running, is replaced, on a
  host without one. A seed whose host goes down or into maintenance stays
  where it is, unforked, and the pool boots another on a host that's up; once
  the host is back, the extra seed is destroyed. So are a second seed on a
  host (one migrated there, say) and those beyond `seed_hosts`, the newest
  first. When forking a seed fails (its host has no room, say),
  the pool logs it, forks the others, and tries it again on its next pass. A
  pool set to stop forking destroys its seeds; its members stay until they're
  claimed.
- The template must be forkable as a sandbox is (see "What forks").
- A template booting an OCI image takes a pool too. A pool that boots its
  members pulls the image for each, as `POST /v1/sandboxes` does; a pool that
  forks pulls it once, for each seed, and each member gets the image with its
  seed's changes to it as they were at the seed's snapshot. The
  VMs the pool boots go on hosts that boot the image the way the template
  says, as any VM booting an image does: with an OverlayBD storage pool, or
  from EROFS on hosts whose node can.

### A seed's snapshot

The pool's first fork of a seed, a refill or a sandbox on its request,
pauses the seed and takes a snapshot of it, as a fork does, and the seed's
node keeps it: the seed's memory and device state, its config, its OCI image
disk's writable layer, sealed, and a copy of each of its data disks, as they
were then. Every fork of the seed after that, member or sandbox, loads that
snapshot and leaves the seed alone: no pause, no snapshot, no new memory
image. So every member continues from the seed's state at its snapshot: a
file the seed writes, or a process it starts, after it reaches no member.
And they all map the one memory image: the pages none of them has written
are one copy in the host's page cache, whichever refill made them.

The node drops a seed's snapshot when the seed stops or is deleted (a pool
replaces a seed whose VM stops running) and when the node restarts; the
seed's next fork takes a new one, as does its first fork after the seed's
config changed (resized, a device added or removed). Nothing else makes the
pool take a new snapshot of its running seed.

A kept snapshot takes, on the seed's node, a file the size of the seed's
memory in the runtime directory's `seeds/`, whose pages the page cache keeps
while the members use them; a copy of the seed's OCI writable layer in
OverlayBD's cache directory; and a copy of each of its data disks in the
runtime directory, a reflink when that is on the disk's filesystem (a copy
of the disk's data otherwise, and each member copies it out again). The
files go when the snapshot does: the forks have their own (a Firecracker
fork maps the memory image, which outlives its name; a Cloud Hypervisor
fork, an OCI disk and a data disk copy have files of their own).
