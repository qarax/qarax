"""How long a sandbox takes to boot, answer a command and fork on each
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
from test_sandboxes import (
    bootable_sandbox_template,
    create_sandbox,
    fork_sandbox,
    sandbox_cleanup,
)

HYPERVISORS = ["firecracker", "cloud_hv"]
BOOTS = 5
EXECS = 20
FORKS = 10
BATCH = 4


async def boot(client, sandbox_ids, template_id):
    """Create a sandbox and wait until it is ready; returns what creating it
    did and the milliseconds it took."""
    start = time.monotonic()
    created = await create_sandbox(
        client, f"bench-{uuid.uuid4().hex[:8]}", template_id, idle_timeout_secs=600
    )
    sandbox_ids.append(created["id"])
    while (sandbox := await client.get(f"/sandboxes/{created['id']}"))[
        "status"
    ] != "ready":
        assert sandbox["status"] != "error", sandbox.get("error_message")
        assert time.monotonic() - start < 120, sandbox["status"]
        await asyncio.sleep(0.02)
    return created, (time.monotonic() - start) * 1000


def vmm_memory(vm_id):
    """What the kernel counts for a VM's VMM process, in MiB: all it has
    mapped in (rss), that with shared pages split between their users (pss),
    and what that is made of: memory of its own (anon) and files it has
    mapped (file), which for a fork is the snapshot it restored."""
    # Both VMMs are started with a socket path that has the VM's id.
    script = f"""
for dir in /proc/[0-9]*; do
    case "$(cat $dir/comm 2>/dev/null)" in
        firecracker|cloud-hyperviso*) ;;
        *) continue ;;
    esac
    tr '\\0' ' ' < $dir/cmdline | grep -q {vm_id} && cat $dir/smaps_rollup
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
    """The numbers for one hypervisor, of 1 vCPU, 256 MiB sandboxes booted
    from the test kernel and initramfs, without disks or NICs."""
    async with (
        bootable_sandbox_template(client, hypervisor) as template_id,
        sandbox_cleanup(client) as sandbox_ids,
    ):
        booted = [await boot(client, sandbox_ids, template_id) for _ in range(BOOTS)]
        boots = [took for _, took in booted]
        # The last one is forked; the others would count against what the
        # host has room for.
        source, _ = booted[-1]
        for created, _ in booted[:-1]:
            await client.delete(f"/sandboxes/{created['id']}")
            sandbox_ids.remove(created["id"])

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
            forks += await fork_sandbox(client, sandbox_ids, source, 1)
            single.append((time.monotonic() - start) * 1000)
        start = time.monotonic()
        forks += await fork_sandbox(client, sandbox_ids, source, BATCH)
        batch = (time.monotonic() - start) * 1000 / BATCH

        # Each answers a command, so it is a running guest that is measured.
        for fork in forks:
            result = await client.post(f"/vms/{fork['vm_id']}/exec", json=shell("true"))
            assert result["exit_code"] == 0, result
        forked = [vmm_memory(fork["vm_id"]) for fork in forks]
        alone, together = forked[:FORKS], forked[FORKS:]

        return {
            "boot": boots,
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
        "| 1 vCPU, 256 MiB sandbox (medians) | " + " | ".join(results) + " |",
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
