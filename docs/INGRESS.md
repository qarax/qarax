# HTTP to servers in VMs

The ingress takes HTTP requests from outside to the servers in VMs' guests, and
wakes the VMs that are suspended: an agent that serves HTTP or MCP can sleep
until somebody calls it. The control plane serves it, on a port of its own, once
`ingress.domain` (`INGRESS_DOMAIN`) names a domain:

```
http://<port>-<VM name or ID>.<domain>:8001/
```

A request goes to that port on the guest's loopback, through the VM's host and
its guest agent. So the VM needs the guest agent, but no NIC, and its server may
listen on `127.0.0.1` alone; security groups, which filter NICs, don't apply. A
name with capitals or other characters that hostnames don't have can't be used:
use the VM's ID.

```bash
# On the local stack, whose domain is vms.localhost
qarax vm exec agent --detach -- python3 -m http.server 8080
qarax vm suspend agent
curl -H "X-Qarax-Token: $QARAX_TOKEN" http://8080-agent.vms.localhost:8001/
```

## Setting it up

- Point `*.<domain>` at the control plane, with a wildcard DNS record. Browsers
  and curl resolve `*.localhost` to the machine they run on without one.
- Open the port: 8001, or `ingress.port` (`INGRESS_PORT`).
- For HTTPS, put a reverse proxy with a certificate for `*.<domain>` in front.
  It must pass the Host header on.

## Who may call

The ingress is as open as the API. With API tokens on (`auth.enabled`), a
request needs one in the `X-Qarax-Token` header, which the guest never sees;
`Authorization` is the guest's server's, and reaches it. With them off, whoever
reaches the ingress reaches every server in every guest, those that listen on
loopback to keep to themselves included.

### Ports open without a token

Browsers and webhooks can't add the header. For them, open a port of the VM:
requests to it need no token, and those to its other ports still do.

```bash
qarax vm open-port agent 8080     # PUT /v1/vms/{id}/open-ports/8080
curl http://8080-agent.vms.localhost:8001/
qarax vm close-port agent 8080    # DELETE /v1/vms/{id}/open-ports/8080
```

A VM starts with none open, a fork too, whatever its source has. Its
`open_ports` lists them (`qarax vm get`), and the audit log says when each was
opened and closed, as updates of the VM.

Whoever reaches the ingress can then call the server, wake the VM by it, and
keep it from suspending, so have the server check who calls it if that matters:
a webhook's signature, say, or a login of its own.

An MCP client, for example:

```bash
claude mcp add --transport http agent http://8000-agent.vms.localhost:8001/mcp \
  --header "X-Qarax-Token: $QARAX_TOKEN"
```

The server gets the Host header its client sent. One that only takes
`localhost`, as MCP servers and development servers may by default, against DNS
rebinding, has to be told to allow the VM's hostname.

## While a VM wakes, and after

A request to a suspended VM is held until the VM runs, on its own host or, if
that is down or full, on another (see "Suspended VMs" in
[VM_FORKING.md](VM_FORKING.md#suspended-vms)). One that comes while the VM is
started, or being suspended, waits for up to a minute.

A request is a call to the guest: the VM isn't idle, however short its idle
timeout, until the response has ended or the client has hung up. That goes for
long responses, event streams and WebSockets too, so a client that keeps one
open keeps the VM awake.

What the client gets when no server answers:

| Status | |
|---|---|
| 401 | No valid API token, and the VM doesn't have the port open or doesn't exist |
| 404 | No such VM, or the hostname isn't `<port>-<VM>.<domain>` |
| 502 | Nothing listens on the port, or the VM is stopped or has no guest agent |
| 503 | The VM can't wake now: no host that can run it is up and has room |

A guest takes up to 256 connections at once, one for each request.
