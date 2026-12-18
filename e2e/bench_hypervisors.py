"""How long a VM run from a template takes to boot, answer a command and fork on each
hypervisor, and the memory its VMM holds: measured through the API on the e2e
stack. Not a test, as nothing here judges the numbers, so pytest collects it
only by name:

    bash e2e/run_e2e_tests.sh bench_hypervisors.py -s

CI runs it as the E2E (bench) job and puts the table in the job's summary. Its
runners are VMs themselves, so the times are those of nested virtualization.
"""

import asyncio
import os
import statistics
import time
import uuid

from helpers import NODE_CONTAINER_PREFIX, containers, docker, shell
from test_vm_run import (
    bootable_template,
    fork_vm,
    run_vm,
    vm_cleanup,
)

HYPERVISORS = ["firecracker", "cloud_hv"]
# Where each hypervisor's guest kernel logs as qarax boots an image: Cloud
# Hypervisor on its virtio console, Firecracker, which has none, on the
# serial port but only warnings and errors. Boots with the whole log on the
# serial port are measured too, for what that costs.
CONSOLE = {"cloud_hv": "console=hvc0", "firecracker": "console=ttyS0 quiet"}
SERIAL_CONSOLE = "console=ttyS0"
BOOTS = 5
EXECS = 20
FORKS = 10
BATCH = 4


async def boot(client, made, template_id):
    """Run a VM of the template and wait until it takes commands; returns
    what running it answered and the milliseconds it took."""
    start = time.monotonic()
    created = await run_vm(
        client, f"bench-{uuid.uuid4().hex[:8]}", template_id, idle_timeout_secs=600
    )
    made.append(f"/vms/{created['vm_id']}")
    path = f"/jobs/{created['job_id']}"
    while (job := await client.get(path))["status"] != "completed":
        assert job["status"] != "failed", job.get("error")
        assert time.monotonic() - start < 120, job["status"]
        await asyncio.sleep(0.02)
    return created, (time.monotonic() - start) * 1000


def vmm_memory(vm_id):
    """What the kernel counts for a VM's VMM process, in MiB: all it has
    mapped in (rss), that with shared pages split between their users (pss),
    and what that is made of: memory of its own (anon) and files it has
    mapped (file), which for a fork is the snapshot it restored."""
    # Both VMMs are started with a socket path that has the VM's id. An `if`,
    # so another VM's VMM listed last doesn't end the loop with grep's 1.
    script = f"""
for dir in /proc/[0-9]*; do
    case "$(cat $dir/comm 2>/dev/null)" in
        firecracker|cloud-hyperviso*) ;;
        *) continue ;;
    esac
    if tr '\\0' ' ' < $dir/cmdline | grep -q {vm_id}; then cat $dir/smaps_rollup; fi
done
"""
    for container in containers(NODE_CONTAINER_PREFIX):
        rollup = docker("exec", container, "sh", "-c", script).stdout
        kib = {
            line.split(":")[0]: int(line.split()[1])
            for line in rollup.splitlines()
            if line.endswith(" kB")
        }
        if kib:
            return {
                "rss": kib["Rss"] / 1024,
                "pss": kib["Pss"] / 1024,
                "anon": kib["Pss_Anon"] / 1024,
                "file": kib["Pss_File"] / 1024,
            }
    raise AssertionError(f"no VMM process for VM {vm_id} on any node")


async def measure(client, hypervisor):
    """The numbers for one hypervisor, of 1 vCPU, 256 MiB VMs booted
    from the test kernel and initramfs, without disks or NICs."""
    async with (
        bootable_template(
            client, hypervisor, kernel_params=SERIAL_CONSOLE
        ) as template_id,
        vm_cleanup(client) as made,
    ):
        serial_boots = [
            (await boot(client, made, template_id))[1] for _ in range(BOOTS)
        ]
    async with (
        bootable_template(
            client, hypervisor, kernel_params=CONSOLE[hypervisor]
        ) as template_id,
        vm_cleanup(client) as made,
    ):
        booted = [await boot(client, made, template_id) for _ in range(BOOTS)]
        boots = [took for _, took in booted]
        # The last one is forked; the others would count against what the
        # host has room for.
        source, _ = booted[-1]
        for created, _ in booted[:-1]:
            await client.delete(f"/vms/{created['vm_id']}")
            made.remove(f"/vms/{created['vm_id']}")

        execs = []
        for _ in range(EXECS):
            start = time.monotonic()
            result = await client.post(
                f"/vms/{source['vm_id']}/exec", json=shell("true")
            )
            execs.append((time.monotonic() - start) * 1000)
            assert result["exit_code"] == 0, result

        source_memory = vmm_memory(source["vm_id"])

        # One at a time, then several in one call. The first fork of a VM
        # snapshots all of its memory, and the forks of one call restore one
        # snapshot, as a pool's forks do.
        forks, single = [], []
        for _ in range(FORKS):
            start = time.monotonic()
            forks += await fork_vm(client, made, source, 1)
            single.append((time.monotonic() - start) * 1000)
        start = time.monotonic()
        forks += await fork_vm(client, made, source, BATCH)
        batch = (time.monotonic() - start) * 1000 / BATCH

        # Each answers a command, so it is a running guest that is measured.
        for fork in forks:
            result = await client.post(f"/vms/{fork['id']}/exec", json=shell("true"))
            assert result["exit_code"] == 0, result
        forked = [vmm_memory(fork["id"]) for fork in forks]
        alone, together = forked[:FORKS], forked[FORKS:]

        return {
            "boot": boots,
            "serial boot": serial_boots,
            "exec": execs,
            "first fork": single[:1],
            "later forks": single[1:],
            "batch": [batch],
            "booted": source_memory,
            "alone": alone,
            "together": together,
        }


def times(values):
    return f"{statistics.median(values):.0f} ({min(values):.0f}-{max(values):.0f})"


def memory(samples, key):
    return f"{statistics.median(sample[key] for sample in samples):.1f}"


def table(results):
    rows = [
        (f"Boot to ready, ms: median of {BOOTS} (range)", lambda r: times(r["boot"])),
        (
            f"Boot to ready, whole kernel log on serial, ms: median of {BOOTS} (range)",
            lambda r: times(r["serial boot"]),
        ),
        (f"Exec of `true`, ms: median of {EXECS} (range)", lambda r: times(r["exec"])),
        ("First fork, ms", lambda r: f"{r['first fork'][0]:.0f}"),
        (
            f"Later forks, ms: median of {FORKS - 1} (range)",
            lambda r: times(r["later forks"]),
        ),
        (f"{BATCH} forks in one call, ms per fork", lambda r: f"{r['batch'][0]:.0f}"),
        ("Booted VM, MiB: rss", lambda r: memory([r["booted"]], "rss")),
        ("Booted VM, MiB: pss", lambda r: memory([r["booted"]], "pss")),
        ("Booted VM, MiB: pss, its own", lambda r: memory([r["booted"]], "anon")),
        ("Booted VM, MiB: pss, files", lambda r: memory([r["booted"]], "file")),
        ("Fork made alone, MiB: pss", lambda r: memory(r["alone"], "pss")),
        ("Fork made alone, MiB: pss, its own", lambda r: memory(r["alone"], "anon")),
        ("Fork made alone, MiB: pss, files", lambda r: memory(r["alone"], "file")),
        (
            f"Fork made with {BATCH - 1} others, MiB: pss",
            lambda r: memory(r["together"], "pss"),
        ),
        (
            f"Fork made with {BATCH - 1} others, MiB: pss, its own",
            lambda r: memory(r["together"], "anon"),
        ),
        (
            f"Fork made with {BATCH - 1} others, MiB: pss, files",
            lambda r: memory(r["together"], "file"),
        ),
    ]
    lines = [
        "| 1 vCPU, 256 MiB VM (medians) | " + " | ".join(results) + " |",
        "|---|" + "---|" * len(results),
    ]
    for name, cell in rows:
        cells = " | ".join(cell(result) for result in results.values())
        lines.append(f"| {name} | {cells} |")
    return "\n".join(lines)


async def test_hypervisor_benchmark(client):
    results = {}
    for hypervisor in HYPERVISORS:
        results[hypervisor] = await measure(client, hypervisor)
    report = table(results)
    print(f"\n{report}\n")
    if summary := os.getenv("GITHUB_STEP_SUMMARY"):
        with open(summary, "a") as file:
            file.write(f"## Hypervisor benchmark\n\n{report}\n")
