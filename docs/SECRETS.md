# Secrets a VM uses without seeing them

An agent in a VM that calls an API needs the API's key, and whatever runs in the
VM can then read the key and send it anywhere. With qarax the key can stay out
of the VM: the guest gets a placeholder, and the VM's host puts the real value
in its place, only in requests to the hosts you name.

```bash
qarax vm create --name agent \
  --image-ref docker.io/library/python:3.13 \
  --vcpus 1 --memory 1GiB --guest-agent \
  --network sandbox \
  --secret 'API_KEY=env://API_KEY@api.example.com'
qarax vm start agent --wait
qarax vm exec agent -- sh -c 'curl -H "Authorization: Bearer $API_KEY" https://api.example.com/v1/me'
```

In the guest, `API_KEY` is `qarax-secret-` and a random string. The request that
reaches `api.example.com` has the key.

A secret is `NAME=REFERENCE@HOST[,HOST]`:

- `NAME` is the guest's environment variable.
- `REFERENCE` is where the control plane reads the value: `env://VARIABLE` from
  its environment, or `file:///path`, without the file's last newline.
- `HOST` is a hostname, or `*.example.com` for every name under
  `example.com`.

A VM template takes them too (`qarax vm-template create --secret`), for its VMs
that don't name their own. `qarax vm list-secrets` shows a VM's, by name.
Neither it nor the API shows values or references.

## What happens to a request

The VM's DNS server, its network's gateway, answers for the secrets' hosts with
an address of its own (`192.0.2.1`). The guest connects there, to a proxy on the
host, which:

1. ends the guest's TLS, with a certificate for the host's name signed by a CA
   made for this VM;
2. checks that the request's `Host` is the name the connection was made for, on
   every request, and answers 421 if it isn't;
3. replaces the placeholders in the request's headers, including in `Basic`
   credentials, which are encoded;
4. sends the request over a TLS connection of its own, to the real host, whose
   certificate it checks against the CAs that the *host* trusts.

HTTP/1.1, HTTP/2 and WebSockets work. Bodies pass through as they are, and so do
responses.

qarax's init adds the VM's CA to the image's CA bundle at boot, and points
`SSL_CERT_FILE`, `REQUESTS_CA_BUNDLE` and `NODE_EXTRA_CA_CERTS` at a bundle that
has it. Most programs then trust it: those that use OpenSSL, GnuTLS or Go,
Python's `requests` and `httpx`, and Node.js. Java keeps its CAs elsewhere, and a
client that pins certificates won't work with a secret's host.

## Where the value is

The control plane stores the reference, and reads the value when it sends the
VM's host the VM's network policy: when the VM starts, wakes, is forked or
migrates, when its security groups or NICs change, and when its host is
initialized. A value that changed is picked up then. If it can't be read, the
VM doesn't start.

The host keeps values in memory only. A restart of its agent loses them, and the
control plane sends them again when it initializes the host. The VM's CA is in
the control plane's database, with its key.

A fork has its source's placeholders and CA, since it starts from its source's
memory. That goes for a pool's VMs as well.

## Limits

- **The secret's hosts are trusted with it.** If one of them repeats a request's
  headers in its answer, the guest sees the value. Name the hosts that need
  it, and avoid `*.example.com` where anyone can put a site under it.
- **Whoever can create VMs can use every secret the control plane can read**: a
  reference can name any of its variables and files, and the hosts are the
  request's choice. This is the same as for the references of host credentials.
  Run the control plane with only the variables and files it needs.
- Only headers are searched. A secret that goes in a body or a URL isn't
  replaced.
- Secrets don't restrict what else the VM connects to, or allow it more than
  their hosts, which need no rule of their own. A guest that goes around the
  proxy has only the placeholder to send. To limit where it connects, use
  [rules on hostnames](NETWORK_ISOLATION.md#egress-by-hostname).
- The VM has to boot an OCI image (`--image-ref`), since qarax's init sets up the
  variables and the CA, and all its NICs have to be on networks whose gateway is
  the host, as for rules on hostnames.
- Secrets are set when a VM is created. To change which it has, create another
  VM.
