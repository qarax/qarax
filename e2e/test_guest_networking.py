"""Guest networking on one node: DHCP, DNS, filtering between VMs, egress by
hostname, secrets, and isolation between VPCs.

The guests boot the test initramfs; commands run in them over SSH from the
node that hosts them (guest-ssh), since guest subnets are only routable there.
Those that fetch over TLS boot Alpine, with the guest agent.
"""

import asyncio
import contextlib
import re
import subprocess
import time
import uuid

import pytest

from helpers import (
    COMPOSE_PROJECT,
    MIB,
    compose_container,
    create_vm,
    docker,
    exec_when_ready,
    start_vm,
    wait_for_job,
)

GUEST_READY_TIMEOUT = 60
# The names of https_site.
ALLOWED_SITE = "allowed.e2e.test"
OTHER_SITE = "other.e2e.test"
# The name of secret_site.
SECRET_SITE = "secrets.e2e.test"


def _result(cmd, output, returncode):
    return subprocess.CompletedProcess(cmd, returncode, stdout=output, stderr="")


class GuestNetwork:
    """An isolated network on one UP host, in VPC vpc if given, with the VMs
    and security groups a test makes on it. Everything is deleted when the
    test ends."""

    def __init__(self, client, subnet, gateway, vpc):
        self.client = client
        self.subnet = subnet
        self.gateway = gateway
        self.vpc = vpc
        self.name = f"e2e-guestnet-{uuid.uuid4().hex[:8]}"
        self.network_id = None
        # Set once the network is attached to the host.
        self.host_id = None
        self.node = None
        self.vm_ids = []
        self.sg_ids = []

    async def create(self):
        hosts = (await self.client.get("/hosts"))["items"]
        host = next(
            (
                h
                for h in hosts
                if h["status"] == "up" and h["address"].startswith("qarax-node")
            ),
            None,
        )
        assert host, "needs an UP qarax-node host"
        self.node = compose_container(host["address"])

        self.network_id = await self.client.post(
            "/networks",
            json={
                "name": self.name,
                "subnet": self.subnet,
                "gateway": self.gateway,
                "vpc_name": self.vpc,
                "type": "isolated",
            },
            expect=201,
        )
        await self.client.post(
            f"/networks/{self.network_id}/hosts",
            json={"host_id": host["id"], "bridge_name": f"qgn{uuid.uuid4().hex[:8]}"},
            expect=204,
        )
        self.host_id = host["id"]

    async def vm(self, ip=None):
        """Create and start a VM with a NIC on the network; return its id and
        address."""
        # A NIC with a requested address, or the network's next free one.
        if ip:
            nics = {
                "networks": [{"id": "net0", "network_id": self.network_id, "ip": ip}]
            }
        else:
            nics = {"network_id": self.network_id}
        vm_id = await create_vm(
            self.client, f"{self.name}-vm{len(self.vm_ids)}", **nics
        )
        self.vm_ids.append(vm_id)
        await start_vm(self.client, vm_id, timeout=GUEST_READY_TIMEOUT)

        nics = await self.client.get(f"/vms/{vm_id}/nics")
        address = nics[0]["ip_address"].split("/")[0]
        await self.wait_for_ssh(address)
        return vm_id, address

    async def image_vm(self, image_ref, **fields):
        """Create and start a VM with a NIC on the network that boots
        image_ref, with the guest agent, and these other fields; return its
        id."""
        created = await self.client.post(
            "/vms",
            json={
                "name": f"{self.name}-vm{len(self.vm_ids)}",
                "hypervisor": "cloud_hv",
                "boot_vcpus": 1,
                "max_vcpus": 1,
                "memory_size": 256 * MIB,
                "image_ref": image_ref,
                "guest_agent": True,
                "network_id": self.network_id,
                **fields,
            },
            expect=202,
        )
        self.vm_ids.append(created["vm_id"])
        await wait_for_job(self.client, created["job_id"], timeout=120)
        await start_vm(self.client, created["vm_id"], timeout=GUEST_READY_TIMEOUT)
        return created["vm_id"]

    def guest(self, address, *cmd, timeout=25):
        """Run cmd in the guest at address; never raises on a timeout."""
        argv = ["docker", "exec", self.node, "guest-ssh", f"root@{address}", *cmd]
        try:
            return subprocess.run(
                argv, capture_output=True, text=True, timeout=timeout, check=False
            )
        except subprocess.TimeoutExpired as exc:
            return _result(argv, (exc.stdout or b"").decode(errors="replace"), 124)

    async def wait_for_ssh(self, address):
        deadline = time.monotonic() + GUEST_READY_TIMEOUT
        while self.guest(address, "true", timeout=10).returncode != 0:
            assert time.monotonic() < deadline, f"no SSH to the guest at {address}"
            await asyncio.sleep(1)

    def ping_loss(self, src, dst, *args):
        """Packet loss (%) of a ping from the guest at src to dst; None when
        the ping didn't run (no SSH)."""
        result = self.guest(src, "ping", "-c", "3", "-W", "1", *args, dst)
        match = re.search(r"(\d+)% packet loss", result.stdout)
        return int(match.group(1)) if match else None

    async def expect_ping_loss(self, src, dst, loss, *args, attempts=10):
        """Poll until a ping from src to dst loses `loss` percent; rules take
        effect within a moment of the API call."""
        got = None
        for _ in range(attempts):
            got = self.ping_loss(src, dst, *args)
            if got == loss:
                return
            await asyncio.sleep(1)
        pytest.fail(
            f"ping {src} -> {dst} {args}: expected {loss}% loss, last got {got}"
        )

    async def security_group(self, vm_id, rules=()):
        sg_id = await self.client.post(
            "/security-groups",
            json={"name": f"{self.name}-sg{len(self.sg_ids)}"},
            expect=201,
        )
        self.sg_ids.append(sg_id)
        for rule in rules:
            await self.add_rule(sg_id, rule)
        await self.client.post(
            f"/vms/{vm_id}/security-groups",
            json={"security_group_id": sg_id},
            expect=204,
        )
        return sg_id

    async def add_rule(self, sg_id, rule):
        await self.client.post(f"/security-groups/{sg_id}/rules", json=rule, expect=201)

    async def delete(self):
        for vm_id in self.vm_ids:
            await self.client.delete(f"/vms/{vm_id}")
        for sg_id in self.sg_ids:
            await self.client.delete(f"/security-groups/{sg_id}")
        if self.host_id:
            await self.client.delete(
                f"/networks/{self.network_id}/hosts/{self.host_id}"
            )
        if self.network_id:
            await self.client.delete(f"/networks/{self.network_id}")


@pytest.fixture
async def guest_network(client):
    """Factory for GuestNetwork, cleaned up after the test."""
    made = []

    async def make(subnet, gateway, vpc=None):
        network = GuestNetwork(client, subnet, gateway, vpc)
        made.append(network)
        await network.create()
        return network

    yield make
    for network in made:
        await network.delete()


@contextlib.contextmanager
def _site(names, certificate, options=(), command=()):
    """An HTTPS server on the nodes' network with these names, one address and
    the certificate that gen-node-tls made for `certificate`: a registry, which
    answers GET /v2/ with {}. Yields its address."""
    name = f"e2e-site-{uuid.uuid4().hex[:8]}"
    tls = f"/node-tls/nodes/{certificate}/server"
    docker(
        "run",
        "--detach",
        f"--name={name}",
        f"--network={COMPOSE_PROJECT}_default",
        *(f"--network-alias={alias}" for alias in names),
        f"--volume={COMPOSE_PROJECT}_node_tls:/node-tls:ro",
        f"--env=REGISTRY_HTTP_TLS_CERTIFICATE={tls}-cert.pem",
        f"--env=REGISTRY_HTTP_TLS_KEY={tls}-key.pem",
        *options,
        "registry:3",
        *command,
    )
    try:
        address = "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}"
        yield docker("inspect", f"--format={address}", name).stdout.strip()
    finally:
        docker("rm", "--force", "--volumes", name, check=False)


@pytest.fixture(scope="module")
def https_site():
    """A site with two names and one address, like sites behind a CDN. Yields
    its address."""
    # Any certificate will do: the guests don't check it.
    with _site([ALLOWED_SITE, OTHER_SITE], "qarax-node") as address:
        yield address


@pytest.fixture(scope="module")
def secret_site():
    """A site that answers only the user "agent" with the control plane's
    E2E_SITE_PASSWORD (docker-compose.yml). Yields its address."""
    # From `htpasswd -nbB agent e2e-site-password`.
    user = "agent:$2y$05$2uxfmNB0Yl5LzZQXFAOBI.tK9Dul4ug4R9vM2unCIoux75R.jkOi2"
    options = [
        "--env=REGISTRY_AUTH=htpasswd",
        "--env=REGISTRY_AUTH_HTPASSWD_REALM=e2e",
        "--env=REGISTRY_AUTH_HTPASSWD_PATH=/htpasswd",
        "--entrypoint=sh",
    ]
    serve = "exec registry serve /etc/distribution/config.yml"
    command = ["-c", f"echo '{user}' > /htpasswd && {serve}"]
    with _site([SECRET_SITE], SECRET_SITE, options, command) as address:
        yield address


async def test_dhcp_answers_each_nic_with_its_ipam_address_and_mask(guest_network):
    # A /23 and an address that isn't the first free one: a server handing
    # out leases from a pool, or assuming /24, gets both wrong.
    net = await guest_network("10.141.0.0/23", "10.141.0.1")
    _, address = await net.vm(ip="10.141.1.77")

    result = net.guest(
        address,
        "udhcpc",
        "-i",
        "eth0",
        "-f",
        "-q",
        "-n",
        "-t",
        "5",
        "-T",
        "1",
        "-s",
        "/etc/udhcpc.script",
    )
    assert (
        "lease ip=10.141.1.77 subnet=255.255.254.0 router=10.141.0.1 dns=10.141.0.1"
        in (result.stdout)
    ), f"rc={result.returncode} stdout={result.stdout!r} stderr={result.stderr!r}"


async def test_guests_resolve_names_through_their_gateway(guest_network):
    net = await guest_network("10.142.0.0/24", "10.142.0.1")
    _, address = await net.vm()

    # Named after its VM: named after its address, the guest would have
    # resolvers append the address's tail (142.0.2) to single-label names.
    hostname = net.guest(address, "uname", "-n")
    assert hostname.stdout.strip() == f"{net.name}-vm0", hostname

    # No server given: the guest's /etc/resolv.conf names its network's DNS
    # server, the gateway. "registry" is a compose service: only the node's
    # own resolver knows it, through the gateway's forwarder.
    result = net.guest(address, "nslookup", "registry")
    assert re.search(
        r"Name:\s+registry\s+Address:\s+\d+\.\d+\.\d+\.\d+", result.stdout
    ), f"rc={result.returncode} stdout={result.stdout!r} stderr={result.stderr!r}"


async def test_security_groups_filter_traffic_between_vms_on_one_network(guest_network):
    net = await guest_network("10.143.0.0/24", "10.143.0.1")
    _, a = await net.vm()
    b_id, b = await net.vm()
    await net.expect_ping_loss(a, b, 0)

    # Default deny ingress, also from a VM on the same bridge.
    sg_id = await net.security_group(b_id)
    await net.expect_ping_loss(a, b, 100)
    # b's own connections still work: replies come back as established.
    await net.expect_ping_loss(b, a, 0)

    await net.add_rule(
        sg_id,
        {"direction": "ingress", "protocol": "icmp", "peer": {"cidr": "10.143.0.0/24"}},
    )
    await net.expect_ping_loss(a, b, 0)


async def test_a_vm_cannot_send_from_an_address_it_was_not_given(guest_network):
    net = await guest_network("10.144.0.0/24", "10.144.0.1")
    _, a = await net.vm()
    _, b = await net.vm()

    added = net.guest(a, "ip", "addr", "add", "10.144.0.200/24", "dev", "eth0")
    assert added.returncode == 0, added.stderr
    await net.expect_ping_loss(a, b, 100, "-I", "10.144.0.200")
    await net.expect_ping_loss(a, b, 0)


async def test_security_groups_see_through_the_hosts_masquerade(guest_network):
    # Networks without a VPC route to each other through the host, which
    # masquerades a's traffic to b's gateway address. b's security group must
    # still deny it (it isn't the host's own traffic) and match a's subnet.
    net_a = await guest_network("10.145.0.0/24", "10.145.0.1")
    net_b = await guest_network("10.146.0.0/24", "10.146.0.1")
    _, a = await net_a.vm()
    b_id, b = await net_b.vm()
    await net_a.expect_ping_loss(a, b, 0)

    sg_id = await net_b.security_group(b_id)
    await net_a.expect_ping_loss(a, b, 100)

    await net_b.add_rule(
        sg_id,
        {"direction": "ingress", "protocol": "icmp", "peer": {"cidr": "10.145.0.0/24"}},
    )
    await net_a.expect_ping_loss(a, b, 0)


async def test_a_vm_reaches_only_the_hosts_its_rules_name(
    client, guest_network, https_site, bootable_oci_image_ref
):
    """A VM with an egress rule on a hostname connects to that host, wherever
    it thinks it is, and not to another at the same address, which it can't
    look up either. A fork is held to its source's rules."""
    net = await guest_network("10.149.0.0/24", "10.149.0.1")
    vm_id = await net.image_vm(bootable_oci_image_ref)

    async def fetch(vm_id, site):
        """What a VM gets from site, or the error it ends with."""
        fetched = await exec_when_ready(
            client,
            vm_id,
            f"wget -T 10 -O- --no-check-certificate https://{site}:5000/v2/ 2>&1",
        )
        return fetched["exit_code"], fetched["output"]["text"]

    # Both answer before it has rules.
    for site in (ALLOWED_SITE, OTHER_SITE):
        exit_code, output = await fetch(vm_id, site)
        assert exit_code == 0 and "{}" in output, output

    await net.security_group(
        vm_id,
        [
            {
                "direction": "egress",
                "protocol": "tcp",
                "peer": {"hostname": ALLOWED_SITE},
                "port_start": 5000,
                "port_end": 5000,
            }
        ],
    )
    exit_code, output = await fetch(vm_id, ALLOWED_SITE)
    assert exit_code == 0 and "{}" in output, output
    lookup = await exec_when_ready(client, vm_id, f"nslookup {OTHER_SITE} 2>&1")
    assert "NXDOMAIN" in lookup["output"]["text"], lookup
    ping = await exec_when_ready(client, vm_id, f"ping -c 1 -W 2 {https_site}")
    assert "100% packet loss" in ping["output"]["text"], ping

    # Names the guest resolves itself: the other site to its address, and the
    # allowed one to an address nobody has.
    hosts = await exec_when_ready(
        client,
        vm_id,
        f"echo {https_site} {OTHER_SITE} >> /etc/hosts && "
        f"echo 203.0.113.1 {ALLOWED_SITE} >> /etc/hosts",
    )
    assert hosts["exit_code"] == 0, hosts
    [fork] = await client.post(f"/vms/{vm_id}/fork", json={"count": 1}, expect=201)
    net.vm_ids.append(fork["id"])
    for held in (vm_id, fork["id"]):
        exit_code, output = await fetch(held, ALLOWED_SITE)
        assert exit_code == 0 and "{}" in output, output
        exit_code, output = await fetch(held, OTHER_SITE)
        assert exit_code != 0 and "{}" not in output, output


async def test_a_vm_uses_a_secret_it_never_sees(
    client, guest_network, secret_site, bootable_oci_image_ref
):
    """A VM has a placeholder for its secret, and the site the secret is for
    gets the value, over TLS that both the VM and its host check. So it goes
    for a fork. No other host is asked for with it, and the site itself gets
    the placeholder from a VM that goes around its host."""
    net = await guest_network("10.150.0.0/24", "10.150.0.1")
    secret = {
        "name": "SITE_PASSWORD",
        "credential_ref": "env://E2E_SITE_PASSWORD",
        "hosts": [SECRET_SITE],
    }
    vm_id = await net.image_vm(bootable_oci_image_ref, secrets=[secret])
    [fork] = await client.post(f"/vms/{vm_id}/fork", json={"count": 1}, expect=201)
    net.vm_ids.append(fork["id"])

    async def fetch(vm_id, *options):
        """What a VM gets from the site, logging in with its secret, or the
        error it ends with."""
        fetched = await exec_when_ready(
            client,
            vm_id,
            "login=$(printf 'agent:%s' \"$SITE_PASSWORD\" | base64 -w 0); "
            'wget -T 10 -O- --header "Authorization: Basic $login" '
            f"{' '.join(options)} https://{SECRET_SITE}:5000/v2/ 2>&1",
        )
        return fetched["exit_code"], fetched["output"]["text"]

    for holder in (vm_id, fork["id"]):
        shown = await exec_when_ready(client, holder, "echo $SITE_PASSWORD")
        assert shown["output"]["text"].startswith("qarax-secret-"), shown
        exit_code, output = await fetch(holder)
        assert exit_code == 0 and "{}" in output, output
        exit_code, output = await fetch(holder, f"--header 'Host: {OTHER_SITE}'")
        assert exit_code != 0 and "421" in output, output

    hosts = await exec_when_ready(
        client, vm_id, f"echo {secret_site} {SECRET_SITE} >> /etc/hosts"
    )
    assert hosts["exit_code"] == 0, hosts
    exit_code, output = await fetch(vm_id, "--no-check-certificate")
    assert exit_code != 0 and "401" in output, output


async def test_vpc_networks_drop_traffic_from_other_vpcs(guest_network):
    # A network in a VPC drops traffic to and from the subnets of networks
    # outside it, also on the same host. c answers SSH from its node (vm()
    # waits for that), so the lost pings are the VPCs' doing.
    net_a = await guest_network(
        "10.147.0.0/24", "10.147.0.1", vpc=f"e2e-vpc-{uuid.uuid4().hex[:8]}"
    )
    net_c = await guest_network(
        "10.148.0.0/24", "10.148.0.1", vpc=f"e2e-vpc-{uuid.uuid4().hex[:8]}"
    )
    _, a = await net_a.vm()
    _, c = await net_c.vm()
    await net_a.expect_ping_loss(a, c, 100)
