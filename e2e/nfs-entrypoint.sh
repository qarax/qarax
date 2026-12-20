#!/bin/sh
set -eu

SHARED_DIR="${SHARED_DIRECTORY:-/nfs-export}"
mkdir -p "$SHARED_DIR"

# fsid=0 makes the export the NFSv4 root, which clients mount as nfs-server:/.
# Without it, the kernel's nfsd looks for the export's path outside the
# container, where it doesn't exist.
echo "${SHARED_DIR} *(rw,sync,fsid=0,no_subtree_check,no_root_squash)" >/etc/exports

RPCBIND_PID=""
MOUNTD_PID=""
REFRESH_PID=""

cleanup() {
	trap - EXIT INT TERM

	echo "Shutting down NFS server..."
	exportfs -au 2>/dev/null || true
	exportfs -f 2>/dev/null || true
	rpc.nfsd 0 2>/dev/null || true

	if [ -n "${REFRESH_PID}" ]; then
		kill "${REFRESH_PID}" 2>/dev/null || true
		wait "${REFRESH_PID}" 2>/dev/null || true
	fi

	if [ -n "${MOUNTD_PID}" ]; then
		kill "${MOUNTD_PID}" 2>/dev/null || true
		wait "${MOUNTD_PID}" 2>/dev/null || true
	fi

	if [ -n "${RPCBIND_PID}" ]; then
		kill "${RPCBIND_PID}" 2>/dev/null || true
		wait "${RPCBIND_PID}" 2>/dev/null || true
	fi

	umount /proc/fs/nfsd 2>/dev/null || true
}

trap cleanup EXIT INT TERM

# Mount the nfsd kernel filesystem — requires --privileged
mount -t nfsd nfsd /proc/fs/nfsd 2>/dev/null || true

# Before nfsd starts: a short NFSv4 lease, which the storage lease tests wait
# out (a node kills the VMs on a pool whose lease ran out), and a grace period
# as short, during which a server that just started takes no new locks.
echo "${NFSV4_LEASE_SECONDS:-15}" >/proc/fs/nfsd/nfsv4leasetime
echo "${NFSV4_LEASE_SECONDS:-15}" >/proc/fs/nfsd/nfsv4gracetime

rpcbind -f -w &
RPCBIND_PID=$!

# Wait for rpcbind to be ready before starting other RPC services
until rpcinfo -p localhost >/dev/null 2>&1; do
	sleep 0.5
done

rpc.nfsd 8
rpc.mountd --no-udp -F &
MOUNTD_PID=$!
exportfs -ra

echo "NFS server ready: $(cat /etc/exports)"

# Stay alive and keep exports current
(
	while true; do
		sleep 30
		exportfs -ra 2>/dev/null || true
	done
) &
REFRESH_PID=$!

wait "${MOUNTD_PID}"
