"""
E2E tests for a VM's console over its WebSocket: what is typed reaches the
guest and comes back, on the serial port or on the virtio console, with the
API token as a subprotocol as a browser sends it.
"""

import asyncio
import uuid

from websockets.asyncio.client import connect

from helpers import (
    QARAX_TEST_TOKEN,
    QARAX_URL,
    create_vm,
    start_vm,
)
from test_vm_run import (
    bootable_template,
    run_vm,
    vm_cleanup,
    wait_until_ready,
)

CONSOLE_DEADLINE_SECONDS = 90


async def test_console_with_token_subprotocol(client):
    """The console as a browser attaches to it: a browser can't set the
    Authorization header on a WebSocket, so the token goes as a subprotocol.
    What is typed reaches the guest and comes back: the guest's serial tty
    echoes it (qarax-node keeps its end of the PTY raw, so only the guest
    echoes). The test guest's console runs a script, not a shell, so echo is
    what it answers with."""
    vm_id = await create_vm(client, "test-console")
    try:
        await start_vm(client, vm_id)
        await assert_console_echoes(vm_id)
    finally:
        await client.post(f"/vms/{vm_id}/force-stop")
        await client.delete(f"/vms/{vm_id}")


async def assert_console_echoes(vm_id):
    """What is typed on the VM's console, attached to with the token as a
    subprotocol, reaches the guest and comes back."""
    url = QARAX_URL.replace("http", "ws", 1) + f"/v1/vms/{vm_id}/console/attach"
    token = QARAX_TEST_TOKEN.encode().hex()
    async with connect(
        url, subprotocols=["qarax.console", f"qarax.bearer.{token}"]
    ) as ws:
        assert ws.subprotocol == "qarax.console"
        marker = f"qarax-console-{uuid.uuid4().hex[:12]}".encode()
        output = b""
        deadline = asyncio.get_running_loop().time() + CONSOLE_DEADLINE_SECONDS
        while marker not in output:
            assert asyncio.get_running_loop().time() < deadline, (
                f"the guest didn't echo what was typed; the console said: {output[-800:]!r}"
            )
            # Again until the guest's console is open to take it.
            await ws.send(marker + b"\r")
            try:
                while marker not in output:
                    frame = await asyncio.wait_for(ws.recv(), timeout=3)
                    # A text frame is the server's: it couldn't attach.
                    assert isinstance(frame, bytes), frame
                    output += frame
            except TimeoutError:
                pass


async def test_console_on_the_virtio_console(client):
    """A Cloud Hypervisor guest whose kernel console is the virtio console
    (console=hvc0), as one booting an image has, has its serial port off:
    attaching reaches the virtio console instead."""
    async with (
        bootable_template(
            client, "cloud_hv", kernel_params="console=hvc0"
        ) as template_id,
        vm_cleanup(client) as made,
    ):
        created = await run_vm(client, f"test-hvc0-{uuid.uuid4().hex[:8]}", template_id)
        made.append(f"/vms/{created['vm_id']}")
        await wait_until_ready(client, created)
        await assert_console_echoes(created["vm_id"])
