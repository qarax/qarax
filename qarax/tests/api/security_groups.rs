//! Security-group rules on hostnames: how they are stored and sent to the
//! node, and those refused because it couldn't hold a VM to them.

use qarax::grpc_client::node::vm_firewall_rule::Peer;
use reqwest::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

use super::support::fake_node::add_forking_node;
use super::support::{TestApp, add_up_host, running_vm, set_vm_status, spawn_app};

async fn post(app: &TestApp, path: &str, body: Value) -> (StatusCode, String) {
    let res = reqwest::Client::new()
        .post(format!("{}{path}", app.address))
        .json(&body)
        .send()
        .await
        .unwrap();
    (res.status(), res.text().await.unwrap())
}

async fn group(app: &TestApp, name: &str) -> String {
    let (status, id) = post(app, "/security-groups", json!({ "name": name })).await;
    assert_eq!(status, StatusCode::CREATED, "{id}");
    id
}

async fn add_rule(app: &TestApp, group: &str, rule: Value) -> (StatusCode, String) {
    post(app, &format!("/security-groups/{group}/rules"), rule).await
}

async fn attach(app: &TestApp, vm_id: Uuid, group: &str) -> (StatusCode, String) {
    let body = json!({ "security_group_id": group });
    post(app, &format!("/vms/{vm_id}/security-groups"), body).await
}

async fn list(app: &TestApp, path: String) -> Vec<Value> {
    let res = reqwest::get(format!("{}{path}", app.address))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    res.json().await.unwrap()
}

fn https_to(hostname: &str) -> Value {
    json!({
        "direction": "egress",
        "protocol": "tcp",
        "peer": { "hostname": hostname },
        "port_start": 443,
        "port_end": 443,
    })
}

/// A NIC of `vm_id` on a new network of `network_type`, attached to `host_id`
/// with the uplink `parent_interface`.
async fn add_nic(
    app: &TestApp,
    host_id: Uuid,
    vm_id: Uuid,
    network_type: &str,
    parent_interface: Option<&str>,
) {
    let network_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO networks (id, name, subnet, gateway, type) \
         VALUES ($1, 'sg-net', '10.9.0.0/24', '10.9.0.1', $2)",
    )
    .bind(network_id)
    .bind(network_type)
    .execute(&app.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO host_networks (host_id, network_id, bridge_name, parent_interface) \
         VALUES ($1, $2, 'brsg', $3)",
    )
    .bind(host_id)
    .bind(network_id)
    .bind(parent_interface)
    .execute(&app.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO network_interfaces (network_id, vm_id, interface_type, device_id, ip_address) \
         VALUES ($1, $2, 'tap', 'net0', '10.9.0.2')",
    )
    .bind(network_id)
    .bind(vm_id)
    .execute(&app.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn the_node_gets_each_rule_with_its_peer() {
    let app = spawn_app().await;
    let (host_id, node) = add_forking_node(&app, "sg-host").await;
    let vm_id = running_vm(&app, host_id, true).await;
    add_nic(&app, host_id, vm_id, "isolated", None).await;
    let group = group(&app, "agents").await;
    for rule in [
        https_to("*.Example.COM."),
        json!({ "direction": "egress", "protocol": "udp", "peer": { "cidr": "10.1.0.0/16" } }),
        json!({ "direction": "ingress", "protocol": "icmp" }),
    ] {
        let (status, body) = add_rule(&app, &group, rule).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    let rules = list(&app, format!("/security-groups/{group}/rules")).await;
    let peers: Vec<&Value> = rules.iter().map(|rule| &rule["peer"]).collect();
    assert_eq!(
        peers,
        [
            &json!("any"),
            &json!({ "hostname": "*.example.com" }),
            &json!({ "cidr": "10.1.0.0/16" }),
        ]
    );

    let (status, body) = attach(&app, vm_id, &group).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let policies = node.policies();
    let [nic] = &policies.last().unwrap().policy.as_ref().unwrap().interfaces[..] else {
        panic!("{policies:?}");
    };
    assert_eq!(
        (nic.bridge_name.as_str(), nic.ip.as_str()),
        ("brsg", "10.9.0.2")
    );
    let peers: Vec<_> = nic.rules.iter().map(|rule| rule.peer.clone()).collect();
    assert_eq!(
        peers,
        [
            None,
            Some(Peer::Hostname("*.example.com".into())),
            Some(Peer::Cidr("10.1.0.0/16".into())),
        ]
    );
}

#[tokio::test]
async fn a_peer_the_node_could_not_check_is_refused() {
    let app = spawn_app().await;
    let group = group(&app, "agents").await;
    let with = |field: &str, value: Value| {
        let mut rule = https_to("example.com");
        rule[field] = value;
        rule
    };
    for rule in [
        with("peer", json!({ "cidr": "10.0.0.5/24" })),
        with("peer", json!({ "cidr": "10.0.0.5" })),
        with("peer", json!({ "cidr": "fd00::/8" })),
        https_to("10.0.0.1"),
        https_to("*"),
        https_to("https://example.com"),
        with("direction", json!("ingress")),
        with("protocol", json!("udp")),
    ] {
        let (status, body) = add_rule(&app, &group, rule.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{rule}: {body}");
    }
    let rules = list(&app, format!("/security-groups/{group}/rules")).await;
    assert_eq!(rules, Vec::<Value>::new());
}

/// A NIC whose traffic doesn't go through its host's gateway would get around
/// them, whichever of the rule, the group and the NIC comes last.
#[tokio::test]
async fn a_vm_with_another_way_out_gets_no_hostname_rules() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let host_id = add_up_host(&client, &app.address, "sg-host").await;
    for (network_type, parent_interface) in [("passt", None), ("bridge", Some("eth0"))] {
        let vm_id = running_vm(&app, host_id, true).await;
        // No node listens on the host: only a stopped VM's rules are left at
        // that.
        set_vm_status(&app.pool, vm_id, "CREATED").await;
        add_nic(&app, host_id, vm_id, network_type, parent_interface).await;

        let bound = group(&app, &format!("bound-{network_type}")).await;
        let (status, body) = attach(&app, vm_id, &bound).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        let (status, body) = add_rule(&app, &bound, https_to("example.com")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(body.contains("its NIC net0"), "{body}");
        let rules = list(&app, format!("/security-groups/{bound}/rules")).await;
        assert_eq!(rules, Vec::<Value>::new());

        let named = group(&app, &format!("named-{network_type}")).await;
        let (status, body) = add_rule(&app, &named, https_to("example.com")).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let (status, body) = attach(&app, vm_id, &named).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            list(&app, format!("/vms/{vm_id}/security-groups"))
                .await
                .len(),
            1
        );

        sqlx::query("DELETE FROM networks")
            .execute(&app.pool)
            .await
            .unwrap();
        // Held to the rules, without a NIC; then one that isn't on a network.
        let (status, body) = attach(&app, vm_id, &named).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        let nic = json!({ "id": "net1", "tap": "tap9" });
        let (status, body) = post(&app, &format!("/vms/{vm_id}/nics"), nic).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            list(&app, format!("/vms/{vm_id}/nics")).await,
            Vec::<Value>::new()
        );
    }
}
