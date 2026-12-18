# qarax-init

Minimal PID 1 init process for VMs that boot from OCI container images. Allows containers -- including scratch/distroless images with no userspace tools -- to run as Cloud Hypervisor VMs.

## What it does

When the kernel starts qarax-init as PID 1 inside a VM:

1. Mounts `/proc`, `/sys`, `/dev`
2. Creates `/dev/fd`, `/dev/stdin`, `/dev/stdout`, `/dev/stderr` symlinks
3. If running from an initramfs, mounts the real root device (from the `root=` kernel param) and performs switch_root
4. Brings up the loopback interface (raw ioctls, no `ip` binary needed)
5. Writes `/etc/resolv.conf` naming the DNS server from the `ip=` kernel parameters (`/proc/net/pnp`), and adds `localhost` to `/etc/hosts` when it doesn't name it, as a container runtime would ([docs/OCI_IMAGES.md](../docs/OCI_IMAGES.md#name-resolution-in-the-guest))
6. Reads `/.qarax-config.json` for entrypoint, cmd, and env from the OCI image config
7. Forks, execs the workload in the child, and reaps zombies in the parent
8. Watches `/dev/input` for the power button, and shuts the VM down when it is pressed

Logs to both `/dev/kmsg` and stderr.

## Shutdown

qarax-node stops a Cloud Hypervisor VM by pressing its ACPI power button, which the guest kernel reports as a `KEY_POWER` press on an input device. qarax-init then sends SIGTERM to every process, gives them 10 seconds to exit (like `docker stop`), sends SIGKILL to whatever is left, syncs and powers off. It powers off as soon as everything has exited.

A Firecracker VM has no power button, so qarax-node asks the guest agent instead, sending `{"shutdown": {"reboot": true}}` on its vsock port. The shutdown is the same, except that it ends in a reboot: Firecracker can't power a guest off, only halt it, but its process exits when the guest reboots (`reboot=k`).

The guest kernel needs `CONFIG_ACPI_BUTTON` and `CONFIG_INPUT_EVDEV` (both built into the Cloud Hypervisor guest kernel). Without them the press goes unseen and qarax-node forces the VM off after its graceful stop timeout.

## Building

```bash
cargo build -p qarax-init --release --target x86_64-unknown-linux-musl
```

Must be a static musl binary since it runs in minimal VM environments.

## Configuration

qarax-init reads two sources:

**`/.qarax-config.json`** -- placed by qarax-node in the VM's initramfs:

```json
{
  "entrypoint": ["/usr/bin/myapp"],
  "cmd": ["--flag"],
  "env": ["KEY=value"]
}
```

All fields are optional. Defaults to `/bin/sh` if both entrypoint and cmd are empty.

**Kernel command line** (parsed from `/proc/cmdline`):

- `root=DEVICE` -- root block device to mount when booting from initramfs (e.g. `root=/dev/vda`)
- `rootfstype=TYPE` -- filesystem type for root device (default: `ext4`)

## How it gets into a VM

qarax-node boots each OCI-booted VM's kernel with an initramfs of its own: qarax-init as `/init`, which the kernel runs as PID 1, and the image's `/.qarax-config.json`. qarax-init mounts the image's EROFS root (`root=`), stacks the VM's writable upper layer over it, and switches to the overlay ([docs/OCI_IMAGES.md](../docs/OCI_IMAGES.md#start)).

The qarax-node `--qarax-init-binary` flag controls where the binary is read from (default: `/usr/local/bin/qarax-init`). Without it, the node boots no OCI images.
