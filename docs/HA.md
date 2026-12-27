# High availability

A VM created with `--ha` starts on another host, from its disks, when its own
host dies. All its disks must be on shared storage, and an `up` host with room
for it must have their pools.

A host that stops answering turns `down`. It may still run its VMs: only its
`qarax-node` or its network may have died. A VM that ran twice would corrupt its
disks, so it starts elsewhere only once one of these shows that it no longer
runs:

| What shows it | Which VMs go | When |
|---|---|---|
| Its host's management controller reads it as off | every HA VM | `ha.failover_grace_seconds` after the host stopped answering |
| Its storage lease: the NFS server holds its disk's lock for its host only while that renews its lease, and holds it no longer | those on Cloud Hypervisor with a writable disk on an NFS pool | `ha.failover_grace_seconds` after the host stopped answering |
| An operator, with `qarax host confirm-fenced HOST` | every HA VM | at once |

Until then the VM is left alone. An HA VM that doesn't start on the other host
goes back to its own as it was, and is tried again after
`ha.retry_cooldown_seconds`.

A host that was only cut off may have kept a copy of a VM that moved on, or
that was deleted meanwhile. qarax removes it as soon as the host answers again,
whatever the host's status, and places the VM there again only after that.

A `down` host comes back by itself: once its node answers, qarax attaches its
storage pools and networks, and then marks it `up`. If one can't be attached,
such as an NFS export that is still gone, the host stays `down` and qarax tries
again every `scheduling.probe_interval_seconds` (30). `qarax host init HOST`
tries at once and says what is wrong. A `fenced` host waits for that command.

Then the VMs that ran on it start again, whether they are HA VMs or not. Once
the node answers that it no longer has a VM that ran, the VM is `interrupted`,
until its host is `up` and it runs again. One that doesn't start is tried again
every two minutes. Stop an `interrupted` VM to keep it off. VMs of a template
pool are replaced instead, and suspended ones stay suspended.

## Power a host off

qarax powers a dead host off through the Redfish API of its management
controller (BMC: iDRAC, iLO, XCC, OpenBMC and others). There is no support for
IPMI. The control plane must reach the controller.

1. Find the host's system. The controller lists its systems at
   `/redfish/v1/Systems`:

   ```bash
   curl -u qarax https://10.0.0.5/redfish/v1/Systems
   ```

2. Give the control plane the password, in its environment or a file. qarax
   stores only where to find it.

3. Tell qarax:

   ```bash
   qarax host power set node-01 \
     --redfish-url https://10.0.0.5/redfish/v1/Systems/1 \
     --user qarax --credential-ref file:///etc/qarax/bmc/node-01
   ```

   This asks the controller for the system and shows its name, model and serial
   number. **Check that it is the host.** With another machine's, that machine
   goes off and the host's VMs may run twice.

Many controllers come with a self-signed certificate, which qarax refuses. Give
the controller one that the control plane's system trusts, or pass
`--skip-tls-verify`: whoever can pose as the controller then gets the password.

Once the host has been down for the grace period, and one of its HA VMs has a
host to go to, qarax forces it off, waits until the controller reads it as off,
marks it `fenced` and starts its HA VMs elsewhere. So:

- Everything else on the host stops too.
- A host whose `qarax-node` alone is down goes off as well. Put a host into
  maintenance before you work on it or reboot it.
- The host stays off. Power it on once you know why it died, then run
  `qarax host init`.
- A controller that lost power with its host can't say that the host is off.
  The host stays `down`, and only the VMs its storage lease fences go. Confirm
  the others yourself with `qarax host confirm-fenced`.
