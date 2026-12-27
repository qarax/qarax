# Network Isolation Guide

This guide covers the network-isolation features added on top of Qarax managed
networks:

- **VPC-style subnet grouping** with `vpc_name`
- **Security groups** attached to VMs, with rules on addresses and, for egress,
  on hostnames

These features are designed to work with Qarax-managed networks and managed VM
NICs. When the same VPC spans multiple hosts, Qarax now uses a VXLAN transport
between hosts so the VPC remains private across the cluster.

## Mental model

- A **network** is a managed subnet in Qarax.
- A **VPC** is an optional label on a network. Networks with the same VPC name
  can route between their subnets across hosts.
- A **security group** is a reusable set of firewall rules attached to a VM.

In practice:

- same VPC name => cross-subnet routing allowed across attached hosts
- different VPC names => cross-subnet traffic blocked
- no VPC name => legacy behavior stays in place

## Scope and limits

Current behavior is intentionally narrow:

- VPC routing/isolation is enforced for managed subnets attached to hosts in the
  same Qarax cluster
- cross-host traffic uses a Qarax-managed VXLAN transport; VMs still keep their
  existing per-subnet gateway model
- security groups apply to **managed routed traffic** on managed NICs
- empty security groups still take effect and give you **default-deny ingress**
- if a VM has no explicit egress rules, egress remains allowed
- rules on hostnames need isolated networks: see
  [Egress by hostname](#egress-by-hostname)
- networks using passt/manual unmanaged paths are outside this enforcement path

## Quick start

### 1. Create two managed networks in the same VPC

```bash
qarax network create \
  --name app-a \
  --subnet 10.10.1.0/24 \
  --gateway 10.10.1.1 \
  --vpc demo \
  --network-type isolated

qarax network create \
  --name app-b \
  --subnet 10.10.2.0/24 \
  --gateway 10.10.2.1 \
  --vpc demo \
  --network-type isolated
```

Use `--network-type isolated` for networks in a VPC that spans hosts: only
isolated networks exempt same-VPC traffic from NAT. With the default `bridge`
type, traffic between hosts is masqueraded to the overlay address, so a
security-group rule matching the source subnet (step 4) never matches it.

### 2. Attach the networks to hosts

```bash
qarax network attach-host --network app-a --host node-a --bridge-name qappa
qarax network attach-host --network app-b --host node-b --bridge-name qappb
```

This creates the bridge/DHCP/NAT state on each host. If both networks share a
VPC, Qarax also programs the host-to-host VXLAN transport and remote subnet
routes automatically.

### 3. Create a security group

```bash
qarax security-group create --name web --description "allow app subnet access"
```

### 4. Add rules

Allow SSH and ICMP from subnet `10.10.1.0/24`:

```bash
qarax security-group add-rule \
  --security-group web \
  --direction ingress \
  --protocol tcp \
  --cidr 10.10.1.0/24 \
  --port-start 22 \
  --port-end 22

qarax security-group add-rule \
  --security-group web \
  --direction ingress \
  --protocol icmp \
  --cidr 10.10.1.0/24
```

Rule fields:

- `--direction`: `ingress` or `egress`
- `--protocol`: `any`, `tcp`, `udp`, or `icmp`
- `--cidr`: optional source/destination CIDR
- `--hostname`: instead of a CIDR, the host a VM may connect to, for
  `egress` and `tcp`
- `--port-start` / `--port-end`: for TCP/UDP rules

### 5. Create VMs and bind security groups

Bind at create time:

```bash
qarax vm create --name vm-a --network app-a
qarax vm create --name vm-b --network app-b --security-group web
```

Or attach later:

```bash
qarax vm attach-security-group vm-b --security-group web
```

Attaching an empty security group is valid. It immediately applies a
default-deny ingress policy until you add rules.

## Common workflows

### List networks and verify VPC membership

```bash
qarax network list
qarax network get app-a
```

### Inspect security groups

```bash
qarax security-group list
qarax security-group get web
qarax security-group list-rules web
```

### Inspect VM bindings

```bash
qarax vm list-security-groups vm-b
```

### Remove a rule or detach a group

```bash
qarax security-group delete-rule --security-group web --rule-id <rule-uuid>
qarax vm detach-security-group vm-b --security-group web
```

Changes are synced live to the host. You do not need to recreate the VM to
apply updated rules.

## Behavior details

### VPC behavior

When Qarax computes host isolation for an attached network:

- if the network has a `vpc_name`, traffic to attached networks with a
  **different** `vpc_name` is blocked
- traffic to attached networks with the **same** `vpc_name` is allowed
- if the network has **no** `vpc_name`, Qarax does not add the new VPC-specific
  isolation rules

This preserves backward compatibility for existing managed networks.

### Security-group behavior

Security groups are attached to the **VM**, not the network.

Qarax resolves the VM's managed NICs and pushes firewall state down to the host.
That sync happens when:

- the VM starts
- a NIC is added or removed
- a security group is attached or detached
- a security-group rule is created or deleted

### Egress by hostname

A site's addresses change, and on a CDN they are shared with other sites, so a
CIDR can't say "this VM may use `api.example.com`". A hostname can:

```bash
qarax security-group add-rule \
  --security-group agents \
  --direction egress \
  --protocol tcp \
  --hostname '*.example.com' \
  --port-start 443 \
  --port-end 443
```

`*.example.com` is every name under `example.com`, at any depth, but not
`example.com` itself, which takes a rule of its own.

The host sends the VM's TCP connections that no CIDR rule allows to a proxy on
the network's gateway. It reads the name the client gives, a TLS server name or
an HTTP `Host`, checks it against the rules, looks it up itself and connects.
The address the guest dialed doesn't matter. Nothing is decrypted.

- **DNS.** A VM with a hostname rule can look up the names its rules allow, and
  no others: they don't exist as far as it can tell. That goes for any DNS
  server it asks, unless a CIDR rule allows it to reach that server.
- **Protocols.** The client has to give a name first. SSH and most databases
  don't, and need a CIDR rule; if the VM looks their names up too, add a
  hostname rule for them. QUIC is dropped like other UDP, and clients fall back
  to TCP.
- **Refusals.** A connection to another host ends with a TLS `access_denied`
  alert or an HTTP 403.
- **What names can't reach.** A name that resolves to the host itself, a
  link-local address such as a cloud's metadata service, or a VM on a managed
  network isn't connected to. Use a CIDR rule for another VM.
- **Networks.** Every NIC of the VM must be on a network whose gateway is the
  host, that is, one attached without a parent interface. Other VMs are refused
  hostname rules (422).
- **Changes.** Removing a rule also closes the connections it allowed. A
  restart of the node's agent closes all of them, and new ones are refused until
  it is back and qarax has attached its networks again, within
  `scheduling.probe_interval_seconds` (30), which the node's DHCP and DNS need
  too. Live migration closes them as well.
- **Domain fronting** isn't detected: the proxy sees the name in the TLS
  handshake, not the `Host` inside, and over HTTP only the first request's. A
  site on the same CDN as an allowed one may be reachable that way, if the CDN
  lets it.
- **Encrypted names.** Browsers and some other clients encrypt the server name
  if DNS gives them a key for it (ECH). The DNS server of a VM with a hostname
  rule doesn't pass such keys on (`HTTPS` and `SVCB` records), so the names stay
  readable.

To let a VM use an API key it can't read, see [SECRETS.md](SECRETS.md).

## Example: isolate environments across hosts

Put production subnets in one VPC and staging subnets in another:

```bash
qarax network create --name prod-a --subnet 10.20.1.0/24 --gateway 10.20.1.1 --vpc prod
qarax network create --name prod-b --subnet 10.20.2.0/24 --gateway 10.20.2.1 --vpc prod
qarax network create --name stage-a --subnet 10.30.1.0/24 --gateway 10.30.1.1 --vpc stage
```

Result across attached hosts:

- `prod-a` <-> `prod-b`: allowed
- `prod-a` <-> `stage-a`: blocked

Then use security groups to further restrict which VMs in `prod` may accept
SSH, app traffic, or ICMP.

## Cleanup

```bash
qarax vm detach-security-group vm-b --security-group web
qarax security-group delete web

qarax network detach-host --network app-a --host local-node
qarax network detach-host --network app-b --host local-node

qarax network delete app-a
qarax network delete app-b
```
