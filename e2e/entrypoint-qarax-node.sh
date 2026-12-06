#!/bin/sh
# Entrypoint for qarax-node container (E2E testing).
# Loads kernel modules, creates UIO device nodes, starts overlaybd-tcmu,
# then runs qarax-node.
set -e

# Kernel modules
modprobe target_core_user 2>/dev/null || true
modprobe tcm_loop 2>/dev/null || true
modprobe uio 2>/dev/null || true
modprobe vhost_vsock 2>/dev/null || true
modprobe iscsi_tcp 2>/dev/null || true
modprobe ublk_drv 2>/dev/null || true

# iSCSI initiator for BLOCK storage pools. There is no systemd here, so do what
# iscsi-init.service and iscsid.socket do on a real host: generate a per-node
# initiator name (the image ships none) and start iscsid for iscsiadm login.
if command -v iscsid >/dev/null 2>&1; then
	[ -s /etc/iscsi/initiatorname.iscsi ] ||
		echo "InitiatorName=$(iscsi-iname)" >/etc/iscsi/initiatorname.iscsi
	iscsid || echo "WARNING: failed to start iscsid; BLOCK storage pools will not attach"
fi

sync_uio_nodes() {
	for sys_uio in /sys/class/uio/uio*; do
		[ -e "$sys_uio" ] || continue
		node="/dev/${sys_uio##*/}"
		[ -e "$node" ] && continue
		if IFS=: read -r major minor <"$sys_uio/dev"; then
			echo "Creating UIO device node ${node} (${major}:${minor})"
			mknod "$node" c "$major" "$minor"
		fi
	done
}

# Each TCMU device (an OCI image disk) takes a UIO device, whose minor is its
# number, and overlaybd-tcmu opens its node as soon as the kernel adds it:
# sooner than the loop below can make it. So make the nodes of the first 256
# up front.
UIO_MAJOR=$(awk '/[[:space:]]uio$/{print $1}' /proc/devices 2>/dev/null | head -1)
if [ -n "$UIO_MAJOR" ]; then
	echo "Pre-creating UIO device nodes 0-255 (major=${UIO_MAJOR})"
	i=0
	while [ "$i" -lt 256 ]; do
		[ -e "/dev/uio${i}" ] || mknod "/dev/uio${i}" c "${UIO_MAJOR}" "${i}"
		i=$((i + 1))
	done
else
	echo "WARNING: could not determine UIO major; overlaybd-tcmu may fail"
fi

# Keep /dev/uioN in sync with the real sysfs devices. The container has no udev,
# so overlaybd-tcmu otherwise sees missing device nodes when target_core_user
# allocates a fresh UIO device during TCMU enable.
sync_uio_nodes
(
	while true; do
		sync_uio_nodes
		sleep 0.1
	done
) &

# ublk, for lazy EROFS images. The container has no udev, and a ublk disk's
# minor changes from one device to the next, so a node made here would go
# stale. The kernel's own devtmpfs keeps the nodes of the devices there are:
# link /dev/ublk-control and the names of the first 256 devices to it.
mkdir -p /run/host-dev
if mount -t devtmpfs devtmpfs /run/host-dev; then
	ln -sf /run/host-dev/ublk-control /dev/ublk-control
	i=0
	while [ "$i" -lt 256 ]; do
		ln -sf "/run/host-dev/ublkc${i}" "/dev/ublkc${i}"
		ln -sf "/run/host-dev/ublkb${i}" "/dev/ublkb${i}"
		i=$((i + 1))
	done
else
	echo "WARNING: could not mount devtmpfs; lazy EROFS images are disabled"
fi

# overlaybd-tcmu
if [ "${START_OVERLAYBD_TCMU:-1}" = "1" ] && [ -x /opt/overlaybd/bin/overlaybd-tcmu ]; then
	echo "Starting overlaybd-tcmu..."
	/opt/overlaybd/bin/overlaybd-tcmu &
	sleep 1
	echo "overlaybd-tcmu started"
else
	echo "overlaybd-tcmu disabled for this node"
fi

exec /usr/local/bin/qarax-node --port 50051 "$@"
