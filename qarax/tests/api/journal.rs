//! The journal of a VM's guest: which calls are steps of it, what a step
//! keeps of its call and of what came of it, and what forks and snapshots
//! take of it. The guest is a fake; e2e/test_vm_run.py has a real one.

use crate::support::{
    TestApp,
    fake_node::{ForkingNode, add_forking_node, reply},
    running_vm, set_vm_status, spawn_app,
};
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio::{io::AsyncWriteExt, net::TcpStream};
use uuid::Uuid;

struct Guest {
    app: TestApp,
    client: reqwest::Client,
    node: ForkingNode,
    vm_id: Uuid,
}

impl Guest {
    async fn new() -> Self {
        let app = spawn_app().await;
        let (host_id, node) = add_forking_node(&app, "guest-node").await;
        let vm_id = running_vm(&app, host_id, true).await;
        Guest {
            app,
            client: reqwest::Client::new(),
            node,
            vm_id,
        }
    }

    fn url(&self, vm_id: Uuid, path: &str) -> String {
        format!("{}/vms/{vm_id}/{path}", self.app.address)
    }

    async fn post(&self, vm_id: Uuid, path: &str, body: Value) -> (StatusCode, Value) {
        let res = self
            .client
            .post(self.url(vm_id, path))
            .json(&body)
            .send()
            .await
            .unwrap();
        (res.status(), res.json().await.unwrap())
    }

    /// Run `true` in the guest of `vm_id`, which answers with `process`.
    async fn exec(&self, vm_id: Uuid, process: Value) {
        self.node.answer_guest_call(reply(process));
        let (status, body) = self.post(vm_id, "exec", json!({ "argv": ["true"] })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    /// Add a storage pool for snapshots.
    async fn add_snapshot_pool(&self) {
        let res = self
            .client
            .post(format!("{}/storage-pools", self.app.address))
            .json(&json!({
                "name": "journal-pool",
                "pool_type": "local",
                "config": { "path": "/tmp/journal-pool" }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CREATED);
    }

    async fn page(&self, vm_id: Uuid, query: &str) -> Value {
        let res = self
            .client
            .get(self.url(vm_id, &format!("journal?{query}")))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        res.json().await.unwrap()
    }

    async fn journal(&self, vm_id: Uuid) -> Vec<Value> {
        let page = self.page(vm_id, "").await;
        page["items"].as_array().unwrap().clone()
    }

    /// Wait for the VM's step `step` to be recorded, pending or not as
    /// `pending` says.
    async fn wait_for_step(&self, step: usize, pending: bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let journal = self.journal(self.vm_id).await;
            if let Some(step) = journal.get(step - 1)
                && (step["outcome"]["state"] == "pending") == pending
            {
                return step.clone();
            }
            assert!(Instant::now() < deadline, "step {step}: {journal:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

fn process(id: u64, state: Value) -> Value {
    let mut process = json!({
        "id": id,
        "argv": ["true"],
        "cwd": "/",
        "started_at_ms": 1_764_000_000_000u64,
        "duration_ms": 10
    });
    for (key, value) in state.as_object().unwrap() {
        process[key] = value.clone();
    }
    process
}

fn running(id: u64) -> Value {
    process(id, json!({ "state": "running" }))
}

fn exited(id: u64) -> Value {
    process(
        id,
        json!({ "state": "exited", "exit_code": 143, "signal": 15, "timed_out": true }),
    )
}

/// A step's call and outcome: all it keeps but its number and time.
fn calls(journal: &[Value]) -> Vec<(&Value, &Value)> {
    journal
        .iter()
        .map(|step| (&step["call"], &step["outcome"]))
        .collect()
}

fn numbers(steps: &Value) -> Vec<i64> {
    let steps = steps.as_array().unwrap();
    steps.iter().map(|s| s["step"].as_i64().unwrap()).collect()
}

/// An exec, a file write and a signal are steps, with what they were asked
/// but for what may be secret (the values of environment variables, standard
/// input, a file's content); reads aren't.
#[tokio::test]
async fn the_calls_that_change_the_guest_are_steps_without_what_may_be_secret() {
    let guest = Guest::new().await;
    let vm_id = guest.vm_id;

    guest.node.answer_guest_call(reply(exited(7)));
    let (status, body) = guest
        .post(
            vm_id,
            "exec",
            json!({
                "command": "make test",
                "cwd": "/work",
                "user": "app",
                "env": { "TOKEN": "s3cret", "A": "1" },
                "stdin": "hunter2",
                "kill_after_secs": 5,
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let file = json!({ "kind": "file", "size": 6, "mode": 0o755, "modified_ms": 0 });
    guest.node.answer_guest_call(reply(file.clone()));
    let res = guest
        .client
        .put(guest.url(vm_id, "files?path=/work/run.sh&mode=755"))
        .body("hello\n")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    guest.node.answer_guest_call(reply(file));
    let stat = guest.url(vm_id, "files?path=/work/run.sh");
    let res = guest.client.head(stat).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    guest.node.answer_guest_call(reply(running(8)));
    let (status, body) = guest
        .post(vm_id, "processes/8/signal", json!({ "signal": "SIGINT" }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let journal = guest.journal(vm_id).await;
    assert_eq!(
        calls(&journal),
        [
            (
                &json!({
                    "kind": "exec",
                    "argv": ["/bin/sh", "-c", "make test"],
                    "cwd": "/work",
                    "user": "app",
                    "env": ["A", "TOKEN"],
                    "stdin_bytes": 7,
                    "kill_after_secs": 5,
                }),
                &json!({
                    "state": "exited",
                    "process_id": 7,
                    "exit_code": 143,
                    "signal": "SIGTERM",
                    "timed_out": true,
                }),
            ),
            (
                &json!({ "kind": "write_file", "path": "/work/run.sh", "mode": "0755" }),
                &json!({
                    "state": "written",
                    "size": 6,
                    "sha256": "5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03",
                }),
            ),
            (
                &json!({ "kind": "signal", "process_id": 8, "signal": "SIGINT" }),
                &json!({ "state": "done" }),
            ),
        ]
    );
}

/// A call the guest agent doesn't answer is a step that failed. One refused
/// before it is made is none.
#[tokio::test]
async fn a_failed_call_is_a_step_and_a_refused_one_is_not() {
    let guest = Guest::new().await;

    let (status, _) = guest.post(guest.vm_id, "exec", json!({ "argv": [] })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = guest
        .post(guest.vm_id, "exec", json!({ "argv": ["true"] }))
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    let journal = guest.journal(guest.vm_id).await;
    assert_eq!(journal.len(), 1, "{journal:?}");
    assert_eq!(
        journal[0]["outcome"],
        json!({ "state": "failed", "error": "the guest agent did not answer" })
    );
}

#[tokio::test]
async fn a_call_that_cant_be_recorded_is_not_made() {
    let guest = Guest::new().await;
    guest.node.answer_guest_call(reply(exited(1)));
    sqlx::query("DROP TABLE vm_journal")
        .execute(&guest.app.pool)
        .await
        .unwrap();

    let (status, _) = guest
        .post(guest.vm_id, "exec", json!({ "argv": ["true"] }))
        .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(guest.node.guest_calls().is_empty());
}

/// A command that outlasts its exec exits unseen until someone gets its
/// process: the exit goes to the step that started it. A guest that booted
/// again numbers its processes from 1 again, so that is the last step with
/// the ID.
#[tokio::test]
async fn a_step_gets_its_exit_when_its_process_is_next_looked_at() {
    let guest = Guest::new().await;
    guest.exec(guest.vm_id, running(1)).await;
    guest.exec(guest.vm_id, running(1)).await;

    guest.node.answer_guest_call(reply(exited(1)));
    let res = guest
        .client
        .get(guest.url(guest.vm_id, "processes/1"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let journal = guest.journal(guest.vm_id).await;
    assert_eq!(
        journal[0]["outcome"],
        json!({ "state": "running", "process_id": 1 })
    );
    assert_eq!(journal[1]["outcome"]["state"], "exited");
    assert_eq!(journal[1]["outcome"]["exit_code"], 143);
}

/// A caller that gives up on a long exec leaves the command running in the
/// guest, and the journal still learns what came of it.
#[tokio::test]
async fn a_step_gets_its_outcome_after_its_caller_has_gone() {
    let guest = Guest::new().await;
    guest
        .node
        .answer_guest_call_after(Duration::from_secs(2), reply(exited(3)));

    let exec = guest.post(guest.vm_id, "exec", json!({ "argv": ["true"] }));
    tokio::select! {
        answer = exec => panic!("the exec returned: {answer:?}"),
        // Drops the request, and its connection with it.
        _ = guest.wait_for_step(1, true) => {}
    }

    let step = guest.wait_for_step(1, false).await;
    assert_eq!(step["outcome"]["state"], "exited", "{step}");
}

/// A write goes on without its caller too, but not to its end: a file whose
/// caller left midway, by closing or resetting the connection, is not taken
/// for whole.
#[tokio::test]
async fn a_write_whose_caller_leaves_midway_is_a_failed_step_and_no_file() {
    let guest = Guest::new().await;
    let address = guest.app.address.strip_prefix("http://").unwrap();
    let host = address.strip_suffix("/v1").unwrap();
    for (step, reset) in [(1, false), (2, true)] {
        guest.node.answer_guest_call(reply(
            json!({ "kind": "file", "size": 0, "mode": 0, "modified_ms": 0 }),
        ));
        let mut caller = TcpStream::connect(host).await.unwrap();
        let head = format!(
            "PUT /v1/vms/{}/files?path=/a HTTP/1.1\r\nhost: {host}\r\ncontent-length: 100\r\n\r\npart",
            guest.vm_id
        );
        caller.write_all(head.as_bytes()).await.unwrap();
        guest.wait_for_step(step, true).await;
        if reset {
            caller.set_zero_linger().unwrap();
        }
        drop(caller);

        let step = guest.wait_for_step(step, false).await;
        assert_eq!(step["outcome"]["state"], "failed", "{step}");
        assert!(
            !guest
                .node
                .guest_calls()
                .iter()
                .any(|call| call.upload_ended)
        );
    }
}

/// A fork's journal starts with its source's steps up to the last that had
/// returned, and goes on with its own.
#[tokio::test]
async fn a_fork_goes_on_from_its_sources_journal() {
    let guest = Guest::new().await;
    let source = guest.vm_id;
    guest.exec(source, running(1)).await;
    // The source's second step, still being made when it is forked.
    guest
        .node
        .answer_guest_call_after(Duration::from_secs(2), reply(exited(2)));
    let slow = guest.post(source, "exec", json!({ "argv": ["sleep"] }));
    let forked = async {
        guest.wait_for_step(2, true).await;
        let (status, forks) = guest.post(source, "fork", json!({})).await;
        assert_eq!(status, StatusCode::CREATED, "{forks}");
        forks[0].clone()
    };
    let (_, fork) = tokio::join!(slow, forked);
    assert_eq!(fork["forked_at_step"], 1);
    let fork_id: Uuid = fork["id"].as_str().unwrap().parse().unwrap();

    guest.exec(fork_id, exited(2)).await;
    let source_steps = guest.journal(source).await;
    let fork_steps = guest.page(fork_id, "").await["items"].clone();
    assert_eq!(numbers(&fork_steps), [1, 2]);
    assert_eq!(fork_steps[0], source_steps[0]);
    assert_eq!(fork_steps[1]["call"]["argv"], json!(["true"]));
    assert_eq!(source_steps.len(), 2);
    assert_eq!(source_steps[1]["call"]["argv"], json!(["sleep"]));
}

/// A fork from a snapshot starts with its source's steps up to the snapshot's,
/// not those since.
#[tokio::test]
async fn a_fork_from_a_snapshot_goes_on_from_its_step() {
    let guest = Guest::new().await;
    let source = guest.vm_id;
    guest.node.take_snapshots();
    guest.add_snapshot_pool().await;
    guest.exec(source, exited(1)).await;
    let (_, snapshot) = guest.post(source, "snapshots", json!({})).await;
    guest.exec(source, exited(2)).await;

    let body = json!({ "snapshot_id": snapshot["id"] });
    let (status, forks) = guest.post(source, "fork", body).await;
    assert_eq!(status, StatusCode::CREATED, "{forks}");
    assert_eq!(forks[0]["forked_at_step"], 1);
    let fork_id: Uuid = forks[0]["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(
        guest.journal(fork_id).await,
        guest.journal(source).await[..1]
    );
}

/// A snapshot says which step it was taken after, and restoring it is a step
/// that says which steps it undid.
#[tokio::test]
async fn a_restore_is_a_step_back_to_its_snapshots_step() {
    let guest = Guest::new().await;
    let vm_id = guest.vm_id;
    guest.node.take_snapshots();
    guest.add_snapshot_pool().await;

    guest.exec(vm_id, exited(1)).await;
    let (status, snapshot) = guest.post(vm_id, "snapshots", json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{snapshot}");
    assert_eq!(snapshot["journal_step"], 1);
    guest.exec(vm_id, exited(2)).await;

    set_vm_status(&guest.app.pool, vm_id, "SHUTDOWN").await;
    let body = json!({ "snapshot_id": snapshot["id"] });
    let (status, vm) = guest.post(vm_id, "restore", body).await;
    assert_eq!(status, StatusCode::OK, "{vm}");

    let journal = guest.journal(vm_id).await;
    assert_eq!(journal.len(), 3);
    assert_eq!(
        calls(&journal)[2],
        (
            &json!({ "kind": "restore", "snapshot_id": snapshot["id"], "journal_step": 1 }),
            &json!({ "state": "done" }),
        )
    );
    let (_, again) = guest.post(vm_id, "snapshots", json!({})).await;
    assert_eq!(again["journal_step"], 3);
}

#[tokio::test]
async fn the_journal_lists_in_pages_oldest_first() {
    let guest = Guest::new().await;
    for id in 1..=4 {
        guest.exec(guest.vm_id, exited(id)).await;
    }

    let first = guest.page(guest.vm_id, "after_step=1&limit=2").await;
    assert_eq!(numbers(&first["items"]), [2, 3]);
    let cursor = first["next_cursor"].as_str().unwrap();
    let last = guest
        .page(
            guest.vm_id,
            &format!("after_step=1&limit=2&cursor={cursor}"),
        )
        .await;
    assert_eq!(numbers(&last["items"]), [4]);
    assert_eq!(last["next_cursor"], Value::Null);

    let nobody = guest.url(Uuid::new_v4(), "journal");
    let res = guest.client.get(nobody).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}
