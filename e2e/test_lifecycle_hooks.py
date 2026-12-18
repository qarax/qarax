"""Lifecycle hooks: webhooks that fire on VM status changes, received by a
webhook server the test runs."""

import hashlib
import hmac
import json
import os
import platform
import subprocess
import time
import uuid
from http.server import BaseHTTPRequestHandler, HTTPServer
from threading import Thread

import pytest

from helpers import create_vm, docker, start_vm, wait_for_status


def _default_webhook_host():
    """Return a host address reachable from Docker Compose services."""
    if platform.system() != "Linux":
        return "host.docker.internal"

    for network in ("e2e_default", "bridge"):
        try:
            result = docker("network", "inspect", network)
            config = json.loads(result.stdout)[0]["IPAM"]["Config"]
            gateway = config[0].get("Gateway")
            if gateway:
                return gateway
        except (
            subprocess.CalledProcessError,
            json.JSONDecodeError,
            IndexError,
            KeyError,
        ):
            continue

    return "172.17.0.1"


class WebhookCollector:
    """The deliveries the webhook server received: (payload, raw body,
    X-Qarax-Signature header)."""

    def __init__(self):
        self.deliveries = []

    def wait_for_transitions(self, vm_id, transitions, timeout=20):
        """Wait until deliveries for `vm_id` cover every "previous→new" status
        change in `transitions`; return that VM's deliveries."""
        deadline = time.time() + timeout
        while True:
            mine = [d for d in list(self.deliveries) if d[0].get("vm_id") == vm_id]
            seen = {
                f"{p.get('previous_status')}→{p.get('new_status')}" for p, _, _ in mine
            }
            if transitions <= seen:
                return mine
            if time.time() >= deadline:
                raise TimeoutError(
                    f"Expected webhooks for VM {vm_id} for {sorted(transitions)}, "
                    f"got {sorted(seen)} after {timeout}s"
                )
            time.sleep(0.5)


collector = WebhookCollector()


class WebhookHandler(BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        collector.deliveries.append(
            (json.loads(body), body, self.headers.get("X-Qarax-Signature"))
        )
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b"ok")

    def log_message(self, format, *args):
        pass  # Suppress request logging


@pytest.fixture(scope="module")
def webhook_url():
    """Start a mock webhook server; return its URL as the qarax container
    reaches it (WEBHOOK_HOST, or the Docker network's gateway)."""
    server = HTTPServer(("0.0.0.0", 0), WebhookHandler)
    thread = Thread(target=server.serve_forever, daemon=True)
    thread.start()
    webhook_host = os.getenv("WEBHOOK_HOST") or _default_webhook_host()
    yield f"http://{webhook_host}:{server.server_address[1]}/webhook"
    server.shutdown()


class TestHookExecution:
    """Hooks fire on VM status changes (requires KVM)."""

    async def test_hook_fires_on_vm_lifecycle(self, client, webhook_url):
        """Create a global hook, run a VM lifecycle, and verify webhooks are received."""
        hook_id = await client.post(
            "/hooks",
            json={
                "name": f"e2e-hook-{uuid.uuid4().hex[:8]}",
                "url": webhook_url,
                "scope": "global",
            },
            expect=201,
        )
        vm_id = None
        try:
            vm_id = await create_vm(client, f"hook-test-{uuid.uuid4().hex[:8]}")
            await start_vm(client, vm_id)
            await client.post(f"/vms/{vm_id}/stop")
            await wait_for_status(client, vm_id, "shutdown")

            # The hook is global, so only count deliveries for this test's VM.
            # hook_executor polls every 2s.
            deliveries = collector.wait_for_transitions(
                vm_id, {"pending→running", "running→shutdown"}
            )
            for payload, _, _ in deliveries:
                assert payload["event"] == "vm.status_changed"
                assert "previous_status" in payload
                assert "timestamp" in payload

            executions = [
                e
                for e in (await client.get(f"/hooks/{hook_id}/executions"))["items"]
                if e["vm_id"] == vm_id
            ]
            delivered = {
                e["new_status"] for e in executions if e["status"] == "delivered"
            }
            assert {"running", "shutdown"} <= delivered, executions
            # The successful delivery itself counts as an attempt.
            assert all(
                e["attempt_count"] >= 1
                for e in executions
                if e["status"] == "delivered"
            ), executions
        finally:
            if vm_id is not None:
                await client.delete(f"/vms/{vm_id}")
            await client.delete(f"/hooks/{hook_id}")

    async def test_tag_hook_signs_every_status_change_through_delete(
        self, client, webhook_url
    ):
        """A hook scoped to a tag delivers each status change of a VM with the
        tag, its deletion included, signed with the hook's secret: X-Qarax-Signature
        is sha256=<HMAC-SHA256 of the body>."""
        tag = f"e2e-hook-tag-{uuid.uuid4().hex[:8]}"
        secret = b"e2e-hook-secret"
        hook_id = await client.post(
            "/hooks",
            json={
                "name": tag,
                "url": webhook_url,
                "scope": "tag",
                "scope_value": tag,
                "secret": secret.decode(),
            },
            expect=201,
        )
        try:
            vm_id = await create_vm(client, tag, tags=[tag])
            try:
                await start_vm(client, vm_id)
                for action in ("pause", "resume", "stop"):
                    await client.post(f"/vms/{vm_id}/{action}")
            finally:
                await client.delete(f"/vms/{vm_id}")

            deliveries = collector.wait_for_transitions(
                vm_id,
                {
                    "created→pending",
                    "pending→running",
                    "running→paused",
                    "paused→running",
                    "running→shutdown",
                    "shutdown→deleted",
                },
            )
            for payload, body, signature in deliveries:
                expected = (
                    "sha256=" + hmac.new(secret, body, hashlib.sha256).hexdigest()
                )
                assert signature == expected, payload
                assert tag in payload["tags"], payload
        finally:
            await client.delete(f"/hooks/{hook_id}")
