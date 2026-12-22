#!/bin/sh
# Entrypoint for qarax-node container (E2E testing).
# Loads kernel modules, starts iscsid, links the ublk device nodes, trusts the
# tests' CA, then runs qarax-node.
set -e

# Kernel modules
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

# Trust the tests' CA, which the site that a VM's secret is for has its
# certificate from: a node sends a secret only to a site it trusts.
cp /var/lib/qarax/node-tls/ca-cert.pem /etc/pki/ca-trust/source/anchors/
update-ca-trust

exec /usr/local/bin/qarax-node --port 50051 "$@"
