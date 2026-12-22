//! The process routes, short of a guest: what qarax asks the guest agent for
//! each request, what it makes of each answer, and what it refuses before
//! calling the agent. The agent itself is tested in qarax-init, and the
//! whole path in e2e/test_vm_run.py.

use crate::support::{
    TestApp,
    fake_node::{ForkingNode, add_forking_node, agent_error, reply},
    idle_for_four_minutes, running_vm, set_vm_status, spawn_app,
};
use guest_protocol::{FrameKind, encode_frame};
use reqwest::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

/// A process as the agent describes one: SIGTERMed at its time limit.
fn timed_out_process(id: u64) -> Value {
    json!({
        "id": id,
        "argv": ["/bin/sh", "-c", "sleep 100"],
        "cwd": "/work",
        "state": "exited",
        "exit_code": 143,
        "signal": 15,
        "timed_out": true,
        "started_at_ms": 1_764_000_000_123u64,
        "duration_ms": 5002,
        "output": {
            "text": "started\n",
            "from": 0,
            "next_offset": 8,
            "omitted_bytes": 0,
            "log_path": format!("/run/qarax/processes/{id}/output")
        }
    })
}

fn running_process(id: u64) -> Value {
    json!({
        "id": id,
        "argv": ["sleep", "100"],
        "cwd": "/",
        "state": "running",
        "started_at_ms": 1_764_000_000_000u64,
        "duration_ms": 10
    })
}

async fn guest_vm(app: &TestApp) -> (Uuid, ForkingNode) {
    let (host_id, node) = add_forking_node(app, "guest-node").await;
    (running_vm(app, host_id, true).await, node)
}

#[tokio::test]
async fn exec_asks_the_guest_agent_and_returns_the_process() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (vm_id, node) = guest_vm(&app).await;
    node.answer_guest_call(reply(timed_out_process(7)));

    let res = client
        .post(format!("{}/vms/{vm_id}/exec", app.address))
        .json(&json!({
            "command": "sleep 100",
            "kill_after_secs": 5,
            "env": { "A": "1" },
            "user": "app",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let process: Value = res.json().await.unwrap();
    assert_eq!(
        process,
        json!({
            "id": 7,
            "argv": ["/bin/sh", "-c", "sleep 100"],
            "cwd": "/work",
            "state": "exited",
            "exit_code": 143,
            "signal": "SIGTERM",
            "timed_out": true,
            "started_at": "2025-11-24T16:00:00.123Z",
            "duration_ms": 5002,
            "output": {
                "text": "started\n",
                "from": 0,
                "next_offset": 8,
                "omitted_bytes": 0,
                "log_path": "/run/qarax/processes/7/output"
            }
        })
    );

    let calls = node.guest_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].vm_id, vm_id.to_string());
    assert_eq!(
        calls[0].request,
        json!({
            "v": 2,
            "op": "exec",
            "command": { "shell": "sleep 100" },
            "user": "app",
            "env": { "A": "1" },
            "wait_secs": 30,
            "kill_after_secs": 5,
            "max_output_bytes": 16384
        })
    );
}

#[tokio::test]
async fn exec_refuses_what_the_guest_agent_would_not_take() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (vm_id, node) = guest_vm(&app).await;
    let exec = |body: Value| {
        client
            .post(format!("{}/vms/{vm_id}/exec", app.address))
            .json(&body)
            .send()
    };

    for (body, because) in [
        (
            json!({ "command": "true", "argv": ["true"] }),
            "one of command and argv",
        ),
        (json!({}), "one of command and argv"),
        (json!({ "argv": [] }), "name a program"),
        (json!({ "argv": ["ls"], "cwd": "tmp" }), "absolute"),
        (json!({ "argv": ["ls"], "wait_secs": 301 }), "300"),
        (
            json!({ "argv": ["ls"], "kill_after_secs": 0 }),
            "kill_after_secs",
        ),
        (
            json!({ "argv": ["ls"], "max_output_bytes": 10 }),
            "max_output_bytes",
        ),
    ] {
        let res = exec(body.clone()).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let text = res.text().await.unwrap();
        assert!(
            text.contains(because),
            "expected {because:?} for {body}: {text}"
        );
    }
    assert!(node.guest_calls().is_empty());
}

#[tokio::test]
async fn processes_need_a_running_vm_with_the_guest_agent() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (host_id, node) = add_forking_node(&app, "guest-node").await;
    let without_agent = running_vm(&app, host_id, false).await;
    let stopped = running_vm(&app, host_id, true).await;
    set_vm_status(&app.pool, stopped, "SHUTDOWN").await;

    for (vm_id, status) in [
        (without_agent, StatusCode::UNPROCESSABLE_ENTITY),
        (stopped, StatusCode::CONFLICT),
        (Uuid::new_v4(), StatusCode::NOT_FOUND),
    ] {
        let res = client
            .get(format!("{}/vms/{vm_id}/processes", app.address))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), status);
    }
    assert!(node.guest_calls().is_empty());
}

#[tokio::test]
async fn guest_agent_failures_have_their_own_statuses() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (vm_id, node) = guest_vm(&app).await;

    for (answer, status) in [
        (Some(agent_error("not_found")), StatusCode::NOT_FOUND),
        (Some(agent_error("evicted")), StatusCode::GONE),
        (Some(agent_error("busy")), StatusCode::TOO_MANY_REQUESTS),
        (
            Some(agent_error("invalid")),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (Some(agent_error("unsupported")), StatusCode::CONFLICT),
        (Some(agent_error("internal")), StatusCode::BAD_GATEWAY),
        // An agent older than the protocol answers any line with JSON.
        (
            Some(
                br#"{"exit_code":1,"stdout":"","stderr":"bad request","timed_out":false}"#.to_vec(),
            ),
            StatusCode::CONFLICT,
        ),
        // One that closes the call mid-frame.
        (
            Some(reply(running_process(3))[..9].to_vec()),
            StatusCode::BAD_GATEWAY,
        ),
        // One that doesn't answer yet, as while its VM boots.
        (None, StatusCode::SERVICE_UNAVAILABLE),
    ] {
        if let Some(answer) = answer.clone() {
            node.answer_guest_call(answer);
        }
        let res = client
            .get(format!("{}/vms/{vm_id}/processes/3", app.address))
            .send()
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            status,
            "{:?}",
            answer.as_deref().map(String::from_utf8_lossy)
        );
    }
    let calls = node.guest_calls();
    assert_eq!(
        calls[0].request,
        json!({ "v": 2, "op": "get", "id": 3, "wait_secs": 0, "since": 0, "max_output_bytes": 16384 })
    );
}

#[tokio::test]
async fn processes_list_in_pages_newest_first() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (vm_id, node) = guest_vm(&app).await;
    let list = |query: &'static str| {
        client
            .get(format!("{}/vms/{vm_id}/processes?{query}", app.address))
            .send()
    };

    // The agent is asked for one more than the page holds, which says
    // whether another page follows.
    node.answer_guest_call(reply(json!({
        "processes": [running_process(9), timed_out_process(8), running_process(5)]
    })));
    let page: Value = list("limit=2&running=true")
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ids: Vec<&Value> = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| &p["id"])
        .collect();
    assert_eq!(ids, [&json!(9), &json!(8)]);
    assert_eq!(page["next_cursor"], "8");

    node.answer_guest_call(reply(json!({ "processes": [running_process(5)] })));
    let page: Value = list("limit=2&running=true&cursor=8")
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page["items"][0]["id"], 5);
    assert_eq!(page["next_cursor"], Value::Null);

    let requests: Vec<Value> = node.guest_calls().into_iter().map(|c| c.request).collect();
    assert_eq!(
        requests,
        [
            json!({ "v": 2, "op": "list", "running_only": true, "limit": 3 }),
            json!({ "v": 2, "op": "list", "running_only": true, "before": 8, "limit": 3 }),
        ]
    );

    for query in ["limit=0", "limit=1001", "cursor=x"] {
        let res = client
            .get(format!("{}/vms/{vm_id}/processes?{query}", app.address))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY, "{query}");
    }
}

#[tokio::test]
async fn output_is_the_raw_bytes_the_agent_streams() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (vm_id, node) = guest_vm(&app).await;
    let mut answer = reply(json!({ "from": 4096, "size": 5000, "running": true }));
    answer.extend(encode_frame(FrameKind::Data, b"hello "));
    // What the agent sends a follower while the process is quiet.
    answer.extend(encode_frame(FrameKind::Data, b""));
    answer.extend(encode_frame(FrameKind::Data, b"world\n"));
    answer.extend(encode_frame(FrameKind::End, b""));
    node.answer_guest_call(answer);

    let res = client
        .get(format!(
            "{}/vms/{vm_id}/processes/4/output?offset=-100&follow=true",
            app.address
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let header = |name: &str| res.headers()[name].to_str().unwrap().to_string();
    assert_eq!(header("content-type"), "application/octet-stream");
    assert_eq!(header("x-qarax-output-from"), "4096");
    assert_eq!(header("x-qarax-output-size"), "5000");
    assert_eq!(header("x-qarax-process-running"), "true");
    assert_eq!(res.text().await.unwrap(), "hello world\n");

    assert_eq!(
        node.guest_calls()[0].request,
        json!({ "v": 2, "op": "output", "id": 4, "offset": -100, "follow": true })
    );
}

#[tokio::test]
async fn signal_defaults_to_sigterm() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (vm_id, node) = guest_vm(&app).await;

    for body in [json!({}), json!({ "signal": "SIGKILL" })] {
        node.answer_guest_call(reply(running_process(2)));
        let res = client
            .post(format!("{}/vms/{vm_id}/processes/2/signal", app.address))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }
    let signals: Vec<Value> = node
        .guest_calls()
        .into_iter()
        .map(|c| c.request["signal"].clone())
        .collect();
    assert_eq!(signals, ["SIGTERM", "SIGKILL"]);
}

async fn idle_secs(app: &TestApp, vm_id: Uuid) -> f64 {
    sqlx::query_scalar(
        "SELECT EXTRACT(EPOCH FROM NOW() - last_activity_at)::float8 FROM vms WHERE id = $1",
    )
    .bind(vm_id)
    .fetch_one(&app.pool)
    .await
    .unwrap()
}

/// A call to a VM's guest is the VM's activity, which keeps it from counting
/// as idle; a call that is refused is not.
#[tokio::test]
async fn a_call_to_a_guest_is_its_vms_activity() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (host_id, node) = add_forking_node(&app, "guest-node").await;
    let vm_id = running_vm(&app, host_id, true).await;
    idle_for_four_minutes(&app, vm_id).await;
    node.answer_guest_call(reply(running_process(1)));

    let res = client
        .post(format!("{}/vms/{vm_id}/exec", app.address))
        .json(&json!({ "argv": ["sleep", "100"], "wait_secs": 0 }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(idle_secs(&app, vm_id).await < 60.0);
    assert_eq!(node.guest_calls()[0].vm_id, vm_id.to_string());

    let stopped = running_vm(&app, host_id, true).await;
    idle_for_four_minutes(&app, stopped).await;
    set_vm_status(&app.pool, stopped, "SHUTDOWN").await;
    let res = client
        .post(format!("{}/vms/{stopped}/exec", app.address))
        .json(&json!({ "argv": ["true"] }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    assert!(idle_secs(&app, stopped).await > 200.0);
    assert_eq!(node.guest_calls().len(), 1);
}

/// A keepalive is a VM's activity too, for one used in ways qarax doesn't
/// see.
#[tokio::test]
async fn a_keepalive_is_a_vms_activity() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (host_id, _node) = add_forking_node(&app, "keepalive-node").await;
    let vm_id = running_vm(&app, host_id, true).await;
    idle_for_four_minutes(&app, vm_id).await;

    let res = client
        .post(format!("{}/vms/{vm_id}/keepalive", app.address))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    assert!(idle_secs(&app, vm_id).await < 60.0);

    let res = client
        .post(format!("{}/vms/{}/keepalive", app.address, Uuid::new_v4()))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

/// A call to a suspended VM's guest wakes the VM on its node first.
#[tokio::test]
async fn a_call_to_a_suspended_vms_guest_wakes_it() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (vm_id, node) = guest_vm(&app).await;
    set_vm_status(&app.pool, vm_id, "SUSPENDED").await;
    node.answer_guest_call(reply(timed_out_process(7)));

    let res = client
        .post(format!("{}/vms/{vm_id}/exec", app.address))
        .json(&json!({ "command": "sleep 100" }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let woken = node.woken();
    assert_eq!(woken.len(), 1);
    assert_eq!(woken[0].vm_id, vm_id.to_string());
    assert_eq!(node.guest_calls().len(), 1);
    let vm: Value = client
        .get(format!("{}/vms/{vm_id}", app.address))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(vm["status"], "running");
}
