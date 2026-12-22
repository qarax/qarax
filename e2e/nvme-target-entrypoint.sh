#!/bin/sh
# NVMe/TCP target for BLOCK storage pools (compose service nvme-target, used by
# the e2e BLOCK tests).
#
# Exports a 1 GiB file as namespace 1 of a subsystem that lets any host in. The
# target is the host kernel's nvmet, set up through configfs, so it outlives
# the container unless removed. The script removes this subsystem and port on
# start (stale state from an earlier run) and on SIGTERM.

set -eu

SUBSYSTEM_NQN="${SUBSYSTEM_NQN:-nqn.2024-01.io.qarax:e2e}"
FILE=/var/lib/qarax-block/ns1.img
SUBSYSTEM="/sys/kernel/config/nvmet/subsystems/$SUBSYSTEM_NQN"
PORT=/sys/kernel/config/nvmet/ports/4420

# Only ever remove this target's objects: the host's nvmet is shared.
remove_target() {
	rm -f "$PORT/subsystems/$SUBSYSTEM_NQN"
	for dir in "$PORT" "$SUBSYSTEM/namespaces/1" "$SUBSYSTEM"; do
		[ ! -d "$dir" ] || rmdir "$dir"
	done
}

shutdown() {
	echo "==> Removing NVMe subsystem $SUBSYSTEM_NQN"
	remove_target
	exit 0
}

modprobe nvmet_tcp
remove_target
trap shutdown TERM INT

mkdir -p "$(dirname "$FILE")"
[ -f "$FILE" ] || truncate -s 1G "$FILE"

echo "==> Exporting $FILE as namespace 1 of $SUBSYSTEM_NQN"
mkdir "$SUBSYSTEM"
echo 1 >"$SUBSYSTEM/attr_allow_any_host"
mkdir "$SUBSYSTEM/namespaces/1"
printf %s "$FILE" >"$SUBSYSTEM/namespaces/1/device_path"
echo 1 >"$SUBSYSTEM/namespaces/1/enable"
mkdir "$PORT"
echo tcp >"$PORT/addr_trtype"
echo ipv4 >"$PORT/addr_adrfam"
echo 0.0.0.0 >"$PORT/addr_traddr"
echo 4420 >"$PORT/addr_trsvcid"
# The port listens once it has a subsystem, in this network namespace.
ln -s "$SUBSYSTEM" "$PORT/subsystems/$SUBSYSTEM_NQN"

echo "==> Target ready on port 4420"

# There is no user-space process to wait on. Sleep in the background so the
# TERM trap runs promptly on stop.
sleep infinity &
wait $!
