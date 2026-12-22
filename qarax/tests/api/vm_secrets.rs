//! Secrets a VM uses without seeing them, short of the node: which of its
//! requests have the values, which have only their placeholders, and what is
//! refused. The gateway that puts them in place is tested in qarax-node, and
//! with a guest in e2e/test_egress_hostnames.py.

use std::io::Write;
use std::time::Duration;

use qarax::grpc_client::node::{VmNetworkPolicy, VmSecrets};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tempfile::NamedTempFile;
use uuid::Uuid;

use super::support::fake_node::{ForkingNode, add_forking_node};
use super::support::{TestApp, set_erofs_image_boot, set_vm_status, spawn_app};

async fn send(app: &TestApp, method: Method, path: &str, body: Value) -> (StatusCode, Value) {
    let res = reqwest::Client::new()
        .request(method, format!("{}{path}", app.address))
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = res.status();
    let text = res.text().await.unwrap();
    // A created resource's ID is plain text.
    (
        status,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    )
}

async fn post(app: &TestApp, path: &str, body: Value) -> (StatusCode, Value) {
    send(app, Method::POST, path, body).await
}

async fn get(app: &TestApp, path: &str) -> Value {
    let (status, body) = send(app, Method::GET, path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// The finished job that a 202's `body` names.
async fn job(app: &TestApp, body: &Value) -> Value {
    let path = format!("/jobs/{}", body["job_id"].as_str().unwrap());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let job = get(app, &path).await;
        if job["status"] == "completed" || job["status"] == "failed" {
            return job;
        }
        assert!(tokio::time::Instant::now() < deadline, "{job}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A network of `network_type` on `host_id`.
async fn network(app: &TestApp, host_id: Uuid, network_type: &str) -> Uuid {
    let network_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO networks (id, name, subnet, gateway, type) \
         VALUES ($1, $2, '10.9.0.0/24', '10.9.0.1', $2)",
    )
    .bind(network_id)
    .bind(network_type)
    .execute(&app.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO host_networks (host_id, network_id, bridge_name) VALUES ($1, $2, 'brsec')",
    )
    .bind(host_id)
    .bind(network_id)
    .execute(&app.pool)
    .await
    .unwrap();
    network_id
}

/// A host whose node makes and boots images, and a network on it.
async fn image_host(app: &TestApp) -> (Uuid, ForkingNode, Uuid) {
    let (host_id, node) = add_forking_node(app, "secrets-host").await;
    set_erofs_image_boot(app, host_id).await;
    let network_id = network(app, host_id, "isolated").await;
    (host_id, node, network_id)
}

fn vm_body(name: &str, network_id: Uuid, secrets: Value) -> Value {
    json!({
        "name": name,
        "hypervisor": "firecracker",
        "boot_vcpus": 1,
        "memory_size": 256 << 20,
        "image_ref": "registry.invalid/agent:latest",
        "guest_agent": true,
        "network_id": network_id,
        "secrets": secrets,
        "config": {},
    })
}

async fn create(app: &TestApp, body: Value) -> Uuid {
    let (status, created) = post(app, "/vms", body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{created}");
    let job = job(app, &created).await;
    assert_eq!(job["status"], "completed", "{job}");
    created["vm_id"].as_str().unwrap().parse().unwrap()
}

fn secret_file(value: &str) -> NamedTempFile {
    let mut file = NamedTempFile::new().unwrap();
    writeln!(file, "{value}").unwrap();
    file
}

fn reference(file: &NamedTempFile) -> String {
    format!("file://{}", file.path().display())
}

fn secrets_of(policy: Option<VmNetworkPolicy>) -> VmSecrets {
    policy.unwrap().secrets.expect("the VM has secrets")
}

/// The placeholders are the guest's from its first boot on, and its forks'
/// too, which start from its memory. The values are only the node's, read
/// again for each start, fork, wake and restart of the node.
#[tokio::test]
async fn the_node_gets_a_secrets_value_and_the_guest_a_placeholder() {
    let app = spawn_app().await;
    let (host_id, node, network_id) = image_host(&app).await;
    let key = secret_file("value-1");
    let secrets = json!([{
        "name": "API_KEY",
        "credential_ref": reference(&key),
        "hosts": ["API.example.com", "*.example.org"],
    }]);
    let vm_id = create(&app, vm_body("agent", network_id, secrets)).await;
    assert_eq!(
        get(&app, &format!("/vms/{vm_id}/secrets")).await,
        json!([{ "name": "API_KEY", "hosts": ["api.example.com", "*.example.org"] }])
    );

    node.define_vms();
    let (status, started) = post(&app, &format!("/vms/{vm_id}/start"), json!({})).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{started}");
    job(&app, &started).await;
    let image = node.created()[0].image.clone().unwrap();
    let placeholder = image.env["API_KEY"].clone();
    assert_ne!(placeholder, "");
    let at_start = secrets_of(node.policies().last().unwrap().policy.clone());
    let [secret] = &at_start.secrets[..] else {
        panic!("{} secrets", at_start.secrets.len());
    };
    assert_eq!(secret.value, "value-1");
    assert_eq!(secret.placeholder, placeholder);
    assert_eq!(secret.hosts, ["api.example.com", "*.example.org"]);
    assert_eq!(image.trusted_ca, Some(at_start.ca_certificate.clone()));

    std::fs::write(key.path(), "value-2").unwrap();
    set_vm_status(&app.pool, vm_id, "RUNNING").await;
    let (status, forks) = post(&app, &format!("/vms/{vm_id}/fork"), json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{forks}");
    let (status, body) = post(&app, &format!("/vms/{vm_id}/suspend"), json!({})).await;
    assert!(status.is_success(), "{body}");
    let (status, body) = post(&app, &format!("/vms/{vm_id}/resume"), json!({})).await;
    assert!(status.is_success(), "{body}");
    let sent_before = node.policies().len();
    let (status, body) = post(&app, &format!("/hosts/{host_id}/init"), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    // The VM's and its fork's.
    while node.policies().len() < sent_before + 2 {
        assert!(tokio::time::Instant::now() < deadline, "no policies came");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let later = [
        node.forks()[0].forks[0].policy.clone(),
        node.woken()[0].policy.clone(),
        node.policies()[sent_before].policy.clone(),
        node.policies()[sent_before + 1].policy.clone(),
    ];
    for secrets in later.map(secrets_of) {
        assert_eq!(secrets.secrets[0].value, "value-2");
        assert_eq!(secrets.secrets[0].placeholder, placeholder);
        assert_eq!(secrets.ca_key, at_start.ca_key);
    }
}

#[tokio::test]
async fn a_vm_that_could_not_use_its_secrets_is_refused() {
    let app = spawn_app().await;
    let (host_id, _node, network_id) = image_host(&app).await;
    let secret = |field: &str, value: Value| {
        let mut secret = json!({
            "name": "API_KEY",
            "credential_ref": "env://API_KEY",
            "hosts": ["api.example.com"],
        });
        secret[field] = value;
        secret
    };
    let good = || secret("name", json!("API_KEY"));
    for (secrets, because) in [
        (
            json!([secret("name", json!("API-KEY"))]),
            "environment variable",
        ),
        (json!([secret("name", json!(""))]), "environment variable"),
        (json!([good(), good()]), "two with this name"),
        (
            json!([secret("credential_ref", json!("hunter2"))]),
            "scheme",
        ),
        (json!([secret("hosts", json!([]))]), "needs the hosts"),
        (json!([secret("hosts", json!(["10.0.0.1"]))]), "10.0.0.1"),
    ] {
        let (status, body) = post(
            &app,
            "/vms",
            vm_body("refused", network_id, secrets.clone()),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{secrets}: {body}"
        );
        assert!(body.to_string().contains(because), "{secrets}: {body}");
        let template = json!({ "name": "refused", "secrets": secrets });
        let (status, body) = post(&app, "/vm-templates", template).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }

    let mut no_image = vm_body("refused", network_id, json!([good()]));
    no_image["image_ref"] = Value::Null;
    let (status, body) = post(&app, "/vms", no_image).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.to_string().contains("image_ref"), "{body}");

    // Its traffic doesn't go through the host's gateway.
    sqlx::query("DELETE FROM networks")
        .execute(&app.pool)
        .await
        .unwrap();
    let passt = network(&app, host_id, "passt").await;
    let (status, body) = post(&app, "/vms", vm_body("refused", passt, json!([good()]))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.to_string().contains("NIC"), "{body}");
    assert_eq!(get(&app, "/vms").await["items"], json!([]));
}

#[tokio::test]
async fn a_vm_whose_secret_is_missing_does_not_start() {
    let app = spawn_app().await;
    let (_, node, network_id) = image_host(&app).await;
    let secrets = json!([{
        "name": "API_KEY",
        "credential_ref": "file:///nowhere/api-key",
        "hosts": ["api.example.com"],
    }]);
    let vm_id = create(&app, vm_body("agent", network_id, secrets)).await;

    node.define_vms();
    let (_, started) = post(&app, &format!("/vms/{vm_id}/start"), json!({})).await;
    let job = job(&app, &started).await;

    assert_eq!(job["status"], "failed", "{job}");
    let error = job["error"].as_str().unwrap();
    assert!(error.contains("API_KEY"), "{error}");
    assert!(!error.contains("/nowhere"), "{error}");
    assert_eq!(node.deleted(), [vm_id.to_string()]);
}

#[tokio::test]
async fn a_templates_vms_have_its_secrets_unless_they_name_their_own() {
    let app = spawn_app().await;
    let (_, _node, network_id) = image_host(&app).await;
    let secret = |name: &str| json!([{ "name": name, "credential_ref": "env://KEY", "hosts": ["api.example.com"] }]);
    let shown = |name: &str| json!([{ "name": name, "hosts": ["api.example.com"] }]);
    let mut template = vm_body("agents", network_id, secret("TEMPLATES"));
    template.as_object_mut().unwrap().remove("guest_agent");
    let (status, template) = post(&app, "/vm-templates", template).await;
    assert_eq!(status, StatusCode::CREATED, "{template}");
    let template = template.as_str().unwrap();
    let stored = get(&app, &format!("/vm-templates/{template}")).await;
    assert_eq!(stored["secrets"], shown("TEMPLATES"));

    let from = |name: &str, template: &str| json!({ "name": name, "vm_template_id": template, "config": {} });
    let inherits = create(&app, from("inherits", template)).await;
    let mut body = from("names-its-own", template);
    body["secrets"] = secret("ITS_OWN");
    let names_its_own = create(&app, body).await;
    for (vm_id, name) in [(inherits, "TEMPLATES"), (names_its_own, "ITS_OWN")] {
        assert_eq!(
            get(&app, &format!("/vms/{vm_id}/secrets")).await,
            shown(name)
        );
    }

    // A template made of the VM has its references too: its VMs can start.
    let path = format!("/vms/{names_its_own}/template");
    let (status, copy) = post(&app, &path, json!({ "name": "copy" })).await;
    assert_eq!(status, StatusCode::CREATED, "{copy}");
    let of_copy = create(&app, from("of-copy", copy.as_str().unwrap())).await;
    let reference: String =
        sqlx::query_scalar("SELECT secrets->0->>'credential_ref' FROM vm_secrets WHERE vm_id = $1")
            .bind(of_copy)
            .fetch_one(&app.pool)
            .await
            .unwrap();
    assert_eq!(reference, "env://KEY");
}
