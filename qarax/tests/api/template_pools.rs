use crate::support::{
    TestApp, add_up_host, fake_node::add_forking_node, running_vm, set_total_memory, spawn_app,
};
use reqwest::StatusCode;
use serde_json::json;
use uuid::Uuid;

/// A Firecracker template named `name`, with `extra` set in its create body.
async fn create_template(
    client: &reqwest::Client,
    address: &str,
    name: &str,
    extra: serde_json::Value,
) -> Uuid {
    let mut body = json!({
        "name": name,
        "hypervisor": "firecracker",
        "boot_vcpus": 1,
        "max_vcpus": 1,
        "memory_size": 268435456,
        "boot_mode": "kernel",
        "config": {}
    });
    for (key, value) in extra.as_object().unwrap() {
        body[key] = value.clone();
    }
    let res = client
        .post(format!("{address}/vm-templates"))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    Uuid::parse_str(&res.text().await.unwrap()).unwrap()
}

#[tokio::test]
async fn a_templates_pool_supports_crud() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let template_id = create_template(&client, &app.address, "pool-template", json!({})).await;
    let template_url = format!("{}/vm-templates/{template_id}", app.address);
    let pool_url = format!("{template_url}/pool");

    let res = client
        .put(&pool_url)
        .json(&json!({ "min_ready": 2 }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let configured: serde_json::Value = res.json().await.unwrap();
    assert_eq!(configured["vm_template_id"], template_id.to_string());
    assert_eq!(configured["min_ready"], 2);
    assert_eq!(configured["current_ready"], 0);
    assert_eq!(configured["fork"], false);
    assert_eq!(configured["seed_hosts"], 1);
    assert_eq!(configured["seeds"], json!([]));

    let res = client
        .put(&pool_url)
        .json(&json!({ "min_ready": 2, "fork": true, "seed_hosts": 2 }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let configured: serde_json::Value = res.json().await.unwrap();
    assert_eq!(configured["fork"], true);
    assert_eq!(configured["seed_hosts"], 2);

    // A seed takes a host, and only a pool that forks has any.
    for (body, error) in [
        (
            json!({ "min_ready": 2, "fork": true, "seed_hosts": 0 }),
            "at least 1",
        ),
        (
            json!({ "min_ready": 2, "seed_hosts": 2 }),
            "for a pool that forks",
        ),
    ] {
        let res = client.put(&pool_url).json(&body).send().await.unwrap();
        assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let text = res.text().await.unwrap();
        assert!(text.contains(error), "{body}: {text}");
    }

    let res = client.get(&pool_url).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let fetched: serde_json::Value = res.json().await.unwrap();
    assert_eq!(fetched["vm_template_id"], template_id.to_string());
    assert_eq!(fetched["min_ready"], 2);

    let res = client
        .get(format!("{}/template-pools", app.address))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let pools: serde_json::Value = res.json().await.unwrap();
    assert_eq!(pools["items"].as_array().unwrap().len(), 1);

    // The template can't go while a pool still draws from it.
    let res = client.delete(&template_url).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    assert!(res.text().await.unwrap().contains("has a pool"));

    let res = client.delete(&pool_url).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    let res = client.get(&pool_url).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    let res = client.delete(&template_url).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn a_pool_takes_a_template_that_boots_an_oci_image() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let template_id = create_template(
        &client,
        &app.address,
        "oci-pool-template",
        json!({ "image_ref": "registry.example/agent:latest" }),
    )
    .await;
    let pool_url = format!("{}/vm-templates/{template_id}/pool", app.address);

    for fork in [false, true] {
        let res = client
            .put(&pool_url)
            .json(&json!({ "min_ready": 1, "fork": fork }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "fork: {fork}");
        let configured: serde_json::Value = res.json().await.unwrap();
        assert_eq!(configured["fork"], fork);
    }
}

#[tokio::test]
async fn a_run_hands_out_a_ready_pool_member() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let template_id = create_template(&client, &app.address, "claim-template", json!({})).await;

    let res = client
        .put(format!("{}/vm-templates/{}/pool", app.address, template_id))
        .json(&json!({ "min_ready": 1 }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let configured: serde_json::Value = res.json().await.unwrap();
    let pool_id = Uuid::parse_str(configured["id"].as_str().unwrap()).unwrap();

    let vm_id = Uuid::new_v4();
    let internal_name = format!("pool-{}", &vm_id.to_string()[..8]);
    sqlx::query(
        r#"
INSERT INTO vms (
    id, name, tags, status, host_id, hypervisor, config,
    boot_vcpus, max_vcpus, memory_size, boot_mode
)
VALUES (
    $1, $2, ARRAY[]::TEXT[], 'RUNNING', NULL, 'FIRECRACKER', $3,
    1, 1, 268435456, 'KERNEL'
)
        "#,
    )
    .bind(vm_id)
    .bind(&internal_name)
    .bind(serde_json::json!({ "guest_agent": true }))
    .execute(&app.pool)
    .await
    .unwrap();
    // The pool has kept it for an hour.
    sqlx::query("UPDATE vms SET last_activity_at = NOW() - INTERVAL '1 hour' WHERE id = $1")
        .bind(vm_id)
        .execute(&app.pool)
        .await
        .unwrap();

    sqlx::query(
        r#"
INSERT INTO template_pool_members (id, template_pool_id, vm_id, status)
VALUES ($1, $2, $3, 'READY')
        "#,
    )
    .bind(Uuid::new_v4())
    .bind(pool_id)
    .bind(vm_id)
    .execute(&app.pool)
    .await
    .unwrap();

    let res = run(&client, &app, template_id, "handed-out").await;
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    let created: serde_json::Value = res.json().await.unwrap();
    let job_id = created["job_id"].as_str().unwrap();
    assert_eq!(created["vm_id"], vm_id.to_string());

    // The VM is the caller's now: under the name asked for, its idle
    // timeout counting from the request.
    let vm = get_json(&client, format!("{}/vms/{vm_id}", app.address)).await;
    assert_eq!(vm["name"], "handed-out");
    assert_eq!(vm["status"], "running");
    assert_eq!(vm["idle_timeout_secs"], 600);
    let idle_secs: f64 = sqlx::query_scalar(
        "SELECT EXTRACT(EPOCH FROM NOW() - last_activity_at)::float8 FROM vms WHERE id = $1",
    )
    .bind(vm_id)
    .fetch_one(&app.pool)
    .await
    .unwrap();
    assert!(idle_secs < 60.0, "{idle_secs}");

    let res = client
        .get(format!("{}/jobs/{}", app.address, job_id))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let job: serde_json::Value = res.json().await.unwrap();
    assert_eq!(job["status"], "completed");
    assert_eq!(job["job_type"], "vm_run");
    assert_eq!(job["resource_id"], vm_id.to_string());

    let remaining_members: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::bigint FROM template_pool_members WHERE template_pool_id = $1",
    )
    .bind(pool_id)
    .fetch_one(&app.pool)
    .await
    .unwrap();
    assert_eq!(remaining_members, 0);
}

const MIB: i64 = 1024 * 1024;

/// The template's forking pool with its seeds and members, all ready and
/// made at once: the pool manager boots seeds of its own for a forking pool
/// short of them. The seeds are oldest first as listed.
async fn forking_pool(
    app: &TestApp,
    template_id: Uuid,
    min_ready: i32,
    seed_hosts: i32,
    seeds: &[Uuid],
    members: &[Uuid],
) -> Uuid {
    let mut tx = app.pool.begin().await.unwrap();
    let pool_id: Uuid = sqlx::query_scalar(
        "INSERT INTO template_pools (vm_template_id, min_ready, fork, seed_hosts) \
         VALUES ($1, $2, true, $3) RETURNING id",
    )
    .bind(template_id)
    .bind(min_ready)
    .bind(seed_hosts)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    let vms = seeds
        .iter()
        .map(|vm_id| (vm_id, true))
        .chain(members.iter().map(|vm_id| (vm_id, false)));
    for (age, (vm_id, seed)) in vms.enumerate() {
        sqlx::query(
            "INSERT INTO template_pool_members (template_pool_id, vm_id, status, seed, created_at) \
             VALUES ($1, $2, 'READY', $3, NOW() - make_interval(mins => 60 - $4))",
        )
        .bind(pool_id)
        .bind(vm_id)
        .bind(seed)
        .bind(age as i32)
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();
    pool_id
}

async fn get_json(client: &reqwest::Client, url: String) -> serde_json::Value {
    let res = client.get(&url).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::OK, "{url}");
    res.json().await.unwrap()
}

/// Ask for a VM of the template, named `name`, idle for at most ten minutes.
async fn run(
    client: &reqwest::Client,
    app: &TestApp,
    template_id: Uuid,
    name: &str,
) -> reqwest::Response {
    client
        .post(format!("{}/vm-templates/{template_id}/run", app.address))
        .json(&json!({ "name": name, "idle_timeout_secs": 600 }))
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn a_forking_pool_s_seed_is_never_handed_out() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    // Once a run has the member, room for neither a fork nor a booted VM:
    // the seed is charged its 256 MiB, and the member, charged by use once
    // the run gives it an idle timeout, 64 MiB until it is measured.
    let host_id = add_up_host(&client, &app.address, "pool-host").await;
    set_total_memory(&app, host_id, 300 * MIB).await;
    let template_id = create_template(&client, &app.address, "fork-pool-template", json!({})).await;
    // Without the guest agent, the seed can't fork.
    let seed_vm = running_vm(&app, host_id, false).await;
    let member_vm = running_vm(&app, host_id, false).await;
    forking_pool(&app, template_id, 1, 1, &[seed_vm], &[member_vm]).await;
    let pool_url = format!("{}/vm-templates/{template_id}/pool", app.address);

    // The pool counts its members, and shows its seed apart.
    let pool = get_json(&client, pool_url.clone()).await;
    assert_eq!(pool["current_ready"], 1);
    assert_eq!(
        pool["seeds"],
        json!([{ "vm_id": seed_vm, "host_id": host_id, "status": "ready" }])
    );

    let res = run(&client, &app, template_id, "first").await;
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    let created: serde_json::Value = res.json().await.unwrap();
    assert_eq!(created["vm_id"], member_vm.to_string());

    // With only the seed left, a run forks it. This one can't be, so the VM
    // is booted instead, and its host has no room left.
    let res = run(&client, &app, template_id, "second").await;
    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = res.text().await.unwrap();
    assert!(body.contains("no hosts in UP state"), "{body}");
    let pool = get_json(&client, pool_url).await;
    assert_eq!(pool["current_ready"], 0);
    assert_eq!(pool["seeds"][0]["vm_id"], seed_vm.to_string());
}

#[tokio::test]
async fn a_run_forks_the_seed_of_a_pool_with_no_member_ready() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (host_id, node) = add_forking_node(&app, "fork-node").await;
    let template_id = create_template(&client, &app.address, "seed-only-template", json!({})).await;
    let seed_vm = running_vm(&app, host_id, true).await;
    forking_pool(&app, template_id, 0, 1, &[seed_vm], &[]).await;

    let res = run(&client, &app, template_id, "forked").await;
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    let created: serde_json::Value = res.json().await.unwrap();
    let vm_id = created["vm_id"].as_str().unwrap().to_string();
    assert_ne!(vm_id, seed_vm.to_string());

    // The node forked the seed into the VM, from the seed's snapshot it
    // keeps rather than from its current state.
    assert!(node.forks().is_empty());
    let forks = node.seed_forks();
    assert_eq!(forks.len(), 1);
    assert_eq!(forks[0].source_vm_id, seed_vm.to_string());
    let fork_ids: Vec<&str> = forks[0].forks.iter().map(|f| f.vm_id.as_str()).collect();
    assert_eq!(fork_ids, [vm_id.as_str()]);
    // Its guest is to take the name asked for as its hostname.
    assert_eq!(forks[0].forks[0].hostname, "forked");

    // Running when the request returns, as the request asked for it.
    let vm = get_json(&client, format!("{}/vms/{vm_id}", app.address)).await;
    assert_eq!(vm["status"], "running");
    assert_eq!(vm["name"], "forked");
    assert_eq!(vm["idle_timeout_secs"], 600);
    let job = get_json(
        &client,
        format!(
            "{}/jobs/{}",
            app.address,
            created["job_id"].as_str().unwrap()
        ),
    )
    .await;
    assert_eq!(job["status"], "completed");
    assert_eq!(job["job_type"], "vm_run");
    assert_eq!(job["resource_id"], vm_id);
    assert_eq!(job["result"]["seed_vm_id"], seed_vm.to_string());

    // The seed stays the pool's, still its only member.
    let pool = get_json(
        &client,
        format!("{}/vm-templates/{template_id}/pool", app.address),
    )
    .await;
    assert_eq!(
        pool["seeds"],
        json!([{ "vm_id": seed_vm, "host_id": host_id, "status": "ready" }])
    );
    assert_eq!(pool["current_ready"], 0);
}

/// A run places a VM it boots as the VM will be charged: with an idle
/// timeout, by use, so a host too loaded to fork the pool's seed is given no
/// booted VM in its place; without one, by its reservation, which the host's
/// load doesn't count against.
#[tokio::test]
async fn a_run_boots_a_vm_with_an_idle_timeout_only_where_it_could_fork_one() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (host_id, node) = add_forking_node(&app, "loaded-node").await;
    let template_id = create_template(&client, &app.address, "loaded-template", json!({})).await;
    let seed_vm = running_vm(&app, host_id, true).await;
    forking_pool(&app, template_id, 0, 1, &[seed_vm], &[]).await;
    // Its load average is up to its CPU count, as its node reports it.
    sqlx::query("UPDATE hosts SET total_cpus = 4, load_average = 4.0 WHERE id = $1")
        .bind(host_id)
        .execute(&app.pool)
        .await
        .unwrap();

    let res = run(&client, &app, template_id, "by-use").await;
    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = res.text().await.unwrap();
    assert!(body.contains("no hosts in UP state"), "{body}");
    assert!(node.seed_forks().is_empty());
    assert!(node.created().is_empty());

    let res = client
        .post(format!("{}/vm-templates/{template_id}/run", app.address))
        .json(&json!({ "name": "kept" }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::ACCEPTED);
}

#[tokio::test]
async fn a_pool_forks_the_seed_on_a_host_with_room() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (roomy, node) = add_forking_node(&app, "roomy").await;
    // Room for its seed and no fork of it.
    let full = add_up_host(&client, &app.address, "full").await;
    set_total_memory(&app, full, 300 * MIB).await;
    let template_id = create_template(&client, &app.address, "two-seed-template", json!({})).await;
    let full_seed = running_vm(&app, full, true).await;
    let roomy_seed = running_vm(&app, roomy, true).await;
    // Neither host holds a member: the older seed, the full host's, is tried
    // first.
    forking_pool(&app, template_id, 1, 2, &[full_seed, roomy_seed], &[]).await;
    let pool_url = format!("{}/vm-templates/{template_id}/pool", app.address);

    let res = run(&client, &app, template_id, "forked").await;
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    let created: serde_json::Value = res.json().await.unwrap();
    // The claim starts a refill: the pool keeps a member ready.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while get_json(&client, pool_url.clone()).await["current_ready"] != 1 {
        assert!(
            std::time::Instant::now() < deadline,
            "the pool didn't refill"
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }

    // Both the VM and the member are forks of the seed with room, on its
    // host, from the snapshot of it the node keeps, and say so.
    assert!(node.forks().is_empty());
    let forks = node.seed_forks();
    assert_eq!(forks.len(), 2, "{forks:?}");
    assert!(
        forks
            .iter()
            .all(|fork| fork.source_vm_id == roomy_seed.to_string()),
        "{forks:?}"
    );
    let fork_vms: Vec<Uuid> = forks
        .iter()
        .flat_map(|fork| &fork.forks)
        .map(|fork| Uuid::parse_str(&fork.vm_id).unwrap())
        .collect();
    assert!(fork_vms.contains(&Uuid::parse_str(created["vm_id"].as_str().unwrap()).unwrap()));
    for vm_id in fork_vms {
        let vm = get_json(&client, format!("{}/vms/{vm_id}", app.address)).await;
        assert_eq!(vm["host_id"], roomy.to_string());
        assert_eq!(vm["forked_from"], roomy_seed.to_string());
    }
}

/// Without a pool to give one, a run boots a VM, and its job says how that
/// went: here the node refuses to create it. The VM is kept as it is, without
/// an idle timeout, for whoever asked for it to look at.
#[tokio::test]
async fn a_run_that_boots_a_vm_fails_its_job_when_the_vm_cant_start() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let (_host_id, node) = add_forking_node(&app, "boot-node").await;
    let template_id = create_template(&client, &app.address, "boot-template", json!({})).await;

    let res = run(&client, &app, template_id, "booted").await;
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    let created: serde_json::Value = res.json().await.unwrap();
    let vm_url = format!("{}/vms/{}", app.address, created["vm_id"].as_str().unwrap());
    let job_url = format!(
        "{}/jobs/{}",
        app.address,
        created["job_id"].as_str().unwrap()
    );

    // The run's job follows the VM's start, whose failure it finds on its
    // next look, 5 s later.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let job = loop {
        let job = get_json(&client, job_url.clone()).await;
        if job["status"] != "pending" && job["status"] != "running" {
            break job;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the run's job didn't end: {job}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    };
    assert_eq!(job["job_type"], "vm_run");
    assert_eq!(job["status"], "failed", "{job}");
    assert!(
        job["error"].as_str().unwrap().contains("create_vm"),
        "{job}"
    );
    assert_eq!(node.created().len(), 1);

    let vm = get_json(&client, vm_url).await;
    assert_eq!(vm["name"], "booted");
    assert_eq!(vm["hypervisor"], "firecracker");
    assert_eq!(vm["guest_agent"], true);
    assert_eq!(vm["idle_timeout_secs"], json!(null));
}

#[tokio::test]
async fn a_run_refuses_what_it_cant_make() {
    let app = spawn_app().await;
    let client = reqwest::Client::new();
    let template_id = create_template(&client, &app.address, "refusing-template", json!({})).await;

    // Nor a pool, of a template that isn't there.
    let no_template = Uuid::new_v4();
    let res = run(&client, &app, no_template, "no-template").await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let res = client
        .put(format!("{}/vm-templates/{no_template}/pool", app.address))
        .json(&json!({ "min_ready": 1 }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    let res = client
        .post(format!("{}/vm-templates/{template_id}/run", app.address))
        .json(&json!({ "name": "never-idle", "idle_timeout_secs": 0 }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(res.text().await.unwrap().contains("at least 1"));
}
