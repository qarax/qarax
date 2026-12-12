"""
E2E tests for the web UI: the control-plane image serves its build at /ui, the
console connection the UI makes reaches a VM's console, on the serial port or
on the virtio console, and in a real
browser (headless Chromium) the UI signs in, creates, starts and deletes a VM,
takes a VM's snapshot and restores it from it, runs a VM of a template, runs a
command in it and deletes it, makes a VM from a VM template and deletes the
template, and creates a network and a storage pool, attaches each to a host,
detaches it and deletes it.
"""

import asyncio
import re
import uuid

import httpx2
import pytest
from playwright.async_api import Page, async_playwright, expect
from websockets.asyncio.client import connect

from helpers import (
    MIB,
    QARAX_TEST_TOKEN,
    QARAX_URL,
    create_vm,
    local_pool,
    start_vm,
    up_hosts,
)
from test_sandboxes import (
    bootable_sandbox_template,
    run_vm,
    sandbox_cleanup,
    wait_until_ready,
)

CONSOLE_DEADLINE_SECONDS = 90
# A start job boots the guest before the VM turns running.
START_DEADLINE_MS = 120_000


def test_ui_is_served():
    """The image ships the UI's build: any page under /ui is its index.html,
    which loads the build's hashed scripts, cached for good."""
    page = httpx2.get(f"{QARAX_URL}/ui/vms")
    assert page.status_code == 200
    assert page.headers["content-type"].startswith("text/html")
    script = re.search(r"/ui/_app/immutable/[^\"']+\.js", page.text)
    assert script, f"index.html names no script: {page.text[:500]}"

    asset = httpx2.get(f"{QARAX_URL}{script.group(0)}")
    assert asset.status_code == 200
    assert "immutable" in asset.headers["cache-control"]


async def test_console_with_token_subprotocol(client):
    """The console as the UI attaches to it: a browser can't set the
    Authorization header on a WebSocket, so the token goes as a subprotocol.
    What is typed reaches the guest and comes back: the guest's serial tty
    echoes it (qarax-node keeps its end of the PTY raw, so only the guest
    echoes). The test guest's console runs a script, not a shell, so echo is
    what it answers with."""
    vm_id = await create_vm(client, "test-webui-console")
    try:
        await start_vm(client, vm_id)
        await assert_console_echoes(vm_id)
    finally:
        await client.post(f"/vms/{vm_id}/force-stop")
        await client.delete(f"/vms/{vm_id}")


async def assert_console_echoes(vm_id):
    """What is typed on the VM's console, as the UI attaches to it, reaches
    the guest and comes back."""
    url = QARAX_URL.replace("http", "ws", 1) + f"/v1/vms/{vm_id}/console/attach"
    token = QARAX_TEST_TOKEN.encode().hex()
    async with connect(
        url, subprotocols=["qarax.console", f"qarax.bearer.{token}"]
    ) as ws:
        assert ws.subprotocol == "qarax.console"
        marker = f"qarax-ui-{uuid.uuid4().hex[:12]}".encode()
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
        bootable_sandbox_template(
            client, "cloud_hv", kernel_params="console=hvc0"
        ) as template_id,
        sandbox_cleanup(client) as made,
    ):
        created = await run_vm(client, f"test-hvc0-{uuid.uuid4().hex[:8]}", template_id)
        made.append(f"/vms/{created['vm_id']}")
        await wait_until_ready(client, created)
        await assert_console_echoes(created["vm_id"])


@pytest.fixture
async def page():
    """A signed-in browser page on the UI."""
    async with async_playwright() as playwright:
        browser = await playwright.chromium.launch()
        try:
            # Wide enough for PatternFly to keep the sidebar beside the page.
            page = await browser.new_page(viewport={"width": 1400, "height": 1000})
            await page.goto(f"{QARAX_URL}/ui/")
            await page.get_by_label("API token").fill(QARAX_TEST_TOKEN)
            await page.get_by_role("button", name="Sign in").click()
            await expect(page.get_by_role("heading", name="Overview")).to_be_visible()
            yield page
        finally:
            await browser.close()


async def test_browser_pages_load(page: Page):
    """Each section of the sidebar, and a host's own page, loads what it shows
    from the API, in the browser, without an error."""
    sections = [
        "Virtual machines",
        "VM templates",
        "Hosts",
        "Networks",
        "Storage pools",
        "Overview",
    ]
    for section in sections:
        await (
            page.get_by_role("navigation", name="Global")
            .get_by_role("link", name=section)
            .click()
        )
        await expect(page.get_by_role("heading", level=1, name=section)).to_be_visible()
        # Loaded: no "Loading ..." spinner left, and no "Couldn't load ..." alert.
        await expect(
            page.get_by_role("progressbar", name=re.compile("^Loading"))
        ).to_have_count(0)
        await expect(
            page.get_by_role("alert").filter(has_text="Couldn't load")
        ).to_have_count(0)

    nav = page.get_by_role("navigation", name="Global")
    await nav.get_by_role("link", name="Hosts").click()
    host = page.get_by_role("table", name="Hosts").get_by_role("link").first
    name = await host.inner_text()
    await host.click()
    await expect(page.get_by_role("heading", level=1, name=name)).to_be_visible()
    await expect(page.get_by_role("heading", level=2, name="Capacity")).to_be_visible()
    await expect(
        page.get_by_role("alert").filter(has_text="Couldn't load")
    ).to_have_count(0)


async def test_browser_create_start_delete_vm(page: Page, client):
    """A VM's life through the UI: the create form makes it, its page starts
    it and follows it to running, and Delete, once confirmed, removes it."""
    name = f"test-webui-browser-{uuid.uuid4().hex[:8]}"
    try:
        nav = page.get_by_role("navigation", name="Global")
        await nav.get_by_role("link", name="Virtual machines").click()
        await page.get_by_role("link", name="Create VM").click()

        # By accessible name: a required field's label text also has its asterisk.
        await page.get_by_role("textbox", name="Name", exact=True).fill(name)
        # The control plane's default kernel and initramfs, as the other tests boot.
        await page.get_by_role("radio", name="A kernel").check()
        await page.get_by_role("spinbutton", name="vCPUs").fill("1")
        await page.get_by_role("spinbutton", name="Memory", exact=True).fill("256")
        await page.get_by_role("combobox", name="Memory unit").select_option("MiB")
        await page.get_by_role("button", name="Create", exact=True).click()

        await expect(page).to_have_url(re.compile(r"/ui/vms/[0-9a-f-]{36}$"))
        await expect(page.get_by_role("heading", level=1, name=name)).to_be_visible()
        await expect(page.get_by_text("Created", exact=True)).to_be_visible()

        await page.get_by_role("button", name="Start", exact=True).click()
        await expect(page.get_by_text("Running", exact=True)).to_be_visible(
            timeout=START_DEADLINE_MS
        )

        await page.get_by_role("button", name="Delete", exact=True).click()
        dialog = page.get_by_role("dialog", name=f"Delete {name}?")
        await dialog.get_by_role("button", name="Delete", exact=True).click()
        await expect(page).to_have_url(re.compile(r"/ui/vms$"))
        await expect(page.get_by_role("link", name=name, exact=True)).to_have_count(0)
        assert not await named(client, "vms", name), (
            f"{name} is still there after Delete"
        )
    finally:
        for vm in await named(client, "vms", name):
            await client.delete(f"/vms/{vm['id']}")


async def test_browser_vm_snapshot_restore(page: Page, client):
    """A VM's Storage tab: it lists the VM's disks (none, for a VM booted
    from a kernel), takes a snapshot of the running VM, restores the stopped
    VM from it to running, and deletes it once confirmed."""
    suffix = uuid.uuid4().hex[:8]
    name = f"test-webui-snapshot-{suffix}"
    snapshot = f"before-{suffix}"
    up = await up_hosts(client)
    assert up, "Expected at least one UP host"
    # Snapshots go to an active pool that isn't OverlayBD.
    pool_id = await local_pool(
        client,
        f"test-webui-snapshots-{suffix}",
        "/var/lib/qarax/snapshots",
        [up[0]["id"]],
    )
    try:
        await start_vm(client, await create_vm(client, name))

        nav = page.get_by_role("navigation", name="Global")
        await nav.get_by_role("link", name="Virtual machines").click()
        # In the VM list: until the page changes, the overview's recent
        # changes link the VM once per status change.
        await (
            page.get_by_role("table", name="Virtual machines")
            .get_by_role("link", name=name, exact=True)
            .click()
        )
        await page.get_by_role("tab", name="Storage").click()
        await expect(page.get_by_text("None: it boots from a kernel")).to_be_visible()
        await expect(
            page.get_by_role("alert").filter(has_text="Couldn't load")
        ).to_have_count(0)

        await page.get_by_role("textbox", name="Snapshot name").fill(snapshot)
        await page.get_by_role("button", name="Take snapshot").click()
        snapshots = page.get_by_role("table", name="Snapshots")
        await expect(
            snapshots.get_by_role("row", name=re.compile(snapshot))
        ).to_contain_text("Ready", timeout=START_DEADLINE_MS)

        await page.get_by_role("button", name="Stop", exact=True).click()
        restore = page.get_by_role("button", name=f"Restore from {snapshot}")
        await expect(restore).to_be_visible(timeout=START_DEADLINE_MS)
        await restore.click()
        dialog = page.get_by_role("dialog", name=f"Restore {name} from {snapshot}?")
        await dialog.get_by_role("button", name="Restore", exact=True).click()
        await expect(page.get_by_text("Running", exact=True)).to_be_visible(
            timeout=START_DEADLINE_MS
        )
        await expect(page.get_by_role("alert")).to_have_count(0)

        await page.get_by_role("button", name=f"Delete {snapshot}").click()
        dialog = page.get_by_role("dialog", name=f"Delete {snapshot}?")
        await dialog.get_by_role("button", name="Delete", exact=True).click()
        await expect(page.get_by_text("None yet.")).to_be_visible()
    finally:
        for vm in await named(client, "vms", name):
            await client.post(f"/vms/{vm['id']}/force-stop")
            await client.delete(f"/vms/{vm['id']}")
        await client.delete(f"/storage-pools/{pool_id}")


async def test_browser_runs_a_vm_of_a_template_and_a_command_in_it(page: Page, client):
    """A VM run from a template, through the UI: the run form makes it, its
    page follows it until it takes commands and runs one in it, showing what
    the command printed, and Delete, once confirmed, removes it."""
    suffix = uuid.uuid4().hex[:8]
    name = f"test-webui-run-{suffix}"
    # The control plane's default kernel and initramfs, whose init answers as
    # the guest agent.
    template_id = await client.post(
        "/vm-templates",
        json={
            "name": f"test-webui-run-template-{suffix}",
            "hypervisor": "cloud_hv",
            "boot_vcpus": 1,
            "memory_size": 256 * MIB,
        },
        expect=201,
    )
    try:
        nav = page.get_by_role("navigation", name="Global")
        await nav.get_by_role("link", name="Virtual machines").click()
        await page.get_by_role("link", name="Run from a template").click()

        await page.get_by_role("combobox", name="Template").select_option(
            label=f"test-webui-run-template-{suffix}"
        )
        await page.get_by_role("textbox", name="Name", exact=True).fill(name)
        await page.get_by_role("button", name="Run", exact=True).click()

        await expect(page).to_have_url(re.compile(r"/ui/vms/[0-9a-f-]{36}\?run="))
        await expect(page.get_by_role("heading", level=1, name=name)).to_be_visible()
        await page.get_by_role("tab", name="Commands").click()

        # The box is there once the VM's guest agent answers.
        command = page.get_by_role("textbox", name="Command")
        await expect(command).to_be_visible(timeout=START_DEADLINE_MS)
        await command.fill("echo ui-$((6 * 7)); echo to-stderr >&2; exit 3")
        await page.get_by_role("button", name="Run", exact=True).click()
        # The shell ran it: the arithmetic is done, its output has what it
        # wrote to stdout and to stderr, in the order it wrote them (the
        # match reads the line break as a space), and the exit code shows.
        await expect(page.get_by_text("Exit code 3", exact=True)).to_be_visible()
        await expect(page.get_by_text("ui-42 to-stderr", exact=True)).to_be_visible()

        await page.get_by_role("button", name="Delete", exact=True).click()
        dialog = page.get_by_role("dialog", name=f"Delete {name}?")
        await dialog.get_by_role("button", name="Delete", exact=True).click()
        await expect(page).to_have_url(re.compile(r"/ui/vms$"))
        await expect(page.get_by_role("link", name=name, exact=True)).to_have_count(0)
        assert not await named(client, "vms", name), (
            f"{name} is still there after Delete"
        )
    finally:
        for vm in await named(client, "vms", name):
            await client.delete(f"/vms/{vm['id']}")
        await client.delete(f"/vm-templates/{template_id}")


async def test_browser_vm_from_template(page: Page, client):
    """A template's page leads to the create form with the template picked;
    the VM gets the template's size and hypervisor without the form setting
    them, and Delete, once confirmed, removes the template."""
    suffix = uuid.uuid4().hex[:8]
    template_name = f"test-webui-template-{suffix}"
    vm_name = f"test-webui-from-template-{suffix}"
    template_id = await client.post(
        "/vm-templates",
        json={
            "name": template_name,
            "hypervisor": "cloud_hv",
            "boot_vcpus": 2,
            "memory_size": 384 * MIB,
        },
        expect=201,
    )
    try:
        nav = page.get_by_role("navigation", name="Global")
        await nav.get_by_role("link", name="VM templates").click()
        await page.get_by_role("link", name=template_name, exact=True).click()
        await expect(
            page.get_by_role("heading", level=1, name=template_name)
        ).to_be_visible()

        await page.get_by_role("link", name="Create VM").click()
        await expect(page.get_by_role("combobox", name="Template")).to_have_value(
            template_id
        )
        await expect(page.get_by_role("radio", name="Its template")).to_be_checked()
        await page.get_by_role("textbox", name="Name", exact=True).fill(vm_name)
        await page.get_by_role("button", name="Create", exact=True).click()
        await expect(page.get_by_role("heading", level=1, name=vm_name)).to_be_visible()

        [vm] = await named(client, "vms", vm_name)
        assert (vm["hypervisor"], vm["boot_vcpus"], vm["memory_size"]) == (
            "cloud_hv",
            2,
            384 * MIB,
        ), vm

        await nav.get_by_role("link", name="VM templates").click()
        await page.get_by_role("link", name=template_name, exact=True).click()
        await page.get_by_role("button", name="Delete", exact=True).click()
        await (
            page.get_by_role("dialog", name=f"Delete {template_name}?")
            .get_by_role("button", name="Delete", exact=True)
            .click()
        )
        await expect(page).to_have_url(re.compile(r"/ui/templates$"))
        await expect(
            page.get_by_role("link", name=template_name, exact=True)
        ).to_have_count(0)
    finally:
        for vm in await named(client, "vms", vm_name):
            await client.delete(f"/vms/{vm['id']}")
        # 404 once the test has deleted it through the UI.
        response = await client.http.delete(f"/vm-templates/{template_id}")
        assert response.status_code in (204, 404), response.text


async def test_browser_network_and_storage_pool(page: Page, client):
    """A network and a local storage pool made from their forms, attached to
    a host from their pages, detached and deleted once confirmed."""
    suffix = uuid.uuid4().hex[:6]
    host = (await up_hosts(client))[0]["name"]
    network = f"test-webui-net-{suffix}"
    pool = f"test-webui-pool-{suffix}"
    third_octet = int(suffix, 16) % 250
    nav = page.get_by_role("navigation", name="Global")
    try:
        await nav.get_by_role("link", name="Networks").click()
        await page.get_by_role("link", name="Create network").click()
        await page.get_by_role("textbox", name="Name", exact=True).fill(network)
        await page.get_by_role("textbox", name="Subnet").fill(
            f"10.231.{third_octet}.0/24"
        )
        await page.get_by_role("textbox", name="Gateway").fill(
            f"10.231.{third_octet}.1"
        )
        await page.get_by_role("button", name="Create", exact=True).click()
        await expect(page.get_by_role("heading", level=1, name=network)).to_be_visible()

        await page.get_by_role("combobox", name="Host").select_option(label=host)
        # Linux keeps interface names to 15 characters.
        await page.get_by_role("textbox", name="Bridge").fill(f"qbw{suffix}")
        await page.get_by_role("button", name="Attach", exact=True).click()
        hosts_table = page.get_by_role("table", name="Hosts")
        await expect(hosts_table.get_by_role("link", name=host)).to_be_visible()
        await page.get_by_role("button", name=f"Detach from {host}").click()
        await (
            page.get_by_role("dialog", name=f"Detach {network} from {host}?")
            .get_by_role("button", name="Detach", exact=True)
            .click()
        )
        await expect(page.get_by_text("No host carries it yet")).to_be_visible()
        await page.get_by_role("button", name="Delete", exact=True).click()
        await (
            page.get_by_role("dialog", name=f"Delete {network}?")
            .get_by_role("button", name="Delete", exact=True)
            .click()
        )
        await expect(page).to_have_url(re.compile(r"/ui/networks$"))
        assert not await named(client, "networks", network), (
            f"{network} is still there after Delete"
        )

        await nav.get_by_role("link", name="Storage pools").click()
        await page.get_by_role("link", name="Create storage pool").click()
        await page.get_by_role("textbox", name="Name", exact=True).fill(pool)
        await page.get_by_role("textbox", name="Directory").fill(
            f"/var/lib/qarax/test-webui-{suffix}"
        )
        await page.get_by_role("button", name="Create", exact=True).click()
        await expect(page.get_by_role("heading", level=1, name=pool)).to_be_visible()

        await page.get_by_role("combobox", name="Host to attach").select_option(
            label=host
        )
        await page.get_by_role("button", name="Attach", exact=True).click()
        await expect(
            page.get_by_role("table", name="Hosts").get_by_role("link", name=host)
        ).to_be_visible()
        await page.get_by_role("button", name=f"Detach from {host}").click()
        await (
            page.get_by_role("dialog", name=f"Detach {pool} from {host}?")
            .get_by_role("button", name="Detach", exact=True)
            .click()
        )
        await expect(page.get_by_text("No host can use it yet.")).to_be_visible()
        await page.get_by_role("button", name="Delete", exact=True).click()
        await (
            page.get_by_role("dialog", name=f"Delete {pool}?")
            .get_by_role("button", name="Delete", exact=True)
            .click()
        )
        await expect(page).to_have_url(re.compile(r"/ui/storage$"))
        assert not await named(client, "storage-pools", pool), (
            f"{pool} is still there after Delete"
        )
    finally:
        for leftover in await named(client, "networks", network):
            await client.delete(f"/networks/{leftover['id']}")
        for leftover in await named(client, "storage-pools", pool):
            await client.delete(f"/storage-pools/{leftover['id']}")


async def named(client, collection, name):
    """The VMs, networks or storage pools of a name, in the first
    1000 of their list."""
    items = (await client.get(f"/{collection}?limit=1000"))["items"]
    return [item for item in items if item["name"] == name]
