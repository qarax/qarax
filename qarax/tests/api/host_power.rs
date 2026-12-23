use std::{
    io::Write as _,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    http::HeaderMap,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use reqwest::StatusCode;
use serde_json::{Value, json};
use tempfile::NamedTempFile;
use uuid::Uuid;

use crate::support::{
    TestApp, add_up_host, fake_node::add_forking_node, running_vm, spawn_app,
    spawn_app_with_ha_every_second,
};

const SYSTEM: &str = "/redfish/v1/Systems/1";
const RESET: &str = "/redfish/v1/Systems/1/Actions/ComputerSystem.Reset";

/// A management controller with one system, for the user `qarax` whose
/// password is `bmc-password`.
#[derive(Clone)]
struct FakeController {
    url: String,
    password: Arc<NamedTempFile>,
    state: Arc<Mutex<State>>,
}

struct State {
    /// What each read of the system finds, the last one from then on.
    power: Vec<&'static str>,
    /// The bodies of the resets asked for.
    resets: Vec<Value>,
    /// Takes no resets.
    refuses: bool,
}

impl FakeController {
    async fn start(power: &'static str) -> Self {
        let state = Arc::new(Mutex::new(State {
            power: vec![power],
            resets: vec![],
            refuses: false,
        }));
        let (read, reset) = (state.clone(), state.clone());
        let router = Router::new()
            .route(
                SYSTEM,
                get(async move |headers: HeaderMap| {
                    if !authorized(&headers) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    let power = &mut read.lock().unwrap().power;
                    let now = if power.len() > 1 {
                        power.remove(0)
                    } else {
                        power[0]
                    };
                    Json(json!({
                        "Id": "1",
                        "PowerState": now,
                        "HostName": null,
                        "Model": "RackServer 1U",
                        "SerialNumber": "SN-0042",
                        "Actions": {"#ComputerSystem.Reset": {
                            "target": RESET,
                            "ResetType@Redfish.AllowableValues": ["On", "ForceOff"],
                        }},
                    }))
                    .into_response()
                }),
            )
            .route(
                RESET,
                post(
                    async move |headers: HeaderMap, Json(body): Json<Value>| -> Response {
                        let mut state = reset.lock().unwrap();
                        if !authorized(&headers) {
                            return StatusCode::UNAUTHORIZED.into_response();
                        }
                        state.resets.push(body);
                        if state.refuses {
                            return StatusCode::SERVICE_UNAVAILABLE.into_response();
                        }
                        state.power = vec!["PoweringOff", "PoweringOff", "Off"];
                        StatusCode::NO_CONTENT.into_response()
                    },
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}{SYSTEM}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        let mut password = NamedTempFile::new().unwrap();
        writeln!(password, "bmc-password").unwrap();
        Self {
            url,
            password: Arc::new(password),
            state,
        }
    }

    fn settings(&self) -> Value {
        json!({
            "redfish_url": self.url,
            "username": "qarax",
            "credential_ref": format!("file://{}", self.password.path().display()),
        })
    }

    fn resets(&self) -> Vec<Value> {
        self.state.lock().unwrap().resets.clone()
    }

    /// Whether a read of the system finds it off by now.
    fn is_off(&self) -> bool {
        self.state.lock().unwrap().power == ["Off"]
    }
}

fn authorized(headers: &HeaderMap) -> bool {
    // qarax:bmc-password
    headers
        .get("authorization")
        .is_some_and(|value| value == "Basic cWFyYXg6Ym1jLXBhc3N3b3Jk")
}

async fn set_power(app: &TestApp, host_id: Uuid, settings: &Value) -> reqwest::Response {
    reqwest::Client::new()
        .put(format!("{}/hosts/{host_id}/power", app.address))
        .json(settings)
        .send()
        .await
        .unwrap()
}

async fn get_power(app: &TestApp, host_id: Uuid) -> reqwest::Response {
    reqwest::get(format!("{}/hosts/{host_id}/power", app.address))
        .await
        .unwrap()
}

/// An up host, on which no node answers, that `controller` powers off.
async fn powered_host(app: &TestApp, name: &str, controller: &FakeController) -> Uuid {
    let host_id = add_up_host(&reqwest::Client::new(), &app.address, name).await;
    let res = set_power(app, host_id, &controller.settings()).await;
    assert_eq!(
        res.status(),
        StatusCode::OK,
        "{}",
        res.text().await.unwrap()
    );
    host_id
}

async fn ha_vm(app: &TestApp, host_id: Uuid) -> Uuid {
    let vm_id = running_vm(app, host_id, false).await;
    sqlx::query("UPDATE vms SET config = config || '{\"ha_enabled\": true}' WHERE id = $1")
        .bind(vm_id)
        .execute(&app.pool)
        .await
        .unwrap();
    vm_id
}

async fn mark_down(app: &TestApp, host_id: Uuid) {
    let res = reqwest::Client::new()
        .patch(format!("{}/hosts/{host_id}", app.address))
        .json(&json!({"status": "down"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
}

async fn status(app: &TestApp, host_id: Uuid) -> String {
    sqlx::query_scalar("SELECT status::text FROM hosts WHERE id = $1")
        .bind(host_id)
        .fetch_one(&app.pool)
        .await
        .unwrap()
}

async fn failovers(app: &TestApp, vm_id: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM jobs WHERE resource_id = $1 AND job_type = 'VM_FAILOVER'",
    )
    .bind(vm_id)
    .fetch_one(&app.pool)
    .await
    .unwrap()
}

/// A down host may still run its VMs, so an HA VM no storage lease fences
/// fails over only once the host's controller reads it as off. That it took
/// the request isn't enough.
#[tokio::test]
async fn a_down_host_is_powered_off_before_its_ha_vms_fail_over() {
    let app = spawn_app_with_ha_every_second().await;
    let controller = FakeController::start("On").await;
    let host_id = powered_host(&app, "dead", &controller).await;
    let vm_id = ha_vm(&app, host_id).await;
    let (_, node) = add_forking_node(&app, "target").await;
    node.define_vms();
    mark_down(&app, host_id).await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while failovers(&app, vm_id).await == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "VM {vm_id} never failed over"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        controller.is_off(),
        "failed over from a host still going off"
    );
    assert_eq!(controller.resets(), [json!({"ResetType": "ForceOff"})]);
    assert_eq!(status(&app, host_id).await, "FENCED");
}

/// A host whose controller doesn't power it off stays down, its HA VMs on it.
/// And one is powered off only for an HA VM: its others may still run.
#[tokio::test]
async fn a_host_that_stays_on_is_not_fenced() {
    let app = spawn_app_with_ha_every_second().await;
    let refusing = FakeController::start("On").await;
    refusing.state.lock().unwrap().refuses = true;
    let unwanted = FakeController::start("On").await;
    // The monitor sees this one first in each round.
    let without_ha = powered_host(&app, "without-ha", &unwanted).await;
    running_vm(&app, without_ha, false).await;
    let refused = powered_host(&app, "refused", &refusing).await;
    let vm_id = ha_vm(&app, refused).await;
    add_forking_node(&app, "target").await;
    mark_down(&app, without_ha).await;
    mark_down(&app, refused).await;

    // It is tried again, so a whole round has gone by.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while refusing.resets().len() < 3 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the controller wasn't asked again"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(status(&app, refused).await, "DOWN");
    assert_eq!(failovers(&app, vm_id).await, 0);
    assert_eq!(status(&app, without_ha).await, "DOWN");
    assert_eq!(unwanted.resets(), Vec::<Value>::new());
}

/// Settings are stored once the controller has answered with them, for a
/// system that can be the host.
#[tokio::test]
async fn a_controller_is_asked_before_it_is_relied_on() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let host_id = add_up_host(&client, &app.address, "host").await;
    let controller = FakeController::start("On").await;
    let off = FakeController::start("Off").await;
    let with = |field: &str, value: &str| {
        let mut settings = controller.settings();
        settings[field] = json!(value);
        settings
    };

    for (settings, expected) in [
        (
            with("redfish_url", "bmc.test/redfish/v1/Systems/1"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            with("redfish_url", "ftp://bmc.test/redfish/v1/Systems/1"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            with("redfish_url", &controller.url.replace("//", "//qarax:pw@")),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            with("credential_ref", "env://QARAX_TEST_UNSET_BMC_PASSWORD"),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        // Another machine: this host is up.
        (off.settings(), StatusCode::UNPROCESSABLE_ENTITY),
        (with("username", "nobody"), StatusCode::BAD_GATEWAY),
    ] {
        let res = set_power(&app, host_id, &settings).await;
        assert_eq!(res.status(), expected, "{settings}");
        assert_eq!(
            get_power(&app, host_id).await.status(),
            StatusCode::NOT_FOUND,
            "{settings}"
        );
    }

    let res = set_power(&app, host_id, &controller.settings()).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.json::<Value>().await.unwrap(),
        json!({
            "off": false,
            "host_name": null,
            "model": "RackServer 1U",
            "serial_number": "SN-0042",
        })
    );
    // Without where the password comes from.
    assert_eq!(
        get_power(&app, host_id)
            .await
            .json::<Value>()
            .await
            .unwrap(),
        json!({
            "redfish_url": controller.url,
            "username": "qarax",
            "skip_tls_verify": false,
        })
    );

    let res = client
        .delete(format!("{}/hosts/{host_id}/power", app.address))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        get_power(&app, host_id).await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(controller.resets(), Vec::<Value>::new());
}
