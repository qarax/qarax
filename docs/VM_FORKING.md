# Forking VMs

`POST /v1/vms/{id}/fork` (`qarax vm fork VM --count N`) makes new VMs that
continue from a running VM's current state: its memory, its running processes
and its files, whether in a RAM-backed root or on the disk of the OCI image it
booted. They run on the same host, each with addresses of its own on the
source's networks, and are running when the call returns; the source keeps
running. Its forks are VMs like it, to run commands in, fork again and delete.
An agent can branch mid-task to try several approaches from the same point,
or fan out from a warmed VM (imports done, caches loaded) without booting
each copy.

```bash
qarax vm fork my-vm --count 3
```

With a snapshot (`snapshot_id`, `--snapshot`), the forks continue from it
instead of the VM's current state; see
[Forking from a snapshot](#forking-from-a-snapshot).

## What forks

- Firecracker and Cloud Hypervisor VMs with the guest agent (those run from
  a template have it: `qarax vm run --template`), no network interface but ones
  on a managed bridge or isolated network, and no writable disk but their
  cloud-init seed, disks on local or NFS pools and an OCI image's upper disk.
  Any other NIC would leave the forks with the source's addresses; any other
  writable disk (an iSCSI LUN) would have them write to the same place. The
  data disks, the NICs and the seed fork with the VM, and read-only disks and
  an OCI image are shared, see below.
- Up to 16 forks per request. The source's host must have room for them: the
  scheduler counts each fork at the source's vCPUs, and at the memory it holds
  of its own plus headroom rather than the source's memory size (see "What a
  fork counts against its host").
- A fork gets the source's VM configuration and idle timeout, after which it
  is suspended when nothing calls its guest (see "Suspended VMs"), and the
  name
  `<source>-fork-<8 hex digits>`. The ports the source has open to requests
  without an API token (see [INGRESS.md](INGRESS.md)) are closed in the fork.
- A fork's `forked_from` is its source's ID; a forking pool's members, and
  the VMs it forks on request, have their seed's. It stays once the source is
  deleted, so the forks of a deleted VM still show as siblings. A booted VM
  has none.
- A fork's journal starts with its source's (see
  [GUEST_JOURNAL.md](GUEST_JOURNAL.md)), up to its `forked_at_step`.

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
   `RNDRESEEDCRNG`) and sets the clock. Random generators in guest processes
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

A Firecracker VM forked again writes only the memory it dirtied since its
last fork; a Cloud Hypervisor VM writes all of it each time.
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
   gets its default route back.

The guest's connections from before the fork carry the source's address in
the fork, so a fork's TCP connections to other machines break: it reconnects
from its own address. Only guests whose addresses come from the kernel
command line (`ip=`), as qarax sets them up, are re-addressed; a DHCP client or
network manager in the guest keeps its own idea of the source's lease, and a
VM whose network config comes from cloud-init doesn't fork with its NICs.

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

A source booted from an OCI image (see [OCI_IMAGES.md](OCI_IMAGES.md)) has no
image disk to fork.
The image is a read-only file on its host that the guest maps through
virtio-pmem, and each fork maps the same file, as every VM of the image on the
host does, sharing its pages in the host's page cache. What the source wrote to
its root is in its memory, on the overlay's tmpfs, so each fork has it with the
rest of the source's memory: no flush, write-back or copy in the pause. Each
fork gets a copy of its source's initramfs
(qarax-init and the image's config, about 1 MiB), so a Cloud Hypervisor fork
whose guest reboots boots again after its source is gone.

Either every fork of a request starts or none does.

## Forking from a snapshot

A snapshot of a VM (`qarax vm snapshot create`) holds its memory, its devices,
its writable disks and its config. The VM's forks can continue from one, to try
again from an earlier point without undoing what the VM did since, as a restore
would:

```bash
qarax vm snapshot create my-vm --name before-migration
qarax vm fork my-vm --snapshot before-migration --count 3
```

- The VM is left alone, and needn't be running: only its host must be up. The
  forks run there.
- The node first gives the snapshot's memory file a name in its runtime
  directory too, and the forks map that. So all the snapshot's forks share its
  pages, whichever request made them, and the snapshot can be deleted while
  they run. A file on another mount can't have a second name there: the node
  copies it, and the forks of one request share the copy.
- Their data disks are copies of the snapshot's, and their journals have the
  source's steps up to the snapshot's `journal_step`.
- A VM that was resized since the snapshot, or had a disk or network interface
  added, removed or resized, isn't forked from it: the forks' records are made
  from the VM's, and would describe other VMs than the ones that run.

What else goes for forks (what forks, addresses, identities, what they count
against the host) goes for these too.

## Checkpoints

A sandbox that works in steps can keep each one: a checkpoint
(`POST /v1/vms/{id}/checkpoint`, `qarax vm checkpoint`) is a snapshot of a
running VM that the VM goes on from. It is one of the VM's snapshots, to list,
fork from, restore and delete as any other, but isn't recorded as a backup. A
fork is a VM like its source, with checkpoints of its own, so they make a tree:

```bash
qarax vm checkpoint agent --name tests-pass
qarax vm fork agent --snapshot tests-pass --count 4   # four attempts from there
qarax vm checkpoint agent-3f2a --name fix-works       # the fork that got it right
```

What sets it apart from `qarax vm snapshot create` is what it costs to keep. A
snapshot of a VM that booted holds all of its memory. A checkpoint also swaps
the VM's hypervisor process for one restored from it, whose memory maps the
checkpoint's file copy-on-write, and Cloud Hypervisor writes the snapshot of
such a VM as a reflink of that file and the pages changed since. So the first
checkpoint takes the VM's memory size, and each after it the disk of what the
guest changed since the one before. Each is a complete file: there is no chain
to read back through, and any can be deleted without the others.

- That needs a filesystem with reflinks (XFS, btrfs) that has both the node's
  runtime directory and the storage pool. On ext4 each checkpoint takes the
  VM's memory size, and one kept in a pool on another mount is copied there
  whole while the guest is paused.
- The guest is paused while its changes are written and its new hypervisor
  process starts. The node writes back the last checkpoint's file and the VM's
  disks before the pause, which would otherwise wait for the disk, and reads
  the memory the VM has used ahead for the new process.
- The swap closes the connections to the guest agent: an `exec` that waits for
  its command then fails, though the command runs on in the guest. Take
  checkpoints between calls. The guest's clock is set and its random generator
  reseeded, as a fork's are.
- The VM keeps its host and its room there. If the node can't take the
  checkpoint, the VM runs on. If it can't start the VM again from it, the
  checkpoint is kept and the VM is suspended, for the next call to wake (see
  "Suspended VMs").
- Only Cloud Hypervisor VMs with the guest agent have checkpoints, and none
  with a disk a snapshot can't capture. Firecracker writes a whole snapshot
  each time.
- A VM restored in place (`qarax vm snapshot restore`) reads its memory in
  full, so its next checkpoint takes its memory size again. A fork doesn't.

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
| Extra pause for a data disk without reflinks | | the time to copy its data |

A fork's memory grows by what it writes. Data it reads from a disk or
re-reads after its page cache drops also becomes its own; the page cache it
inherits stays shared. It shrinks again by what its guest frees: every VM has
a balloon device that never inflates, through which the guest kernel reports
the pages it frees (free page reporting, `CONFIG_PAGE_REPORTING`), and the
hypervisor drops them. On a fork it drops only the fork's own copy of a page:
the memory image the fork shares with its siblings is never written.

## What a fork counts against its host

The scheduler charges each VM its memory size against its host's memory
(times `scheduling.memory_oversubscription_ratio`), and its vCPUs against the
host's CPUs (times `scheduling.cpu_oversubscription_ratio`). VMs that come and
go are charged by use instead: a fork whose memory is its source's,
copy-on-write, and any VM with an idle timeout. Such a VM is charged the
memory its node last measured it to hold, never more than its memory size, and
`scheduling.unmeasured_memory_ratio` (0.25 by default) of its size before its
node has measured it. Its vCPUs don't count: it is placed on a host while the
host's load average is under its CPU count (times `scheduling.cpu_load_ratio`,
1 by default). With the defaults, a host with room for 10 more 1 GiB VMs takes
40 forks of one before any is measured, and more once the measurements show
how little each holds. `GET /v1/hosts/{id}/resources` (`qarax host resources`)
shows the totals. A run that boots a VM with an idle timeout, because the
template's pool has none to give or its seeds' hosts can't take a fork, places
it by use too: its idle timeout starts once it is ready, and a host too loaded
to fork a seed takes no booted VM either.

The node measures a VM's hypervisor process, found through its API socket:
its anonymous, shared memory and huge pages (`RssAnon`, `RssShmem` and
`HugetlbPages` in `/proc/<pid>/status`). The pages a fork hasn't written
are file pages of its source's memory image, which the kernel can drop and
read back from the node's runtime directory, and aren't counted, and the pages
a guest frees its hypervisor drops (see the balloon above). The control
plane's resource monitor records the measurements every 30 seconds
(`scheduling.probe_interval_seconds`).

This is overcommit: a VM charged by use that writes all of its memory holds
all of it, and nothing stops it from growing between measurements. What
guards the host is `scheduling.memory_health_floor_ratio` (0.1 by default):
no VM is placed on a host whose available memory is at or below that fraction
of its memory, and no VM's memory is grown there.

A fork stops sharing its source's memory when it moves on to a hypervisor
process of its own, started again after a stop, restored, migrated or failed
over. From then on it is charged its memory size, unless it has an idle
timeout, and a VM charged by use counts as unmeasured until its node has
measured the new process. A fork of a Cloud Hypervisor VM with shared memory
or huge pages has a copy of its source's memory, and is charged by use only
if it has an idle timeout.

## Suspended VMs

A VM with the guest agent can be suspended (`POST /v1/vms/{id}/suspend`,
`qarax vm suspend`), and one with an idle timeout is once nothing has called
its guest for that long. Its node pauses it, writes a snapshot of it, memory
included, to its runtime directory (`<vm>.suspended` for Cloud Hypervisor,
`<vm>.fc.suspended` for Firecracker), syncs that to disk and stops the VM's
hypervisor process. The VM is `suspended`: it holds none of its host's memory
or vCPUs. Its snapshot takes about as much of the host's disk as its guest
uses of its memory: the node leaves out the pages that hold only zeros, among
them those the guest freed and gave back to the host.

A call to its guest (`exec`, the process and file routes, an HTTP request to a
server in it through the [ingress](INGRESS.md)), a keepalive or a
resume (`qarax vm resume`) wakes it on its host, if the host is up and has
room for it (a 503 otherwise, unless another host can: see "Waking on another
host"): its node restores the snapshot as it restores a
fork's, paused, filters its NICs and resumes it, and the guest agent sets its
clock and reseeds its random generator. It maps the snapshot's memory
copy-on-write, so it wakes as fast as a fork starts, and reads the pages back
as its guest touches them; so the snapshot keeps its room on the host's disk
until the VM is suspended again or deleted. A call that comes while the VM is being suspended
or woken waits for that to finish. If the node fails to suspend a VM, the VM
runs on, its idle timeout counting anew; if it fails to wake one, the VM stays
suspended.

A suspended VM stays so until it is woken or deleted. It can't be started,
stopped or migrated, and a host with one can't be evacuated. The NICs, disks
and VMs that can't be forked can't be suspended either, for the same reasons.

### Waking on another host

A suspended VM is on its host's disk, so it is out of reach while that host is
down. With `suspend.copy_pool` in the control plane's configuration
(`SUSPEND_COPY_POOL`), the name of an NFS storage pool, hosts copy the VMs they
suspend to it, and a VM whose host is down, doesn't answer or has no room when
it is woken wakes on another host that has the pool, the VM's storage pools and
its networks.

- The copy is made in the background, some seconds after the VM is suspended:
  neither the suspend nor a wake waits for it. It is a storage object named
  `suspended-<VM ID>`, about the size of the snapshot on the host. It goes when
  the VM wakes on its own host, or, on another, once the VM is suspended again
  or stops: until then its memory is read from there.
- The other host maps the copy's memory over NFS, so the VM runs before its
  memory has come over the network, and reads the rest in the background.
  Expect about a second until the guest answers on a 1 Gbit/s network, against
  a few tenths of a second on its own host.
- Only VMs that are all in reach of another host are copied: those with a GPU,
  a disk in a `local` pool, or an OCI image's writes on an ephemeral upper disk
  aren't, and wake only where they were suspended.
- The hosts need CPUs with the same features, as for a live migration, and for
  a VM of an OCI image the same EROFS image of it, which they have when they
  share images (`images.registry_url`, see [OCI_IMAGES.md](OCI_IMAGES.md)). If
  the other host can't restore the VM, the VM stays suspended on its own host.
- The VM keeps its addresses, and its gateway on an isolated network is the same
  to it, down to its MAC.
- The host the VM left removes its files of it at once, or, if it doesn't
  answer, as soon as it does.

## Pools that fork

A template's pool keeps `min_ready` VMs of it, its members, ready for
`POST /v1/vm-templates/{id}/run` (`qarax vm run --template`) to hand out. A
pool that forks makes them by forking one VM of the template it keeps booted,
its seed, instead of booting each:

```bash
qarax vm-template pool set agent-base --min-ready 8 --fork
```

- The pool keeps its seed booted, whatever its `min_ready`, and forks it, up
  to 16 at a time, for each member it is short of: a refill after a member
  is handed out takes milliseconds, not a boot.
- A VM asked for when the pool has no member ready is forked from the
  seed on the request: it is ready when the run returns, a
  fork's time later (see "What it costs"). With `min_ready` 0 the pool keeps
  nothing but its seed, and forks each VM when it is asked for:

  ```bash
  qarax vm-template pool set agent-base --min-ready 0 --fork
  ```

  Requests that fork a seed together load its snapshot side by side (see
  below); only the seed's first fork, which takes the snapshot, holds the
  others up. A seed that isn't running (booting, or being replaced) or can't
  be forked (its host has no room, say) leaves the request to boot a VM of
  its own, as a template without a pool does.
- Each member, and each VM forked on its request, shares the memory of
  its seed's snapshot until it writes it, and counts against the host as a
  fork does (see above); a seed counts in full. They run on their seed's host.
- A pool keeps one seed unless told otherwise, so one host's room caps it,
  and losing that host loses every member. With `seed_hosts`
  (`--seed-hosts`), it keeps a seed on each of that many hosts, never two on
  one:

  ```bash
  qarax vm-template pool set agent-base --min-ready 8 --fork --seed-hosts 2
  ```

  A member is forked from the seed whose host holds the fewest of the pool's
  members, so they spread across the hosts, or from the next when that host
  has no room; a VM forked on its request picks its seed the same way.
  With fewer up hosts than `seed_hosts`, the pool keeps a seed on each it
  has and boots the rest once there are more.
- A member continues from its seed's state when the seed's snapshot was
  taken (see below), not when the member was made. Seeds are never handed
  out; `GET /v1/vm-templates/{id}/pool` lists them in `seeds`
  (each one's VM, host and status), and its counts are of the members alone.
- A seed that fails to boot, or whose VM stops running, is replaced, on a
  host without one. A seed whose host goes down or into maintenance stays
  where it is, unforked, and the pool boots another on a host that's up; once
  the host is back, the extra seed is destroyed. So are a second seed on a
  host (one migrated there, say) and those beyond `seed_hosts`, the newest
  first. When forking a seed fails (its host has no room, say),
  the pool logs it, forks the others, and tries it again on its next pass. A
  pool set to stop forking destroys its seeds; its members stay until they're
  handed out.
- The template's VMs must be forkable (see "What forks").
- A template booting an OCI image takes a pool too. A pool that boots its
  members pulls the image for each, as a run without a pool does; a pool that
  forks pulls it once, for each seed, and each member gets the image with its
  seed's changes to it as they were at the seed's snapshot. The
  VMs the pool boots go on hosts whose node boots images, as any VM booting
  an image does.

### A seed's snapshot

The pool's first fork of a seed, a refill or a VM on its request,
pauses the seed and takes a snapshot of it, as a fork does, and the seed's
node keeps it: the seed's memory and device state, its config, and a copy of
each of its data disks, as they were then. Every fork of the seed after that, member or not, loads that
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
while the members use them, and a copy of each of its data disks in the
runtime directory, a reflink when that is on the disk's filesystem (a copy
of the disk's data otherwise, and each member copies it out again). The
files go when the snapshot does: the forks have their own (a Firecracker
fork maps the memory image, which outlives its name; a Cloud Hypervisor
fork and a data disk copy have files of their own).
