//! The ingress, with a server that the tests run where the guest's would be:
//! what a request to a VM's hostname wakes, what of it reaches the server and
//! what comes back. The agent's end of the connection is tested in qarax-init,
//! and the whole path in e2e/test_vm_run.py.

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::Request,
    response::IntoResponse,
    routing::get,
};
use futures::StreamExt;
use hyper_util::rt::TokioIo;
use qarax::configuration::AuthSettings;
use reqwest::{
    Method, StatusCode,
    header::{AUTHORIZATION, CONNECTION, HOST, UPGRADE},
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc,
};
use uuid::Uuid;

use crate::support::{
    INGRESS_DOMAIN, TestApp,
    fake_node::{ForkingNode, add_forking_node},
    idle_for_four_minutes, running_vm, set_vm_status, spawn_app, spawn_app_with_auth,
};

/// Runs `router` as the server in the guests of `node`.
async fn serve_in_guests(node: &ForkingNode, router: Router) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    node.serve_in_guests(listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
}

/// A server that answers with the request it got.
fn mirror() -> Router {
    Router::new().fallback(|request: Request| async {
        let (parts, body) = request.into_parts();
        let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        let headers: serde_json::Map<String, Value> = parts
            .headers
            .iter()
            .map(|(name, value)| (name.to_string(), json!(value.to_str().unwrap())))
            .collect();
        Json(json!({
            "method": parts.method.as_str(),
            "uri": parts.uri.to_string(),
            "headers": headers,
            "body": String::from_utf8(body.to_vec()).unwrap(),
        }))
    })
}

async fn guest_vm(app: &TestApp) -> (Uuid, ForkingNode) {
    let (host_id, node) = add_forking_node(app, "guest-node").await;
    (running_vm(app, host_id, true).await, node)
}

/// The hostname of port 8080 of `vm`, a name or an ID.
fn hostname(vm: impl std::fmt::Display) -> String {
    format!("8080-{vm}.{INGRESS_DOMAIN}")
}

async fn status_of(app: &TestApp, vm_id: Uuid) -> String {
    sqlx::query_scalar("SELECT status::TEXT FROM vms WHERE id = $1")
        .bind(vm_id)
        .fetch_one(&app.pool)
        .await
        .unwrap()
}

async fn idle_secs(app: &TestApp, vm_id: Uuid) -> f64 {
    sqlx::query_scalar(
        "SELECT EXTRACT(EPOCH FROM NOW() - last_activity_at)::FLOAT8 FROM vms WHERE id = $1",
    )
    .bind(vm_id)
    .fetch_one(&app.pool)
    .await
    .unwrap()
}

/// The first request finds the VM suspended, by its ID; the next, by its name,
/// running.
#[tokio::test]
async fn a_request_wakes_a_suspended_vm_and_reaches_its_server() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (vm_id, node) = guest_vm(&app).await;
    serve_in_guests(&node, mirror()).await;
    set_vm_status(&app.pool, vm_id, "SUSPENDED").await;

    let host = hostname(vm_id);
    let res = client
        .post(format!("http://{}/mcp?session=1", app.ingress))
        .header(HOST, &host)
        .header(AUTHORIZATION, "Bearer for-the-guest")
        .header("x-qarax-token", "not-for-the-guest")
        .header(CONNECTION, "x-this-hop")
        .header("x-this-hop", "1")
        .header("x-forwarded-for", "192.0.2.1")
        .body("a request")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let got: Value = res.json().await.unwrap();
    assert_eq!(got["method"], "POST");
    assert_eq!(got["uri"], "/mcp?session=1");
    assert_eq!(got["body"], "a request");
    let headers = &got["headers"];
    assert_eq!(headers["host"], host);
    assert_eq!(headers["authorization"], "Bearer for-the-guest");
    assert_eq!(headers.get("x-qarax-token"), None);
    assert_eq!(headers.get("x-this-hop"), None);
    // The last of the two: the mirror keeps one value a name.
    assert_eq!(headers["x-forwarded-for"], "127.0.0.1");

    assert_eq!(node.woken().len(), 1);
    assert_eq!(status_of(&app, vm_id).await, "RUNNING");
    let calls = node.guest_calls();
    assert_eq!(calls[0].vm_id, vm_id.to_string());
    assert_eq!(calls[0].request, json!({ "op": "connect", "port": 8080 }));

    let name: String = sqlx::query_scalar("SELECT name FROM vms WHERE id = $1")
        .bind(vm_id)
        .fetch_one(&app.pool)
        .await
        .unwrap();
    let res = client
        .get(format!("http://{}/", app.ingress))
        .header(HOST, hostname(name))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(node.woken().len(), 1);
}

/// Runs a server in the guests of `node` whose one response is what the test
/// sends it, as it does.
async fn serve_events_in_guests(node: &ForkingNode) -> mpsc::Sender<Bytes> {
    let (events, sent) = mpsc::channel::<Bytes>(1);
    let sent = Arc::new(Mutex::new(Some(sent)));
    let router = Router::new().fallback(move || {
        let sent = sent.lock().unwrap().take().unwrap();
        let events = tokio_stream::wrappers::ReceiverStream::new(sent);
        async move { Body::from_stream(events.map(Ok::<_, std::io::Error>)) }
    });
    serve_in_guests(node, router).await;
    events
}

/// However short its idle timeout, and though the server is quiet.
#[tokio::test]
async fn a_vm_is_not_idle_during_a_response() {
    let app = spawn_app().await;
    let (vm_id, node) = guest_vm(&app).await;
    let events = serve_events_in_guests(&node).await;
    sqlx::query("UPDATE vms SET idle_timeout_secs = 1, last_activity_at = NOW() WHERE id = $1")
        .bind(vm_id)
        .execute(&app.pool)
        .await
        .unwrap();

    events.send("thinking".into()).await.unwrap();
    let mut res = reqwest::Client::new()
        .get(format!("http://{}/", app.ingress))
        .header(HOST, hostname(vm_id))
        .send()
        .await
        .unwrap();
    assert_eq!(res.chunk().await.unwrap().unwrap(), "thinking");
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let idle = idle_secs(&app, vm_id).await;
        assert!(idle < 1.0, "idle for {idle} s during a response");
    }
    drop(events);
    assert_eq!(res.chunk().await.unwrap(), None);
}

/// Events reach the client as the server sends them, not once the response
/// has ended.
#[tokio::test]
async fn a_response_streams_as_it_comes() {
    let app = spawn_app().await;
    let (vm_id, node) = guest_vm(&app).await;
    let events = serve_events_in_guests(&node).await;

    events.send("one".into()).await.unwrap();
    let mut res = reqwest::Client::new()
        .get(format!("http://{}/events", app.ingress))
        .header(HOST, hostname(vm_id))
        .send()
        .await
        .unwrap();
    assert_eq!(res.chunk().await.unwrap().unwrap(), "one");
    events.send("two".into()).await.unwrap();
    assert_eq!(res.chunk().await.unwrap().unwrap(), "two");
    drop(events);
    assert_eq!(res.chunk().await.unwrap(), None);
}

/// As a WebSocket's: the connection changes protocol, and is the VM's activity
/// until it closes, if it lasted over a second.
#[tokio::test]
async fn an_upgraded_connection_reaches_the_server() {
    let app = spawn_app().await;
    let (vm_id, node) = guest_vm(&app).await;
    let router = Router::new().route(
        "/echo",
        get(|mut request: Request| async move {
            assert_eq!(request.headers()[UPGRADE], "echo");
            let upgraded = hyper::upgrade::on(&mut request);
            tokio::spawn(async move {
                let (mut from, mut to) = tokio::io::split(TokioIo::new(upgraded.await.unwrap()));
                tokio::io::copy(&mut from, &mut to).await.unwrap();
                to.shutdown().await.unwrap();
            });
            let headers = [(CONNECTION, "upgrade"), (UPGRADE, "echo")];
            (StatusCode::SWITCHING_PROTOCOLS, headers).into_response()
        }),
    );
    serve_in_guests(&node, router).await;

    let res = reqwest::Client::new()
        .get(format!("http://{}/echo", app.ingress))
        .header(HOST, hostname(vm_id))
        .header(CONNECTION, "upgrade")
        .header(UPGRADE, "echo")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SWITCHING_PROTOCOLS);
    let mut connection = res.upgrade().await.unwrap();
    for message in ["ping", "pong"] {
        connection.write_all(message.as_bytes()).await.unwrap();
        let mut echoed = [0; 4];
        connection.read_exact(&mut echoed).await.unwrap();
        assert_eq!(echoed, message.as_bytes());
    }

    idle_for_four_minutes(&app, vm_id).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    connection.shutdown().await.unwrap();
    assert_eq!(connection.read(&mut [0; 1]).await.unwrap(), 0);
    let deadline = Instant::now() + Duration::from_secs(5);
    while idle_secs(&app, vm_id).await > 60.0 {
        assert!(
            Instant::now() < deadline,
            "the connection's end wasn't the VM's activity"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// With API tokens on, the ingress takes one too, in a header of its own:
/// Authorization is the guest's.
#[tokio::test]
async fn the_ingress_takes_an_api_token() {
    let app = spawn_app_with_auth(AuthSettings {
        enabled: true,
        tokens: vec!["test-token".to_string()],
    })
    .await;
    let vm_id = Uuid::new_v4();
    let client = reqwest::Client::new();
    let get = |token: Option<(&'static str, &'static str)>| {
        let mut request = client
            .get(format!("http://{}/", app.ingress))
            .header(HOST, hostname(vm_id));
        if let Some((header, value)) = token {
            request = request.header(header, value);
        }
        request.send()
    };
    for refused in [
        None,
        Some(("x-qarax-token", "wrong-token")),
        Some(("authorization", "Bearer test-token")),
    ] {
        let res = get(refused).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{refused:?}");
    }
    // Let in: there is no such VM.
    let res = get(Some(("x-qarax-token", "test-token"))).await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

/// Without a token, a request goes to the ports the VM has open and no others:
/// one to another doesn't wake the VM, nor say whether there is one.
#[tokio::test]
async fn an_open_port_takes_requests_without_a_token() {
    let app = spawn_app_with_auth(AuthSettings {
        enabled: true,
        tokens: vec!["test-token".to_string()],
    })
    .await;
    let (vm_id, node) = guest_vm(&app).await;
    serve_in_guests(&node, mirror()).await;
    set_vm_status(&app.pool, vm_id, "SUSPENDED").await;
    let client = reqwest::Client::new();
    let get = async |host: String| {
        let request = client.get(format!("http://{}/", app.ingress));
        request.header(HOST, host).send().await.unwrap().status()
    };
    let port_8080 = async |method: Method| {
        let url = format!("{}/vms/{vm_id}/open-ports/8080", app.address);
        let request = client.request(method, url).bearer_auth("test-token");
        let res = request.send().await.unwrap();
        assert_eq!(res.status(), StatusCode::NO_CONTENT);
    };

    let closed = format!("8081-{vm_id}.{INGRESS_DOMAIN}");
    assert_eq!(get(hostname(vm_id)).await, StatusCode::UNAUTHORIZED);
    port_8080(Method::PUT).await;
    assert_eq!(get(closed).await, StatusCode::UNAUTHORIZED);
    assert_eq!(
        get(hostname(Uuid::new_v4())).await,
        StatusCode::UNAUTHORIZED
    );
    assert!(node.woken().is_empty());

    assert_eq!(get(hostname(vm_id)).await, StatusCode::OK);
    assert_eq!(node.woken().len(), 1);

    port_8080(Method::DELETE).await;
    assert_eq!(get(hostname(vm_id)).await, StatusCode::UNAUTHORIZED);
}

/// Opening a port twice, or closing one that isn't open, changes nothing.
#[tokio::test]
async fn a_vm_lists_its_open_ports() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (vm_id, _node) = guest_vm(&app).await;
    let change = async |method: Method, vm_id: Uuid, port: &str| {
        let url = format!("{}/vms/{vm_id}/open-ports/{port}", app.address);
        let res = client.request(method, url).send().await.unwrap();
        res.status()
    };
    let field = async |path: String, field: &str| -> Value {
        let url = format!("{}/{path}", app.address);
        let res = client.get(url).send().await.unwrap();
        res.json::<Value>().await.unwrap()[field].take()
    };

    let vm = format!("vms/{vm_id}");
    assert_eq!(field(vm.clone(), "open_ports").await, json!([]));
    for (method, port, open) in [
        (Method::PUT, "8080", json!([8080])),
        (Method::PUT, "80", json!([80, 8080])),
        (Method::PUT, "8080", json!([80, 8080])),
        (Method::DELETE, "8080", json!([80])),
        (Method::DELETE, "8080", json!([80])),
    ] {
        let status = change(method.clone(), vm_id, port).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{method} {port}");
        assert_eq!(field(vm.clone(), "open_ports").await, open);
    }
    for port in ["0", "65536", "http"] {
        let status = change(Method::PUT, vm_id, port).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{port}");
    }
    for method in [Method::PUT, Method::DELETE] {
        let status = change(method, Uuid::new_v4(), "80").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    let logs = field(
        format!("audit-logs?resource_id={vm_id}&action=update"),
        "items",
    )
    .await;
    let changes: Vec<&Value> = logs
        .as_array()
        .unwrap()
        .iter()
        .map(|log| &log["metadata"])
        .collect();
    assert_eq!(changes.len(), 5);
    assert!(changes.contains(&&json!({ "opened_port": 80 })));
    assert!(changes.contains(&&json!({ "closed_port": 8080 })));
}

/// What the client gets when no server answers it is a gateway's failure, and
/// leaves a VM that isn't suspended as it was.
#[tokio::test]
async fn requests_that_reach_no_server_fail_as_a_gateways() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (host_id, node) = add_forking_node(&app, "guest-node").await;
    let vm_id = running_vm(&app, host_id, true).await;
    let stopped = running_vm(&app, host_id, true).await;
    set_vm_status(&app.pool, stopped, "SHUTDOWN").await;
    let without_agent = running_vm(&app, host_id, false).await;

    for (host, expected) in [
        // Nothing listens on the port.
        (hostname(vm_id), StatusCode::BAD_GATEWAY),
        (hostname(stopped), StatusCode::BAD_GATEWAY),
        (hostname(without_agent), StatusCode::BAD_GATEWAY),
        (hostname("no-such-vm"), StatusCode::NOT_FOUND),
        (format!("{vm_id}.{INGRESS_DOMAIN}"), StatusCode::NOT_FOUND),
        (app.ingress.clone(), StatusCode::NOT_FOUND),
    ] {
        let res = client
            .get(format!("http://{}/", app.ingress))
            .header(HOST, &host)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), expected, "{host}");
    }
    assert_eq!(status_of(&app, stopped).await, "SHUTDOWN");
    assert!(node.woken().is_empty());

    // It takes the connection and closes it without an answer.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address: SocketAddr = listener.local_addr().unwrap();
    node.serve_in_guests(address);
    tokio::spawn(async move {
        let (mut connection, _) = listener.accept().await.unwrap();
        let _ = connection.read(&mut [0; 1024]).await;
    });
    let res = client
        .get(format!("http://{}/", app.ingress))
        .header(HOST, hostname(vm_id))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_GATEWAY);
}
