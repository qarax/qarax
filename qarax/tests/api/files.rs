//! The file routes, short of a guest: what qarax asks the guest agent for
//! each request, what it sends it of a file, what it makes of each answer,
//! and what it refuses before calling the agent. The agent itself is tested
//! in qarax-init, and the whole path in e2e/test_sandboxes.py.

use crate::support::{
    TestApp,
    fake_node::{ForkingNode, add_forking_node, agent_error, reply},
    running_vm, sandbox_on, spawn_app,
};
use guest_protocol::{FrameKind, encode_frame};
use reqwest::{StatusCode, header};
use serde_json::json;
use uuid::Uuid;

/// What the agent says a file is: changed at 2025-11-24T16:00:00Z.
fn file_info(kind: &str, size: u64, mode: u32) -> Vec<u8> {
    reply(json!({
        "kind": kind,
        "size": size,
        "mode": mode,
        "modified_ms": 1_764_000_000_000u64
    }))
}

async fn guest_vm(app: &TestApp) -> (Uuid, ForkingNode) {
    let (host_id, node) = add_forking_node(app, "guest-node").await;
    (running_vm(app, host_id, true).await, node)
}

#[tokio::test]
async fn a_written_file_follows_its_request_in_frames() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (vm_id, node) = guest_vm(&app).await;
    node.answer_guest_call(file_info("file", 200_000, 0o755));
    // Every byte value, over several frames.
    let bytes: Vec<u8> = (0..=255u8).cycle().take(200_000).collect();

    let res = client
        .put(format!(
            "{}/vms/{vm_id}/files?path=/work/data.bin&mode=755",
            app.address
        ))
        .body(bytes.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.json::<serde_json::Value>().await.unwrap(),
        json!({
            "kind": "file",
            "size": 200_000,
            "mode": "0755",
            "modified": "2025-11-24T16:00:00Z"
        })
    );

    let calls = node.guest_calls();
    assert_eq!(
        calls[0].request,
        json!({ "v": 2, "op": "write_file", "path": "/work/data.bin", "mode": 0o755 })
    );
    assert!(calls[0].upload == bytes, "the agent got other bytes");
    assert!(calls[0].upload_ended);
}

#[tokio::test]
async fn a_file_is_read_as_the_agent_sends_it() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (vm_id, node) = guest_vm(&app).await;
    let mut answer = file_info("file", 11, 0o600);
    answer.extend(encode_frame(FrameKind::Data, b"hello "));
    // A keepalive, which is no byte of the file.
    answer.extend(encode_frame(FrameKind::Data, b""));
    answer.extend(encode_frame(FrameKind::Data, b"world"));
    answer.extend(encode_frame(FrameKind::End, b""));
    node.answer_guest_call(answer);

    let res = client
        .get(format!("{}/vms/{vm_id}/files?path=/etc/motd", app.address))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let headers = res.headers().clone();
    assert_eq!(res.bytes().await.unwrap(), "hello world");
    assert_eq!(headers["x-qarax-file-kind"], "file");
    assert_eq!(headers["x-qarax-file-size"], "11");
    assert_eq!(headers["x-qarax-file-mode"], "0600");
    assert_eq!(
        headers[header::LAST_MODIFIED],
        "Mon, 24 Nov 2025 16:00:00 GMT"
    );
    assert_eq!(
        node.guest_calls()[0].request,
        json!({ "v": 2, "op": "read_file", "path": "/etc/motd" })
    );
}

#[tokio::test]
async fn a_read_the_agent_cannot_finish_fails_the_body() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (vm_id, node) = guest_vm(&app).await;
    let mut answer = file_info("file", 100, 0o644);
    answer.extend(encode_frame(FrameKind::Data, b"the first part"));
    answer.extend(agent_error("internal"));
    node.answer_guest_call(answer);

    // The response may fail before its head is out, or midway through its
    // body: either way, not as a whole file.
    let read = async {
        client
            .get(format!(
                "{}/vms/{vm_id}/files?path=/var/log/big",
                app.address
            ))
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await
    };
    assert!(read.await.is_err(), "a cut-short file read as whole");
}

#[tokio::test]
async fn a_stat_is_answered_in_headers() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (vm_id, node) = guest_vm(&app).await;
    node.answer_guest_call(file_info("directory", 4096, 0o1777));

    let res = client
        .head(format!("{}/vms/{vm_id}/files?path=/tmp", app.address))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()[header::CONTENT_LENGTH], "4096");
    assert_eq!(res.headers()["x-qarax-file-kind"], "directory");
    assert_eq!(res.headers()["x-qarax-file-mode"], "1777");
    assert_eq!(
        node.guest_calls()[0].request,
        json!({ "v": 2, "op": "stat", "path": "/tmp" })
    );
}

#[tokio::test]
async fn paths_and_modes_the_agent_would_not_take_are_refused_before_it() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (vm_id, node) = guest_vm(&app).await;
    let files = format!("{}/vms/{vm_id}/files", app.address);

    for (request, because) in [
        (
            client.get(format!("{files}?path=etc/motd")),
            "a relative path",
        ),
        (client.head(format!("{files}?path=etc")), "a relative path"),
        (client.put(format!("{files}?path=a.txt")), "a relative path"),
        (
            client.put(format!("{files}?path=/a&mode=999")),
            "a mode not in octal",
        ),
        (
            client.put(format!("{files}?path=/a&mode=17777")),
            "more than permission bits",
        ),
    ] {
        let res = request.body("x").send().await.unwrap();
        assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY, "{because}");
    }
    assert!(node.guest_calls().is_empty());
}

#[tokio::test]
async fn what_the_guest_refuses_is_a_conflict_and_nothing_there_not_found() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (vm_id, node) = guest_vm(&app).await;
    let files = format!("{}/vms/{vm_id}/files", app.address);

    node.answer_guest_call(agent_error("refused"));
    let res = client
        .put(format!("{files}?path=/usr"))
        .body("x")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    assert!(res.text().await.unwrap().contains("the agent says refused"));

    node.answer_guest_call(agent_error("not_found"));
    let res = client
        .get(format!("{files}?path=/no/such/file"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_sandboxs_files_are_its_vms() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (host_id, node) = add_forking_node(&app, "guest-node").await;
    let vm_id = running_vm(&app, host_id, true).await;
    let sandbox_id = sandbox_on(&app, vm_id, "READY").await;
    node.answer_guest_call(file_info("file", 2, 0o644));

    let res = client
        .put(format!(
            "{}/sandboxes/{sandbox_id}/files?path=/work/a.py",
            app.address
        ))
        .body("1\n")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let calls = node.guest_calls();
    assert_eq!(calls[0].vm_id, vm_id.to_string());
    assert_eq!(calls[0].upload, b"1\n");
}
