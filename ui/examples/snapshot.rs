//! Renders the UI's pages offscreen to PNGs, in both appearances, from a
//! fixture home lab served through a fake HTTP client: the real store, API
//! client and live stream, with no control plane and no window.
//!
//!     cargo run --example snapshot -- <output dir>

use chrono::{Duration as Ago, Utc};
use futures::{StreamExt as _, TryStreamExt as _};
use gpui::{
    AppContext as _, HeadlessAppContext, Keystroke, WindowAppearance,
    http_client::{AsyncBody, FakeHttpClient, Response, StatusCode},
    px, size,
};
use gpui_renderer_wgpu::CosmicTextSystem;
use qarax_api::{
    hosts::{Host, HostResourceCapacity, HostStatus},
    template_pools::{TemplatePool, TemplatePoolMemberStatus, TemplatePoolSeed},
    vms::{BootMode, Hypervisor, Vm, VmStatus},
};
use qarax_ui::{
    Api, Appearance, Assets, Connection, Route, Shell, SignIn, Store, Theme, init, load_fonts,
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use uuid::Uuid;

fn main() -> anyhow::Result<()> {
    let out = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "snapshots".into());
    std::fs::create_dir_all(&out)?;
    let lab = Arc::new(Lab::new());
    let named = |name: &str| lab.vms.iter().find(|vm| vm.name == name).map(|vm| vm.id);
    let cli = SignIn::Cli;
    // As the browser does, but for keeping the token.
    let ask = SignIn::Ask { keep: |_| {} };
    // Each page, how it signs in, and the keys pressed on it.
    for (page, route, sign_in, keys) in [
        ("sign-in", Route::Overview, ask, ""),
        ("sign-in-refused", Route::Overview, ask, "o l d enter"),
        ("overview", Route::Overview, cli, ""),
        (
            "vms",
            Route::Vms {
                selected: named("home-assistant"),
            },
            cli,
            "",
        ),
        // A fork with forks of its own, and one whose source is gone.
        (
            "vm-fork",
            Route::Vms {
                selected: named("sandbox-a24e"),
            },
            cli,
            "",
        ),
        (
            "vm-fork-of-deleted",
            Route::Vms {
                selected: named("agent-e04f"),
            },
            cli,
            "",
        ),
        ("sandboxes", Route::Sandboxes { selected: None }, cli, ""),
        ("hosts", Route::Hosts { selected: None }, cli, ""),
        ("palette", Route::Overview, cli, "secondary-k"),
        ("palette-find", Route::Overview, cli, "secondary-k a t down"),
        (
            "palette-actions",
            Route::Sandboxes { selected: None },
            cli,
            "secondary-k 7 f tab",
        ),
        (
            "palette-fork",
            Route::Sandboxes { selected: None },
            cli,
            "secondary-k s e e d tab f o r k 4",
        ),
        ("palette-nothing", Route::Overview, cli, "secondary-k z o o"),
        (
            "host-opened",
            Route::Overview,
            cli,
            "secondary-k c y g enter",
        ),
        (
            "pool-opened",
            Route::Overview,
            cli,
            "secondary-k b r o w s e r enter",
        ),
    ] {
        for (appearance, name) in [(Appearance::Light, "light"), (Appearance::Dark, "dark")] {
            let path = format!("{out}/{page}-{name}.png");
            render(&lab, route.clone(), sign_in, keys, appearance, &path)?;
            println!("{path}");
        }
    }
    Ok(())
}

fn render(
    lab: &Arc<Lab>,
    route: Route,
    sign_in: SignIn,
    keys: &str,
    appearance: Appearance,
    path: &str,
) -> anyhow::Result<()> {
    let watching = matches!(route, Route::Vms { selected: Some(_) });
    let mut cx = HeadlessAppContext::with_platform(
        Arc::new(CosmicTextSystem::new_without_system_fonts("Inter Variable")),
        Arc::new(Assets),
        gpui_platform::current_headless_renderer,
    );
    let client = match sign_in {
        SignIn::Cli => api(lab.clone()),
        SignIn::Ask { .. } => FakeHttpClient::create(|_| async {
            Ok(Response::builder()
                .status(StatusCode::UNAUTHORIZED)
                .body(AsyncBody::empty())?)
        }),
    };
    cx.update(|cx| -> anyhow::Result<()> {
        cx.set_http_client(client);
        load_fonts(cx)?;
        cx.set_global(Theme::new(appearance, WindowAppearance::Light));
        init(cx);
        Ok(())
    })?;
    let connection = Connection {
        server: "http://qarax.lab:8000".into(),
        token: None,
        sign_in,
    };
    let store = cx.new(|cx| Store::new(Api::new(connection, cx.http_client()), cx));
    let window = cx.open_window(size(px(1360.), px(860.)), |window, cx| {
        cx.new(|cx| Shell::new(store, route, window, cx))
    })?;
    // A caret only shows in the active window.
    cx.update_window(window.into(), |_, window, _| window.activate_window())?;
    cx.simulate_window_scale_factor_change(window.into(), 2.);
    cx.run_until_parked();
    for key in keys.split_whitespace() {
        cx.update_window(window.into(), |_, window, cx| -> anyhow::Result<()> {
            // A key goes to what the last frame drew.
            window.draw(cx).clear(cx);
            let key = Keystroke::parse_with_os(key, cx.platform_info().os)?;
            window.dispatch_keystroke(key, cx);
            Ok(())
        })??;
        cx.run_until_parked();
    }
    if watching {
        // A minute and a half of readings for the open VM's sparklines.
        for _ in 0..45 {
            cx.advance_clock(Duration::from_secs(2));
            cx.run_until_parked();
        }
    } else {
        // Into the flash of the bays that just changed, before a caret
        // blinks off.
        cx.advance_clock(Duration::from_millis(250));
        cx.run_until_parked();
    }
    cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))?;
    cx.capture_screenshot(window.into())?.save(path)?;
    Ok(())
}

/// A home lab: three hosts, one of them down, and the VMs on them.
struct Lab {
    hosts: Vec<Host>,
    vms: Vec<Vm>,
    pools: Vec<TemplatePool>,
    /// Changes the live stream sends: (VM, from, to, seconds ago).
    changes: Vec<(usize, VmStatus, VmStatus, i64)>,
    /// How many times its counters were read, and their totals: rx, tx,
    /// read and write bytes.
    counters: Mutex<(u32, [i64; 4])>,
}

impl Lab {
    fn new() -> Self {
        use Hypervisor::{CloudHv, Firecracker};
        use VmStatus::*;
        let hosts = vec![
            host(1, "atlas", "10.0.4.11", HostStatus::Up, 24, 96, 2.41),
            host(2, "boreas", "10.0.4.12", HostStatus::Up, 16, 64, 0.37),
            host(3, "cygnus", "10.0.4.13", HostStatus::Down, 8, 32, 0.),
        ];
        let image = Some("ghcr.io/qarax/agent-sandbox:2026.12");
        let vms = vec![
            vm(
                10,
                "home-assistant",
                Some(1),
                Running,
                2,
                2048,
                CloudHv,
                None,
            ),
            vm(11, "jellyfin", Some(1), Running, 4, 8192, CloudHv, None),
            vm(12, "gitea", Some(1), Running, 2, 4096, CloudHv, None),
            vm(13, "postgres", Some(1), Running, 4, 16384, CloudHv, None),
            vm(
                14,
                "build-runner-1",
                Some(1),
                Running,
                8,
                16384,
                CloudHv,
                None,
            ),
            vm(
                15,
                "build-runner-2",
                Some(1),
                Running,
                8,
                16384,
                CloudHv,
                None,
            ),
            vm(16, "web-1", Some(2), Running, 2, 2048, CloudHv, None),
            vm(17, "web-2", Some(2), Paused, 2, 2048, CloudHv, None),
            vm(18, "grafana", Some(2), Running, 1, 1024, CloudHv, None),
            vm(19, "windows-11", Some(2), Shutdown, 4, 8192, CloudHv, None),
            vm(
                20,
                "sandbox-seed",
                Some(2),
                Running,
                2,
                1024,
                Firecracker,
                image,
            ),
            vm(
                21,
                "sandbox-7f3a",
                Some(2),
                Running,
                1,
                512,
                Firecracker,
                image,
            ),
            vm(
                22,
                "sandbox-91c0",
                Some(2),
                Suspended,
                1,
                512,
                Firecracker,
                image,
            ),
            vm(
                23,
                "sandbox-a24e",
                Some(2),
                Running,
                1,
                512,
                Firecracker,
                image,
            ),
            vm(
                24,
                "sandbox-c5d1",
                Some(2),
                Pending,
                1,
                512,
                Firecracker,
                image,
            ),
            vm(25, "nas-backup", Some(3), Unknown, 2, 4096, CloudHv, None),
            vm(26, "pihole", Some(3), Unknown, 1, 512, CloudHv, None),
            vm(27, "minecraft", None, Created, 4, 8192, CloudHv, None),
            vm(
                28,
                "seed-atlas",
                Some(1),
                Running,
                2,
                1024,
                Firecracker,
                image,
            ),
            vm(
                29,
                "browser-seed",
                Some(2),
                Running,
                2,
                2048,
                Firecracker,
                Some("ghcr.io/qarax/browser:2026.12"),
            ),
            vm(
                30,
                "agent-7c1e",
                Some(1),
                Running,
                1,
                512,
                Firecracker,
                image,
            ),
            vm(
                31,
                "agent-b9d2",
                Some(1),
                Running,
                1,
                512,
                Firecracker,
                image,
            ),
            vm(
                32,
                "agent-e04f",
                Some(1),
                Running,
                1,
                512,
                Firecracker,
                image,
            ),
            vm(
                33,
                "sandbox-e8b2",
                Some(2),
                Running,
                1,
                512,
                Firecracker,
                image,
            ),
        ];
        let mut vms = vms;
        let id = |n: u128| Uuid::from_u128(0x5eed_0000_0000_0000_0000_0000_0000_0000 + n);
        for vm in &mut vms {
            // The pools' members are forks of their seeds; two sandboxes
            // were forked from another, and one from a VM deleted since.
            vm.forked_from = match vm.name.as_str() {
                "sandbox-7f3a" | "sandbox-91c0" | "sandbox-a24e" => Some(id(20)),
                "sandbox-c5d1" | "sandbox-e8b2" => Some(id(23)),
                "agent-7c1e" | "agent-b9d2" => Some(id(28)),
                "agent-e04f" => Some(id(99)),
                _ => None,
            };
            // Seeds are kept; the others count down from their last call.
            let idle = match vm.name.as_str() {
                "sandbox-seed" | "seed-atlas" | "browser-seed" => None,
                "sandbox-7f3a" => Some(130),
                "sandbox-91c0" => Some(900),
                "sandbox-a24e" => Some(470),
                "sandbox-c5d1" => Some(5),
                "agent-7c1e" => Some(560),
                "agent-b9d2" => Some(25),
                "agent-e04f" => Some(240),
                "sandbox-e8b2" => Some(60),
                _ => continue,
            };
            match idle {
                Some(seconds) => vm.last_activity_at = Utc::now() - Ago::seconds(seconds),
                None => vm.idle_timeout_secs = None,
            }
        }
        let seed = |n: u128, host: u128| TemplatePoolSeed {
            vm_id: id(n),
            host_id: Some(Uuid::from_u128(host)),
            status: TemplatePoolMemberStatus::Ready,
        };
        let pools = vec![
            pool(
                1,
                "agent-python",
                true,
                8,
                (5, 2, 0),
                vec![seed(28, 1), seed(20, 2)],
            ),
            pool(2, "browser", true, 0, (0, 0, 0), vec![seed(29, 2)]),
            pool(3, "ci-runner", false, 3, (2, 0, 1), vec![]),
        ];
        let changes = vec![
            (5, Pending, Running, 4),
            (7, Running, Paused, 40),
            (12, Suspended, Running, 95),
            (14, Created, Pending, 2),
            (15, Running, Unknown, 610),
        ];
        Self {
            hosts,
            vms,
            pools,
            changes,
            counters: Mutex::new((0, [0; 4])),
        }
    }

    fn capacity(&self, host: &Host) -> HostResourceCapacity {
        let on = self
            .vms
            .iter()
            .filter(|vm| vm.host_id == Some(host.id) && vm.status != VmStatus::Shutdown);
        let (vcpus, memory) = on.fold((0, 0), |(vcpus, memory), vm| {
            (vcpus + i64::from(vm.boot_vcpus), memory + vm.memory_size)
        });
        HostResourceCapacity {
            host_id: host.id,
            architecture: host.architecture.clone(),
            total_cpus: host.total_cpus,
            allocated_vcpus: vcpus,
            total_memory_bytes: host.total_memory_bytes,
            allocated_memory_bytes: memory,
            available_memory_bytes: host.available_memory_bytes,
            disk_total_bytes: host.disk_total_bytes,
            disk_available_bytes: host.disk_available_bytes,
        }
    }
}

/// The control plane's API over the lab, as `qarax-server` answers it.
fn api(lab: Arc<Lab>) -> Arc<dyn gpui::http_client::HttpClient> {
    FakeHttpClient::create(move |request| {
        let lab = lab.clone();
        async move {
            let path = request.uri().path().to_string();
            let page = |items: serde_json::Value| serde_json::json!({ "items": items, "next_cursor": null });
            let body = match path.as_str() {
                "/v1/hosts" => page(serde_json::to_value(&lab.hosts)?),
                "/v1/vms" => page(serde_json::to_value(&lab.vms)?),
                "/v1/template-pools" => page(serde_json::to_value(&lab.pools)?),
                "/v1/events" => {
                    let events: Vec<std::io::Result<Vec<u8>>> = lab
                        .changes
                        .iter()
                        .map(|(index, from, to, ago)| {
                            let vm = &lab.vms[*index];
                            let event = serde_json::json!({
                                "event": "vm.status_changed",
                                "timestamp": Utc::now() - Ago::seconds(*ago),
                                "vm_id": vm.id,
                                "vm_name": vm.name,
                                "previous_status": from.to_string(),
                                "new_status": to.to_string(),
                                "host_id": vm.host_id,
                                "tags": [],
                            });
                            Ok(format!("data: {event}\n\n").into_bytes())
                        })
                        .rev()
                        .collect();
                    let stream = futures::stream::iter(events).chain(futures::stream::pending());
                    return Ok(Response::builder()
                        .status(StatusCode::OK)
                        .body(AsyncBody::from_reader(stream.into_async_read()))?);
                }
                path if path.ends_with("/metrics") => {
                    // Traffic in waves: a download, a burst of disk writes.
                    let mut counters = lab.counters.lock().unwrap();
                    let (reads, totals) = &mut *counters;
                    *reads += 1;
                    let t = *reads as f32;
                    let wave = |period: f32, phase: f32| ((t / period + phase).sin() + 1.) / 2.;
                    let rates = [
                        2_400_000. * wave(6., 0.) + 90_000.,
                        310_000. * wave(4., 1.) + 20_000.,
                        180_000. * wave(9., 2.),
                        5_200_000. * wave(3., 0.5).powi(6),
                    ];
                    for (total, rate) in totals.iter_mut().zip(rates) {
                        *total += (rate * 2.) as i64;
                    }
                    let [rx, tx, read, write] = *totals;
                    serde_json::json!({
                        "vm_id": path.trim_start_matches("/v1/vms/").trim_end_matches("/metrics"),
                        "status": "running",
                        "memory_actual_size": null,
                        "counters": {
                            "_net0": { "rx_bytes": rx, "tx_bytes": tx },
                            "_disk0": { "read_bytes": read, "write_bytes": write },
                        },
                    })
                }
                path => match path
                    .strip_prefix("/v1/hosts/")
                    .and_then(|rest| rest.strip_suffix("/resources"))
                    .and_then(|id| lab.hosts.iter().find(|host| host.id.to_string() == id))
                {
                    Some(host) => serde_json::to_value(lab.capacity(host))?,
                    None => {
                        return Ok(Response::builder()
                            .status(StatusCode::NOT_FOUND)
                            .body(AsyncBody::from(r#"{"message":"Not found"}"#))?);
                    }
                },
            };
            Ok(Response::builder()
                .status(StatusCode::OK)
                .body(AsyncBody::from(body.to_string()))?)
        }
    })
}

fn host(
    n: u128,
    name: &str,
    address: &str,
    status: HostStatus,
    cpus: i32,
    gib: i64,
    load: f64,
) -> Host {
    Host {
        id: Uuid::from_u128(n),
        name: name.into(),
        address: address.into(),
        port: 50051,
        status,
        host_user: "root".into(),
        credential_ref: None,
        cloud_hypervisor_version: Some("v48.0".into()),
        firecracker_version: Some("v1.13.1".into()),
        kernel_version: Some("6.17.4".into()),
        node_version: Some("0.1.0".into()),
        erofs_image_boot: true,
        last_deployed_image: None,
        update_available: n == 2,
        reservation_class: None,
        placement_labels: BTreeMap::from([("rack".to_string(), "a".to_string())]),
        architecture: Some("x86_64".into()),
        total_cpus: Some(cpus),
        total_memory_bytes: Some(gib << 30),
        available_memory_bytes: Some((gib << 30) / 3),
        load_average: Some(load),
        disk_total_bytes: Some(1 << 40),
        disk_available_bytes: Some(3 << 38),
        resources_updated_at: Some(Utc::now()),
        installation_error: None,
    }
}

fn pool(
    n: u128,
    template: &str,
    fork: bool,
    min_ready: i32,
    (ready, starting, failed): (i64, i64, i64),
    seeds: Vec<TemplatePoolSeed>,
) -> TemplatePool {
    TemplatePool {
        id: Uuid::from_u128(0x9001_0000_0000_0000_0000_0000_0000_0000 + n),
        vm_template_id: Uuid::from_u128(0x7e3b_0000_0000_0000_0000_0000_0000_0000 + n),
        vm_template_name: template.into(),
        min_ready,
        fork,
        seed_hosts: seeds.len() as i32,
        seeds,
        current_ready: ready,
        current_provisioning: starting,
        current_error: failed,
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}

#[allow(clippy::too_many_arguments)]
fn vm(
    n: u128,
    name: &str,
    host: Option<u128>,
    status: VmStatus,
    vcpus: i32,
    mib: i64,
    hypervisor: Hypervisor,
    image: Option<&str>,
) -> Vm {
    Vm {
        id: Uuid::from_u128(0x5eed_0000_0000_0000_0000_0000_0000_0000 + n),
        name: name.into(),
        tags: if image.is_some() {
            vec!["agent".into()]
        } else {
            vec![]
        },
        host_id: host.map(Uuid::from_u128),
        status,
        hypervisor,
        boot_source_id: None,
        boot_mode: BootMode::Kernel,
        description: None,
        forked_from: None,
        forked_at_step: None,
        placement_policy: None,
        guest_agent: true,
        ha_enabled: n == 10,
        disk_rate_limiter: None,
        boot_vcpus: vcpus,
        max_vcpus: vcpus,
        cpu_topology: None,
        kvm_hyperv: false,
        memory_size: mib << 20,
        memory_hotplug_size: None,
        memory_mergeable: false,
        memory_shared: false,
        memory_hugepages: false,
        memory_hugepage_size: None,
        memory_prefault: false,
        memory_thp: true,
        idle_timeout_secs: image.map(|_| 600),
        last_activity_at: Utc::now() - Ago::minutes((n as i64 * 7) % 95),
        open_ports: if n == 10 { vec![80, 8080] } else { vec![] },
        image_ref: image.map(Into::into),
        image_resolved_ref: None,
        cloud_init_user_data: None,
        cloud_init_meta_data: None,
        cloud_init_network_config: None,
        config: serde_json::json!({}),
    }
}
