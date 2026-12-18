#!/usr/bin/env bash
# Shared utilities sourced by hack/run-local.sh and e2e/setup_host.sh.
#
# Requires REPO_ROOT to be set by the caller before sourcing:
#   REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
#   source "${REPO_ROOT}/hack/lib.sh"

MUSL_TARGET="x86_64-unknown-linux-musl"

# shellcheck disable=SC2034 # run-local.sh prints with it
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
RED='\033[0;31m'
NC='\033[0m'

SERVER="${QARAX_SERVER:-http://localhost:8000}"

# API token for the control plane. The local stack (e2e/docker-compose.yml)
# enables token auth with AUTH_TOKENS=${QARAX_TEST_TOKEN:-e2e-test-token};
# mirror that default. Exported so the qarax CLI (which reads QARAX_TOKEN)
# authenticates too. Harmless when auth is off.
: "${QARAX_TOKEN:=${QARAX_TEST_TOKEN:-e2e-test-token}}"
export QARAX_TOKEN

# e2e/docker-compose.yml interpolates these into node image build args.
: "${CLOUD_HYPERVISOR_VERSION:=$(tr -d '\n' <"${REPO_ROOT}/versions/cloud-hypervisor-version")}"
: "${FIRECRACKER_VERSION:=$(tr -d '\n' <"${REPO_ROOT}/versions/firecracker-version")}"
export CLOUD_HYPERVISOR_VERSION FIRECRACKER_VERSION

# ── Output ───────────────────────────────────────────────────────────────────

warn() { echo -e "  ${YELLOW}!${NC} $1" >&2; }

die() {
	echo -e "${RED}ERROR: $*${NC}" >&2
	exit 1
}

# ── Stack ────────────────────────────────────────────────────────────────────

# curl wrapper for qarax API calls: adds the bearer token header.
api_curl() {
	curl -H "Authorization: Bearer ${QARAX_TOKEN}" "$@"
}

# ── CLI ──────────────────────────────────────────────────────────────────────

# Print the path to the qarax CLI binary: the newest of the cargo debug/release
# builds, falling back to PATH. Picking the newest avoids running a stale debug
# binary after a fresh release build (or vice versa).
find_qarax_bin() {
	local debug="${REPO_ROOT}/target/${MUSL_TARGET}/debug/qarax"
	local release="${REPO_ROOT}/target/${MUSL_TARGET}/release/qarax"
	if [[ -x "$debug" && -x "$release" ]]; then
		if [[ "$release" -nt "$debug" ]]; then echo "$release"; else echo "$debug"; fi
	elif [[ -x "$debug" ]]; then
		echo "$debug"
	elif [[ -x "$release" ]]; then
		echo "$release"
	elif command -v qarax &>/dev/null; then
		echo "qarax"
	fi
}

# The CLI at QARAX_BIN (which the caller sets from find_qarax_bin), pointed at
# SERVER.
qarax() {
	"$QARAX_BIN" --server "$SERVER" "$@"
}

# ── Waiting ──────────────────────────────────────────────────────────────────

# wait_until TIMEOUT_SECONDS CMD...: run CMD every 0.5 s until it succeeds.
# Returns 1 on timeout.
wait_until() {
	local deadline=$((SECONDS + $1))
	shift
	until "$@"; do
		((SECONDS < deadline)) || return 1
		sleep 0.5
	done
}
