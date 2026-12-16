#!/usr/bin/env bash

set -e

echo "===== Qarax E2E Test Runner ====="

# Colors for output
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
RED='\033[0;31m'
NC='\033[0m' # No Color

# Navigate to E2E directory
cd "$(dirname "$0")"

# Environment variables:
#   REBUILD=1       - Rebuild the Docker images without cache
#   KEEP=1          - Keep services running after tests (for debugging)
#   SKIP_BUILD=1    - Use the existing release binaries (CI downloads them)
#   ENABLE_OTEL=1   - Build with `otel` features and point services at a host OTLP receiver
#   E2E_SHARD=...   - Run one CI shard (conftest.py): `bootc` for the tests on the
#                     bootc node VM (and build it), `k/n` for the k-th of n
#                     groups of the other test modules
#   E2E_LOG_DIR=... - Directory to save Compose ps and service logs on failure
#                     before teardown (used by `cargo xtask verify --tier kvm`)
#   E2E_KEPT_STACK_FILE=...
#                   - File to create when the stack is left running (KEEP, or a
#                     stack that was already up), so `cargo xtask verify --tier
#                     kvm` doesn't expect it gone
#
# A stack that was already up when this started (e.g. from `make run-local`,
# which shares the compose project) is left running afterwards, as with KEEP=1.

: "${CLOUD_HYPERVISOR_VERSION:=$(cat ../versions/cloud-hypervisor-version)}"
export CLOUD_HYPERVISOR_VERSION
: "${FIRECRACKER_VERSION:=$(cat ../versions/firecracker-version)}"
export FIRECRACKER_VERSION

# qarax CLI auth token, must match AUTH_TOKENS configured for the qarax
# service in docker-compose.yml (see e2e/helpers.py).
: "${QARAX_TOKEN:=${QARAX_TEST_TOKEN:-e2e-test-token}}"
export QARAX_TOKEN

default_webhook_host() {
	if [ "$(uname -s)" != "Linux" ]; then
		echo "host.docker.internal"
		return
	fi

	local gw
	gw=$(docker network inspect e2e_default 2>/dev/null |
		python3 -c "import json,sys; cfg=json.load(sys.stdin)[0]['IPAM']['Config']; print(cfg[0]['Gateway'])" 2>/dev/null) ||
		gw=$(docker network inspect bridge 2>/dev/null |
			python3 -c "import json,sys; cfg=json.load(sys.stdin)[0]['IPAM']['Config']; print(cfg[0]['Gateway'])" 2>/dev/null) ||
		gw="172.17.0.1"
	echo "$gw"
}

is_truthy() {
	case "${1:-}" in
	1 | true | TRUE | yes | YES | on | ON) return 0 ;;
	*) return 1 ;;
	esac
}

needs_bootc_vm() {
	if is_truthy "${ENABLE_BOOTC_UPGRADE_E2E:-}" || [ "${E2E_SHARD:-}" = bootc ]; then
		return 0
	fi

	for arg in "$@"; do
		case "$arg" in
		*test_node_upgrade.py* | *test_block_storage.py*)
			return 0
			;;
		esac
	done

	return 1
}

docker_build_image() {
	local scope="$1"
	shift

	if is_truthy "${DOCKER_BUILDX:-}" || [ -n "${DOCKER_BUILD_CACHE_FROM:-}" ] || [ -n "${DOCKER_BUILD_CACHE_TO:-}" ]; then
		local cmd=(docker buildx build --load)
		if [ -n "${DOCKER_BUILD_CACHE_FROM:-}" ]; then
			cmd+=(--cache-from "${DOCKER_BUILD_CACHE_FROM},scope=${scope}")
		fi
		if [ -n "${DOCKER_BUILD_CACHE_TO:-}" ]; then
			cmd+=(--cache-to "${DOCKER_BUILD_CACHE_TO},scope=${scope}")
		fi
		"${cmd[@]}" "$@"
	else
		docker build "$@"
	fi
}

if curl -sf --max-time 3 http://localhost:8000/ >/dev/null 2>&1; then
	PREEXISTING_STACK=1
	echo -e "${YELLOW}A stack is already running on :8000; it will be left up afterwards.${NC}"
fi

# Steps that run while the script goes on: run_in_background NAME CMD... runs
# CMD with its output in a file, and join_background NAME waits for it, prints
# that output and fails the script if the step failed.
BACKGROUND_DIR=$(mktemp -d)

run_in_background() {
	local name=$1
	shift
	"$@" >"${BACKGROUND_DIR}/${name}.log" 2>&1 &
	echo "$!" >"${BACKGROUND_DIR}/${name}.pid"
}

join_background() {
	local name=$1 status=0
	wait "$(cat "${BACKGROUND_DIR}/${name}.pid")" || status=$?
	rm "${BACKGROUND_DIR}/${name}.pid"
	cat "${BACKGROUND_DIR}/${name}.log"
	if [ "$status" -ne 0 ]; then
		echo -e "${RED}${name} failed${NC}"
		exit 1
	fi
}

cleanup() {
	# Background steps the script failed before joining.
	local pidfile
	for pidfile in "$BACKGROUND_DIR"/*.pid; do
		if [ -e "$pidfile" ]; then
			kill "$(cat "$pidfile")" 2>/dev/null || true
		fi
	done
	rm -rf "$BACKGROUND_DIR"

	if [ -n "$KEEP" ] || [ -n "${PREEXISTING_STACK:-}" ]; then
		if [ -n "${E2E_KEPT_STACK_FILE:-}" ]; then
			: >"${E2E_KEPT_STACK_FILE}"
		fi
		echo ""
		echo -e "${GREEN}Services kept running${NC}"
		echo ""
		echo "Useful commands:"
		echo "  docker compose logs -f           # Follow logs"
		echo "  docker compose logs qarax-node   # qarax-node logs"
		echo "  docker compose exec qarax-node sh  # Shell into qarax-node"
		echo "  docker compose --profile '*' down -v   # Stop and remove everything"
		echo ""
		echo "Test endpoint:"
		echo "  curl http://localhost:8000/v1/vms"
		echo ""
	else
		echo -e "${YELLOW}Cleaning up...${NC}"
		rm -f "${BOOTC_OVERLAY_DISK}"
		docker compose --profile '*' down -v
	fi
}

trap cleanup EXIT

# Build qarax binaries if needed (Linux musl binary for Docker)
MUSL_TARGET="x86_64-unknown-linux-musl"
BOOTC_OVERLAY_DISK="${PWD}/bootc-vm-overlay.qcow2"

CARGO_FEATURE_ARGS=()
if is_truthy "${ENABLE_OTEL:-}"; then
	OTEL_TEST_PORT="${OTEL_TEST_PORT:-14318}"
	OTEL_GATEWAY_HOST="${OTEL_GATEWAY_HOST:-$(default_webhook_host)}"
	export OTEL_ENABLED=true
	export OTEL_EXPORTER_OTLP_ENDPOINT="${OTEL_EXPORTER_OTLP_ENDPOINT:-http://${OTEL_GATEWAY_HOST}:${OTEL_TEST_PORT}}"
	export OTEL_BSP_SCHEDULE_DELAY="${OTEL_BSP_SCHEDULE_DELAY:-500}"
	export OTEL_METRIC_EXPORT_INTERVAL="${OTEL_METRIC_EXPORT_INTERVAL:-1000}"
	CARGO_FEATURE_ARGS=(--features "qarax/otel,qarax-node/otel")
	echo -e "${YELLOW}Telemetry e2e enabled:${NC} ${OTEL_EXPORTER_OTLP_ENDPOINT}"
fi

# Build on every run: cargo is a fast no-op when nothing changed, and an
# existence-only check would bake stale binaries into the images.
if [ -z "$SKIP_BUILD" ]; then
	BUILD_ARGS=(--release -p qarax -p qarax-node -p qarax-init -p cli "${CARGO_FEATURE_ARGS[@]}")
	echo -e "${YELLOW}Building qarax-server, qarax-node, qarax-init and the qarax CLI...${NC}"
	cd ..
	if [ "$(uname -s)" = "Darwin" ]; then
		if ! command -v cross &>/dev/null; then
			echo -e "${RED}Cross-compilation from macOS requires 'cross'. Install with: cargo install cross${NC}"
			exit 1
		fi
		cross build --target "${MUSL_TARGET}" "${BUILD_ARGS[@]}"
	elif [ -n "${SUDO_USER:-}" ]; then
		# Build as the invoking user so target/ stays user-owned.
		sudo -u "$SUDO_USER" cargo build "${BUILD_ARGS[@]}"
	else
		cargo build "${BUILD_ARGS[@]}"
	fi
	cd e2e
elif is_truthy "${ENABLE_OTEL:-}"; then
	echo -e "${YELLOW}SKIP_BUILD=1 set; make sure existing binaries were built with ENABLE_OTEL=1${NC}"
fi

# Bootc node VM (real bootc upgrade e2e tests): the appliance image installed
# to a disk with bootc, booted by the bootc-vm service (Cloud Hypervisor).
build_bootc_vm() {
	command -v qemu-img &>/dev/null || {
		echo -e "${RED}qemu-img not found. Install qemu-img (qemu-utils).${NC}" >&2
		exit 1
	}

	# The images and the installer go through the registry.
	echo -e "${YELLOW}Starting registry for the bootc node build...${NC}"
	docker compose up -d --wait registry
	bash build-bootc-node.sh

	# The versioned images build while the stack starts: each spends ~20 s in
	# Docker's image store, and only test_node_upgrade.py uses them.
	local version
	for version in "${BOOTC_TEST_VERSIONS[@]}"; do
		run_in_background "versioned-image-${version}" build_versioned_image "$version"
	done
}

# Thin versioned images the tests bootc switch between, built by the daemon's
# builder, which sees the base image build-bootc-node.sh loaded, and pushed by
# BuildKit (see build-bootc-node.sh).
BOOTC_TEST_VERSIONS=(0.1.0 0.2.0-test)
build_versioned_image() {
	printf 'FROM localhost:5001/qarax-node-bootc:base\nRUN mkdir -p /etc/qarax-node && printf "QARAX_NODE_VERSION=%s\\n" > /etc/qarax-node/version.env\n' "$1" |
		docker buildx build --builder default --push -q -t "localhost:5001/qarax-node-test:$1" -
}

BOOTC_VM_ENABLED=0
SERVICES=(postgres nfs-server registry qarax-node qarax-node-2 qarax)
if needs_bootc_vm "$@"; then
	BOOTC_VM_ENABLED=1
	# The tests that need bootc-vm skip without it.
	export ENABLE_BOOTC_UPGRADE_E2E=1
	# iscsi-target: BLOCK pools, which only bootc-vm can log in to.
	SERVICES+=(bootc-vm iscsi-target)
fi

# The stack's images build in the background while the bootc node VM builds:
# neither needs the other. Naming the services also enables their compose
# profiles (nfs-server, qarax-node-2, bootc-vm); --with-dependencies adds certs.
COMPOSE_BUILD_ARGS=(--with-dependencies)
if [ -n "$REBUILD" ]; then
	COMPOSE_BUILD_ARGS+=(--no-cache)
fi
run_in_background stack-images docker compose build "${COMPOSE_BUILD_ARGS[@]}" "${SERVICES[@]}"

if [ "$BOOTC_VM_ENABLED" -eq 1 ]; then
	build_bootc_vm
fi

echo -e "${YELLOW}Building the stack's images...${NC}"
join_background stack-images

save_failure_logs() {
	[ -n "${E2E_LOG_DIR:-}" ] || return 0
	mkdir -p "${E2E_LOG_DIR}"
	docker compose ps -a >"${E2E_LOG_DIR}/compose-ps.txt" 2>&1 || true
	docker compose logs --no-color >"${E2E_LOG_DIR}/compose-logs.txt" 2>&1 || true
}

echo -e "${YELLOW}Starting services...${NC}"
# --wait returns once every service's healthcheck passes.
if ! docker compose up -d --no-build --wait --wait-timeout 600 "${SERVICES[@]}"; then
	echo -e "${RED}Services did not become healthy${NC}"
	save_failure_logs
	docker compose ps
	docker compose logs
	exit 1
fi

# Show service status
echo ""
echo -e "${YELLOW}Service status:${NC}"
docker compose ps
echo ""

bash setup_host.sh http://localhost:8000 qarax-node 50051 e2e-node-1
bash setup_host.sh http://localhost:8000 qarax-node-2 50051 e2e-node-2
echo ""

# Setup Python environment with uv
echo -e "${YELLOW}Installing test dependencies...${NC}"
uv sync --frozen
# The browser test_webui.py drives (headless Chromium); a no-op once installed.
uv run playwright install chromium

if [ "$BOOTC_VM_ENABLED" -eq 1 ]; then
	echo -e "${YELLOW}Pushing versioned bootc node images...${NC}"
	for version in "${BOOTC_TEST_VERSIONS[@]}"; do
		join_background "versioned-image-${version}"
	done
fi

# Run the tests
export WEBHOOK_HOST="${WEBHOOK_HOST:-$(default_webhook_host)}"
echo -e "${YELLOW}Using webhook host:${NC} ${WEBHOOK_HOST}"
echo -e "${YELLOW}Running E2E tests...${NC}"
if uv run pytest -v "$@"; then
	echo ""
	echo -e "${GREEN}All tests passed!${NC}"
	exit 0
else
	echo ""
	echo -e "${RED}Tests failed!${NC}"
	echo ""
	save_failure_logs
	echo -e "${YELLOW}Service logs:${NC}"
	docker compose logs --tail=50
	echo ""

	if [ -z "$KEEP" ]; then
		echo -e "${YELLOW}To keep services running for debugging:${NC}"
		echo -e "${GREEN}  KEEP=1 ./run_e2e_tests.sh${NC}"
		echo ""
	fi

	exit 1
fi
