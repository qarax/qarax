import asyncio
import subprocess
import uuid

import pytest

from helpers import (
    compose_container,
    create_vm,
    docker,
    get_host,
    isolated_network,
    start_vm,
    up_hosts,
)


def _answered(result):
    return result.returncode == 0 and "0% packet loss" in result.stdout


def _blocked(result):
    # The SSH session to the VM worked and ping itself reported every probe
    # lost, not that anything exited non-zero.
    return "100% packet loss" in result.stdout


async def _ping_until(done, container, vm_ip, target, attempts, interval=2, timeout=20):
    """Ping target three times from the VM at vm_ip until done(result), at
    most attempts times; return the last result.

    The isolated networks are bridges inside the qarax-node containers, so the
    test runner can't route to a VM: SSH runs from the node container that
    runs it. busybox ping waits 10s for a reply after its last probe, so an
    unanswered ping needs ~12s to print its statistics.
    """
    # Clear any stale known_hosts entry for this IP to avoid key mismatch errors.
    # ssh-keygen is not available in the container (only dropbear), so use sed.
    docker(
        "exec",
        container,
        "sh",
        "-c",
        f"sed -i '/{vm_ip}/d' /root/.ssh/known_hosts 2>/dev/null || true",
    )
    cmd = ["docker", "exec", container, "dbclient", "-y", "-i", "/root/.ssh/id_rsa"]
    cmd += [f"root@{vm_ip}", "ping", "-c", "3", target]
    for _ in range(attempts):
        try:
            result = await asyncio.to_thread(
                subprocess.run, cmd, capture_output=True, text=True, timeout=timeout
            )
        except subprocess.TimeoutExpired as exc:
            # TimeoutExpired carries raw bytes even with text=True.
            result = subprocess.CompletedProcess(
                cmd,
                returncode=124,
                stdout=(exc.stdout or b"").decode(errors="replace"),
                stderr=(exc.stderr or b"ping timed out").decode(errors="replace"),
            )
        if done(result):
            break
        await asyncio.sleep(interval)
    return result


def _bridge_exists(container, bridge_name):
    return (
        docker(
            "exec", container, "ip", "link", "show", bridge_name, check=False
        ).returncode
        == 0
    )


async def _vm_ip(client, net_id, vm_id):
    """The address network net_id allocated VM vm_id."""
    ips = await client.get(f"/networks/{net_id}/ips")
    vm_ips = [a["ip_address"].split("/")[0] for a in ips if a.get("vm_id") == vm_id]
    assert vm_ips, f"No IP allocated for VM {vm_id} on network {net_id}"
    return vm_ips[0]


async def test_network_crud(client):
    """Test creating, listing, and deleting a network."""
    net_id = await client.post(
        "/networks",
        json={
            "name": "e2e-net-crud",
            "subnet": "10.88.0.0/24",
            "gateway": "10.88.0.1",
            "type": "isolated",
        },
        expect=201,
    )
    try:
        net = await client.get(f"/networks/{net_id}")
        assert net["name"] == "e2e-net-crud"
        assert net["subnet"] == "10.88.0.0/24"

        nets = (await client.get("/networks"))["items"]
        assert any(n["id"] == net["id"] for n in nets)
    finally:
        await client.delete(f"/networks/{net_id}")

    await client.get(f"/networks/{net_id}", expect=404)


async def test_deleting_an_attached_network_removes_its_bridge(
    client, ensure_host_registered
):
    """Deleting a network detaches it from its hosts first, so no bridge,
    DHCP server or NAT rule is left behind on the node."""
    test_id = uuid.uuid4().hex[:6]
    bridge_name = f"br87{test_id}"
    host = await get_host(client, ensure_host_registered)
    container = compose_container(host["address"])
    net_id = await client.post(
        "/networks",
        json={
            "name": f"e2e-net-del-{test_id}",
            "subnet": "10.87.0.0/24",
            "gateway": "10.87.0.1",
            "type": "isolated",
        },
        expect=201,
    )
    try:
        await client.post(
            f"/networks/{net_id}/hosts",
            json={"host_id": host["id"], "bridge_name": bridge_name},
            expect=204,
        )
        attached = await client.get(f"/networks/{net_id}/hosts")
        assert [(a["host_id"], a["bridge_name"]) for a in attached] == [
            (host["id"], bridge_name)
        ]
        assert _bridge_exists(container, bridge_name)

        await client.delete(f"/networks/{net_id}")
        assert not _bridge_exists(container, bridge_name), (
            f"bridge {bridge_name} is still on {host['name']} after the network was deleted"
        )
    finally:
        # 404 once the test has deleted it.
        response = await client.http.delete(f"/networks/{net_id}")
        assert response.status_code in (204, 404), response.text


async def test_host_init_recreates_lost_network_bridges(client, ensure_host_registered):
    """A reboot loses a node's bridges; host init re-creates the networks the
    host is attached to."""
    test_id = uuid.uuid4().hex[:6]
    bridge_name = f"br86{test_id}"
    host = await get_host(client, ensure_host_registered)
    container = compose_container(host["address"])
    net_id = await client.post(
        "/networks",
        json={
            "name": f"e2e-net-reinit-{test_id}",
            "subnet": "10.86.0.0/24",
            "gateway": "10.86.0.1",
            "type": "isolated",
        },
        expect=201,
    )
    try:
        await client.post(
            f"/networks/{net_id}/hosts",
            json={"host_id": host["id"], "bridge_name": bridge_name},
            expect=204,
        )
        docker("exec", container, "ip", "link", "delete", bridge_name)

        await client.post(f"/hosts/{host['id']}/init")

        # Init re-attaches networks in the background.
        for _ in range(60):
            if _bridge_exists(container, bridge_name):
                break
            await asyncio.sleep(0.5)
        else:
            pytest.fail(
                f"bridge {bridge_name} was not re-created on {host['name']} by host init"
            )
        addrs = docker(
            "exec", container, "ip", "-4", "addr", "show", bridge_name
        ).stdout
        assert "10.86.0.1/24" in addrs, addrs
    finally:
        await client.delete(f"/networks/{net_id}")


async def test_vm_with_network(client, ensure_host_registered):
    """Test creating a VM attached to a network, assigning IP, and checking connectivity via SSH."""
    test_id = uuid.uuid4().hex[:8]
    # Attach to one deterministic host to avoid cross-node network drift.
    host = await get_host(client, ensure_host_registered)
    async with isolated_network(client, test_id, [host], 99) as net_id:
        vm_id = await create_vm(client, f"test-vm-{test_id}", network_id=net_id)
        try:
            vm = await start_vm(client, vm_id)
            assert vm["host_id"] == host["id"]
            vm_ip = await _vm_ip(client, net_id, vm_id)

            # Connect via SSH and check ping to gateway, which answers at once:
            # an attempt needs far less than an unanswered ping's 20s.
            result = await _ping_until(
                _answered,
                compose_container(host["address"]),
                vm_ip,
                "10.99.0.1",
                attempts=20,
                timeout=5,
            )
            if not _answered(result):
                console = await client.http.get(f"/vms/{vm_id}/console")
                pytest.fail(
                    f"Failed to establish SSH connection and ping gateway: {result}\n"
                    f"--- VM CONSOLE LOG (HTTP {console.status_code}) ---\n{console.text}"
                )
        finally:
            await client.delete(f"/vms/{vm_id}")


async def test_vpc_routing_and_security_group_updates(client, ensure_host_registered):
    test_id = uuid.uuid4().hex[:8]
    primary_host = await get_host(client, ensure_host_registered)
    secondary_host = next(
        (h for h in await up_hosts(client) if h["id"] != primary_host["id"]), None
    )
    if secondary_host is None:
        pytest.skip("Cross-host VPC test requires at least two UP hosts")

    # Two networks of one VPC, a and b, each on one of the hosts with a VM.
    hosts = (primary_host, secondary_host)
    net_ids = []
    vm_ids = []
    sg_id = None
    try:
        for n, side in enumerate("ab", 1):
            net_id = await client.post(
                "/networks",
                json={
                    "name": f"e2e-vpc-{side}-{test_id}",
                    "subnet": f"10.121.{n}.0/24",
                    "gateway": f"10.121.{n}.1",
                    "vpc_name": f"e2e-vpc-{test_id}",
                    "type": "isolated",
                },
                expect=201,
            )
            net_ids.append(net_id)
        for side, net_id, host in zip("ab", net_ids, hosts):
            await client.post(
                f"/networks/{net_id}/hosts",
                json={"host_id": host["id"], "bridge_name": f"qvp{side}{test_id[:6]}"},
                expect=204,
            )
        for n, net_id in enumerate(net_ids, 1):
            vm_ids.append(
                await create_vm(client, f"e2e-vpc-vm{n}-{test_id}", network_id=net_id)
            )
        for vm_id, host in zip(vm_ids, hosts):
            vm = await start_vm(client, vm_id)
            assert vm["host_id"] == host["id"]

        vm1_ip, vm2_ip = [await _vm_ip(client, n, v) for n, v in zip(net_ids, vm_ids)]
        ssh_container = compose_container(primary_host["address"])

        result = await _ping_until(
            _answered, ssh_container, vm1_ip, vm2_ip, attempts=15
        )
        assert _answered(result), (
            f"Expected cross-host VPC routing from vm1 to vm2 before any security group: {result}"
        )

        sg_id = await client.post(
            "/security-groups",
            json={
                "name": f"e2e-sg-{test_id}",
                "description": "deny ingress until allowed",
            },
            expect=201,
        )
        await client.post(
            f"/vms/{vm_ids[1]}/security-groups",
            json={"security_group_id": sg_id},
            expect=204,
        )
        result = await _ping_until(
            _blocked, ssh_container, vm1_ip, vm2_ip, attempts=10, interval=1
        )
        assert _blocked(result), (
            f"Expected the attached security group to block ingress: {result}"
        )

        await client.post(
            f"/security-groups/{sg_id}/rules",
            json={
                "direction": "ingress",
                "protocol": "icmp",
                "peer": {"cidr": "10.121.1.0/24"},
            },
            expect=201,
        )
        result = await _ping_until(
            _answered, ssh_container, vm1_ip, vm2_ip, attempts=15
        )
        assert _answered(result), (
            f"Expected the ICMP ingress rule to restore connectivity: {result}"
        )
    finally:
        for vm_id in vm_ids:
            await client.delete(f"/vms/{vm_id}")
        # Deleting a network detaches it from its hosts.
        for net_id in net_ids:
            await client.delete(f"/networks/{net_id}")
        if sg_id is not None:
            await client.delete(f"/security-groups/{sg_id}")
