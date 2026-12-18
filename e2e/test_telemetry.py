import pytest


@pytest.mark.telemetry
async def test_otel_exports_trace_propagation_and_metrics(
    client, ensure_host_registered, telemetry_collector
):
    await client.post(f"/hosts/{ensure_host_registered}/init")

    telemetry_collector.wait_for_shared_trace({"qarax", "qarax-node"}, timeout=20.0)
    telemetry_collector.wait_for_metric_names(
        "qarax",
        {"qarax.monitor.cycle.duration", "qarax.monitor.cycles.total"},
        timeout=20.0,
    )
