"""How many VMs a qarax node fits, and what each costs it in memory: measured
through the API on a node that is itself a VM, as a node on KubeVirt is.
Not a test, as nothing here judges the numbers.

Run it against the bootc node microVM of `make run-local VM=1`:

    cd e2e && uv run python bench_density.py [--forks N] [--json PATH]

It refuses to run unless every UP host is that VM: the VMs it starts fill
their node's memory, which must be a VM's and not the machine's own.

Three phases, each on 1 vCPU, 256 MiB VMs booted from the test kernel and
initramfs, on Cloud Hypervisor unless --hypervisor says otherwise:

- booted: VMs run from a template without a pool, each booted;
- forked: VMs run from a template whose pool forks a seed, as agents get
  them, until qarax refuses one even once its node has measured the forks so
  far, a run fails, or the node runs low;
- touched: some of the forked VMs write a file in guest memory and delete
  it, which is what a build or a package install leaves behind.
"""

import argparse
import asyncio
import json
import time
import uuid

from helpers import Api, compose_container, docker, shell, up_hosts
from test_vm_run import bootable_template, template_pool, vm_cleanup

MIB = 1024 * 1024
BOOTC_SERVICE = "bootc-vm"
# The kernel logs on Cloud Hypervisor's virtio console, which costs a boot
# nothing. Firecracker has no virtio console, and its guests don't come up
# with console=hvc0, so they log on the serial port.
KERNEL_PARAMS = {"cloud_hv": "console=hvc0", "firecracker": "console=ttyS0"}
# Long enough that nothing is suspended as idle while the benchmark runs.
IDLE_TIMEOUT_SECS = 3600
RUN_TIMEOUT_SECS = 180
BOOTED = 3
# MiB each touched VM writes to its guest's memory and deletes.
TOUCH_MIB = 64
# How long freed guest memory gets to go back to the node before it is measured.
SETTLE_SECS = 10
# How long a new seed idles before the first fork snapshots it. For its first
# seconds its guest reports the memory it freed as it booted; a snapshot taken
# meanwhile has every fork finish that report as it resumes, ~25 ms each when
# nested, for as long as the pool keeps that snapshot.
SEED_SETTLE_SECS = 5
# How often the control plane measures the VMs on a node. Until it has, a fork
# is charged a quarter of its memory (scheduling.unmeasured_memory_ratio), so
# a burst of forks is refused before its node is full.
MEASURE_SECS = 30

NODE_MEMORY_SCRIPT = r"""
grep -E '^(MemTotal|MemAvailable|AnonPages|Shmem|Cached):' /proc/meminfo
for d in /proc/[0-9]*; do
    case "$(cat $d/comm 2>/dev/null)" in
        cloud-hyperviso*|firecracker) kind=vmm ;;
        qarax-node) kind=node ;;
        *) continue ;;
    esac
    echo "$kind $(grep -E '^(Rss|Pss|Pss_Anon|Pss_File):' $d/smaps_rollup | tr -s ' ' | tr '\n' ' ')"
done
"""


def node_memory():
    """The node VM's memory, in MiB: its meminfo, and what the kernel counts
    for its VMM processes together (pss split between the VMMs that share
    pages, anon their own memory, file the files they map) and for
    qarax-node."""
    out = docker(
        "exec", compose_container(BOOTC_SERVICE), "node-ssh", NODE_MEMORY_SCRIPT
    ).stdout
    memory = {
        "vmms": 0,
        "vmm_rss": 0.0,
        "vmm_pss": 0.0,
        "vmm_anon": 0.0,
        "vmm_file": 0.0,
    }
    for line in out.splitlines():
        words = line.split()
        if not words:
            continue
        if words[0].endswith(":"):
            memory[words[0].rstrip(":")] = int(words[1]) / 1024
            continue
        # "vmm Rss: 1234 kB Pss: 1000 kB ..."
        values = {
            words[i].rstrip(":"): int(words[i + 1]) / 1024
            for i in range(1, len(words) - 1, 3)
        }
        # A VMM that exited between the listing and the read has no stats.
        if "Rss" not in values:
            continue
        if words[0] == "node":
            memory["node_rss"] = values["Rss"]
            continue
        memory["vmms"] += 1
        memory["vmm_rss"] += values["Rss"]
        memory["vmm_pss"] += values["Pss"]
        memory["vmm_anon"] += values["Pss_Anon"]
        memory["vmm_file"] += values["Pss_File"]
    return memory


async def check_hosts(client):
    """Fail unless every UP host is the node VM."""
    hosts = await up_hosts(client)
    addresses = sorted({host["address"] for host in hosts})
    if addresses != [BOOTC_SERVICE]:
        raise SystemExit(
            f"UP hosts are at {addresses}: run this against "
            "`make run-local VM=1`, whose only UP host is the node VM"
        )


async def run_ready(client, made, template_id):
    """Run a VM of the template and wait until it takes commands. Returns
    (vm_id, milliseconds) or, when qarax refuses it or the run fails,
    (None, why)."""
    start = time.monotonic()
    response = await client.http.post(
        f"/vm-templates/{template_id}/run",
        json={
            "name": f"density-{uuid.uuid4().hex[:8]}",
            "idle_timeout_secs": IDLE_TIMEOUT_SECS,
        },
    )
    if response.status_code != 202:
        return None, f"run refused: HTTP {response.status_code}: {response.text}"
    created = response.json()
    made.append(f"/vms/{created['vm_id']}")
    while (job := await client.get(f"/jobs/{created['job_id']}"))[
        "status"
    ] != "completed":
        if job["status"] == "failed":
            return None, f"run failed: {job.get('error')}"
        if time.monotonic() - start > RUN_TIMEOUT_SECS:
            return None, f"run not ready in {RUN_TIMEOUT_SECS} s: {job['status']}"
        await asyncio.sleep(0.05)
    return created["vm_id"], (time.monotonic() - start) * 1000


async def wait_for_seed(client, template_id):
    deadline = time.monotonic() + RUN_TIMEOUT_SECS
    while True:
        pool = await client.get(f"/vm-templates/{template_id}/pool")
        statuses = [seed["status"] for seed in pool["seeds"]]
        if "ready" in statuses:
            return
        assert "error" not in statuses, pool
        assert time.monotonic() < deadline, f"no seed ready: {pool}"
        await asyncio.sleep(0.5)


async def next_measurement(client):
    """Wait until the control plane has next measured the node VM."""
    before = (await up_hosts(client))[0]["resources_updated_at"]
    deadline = time.monotonic() + MEASURE_SECS + 15
    while (await up_hosts(client))[0]["resources_updated_at"] == before:
        assert time.monotonic() < deadline, "the node VM was not measured"
        await asyncio.sleep(1)
    # It records the VMs' memory just after the node's.
    await asyncio.sleep(1)


def per_vm(before, after, count, key):
    return (after[key] - before[key]) / count if count else float("nan")


def template(client, args):
    return bootable_template(client, args.hypervisor, kernel_params=args.kernel_params)


async def booted_phase(client, args):
    async with (
        template(client, args) as template_id,
        vm_cleanup(client) as made,
    ):
        before = node_memory()
        times = []
        for _ in range(BOOTED):
            vm_id, took = await run_ready(client, made, template_id)
            assert vm_id, took
            times.append(took)
        after = node_memory()
    return {"count": BOOTED, "ms": times, "before": before, "after": after}


async def forked_phase(client, args):
    max_forks, floor_mib, touch_vms = args.forks, args.floor_mib, args.touch
    async with (
        template(client, args) as template_id,
        vm_cleanup(client) as made,
    ):
        before_seed = node_memory()
        async with template_pool(client, template_id, min_ready=0, fork=True):
            await wait_for_seed(client, template_id)
            await asyncio.sleep(SEED_SETTLE_SECS)
            with_seed = node_memory()
            forks, times = [], []

            async def fork():
                vm_id, took = await run_ready(client, made, template_id)
                if vm_id is not None:
                    forks.append(vm_id)
                    times.append(took)
                return vm_id, took

            # The first forks write TOUCH_MIB to their guest's memory and
            # delete it, then are left idle with the rest.
            for _ in range(touch_vms):
                vm_id, why = await fork()
                assert vm_id, why
            before_touch = node_memory()
            for vm_id in forks:
                result = await client.post(
                    f"/vms/{vm_id}/exec",
                    json=shell(
                        f"busybox dd if=/dev/zero of=/root/fill bs=1M count={TOUCH_MIB} 2>/dev/null"
                        " && busybox sync && busybox rm /root/fill",
                        timeout=60,
                    ),
                )
                assert result["exit_code"] == 0, result
            await asyncio.sleep(SETTLE_SECS)
            after_touch = node_memory()
            # The smallest free block the guest reports, as an order of 4 KiB
            # pages; the unset -1 (2**32 - 1) when no driver asked for reports.
            order = await client.post(
                f"/vms/{forks[0]}/exec",
                json=shell(
                    "cat /sys/module/page_reporting/parameters/page_reporting_order"
                ),
            )

            # Then idle forks until the node runs low or qarax refuses one
            # even once the forks so far are measured.
            samples, stop = [], f"made all {max_forks}"
            first_refusal, lifted, refused = None, 0, False
            while len(forks) < max_forks:
                vm_id, why = await fork()
                if vm_id is None:
                    if refused:
                        stop = why
                        break
                    if first_refusal is None:
                        first_refusal = len(forks)
                    refused = True
                    await next_measurement(client)
                    continue
                lifted += refused
                refused = False
                if len(forks) % 5 == 0:
                    sample = node_memory()
                    samples.append({"forks": len(forks)} | sample)
                    if sample["MemAvailable"] < floor_mib:
                        stop = f"node MemAvailable {sample['MemAvailable']:.0f} MiB < {floor_mib} MiB"
                        break
            forked = node_memory()
    return {
        "count": len(forks),
        "stop": stop,
        "first_refusal": first_refusal,
        "lifted_refusals": lifted,
        "ms": times,
        "before_seed": before_seed,
        "with_seed": with_seed,
        "touched": touch_vms,
        "reporting_order": order["output"]["text"].strip(),
        "before_touch": before_touch,
        "after_touch": after_touch,
        "forked": forked,
        "samples": samples,
    }


def median(values):
    values = sorted(values)
    return values[len(values) // 2] if values else float("nan")


def report(args, booted, forked):
    b0, b1 = booted["before"], booted["after"]
    s0, s1, t0, t1, f1 = (
        forked["before_seed"],
        forked["with_seed"],
        forked["before_touch"],
        forked["after_touch"],
        forked["forked"],
    )
    n, touched = forked["count"], forked["touched"]
    idle = n - touched
    rows = [
        ("Node VM memory, MiB", f"{b0['MemTotal']:.0f}"),
        ("Node MemAvailable with no VMs, MiB", f"{b0['MemAvailable']:.0f}"),
        ("qarax-node rss, MiB", f"{b0.get('node_rss', float('nan')):.0f}"),
        (
            f"Booted VM: run to ready, ms (median of {booted['count']})",
            f"{median(booted['ms']):.0f}",
        ),
        (
            "Booted VM: node MemAvailable it takes, MiB",
            f"{-per_vm(b0, b1, booted['count'], 'MemAvailable'):.1f}",
        ),
        (
            "Booted VM: VMM pss, MiB",
            f"{per_vm(b0, b1, booted['count'], 'vmm_pss'):.1f}",
        ),
        (
            "Seed: node MemAvailable it takes, MiB",
            f"{s0['MemAvailable'] - s1['MemAvailable']:.1f}",
        ),
        ("Forks made", f"{n}"),
        ("Why it stopped", forked["stop"]),
        ("Forks before the first refusal", f"{forked['first_refusal']}"),
        ("Refusals a measurement lifted", f"{forked['lifted_refusals']}"),
        (f"Fork: run to ready, ms (median of {n})", f"{median(forked['ms']):.0f}"),
        (
            "Idle fork: node MemAvailable it takes, MiB",
            f"{-per_vm(t1, f1, idle, 'MemAvailable'):.1f}",
        ),
        ("Idle fork: VMM pss, MiB", f"{per_vm(t1, f1, idle, 'vmm_pss'):.1f}"),
        (
            "Idle fork: VMM pss, its own (anon), MiB",
            f"{per_vm(t1, f1, idle, 'vmm_anon'):.1f}",
        ),
        ("Idle fork: VMM pss, files, MiB", f"{per_vm(t1, f1, idle, 'vmm_file'):.1f}"),
        ("Guest page_reporting_order", forked["reporting_order"]),
        (f"Touched forks (wrote and deleted {TOUCH_MIB} MiB)", f"{touched}"),
        (
            f"Touched fork: VMM anon it kept after {SETTLE_SECS} s, MiB",
            f"{per_vm(t0, t1, touched, 'vmm_anon'):.1f}",
        ),
        (
            "Touched fork: node MemAvailable it kept, MiB",
            f"{-per_vm(t0, t1, touched, 'MemAvailable'):.1f}",
        ),
        ("Node MemAvailable at the end, MiB", f"{f1['MemAvailable']:.0f}"),
    ]
    lines = [
        f"| Density, 1 vCPU 256 MiB {args.hypervisor} VMs, node in a VM | |",
        "|---|---|",
        f"| Kernel parameters | `{args.kernel_params}` |",
    ]
    lines += [f"| {name} | {value} |" for name, value in rows]
    return "\n".join(lines)


async def main():
    parser = argparse.ArgumentParser(
        description="How many VMs a qarax node VM fits, and what each costs it."
    )
    parser.add_argument("--forks", type=int, default=200, help="most forks to make")
    parser.add_argument(
        "--floor-mib",
        type=int,
        default=256,
        help="stop when the node has less MemAvailable",
    )
    parser.add_argument(
        "--touch", type=int, default=8, help="forks that write and delete memory"
    )
    parser.add_argument(
        "--hypervisor", choices=["cloud_hv", "firecracker"], default="cloud_hv"
    )
    parser.add_argument(
        "--kernel-params",
        help="the guest kernel's command line, by default its console's",
    )
    parser.add_argument("--json", help="also write the raw numbers to this file")
    args = parser.parse_args()
    args.kernel_params = args.kernel_params or KERNEL_PARAMS[args.hypervisor]

    async with Api() as client:
        await check_hosts(client)
        booted = await booted_phase(client, args)
        forked = await forked_phase(client, args)

    print(report(args, booted, forked))
    if args.json:
        with open(args.json, "w") as out:
            json.dump(
                {"args": vars(args), "booted": booted, "forked": forked}, out, indent=1
            )


if __name__ == "__main__":
    asyncio.run(main())
