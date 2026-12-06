"""
E2E test configuration and shared fixtures.

Registers the qarax-node as a host and sets it to UP before running any tests.
This is required for VM scheduling (the control plane picks a host in UP state).
"""

import os
import re
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest
from opentelemetry.proto.collector.metrics.v1.metrics_service_pb2 import (
    ExportMetricsServiceRequest,
)
from opentelemetry.proto.collector.trace.v1.trace_service_pb2 import (
    ExportTraceServiceRequest,
)
from qarax_api_client import Client
from qarax_api_client.api.hosts import add as add_host
from qarax_api_client.api.hosts import delete as delete_host
from qarax_api_client.api.hosts import init as init_host
from qarax_api_client.api.hosts import list_ as list_hosts
from qarax_api_client.models.new_host import NewHost
from qarax_api_client.models.new_host_placement_labels import NewHostPlacementLabels

from helpers import (
    AUTH_HEADERS,
    BOOTC_NODE_BOOT_TIMEOUT_SECONDS,
    BOOTC_NODE_HOST,
    BOOTC_NODE_LABEL,
    BOOTC_NODE_PORT,
    REGISTRY_INTERNAL_URL,
    REGISTRY_PUSH_URL,
    docker,
)

QARAX_URL = os.getenv("QARAX_URL", "http://localhost:8000")
# Address of qarax-node as seen from the qarax control plane (inside docker network)
QARAX_NODE_HOST = os.getenv("QARAX_NODE_HOST", "qarax-node")
QARAX_NODE_PORT = int(os.getenv("QARAX_NODE_PORT", "50051"))
QARAX_NODE_2_HOST = os.getenv("QARAX_NODE_2_HOST", "qarax-node-2")
QARAX_NODE_2_PORT = int(os.getenv("QARAX_NODE_2_PORT", "50051"))
OTEL_TEST_PORT = int(os.getenv("OTEL_TEST_PORT", "14318"))


def _candidate_node_hosts() -> list[str]:
    configured = [QARAX_NODE_HOST]
    fallbacks = os.getenv("QARAX_NODE_HOST_FALLBACKS", "127.0.0.1,localhost")
    configured.extend(host.strip() for host in fallbacks.split(",") if host.strip())

    seen: set[str] = set()
    ordered: list[str] = []
    for host in configured:
        if host not in seen:
            seen.add(host)
            ordered.append(host)
    return ordered


def _is_truthy(value: str | None) -> bool:
    return (value or "").lower() in {"1", "true", "yes", "on"}


def _resource_attribute(resource, key: str) -> str | None:
    for attribute in resource.attributes:
        if attribute.key != key:
            continue
        which = attribute.value.WhichOneof("value")
        if which == "string_value":
            return attribute.value.string_value
    return None


class _TelemetryStore:
    def __init__(self):
        self._lock = threading.Lock()
        self.reset()

    def reset(self):
        with self._lock:
            self.traces: list[dict[str, str]] = []
            self.metrics: list[dict[str, str]] = []
            self.errors: list[str] = []

    def record_trace_payload(self, payload: bytes):
        request = ExportTraceServiceRequest()
        request.ParseFromString(payload)
        trace_rows = []
        for resource_spans in request.resource_spans:
            service_name = (
                _resource_attribute(resource_spans.resource, "service.name")
                or "unknown"
            )
            for scope_spans in resource_spans.scope_spans:
                for span in scope_spans.spans:
                    trace_rows.append(
                        {
                            "service_name": service_name,
                            "trace_id": span.trace_id.hex(),
                            "span_id": span.span_id.hex(),
                            "name": span.name,
                        }
                    )
        with self._lock:
            self.traces.extend(trace_rows)

    def record_metric_payload(self, payload: bytes):
        request = ExportMetricsServiceRequest()
        request.ParseFromString(payload)
        metric_rows = []
        for resource_metrics in request.resource_metrics:
            service_name = (
                _resource_attribute(resource_metrics.resource, "service.name")
                or "unknown"
            )
            for scope_metrics in resource_metrics.scope_metrics:
                for metric in scope_metrics.metrics:
                    metric_rows.append(
                        {
                            "service_name": service_name,
                            "name": metric.name,
                        }
                    )
        with self._lock:
            self.metrics.extend(metric_rows)

    def record_error(self, error: str):
        with self._lock:
            self.errors.append(error)

    def wait_for_shared_trace(
        self, services: set[str], timeout: float = 20.0
    ) -> set[str]:
        deadline = time.time() + timeout
        while time.time() < deadline:
            with self._lock:
                if self.errors:
                    raise AssertionError(
                        f"Telemetry collector failed: {self.errors[0]}"
                    )
                traces = list(self.traces)
            trace_services: dict[str, set[str]] = {}
            for trace in traces:
                trace_services.setdefault(trace["trace_id"], set()).add(
                    trace["service_name"]
                )
            shared = {
                trace_id
                for trace_id, seen_services in trace_services.items()
                if services.issubset(seen_services)
            }
            if shared:
                return shared
            time.sleep(0.25)
        raise AssertionError(
            f"Did not observe a shared trace for services {sorted(services)}"
        )

    def wait_for_metric_names(
        self, service_name: str, expected_names: set[str], timeout: float = 20.0
    ) -> set[str]:
        deadline = time.time() + timeout
        while time.time() < deadline:
            with self._lock:
                if self.errors:
                    raise AssertionError(
                        f"Telemetry collector failed: {self.errors[0]}"
                    )
                metric_names = {
                    metric["name"]
                    for metric in self.metrics
                    if metric["service_name"] == service_name
                }
            if expected_names.issubset(metric_names):
                return metric_names
            time.sleep(0.25)
        raise AssertionError(
            f"Did not observe metrics {sorted(expected_names)} for service {service_name}"
        )


class _TelemetryHandler(BaseHTTPRequestHandler):
    store: _TelemetryStore

    def do_POST(self):
        content_length = int(self.headers.get("Content-Length", "0"))
        payload = self.rfile.read(content_length)
        try:
            if self.path == "/v1/traces":
                self.store.record_trace_payload(payload)
            elif self.path == "/v1/metrics":
                self.store.record_metric_payload(payload)
            else:
                self.send_error(404)
                return
        except Exception as exc:  # noqa: BLE001 - surfaced to the test via store.errors
            self.store.record_error(f"{self.path}: {exc}")
            self.send_error(500, explain=str(exc))
            return

        self.send_response(200)
        self.end_headers()

    def log_message(self, format, *args):
        return


@pytest.fixture(scope="session")
def bootable_oci_image_ref():
    """Push alpine to the local test registry; return its internal ref.

    Unlike busybox (see test_preflight_oci_image), its /bin/sh is a symlink,
    which the OverlayBD conversion keeps, so a VM can boot it.
    """
    tag = f"{REGISTRY_PUSH_URL}/test/alpine:latest"
    docker("pull", "alpine:latest")
    docker("tag", "alpine:latest", tag)
    docker("push", tag)
    return f"{REGISTRY_INTERNAL_URL}/test/alpine:latest"


@pytest.fixture(scope="session")
def _telemetry_store():
    if not _is_truthy(os.getenv("ENABLE_OTEL")):
        pytest.skip("Telemetry e2e requires ENABLE_OTEL=1")

    store = _TelemetryStore()
    server = ThreadingHTTPServer(("0.0.0.0", OTEL_TEST_PORT), _TelemetryHandler)
    server.RequestHandlerClass.store = store
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()

    try:
        yield store
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


@pytest.fixture
def telemetry_collector(_telemetry_store: _TelemetryStore) -> _TelemetryStore:
    _telemetry_store.reset()
    return _telemetry_store


@pytest.fixture(scope="session", autouse=True)
def ensure_host_registered():
    """Register the qarax-node host and initialize it before tests run.

    Returns the host's id. Tests that need a real node should use it instead
    of picking from list_hosts(): other tests register hosts with unreachable
    addresses (the API has no host delete), and the list is ordered by name,
    not by reachability.
    """
    client = Client(base_url=QARAX_URL, headers=AUTH_HEADERS)

    page = list_hosts.sync(client=client)
    if page is None:
        raise RuntimeError("Failed to list hosts")
    hosts = page.items

    last_error: str | None = None
    for address in _candidate_node_hosts():
        selected_host = next((h for h in hosts if h.address == address), None)
        host_id = selected_host.id if selected_host is not None else None

        if host_id is None:
            new_host = NewHost(
                name=f"e2e-node-{address.replace('.', '-').replace(':', '-')}",
                address=address,
                port=QARAX_NODE_PORT,
                host_user="root",
            )
            result = add_host.sync_detailed(client=client, body=new_host)
            if result.status_code.value == 201:
                host_id = uuid.UUID(result.parsed.strip())
            else:
                page = list_hosts.sync(client=client)
                if page is None:
                    raise RuntimeError(
                        "Failed to list hosts after registration attempt"
                    )
                hosts = page.items
                selected_host = next((h for h in hosts if h.address == address), None)
                host_id = selected_host.id if selected_host is not None else None

        if host_id is None:
            last_error = (
                f"Could not register or find a host at {address}:{QARAX_NODE_PORT}"
            )
            continue

        result = init_host.sync_detailed(host_id=host_id, client=client)
        if result.status_code.value == 200:
            return host_id

        last_error = (
            f"Failed to initialize host {host_id} at {address}:{QARAX_NODE_PORT}: "
            f"HTTP {result.status_code}"
        )

    raise RuntimeError(
        last_error or "Failed to initialize any candidate qarax-node host"
    )


def _register_and_init_host(client, address, port, name):
    """Register a host if not already present and initialize it. Returns host_id."""
    page = list_hosts.sync(client=client)
    if page is None:
        raise RuntimeError("Failed to list hosts")
    hosts = page.items

    existing = next((h for h in hosts if h.address == address), None)
    if existing is not None:
        host_id = existing.id
    else:
        new_host = NewHost(name=name, address=address, port=port, host_user="root")
        result = add_host.sync_detailed(client=client, body=new_host)
        if result.status_code.value == 201:
            host_id = uuid.UUID(result.parsed.strip())
        else:
            hosts = list_hosts.sync(client=client).items
            existing = next((h for h in hosts if h.address == address), None)
            if existing is None:
                raise RuntimeError(f"Could not register host at {address}:{port}")
            host_id = existing.id

    result = init_host.sync_detailed(host_id=host_id, client=client)
    if result.status_code.value != 200:
        raise RuntimeError(
            f"Failed to initialize host {host_id}: HTTP {result.status_code}"
        )
    return host_id


@pytest.fixture(scope="module")
def two_hosts():
    """Ensure both qarax-node instances are registered and initialized.

    Returns (host1_id, host2_id): host1 is the qarax-node service, host2 is
    qarax-node-2.
    """
    c = Client(base_url=QARAX_URL, headers=AUTH_HEADERS)
    host1_id = _register_and_init_host(
        c, QARAX_NODE_HOST, QARAX_NODE_PORT, "e2e-node-1"
    )
    host2_id = _register_and_init_host(
        c, QARAX_NODE_2_HOST, QARAX_NODE_2_PORT, "e2e-node-2"
    )
    return host1_id, host2_id


@pytest.fixture(scope="module")
def bootc_host_id():
    """
    Register a host for the bootc node VM, with BOOTC_NODE_LABEL and the SSH
    credentials deploys use, and remove it after the module so later tests
    don't schedule onto it.

    Retries host init until the VM's gRPC port answers (it may still be booting
    when the test suite starts), so node_version is populated. The address is
    a compose service name that only the control plane can resolve, so there
    is no probe from here.
    """
    if not _is_truthy(os.getenv("ENABLE_BOOTC_UPGRADE_E2E")):
        pytest.skip("bootc node e2e disabled (set ENABLE_BOOTC_UPGRADE_E2E=1 to run)")

    client = Client(base_url=QARAX_URL, headers=AUTH_HEADERS)
    result = add_host.sync_detailed(
        client=client,
        body=NewHost(
            name=f"bootc-vm-{uuid.uuid4().hex[:8]}",
            address=BOOTC_NODE_HOST,
            port=BOOTC_NODE_PORT,
            host_user="root",
            credential_ref="env://E2E_UPGRADE_SSH_PASSWORD",
            placement_labels=NewHostPlacementLabels.from_dict(BOOTC_NODE_LABEL),
        ),
    )
    assert result.status_code.value == 201, (
        f"Failed to register the bootc node host: HTTP {result.status_code}"
    )
    host_id = uuid.UUID(result.parsed.strip())

    # The VM may still be booting — retry init until gRPC is reachable.
    deadline = time.time() + BOOTC_NODE_BOOT_TIMEOUT_SECONDS
    while True:
        init_result = init_host.sync_detailed(host_id=host_id, client=client)
        if init_result.status_code.value == 200:
            break
        if time.time() >= deadline:
            pytest.fail(
                f"bootc-vm gRPC port did not become reachable within "
                f"{BOOTC_NODE_BOOT_TIMEOUT_SECONDS}s"
            )
        time.sleep(10)

    yield host_id
    delete_host.sync_detailed(host_id=host_id, client=client)


# Seconds each shard unit's tests took on a CI runner (Rust CI run
# 47658950132), for balancing E2E_SHARD groups. A unit is a module, or a test
# named here as module::function (all its parameters), which then runs apart
# from the rest of its module: only tests that share no module fixture or state
# with the others, and need no order, may be named. Only the balance depends on
# the seconds: a module missing here weighs the average, and each test still
# runs in one group.
SHARD_SECONDS = {
    "test_storage_types.py::test_a_host_boots_an_image_from_the_registry_before_it_has_it": 120,
    "test_storage_types.py::test_the_next_lazy_host_fetches_first_what_a_lazy_boot_read": 110,
    "test_sandboxes.py": 95,
    "test_vm_lifecycle.py": 75,
    "test_sandboxes.py::test_a_forking_sandbox_pool_fills_with_forks_of_its_seed": 64,
    "test_sandboxes.py::test_sandbox_fork_is_charged_the_memory_it_holds_of_its_own": 60,
    "test_ha_failover.py": 56,
    "test_hotplug.py": 43,
    "test_guest_networking.py": 41,
    "test_storage_types.py": 35,
    "test_sandboxes.py::test_sandbox_fork_with_cloud_init_has_a_seed_of_its_own": 34,
    "test_backups.py": 32,
    "test_snapshots.py": 30,
    "test_network.py": 24,
    "test_webui.py": 24,
    "test_disk_resize.py": 21,
    "test_sandboxes.py::test_a_forking_pool_keeps_a_seed_on_each_of_its_seed_hosts": 21,
    "test_live_migration.py": 20,
    "test_node_restart.py": 20,
    "test_firecracker.py": 13,
    "test_storage_safety.py": 13,
    "test_lifecycle_hooks.py": 8,
    "test_resize.py": 5,
    "test_cloud_init.py": 2,
    "test_auth.py": 1,
    "test_gpu_scheduling.py": 1,
    "test_numa.py": 1,
    "test_telemetry.py": 1,
    "test_transfers.py": 1,
}


def _uses_bootc_node(item) -> bool:
    return "bootc_host_id" in item.fixturenames


def _shard_unit(item) -> str:
    """The unit item is placed with: its test, when SHARD_SECONDS names it,
    else its module."""
    test = f"{item.path.name}::{item.originalname}"
    return test if test in SHARD_SECONDS else item.path.name


def _shard_units(units: set[str], index: int, count: int) -> set[str]:
    """The units in group `index` (0-based) of `count`: longest first, each
    to the group with the least so far."""
    average = sum(SHARD_SECONDS.values()) / len(SHARD_SECONDS)
    loads = [0.0] * count
    mine = set()
    for unit in sorted(units, key=lambda u: (-SHARD_SECONDS.get(u, average), u)):
        group = loads.index(min(loads))
        loads[group] += SHARD_SECONDS.get(unit, average)
        if group == index:
            mine.add(unit)
    return mine


def pytest_collection_modifyitems(config, items):
    """Keep only one CI shard's tests (E2E_SHARD); unset keeps them all.

    CI runs each shard on a stack of its own. E2E_SHARD=bootc keeps the tests
    on the bootc node VM, which only that shard's stack builds
    (run_e2e_tests.sh); E2E_SHARD=k/n keeps the k-th of n groups of the other
    tests, by unit (SHARD_SECONDS). A module stays whole but for the tests
    named there, so its fixtures and test order are those of a full run.
    """
    shard = os.getenv("E2E_SHARD")
    if not shard:
        return
    if shard == "bootc":
        keep = [item for item in items if _uses_bootc_node(item)]
    else:
        match = re.fullmatch(r"(\d+)/(\d+)", shard)
        if not match or not 1 <= int(match[1]) <= int(match[2]):
            raise pytest.UsageError(
                f"E2E_SHARD={shard!r}: expected bootc or k/n with 1 <= k <= n"
            )
        others = [item for item in items if not _uses_bootc_node(item)]
        mine = _shard_units(
            {_shard_unit(item) for item in others}, int(match[1]) - 1, int(match[2])
        )
        keep = [item for item in others if _shard_unit(item) in mine]
    kept = set(keep)
    config.hook.pytest_deselected(items=[item for item in items if item not in kept])
    items[:] = keep
