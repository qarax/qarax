use super::*;
use futures::FutureExt;
use std::assert_matches;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::vmm::guest_agent;
use crate::vmm::testing::{
    Asked, PAST_VMM_ANSWER_TIMEOUT, PausableVm, serve_pausable_vmm, serve_vmm,
};
use std::sync::atomic::Ordering;

use crate::rpc::node::{CpuPinning as ProtoCpuPinning, NumaPlacement as ProtoNumaPlacement};
use tempfile::TempDir;

fn test_manager(runtime_dir: &TempDir) -> VmManager {
    VmManager::with_storage(
        runtime_dir.path(),
        "/bin/true",
        StorageBackendRegistry::new(),
        None,
        // Short, so stop_vm tests reach the forced stop quickly.
        Duration::from_secs(1),
        None,
    )
}

fn base_vm_config(memory_size: i64, boot_vcpus: i32) -> VmConfig {
    VmConfig {
        cpus: Some(Box::new(CpusConfig {
            boot_vcpus,
            max_vcpus: boot_vcpus,
            ..Default::default()
        })),
        memory: Some(Box::new(MemoryConfig {
            size: memory_size,
            ..Default::default()
        })),
        ..Default::default()
    }
}

#[test]
fn apply_numa_placement_sets_cpu_affinity() {
    let mut config = base_vm_config(512 * 1024 * 1024, 2);
    let placement = ProtoNumaPlacement {
        host_numa_node_ids: vec![],
        cpu_pinning: vec![
            ProtoCpuPinning {
                vcpu: 0,
                host_cpus: vec![0, 1],
            },
            ProtoCpuPinning {
                vcpu: 1,
                host_cpus: vec![2, 3],
            },
        ],
        memory_zone_ids: vec![],
    };

    VmManager::apply_numa_placement(&mut config, &placement);

    let affinity = config.cpus.as_ref().unwrap().affinity.as_ref().unwrap();
    assert_eq!(affinity.len(), 2);
    assert_eq!(affinity[0].vcpu, 0);
    assert_eq!(affinity[0].host_cpus, vec![0, 1]);
    assert_eq!(affinity[1].vcpu, 1);
    assert_eq!(affinity[1].host_cpus, vec![2, 3]);
}

#[test]
fn apply_numa_placement_creates_memory_zones() {
    let mut config = base_vm_config(1024 * 1024 * 1024, 4);
    let memory = config.memory.as_mut().unwrap();
    memory.mergeable = Some(true);
    memory.prefault = Some(true);
    let placement = ProtoNumaPlacement {
        host_numa_node_ids: vec![0],
        cpu_pinning: vec![],
        memory_zone_ids: vec!["zone0".to_string()],
    };

    VmManager::apply_numa_placement(&mut config, &placement);

    let memory = config.memory.as_ref().unwrap();
    // When zones are set, size must be 0
    assert_eq!(memory.size, 0);
    let zones = memory.zones.as_ref().unwrap();
    assert_eq!(zones.len(), 1);
    assert_eq!(zones[0].id, "zone0");
    assert_eq!(zones[0].host_numa_node, Some(0));
    // A zone has its own flags: the VM's don't reach its memory otherwise.
    assert_eq!(zones[0].mergeable, Some(true));
    assert_eq!(zones[0].prefault, Some(true));
}

#[test]
fn apply_numa_placement_preserves_memory_remainder() {
    let mut config = base_vm_config(1025, 4);
    let placement = ProtoNumaPlacement {
        host_numa_node_ids: vec![0, 1],
        cpu_pinning: vec![],
        memory_zone_ids: vec!["zone0".to_string(), "zone1".to_string()],
    };

    VmManager::apply_numa_placement(&mut config, &placement);

    let memory = config.memory.as_ref().unwrap();
    assert_eq!(memory.size, 0);
    let zones = memory.zones.as_ref().unwrap();
    assert_eq!(zones.len(), 2);
    assert_eq!(zones[0].size, 513);
    assert_eq!(zones[1].size, 512);
}

#[test]
fn apply_numa_placement_sets_guest_numa_topology() {
    let mut config = base_vm_config(512 * 1024 * 1024, 2);
    let placement = ProtoNumaPlacement {
        host_numa_node_ids: vec![0],
        cpu_pinning: vec![
            ProtoCpuPinning {
                vcpu: 0,
                host_cpus: vec![0],
            },
            ProtoCpuPinning {
                vcpu: 1,
                host_cpus: vec![1],
            },
        ],
        memory_zone_ids: vec!["zone0".to_string()],
    };

    VmManager::apply_numa_placement(&mut config, &placement);

    let numa = config.numa.as_ref().unwrap();
    assert_eq!(numa.len(), 1);
    assert_eq!(numa[0].guest_numa_id, 0);
    // All vCPUs (0..boot_vcpus) assigned to guest node 0
    assert_eq!(numa[0].cpus, Some(vec![0, 1]));
    assert_eq!(numa[0].memory_zones, Some(vec!["zone0".to_string()]));
}

#[test]
fn apply_numa_placement_empty_is_noop() {
    let mut config = base_vm_config(512 * 1024 * 1024, 1);
    let original_size = config.memory.as_ref().unwrap().size;
    let placement = ProtoNumaPlacement {
        host_numa_node_ids: vec![],
        cpu_pinning: vec![],
        memory_zone_ids: vec![],
    };

    VmManager::apply_numa_placement(&mut config, &placement);

    // Nothing should have changed
    assert!(config.cpus.as_ref().unwrap().affinity.is_none());
    assert!(config.memory.as_ref().unwrap().zones.is_none());
    assert_eq!(config.memory.as_ref().unwrap().size, original_size);
    assert!(config.numa.is_none());
}

#[test]
fn resolve_vsock_config_sets_defaults() {
    let runtime_dir = TempDir::new().unwrap();
    let manager = test_manager(&runtime_dir);
    let mut vsock = ProtoVsockConfig::default();

    manager.resolve_vsock_config("test-vm", &mut vsock);

    assert!(vsock.cid.is_some());
    assert_eq!(
        vsock.socket.as_deref(),
        Some(
            runtime_dir
                .path()
                .join("test-vm.vsock")
                .to_string_lossy()
                .as_ref()
        )
    );
}

/// Answers Cloud Hypervisor API requests on `listener` with the body
/// `respond(method, endpoint, request body)` returns, and leaves one it
/// returns `None` for unanswered, as a VMM that has stopped answering does.
/// Aborting the returned task closes the listener, as the VMM exiting would.
fn serve_fake_cloud_hypervisor<Answer: Into<Option<String>>>(
    listener: tokio::net::UnixListener,
    respond: impl Fn(&str, &str, &str) -> Answer + Send + Sync + 'static,
) -> tokio::task::JoinHandle<()> {
    let respond = Arc::new(respond);
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let respond = respond.clone();
            tokio::spawn(async move {
                let mut request = vec![0; 4096];
                // One connection can carry several requests (the SDK handle's does).
                while let Ok(size @ 1..) = stream.read(&mut request).await {
                    let request = String::from_utf8_lossy(&request[..size]).into_owned();
                    let mut parts = request.split_whitespace();
                    let method = parts.next().unwrap();
                    let endpoint = parts.next().unwrap().rsplit('/').next().unwrap();
                    let request_body = request.split_once("\r\n\r\n").map_or("", |(_, b)| b);
                    let Some(body) = respond(method, endpoint, request_body).into() else {
                        return std::future::pending().await;
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    stream.write_all(response.as_bytes()).await.unwrap();
                }
            });
        }
    })
}

/// Make `vm_id` one of `manager`'s VMs, running, on a VMM serving its API on
/// its socket.
async fn add_running_vm(manager: &VmManager, vm_id: &str) {
    let socket = manager.socket_path(vm_id);
    let vm = Machine::connect(MachineConfig {
        vm_id: Uuid::parse_str(vm_id).unwrap(),
        socket_path: Cow::Owned(socket.clone()),
        exec_path: Cow::Owned(PathBuf::from("unused-cloud-hypervisor")),
    })
    .await
    .unwrap();
    let instance = VmInstance {
        summary: watch::Sender::new(VmSummary {
            config: ProtoVmConfig {
                vm_id: vm_id.to_string(),
                ..Default::default()
            },
            status: VmStatus::Running,
        }),
        vmm: Vmm::Found,
        vm,
        socket_path: socket,
        tap_devices: Vec::new(),
        passt_processes: Vec::new(),
        serial_pty_path: None,
        console_pty_path: None,
        vsock_socket_path: None,
        seed_snapshot: None,
        woken: false,
    };
    manager
        .vms
        .insert(vm_id.to_string(), ManagedVm::new(instance));
}

/// A VMM that stops answering holds up the operations on its own VM only:
/// those on the node's other VMs go on, and so does listing the node's VMs,
/// which its firewall, DHCP and probes read.
#[tokio::test]
async fn a_vmm_that_does_not_answer_holds_up_only_its_own_vm() {
    let directory = TempDir::new().unwrap();
    let manager = Arc::new(test_manager(&directory));
    let hung = Uuid::new_v4().to_string();
    let answering = Uuid::new_v4().to_string();

    let asked = serve_vmm(
        tokio::net::UnixListener::bind(manager.socket_path(&hung)).unwrap(),
        watch::channel(None).1,
    );
    serve_fake_cloud_hypervisor(
        tokio::net::UnixListener::bind(manager.socket_path(&answering)).unwrap(),
        |method, endpoint, _| match (method, endpoint) {
            ("GET", "vm.info") => vm_info(models::VmState::Paused),
            _ => panic!("unexpected request: {method} {endpoint}"),
        },
    );
    for vm_id in [&hung, &answering] {
        add_running_vm(&manager, vm_id).await;
    }

    let waiting = tokio::spawn({
        let (manager, hung) = (manager.clone(), hung.clone());
        async move { manager.get_vm_info(&hung).await }
    });
    asked.notified().await;

    // Far longer than either takes, even on a loaded machine.
    const PROMPTLY: Duration = Duration::from_secs(5);
    let info = tokio::time::timeout(PROMPTLY, manager.get_vm_info(&answering))
        .await
        .expect("asking for one VM's info waited for another VM's VMM")
        .unwrap();
    assert_eq!(info.status(), VmStatus::Paused);
    let listed = tokio::time::timeout(PROMPTLY, manager.list_vms())
        .await
        .expect("listing the node's VMs waited for a VM's VMM");
    let mut listed: Vec<(String, VmStatus)> = listed
        .into_iter()
        .map(|vm| {
            (
                vm.config.unwrap().vm_id,
                VmStatus::try_from(vm.status).unwrap(),
            )
        })
        .collect();
    listed.sort();
    // The VM whose VMM doesn't answer, as it last was.
    let mut expected = vec![(hung, VmStatus::Running), (answering, VmStatus::Paused)];
    expected.sort();
    assert_eq!(listed, expected);
    assert!(!waiting.is_finished());
    waiting.abort();
}

fn vm_info(state: models::VmState) -> String {
    serde_json::to_string(&models::VmInfo::new(VmConfig::default(), state, 0)).unwrap()
}

/// A status query to a VMM that doesn't answer is given up, and the VM is
/// reported as it last was. That leaves nothing broken for the next query,
/// which sees the VMM's state once it answers again.
#[tokio::test]
async fn status_of_a_vm_whose_vmm_does_not_answer_is_its_last_known_one() {
    let directory = TempDir::new().unwrap();
    let manager = test_manager(&directory);
    let vm_id = Uuid::new_v4().to_string();
    let (answer, answers) = watch::channel(None);
    serve_vmm(
        tokio::net::UnixListener::bind(manager.socket_path(&vm_id)).unwrap(),
        answers,
    );
    add_running_vm(&manager, &vm_id).await;

    let info = tokio::time::timeout(PAST_VMM_ANSWER_TIMEOUT, manager.get_vm_info(&vm_id))
        .await
        .expect("asking for the VM's status waited for a VMM that does not answer")
        .unwrap();
    assert_eq!(info.status(), VmStatus::Running);

    answer.send_replace(Some(vm_info(models::VmState::Paused)));
    let info = tokio::time::timeout(PAST_VMM_ANSWER_TIMEOUT, manager.get_vm_info(&vm_id))
        .await
        .expect("asking for the VM's status again waited")
        .unwrap();
    assert_eq!(info.status(), VmStatus::Paused);
}

/// A VM whose Cloud Hypervisor exited on its own, as one does when KVM can't
/// enter its guest, is reported stopped. Its socket here still says the VM
/// runs: the process the node started is what tells.
#[tokio::test]
async fn a_vm_whose_vmm_exits_is_reported_stopped() {
    let directory = TempDir::new().unwrap();
    let manager = test_manager(&directory);
    let vm_id = Uuid::new_v4().to_string();
    serve_vmm(
        tokio::net::UnixListener::bind(manager.socket_path(&vm_id)).unwrap(),
        watch::channel(Some(vm_info(models::VmState::Running))).1,
    );
    add_running_vm(&manager, &vm_id).await;
    // The VMM this node started, which has exited.
    let mut vmm = tokio::process::Command::new("true").spawn().unwrap();
    vmm.wait().await.unwrap();
    manager.lock_vm(&vm_id).await.unwrap().vmm = Vmm::Started(vmm);

    let info = manager.get_vm_info(&vm_id).await.unwrap();
    assert_eq!(info.status(), VmStatus::Shutdown);
}

/// A guest call goes to the guest without asking its VMM, which takes longer
/// to answer than the guest. Only when the guest can't be reached is the VMM
/// looked at, which finds the VM of one that exited stopped.
#[tokio::test]
async fn a_guest_call_looks_at_the_vmm_only_when_it_cannot_reach_the_guest() {
    let directory = TempDir::new().unwrap();
    let manager = test_manager(&directory);
    let vm_id = Uuid::new_v4().to_string();
    let asked = serve_vmm(
        tokio::net::UnixListener::bind(manager.socket_path(&vm_id)).unwrap(),
        watch::channel(None).1,
    );
    add_running_vm(&manager, &vm_id).await;
    let vsock = manager.vsock_socket_path(&vm_id);
    manager.lock_vm(&vm_id).await.unwrap().vsock_socket_path = Some(vsock.clone());

    let guest = tokio::net::UnixListener::bind(&vsock).unwrap();
    let connected = tokio::spawn(async move {
        let (mut stream, _) = guest.accept().await.unwrap();
        stream.write_all(b"OK 7000\n").await.unwrap();
        stream
    });
    guest_agent::connect_to(&manager, &vm_id).await.unwrap();
    assert!(asked.notified().now_or_never().is_none());

    drop(connected.await.unwrap());
    let mut vmm = tokio::process::Command::new("true").spawn().unwrap();
    vmm.wait().await.unwrap();
    manager.lock_vm(&vm_id).await.unwrap().vmm = Vmm::Started(vmm);
    assert_matches!(
        guest_agent::connect_to(&manager, &vm_id).await,
        Err(crate::vmm::VmmError::GuestAgentUnavailable(_))
    );
}

/// Make `vm_id` one of `manager`'s VMs, running, on a VMM that has stopped
/// answering, and have the VM monitor's status query of it in flight.
async fn add_vm_whose_vmm_does_not_answer(
    manager: &Arc<VmManager>,
    vm_id: &str,
) -> tokio::task::JoinHandle<Result<VmState, VmManagerError>> {
    let asked = serve_vmm(
        tokio::net::UnixListener::bind(manager.socket_path(vm_id)).unwrap(),
        watch::channel(None).1,
    );
    add_running_vm(manager, vm_id).await;
    // The VMM process this node started, which the test stands in for: the
    // test serves its socket. One found at startup is the process that serves
    // the socket, which here is the test's.
    manager.lock_vm(vm_id).await.unwrap().vmm = Vmm::Started(
        tokio::process::Command::new("sleep")
            .arg("60")
            .kill_on_drop(true)
            .spawn()
            .unwrap(),
    );
    let monitor = tokio::spawn({
        let (manager, vm_id) = (manager.clone(), vm_id.to_string());
        async move { manager.get_vm_info(&vm_id).await }
    });
    asked.notified().await;
    monitor
}

/// Force-stopping a VM whose VMM doesn't answer asks the VMM nothing: it
/// waits at most for a status query in flight to be given up.
#[tokio::test]
async fn a_vm_whose_vmm_does_not_answer_can_be_force_stopped() {
    let directory = TempDir::new().unwrap();
    let manager = Arc::new(test_manager(&directory));
    let vm_id = Uuid::new_v4().to_string();
    let monitor = add_vm_whose_vmm_does_not_answer(&manager, &vm_id).await;

    tokio::time::timeout(PAST_VMM_ANSWER_TIMEOUT, manager.force_stop_vm(&vm_id))
        .await
        .expect("force-stopping the VM waited for its VMM")
        .unwrap();
    assert_eq!(
        manager.lock_vm(&vm_id).await.unwrap().status(),
        VmStatus::Shutdown
    );
    monitor.abort();
}

/// Deleting a VM whose VMM doesn't answer waits at most for a status query
/// in flight to be given up and for `vm.shutdown` to go unanswered as long,
/// then cleans up after the VM.
#[tokio::test]
async fn a_vm_whose_vmm_does_not_answer_can_be_deleted() {
    let directory = TempDir::new().unwrap();
    let manager = Arc::new(test_manager(&directory));
    let vm_id = Uuid::new_v4().to_string();
    let monitor = add_vm_whose_vmm_does_not_answer(&manager, &vm_id).await;

    tokio::time::timeout(
        PAST_VMM_ANSWER_TIMEOUT + VMM_ANSWER_TIMEOUT,
        manager.delete_vm(&vm_id),
    )
    .await
    .expect("deleting the VM waited for its VMM")
    .unwrap();
    assert!(manager.list_vms().await.is_empty());
    assert!(!manager.socket_path(&vm_id).exists());
    monitor.abort();
}

/// A VMM that doesn't answer doesn't hold up the node's startup: its VM is
/// recovered with an unknown status.
#[tokio::test]
async fn a_vm_whose_vmm_does_not_answer_is_recovered_with_an_unknown_status() {
    let directory = TempDir::new().unwrap();
    let manager = test_manager(&directory);
    let vm_id = Uuid::new_v4().to_string();
    let config = ProtoVmConfig {
        vm_id: vm_id.clone(),
        ..Default::default()
    };
    tokio::fs::write(manager.config_path(&vm_id), config.encode_to_vec())
        .await
        .unwrap();
    serve_vmm(
        tokio::net::UnixListener::bind(manager.socket_path(&vm_id)).unwrap(),
        watch::channel(None).1,
    );

    tokio::time::timeout(PAST_VMM_ANSWER_TIMEOUT, manager.recover_vms())
        .await
        .expect("recovering the node's VMs waited for a VMM that does not answer");
    let recovered = manager.list_vms().await;
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].status(), VmStatus::Unknown);
}

/// Stopping a VM whose VMM doesn't answer fails, and the VM isn't reported
/// stopped: the VMM may still run its guest. A force stop ends it.
#[tokio::test]
async fn stopping_a_vm_whose_vmm_does_not_answer_fails() {
    let directory = TempDir::new().unwrap();
    let manager = test_manager(&directory);
    let vm_id = Uuid::new_v4().to_string();
    serve_vmm(
        tokio::net::UnixListener::bind(manager.socket_path(&vm_id)).unwrap(),
        watch::channel(None).1,
    );
    add_running_vm(&manager, &vm_id).await;

    // A status query, then vm.shutdown, each given up on.
    let error = tokio::time::timeout(
        PAST_VMM_ANSWER_TIMEOUT + VMM_ANSWER_TIMEOUT,
        manager.stop_vm(&vm_id),
    )
    .await
    .expect("stopping the VM waited for its VMM")
    .expect_err("a VM whose VMM does not answer was reported stopped");
    assert_matches!(error, VmManagerError::NoAnswer(_));
    assert_eq!(
        manager.lock_vm(&vm_id).await.unwrap().status(),
        VmStatus::Running
    );
}

#[tokio::test]
async fn stop_vm_lets_the_guest_power_off_before_forcing_it() {
    use models::VmState::{Paused, Running};

    for (case, state, obeys_power_button, expected_puts) in [
        ("guest powers off", Running, true, &["vm.power-button"][..]),
        (
            "guest ignores the button",
            Running,
            false,
            &["vm.power-button", "vm.shutdown"][..],
        ),
        ("paused guest", Paused, true, &["vm.shutdown"][..]),
    ] {
        let directory = TempDir::new().unwrap();
        let manager = test_manager(&directory);
        let vm_id = Uuid::new_v4().to_string();
        let socket = manager.socket_path(&vm_id);

        let puts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let state = std::sync::Mutex::new(state);
        let served_puts = puts.clone();
        serve_fake_cloud_hypervisor(
            tokio::net::UnixListener::bind(&socket).unwrap(),
            move |method, endpoint, _| match (method, endpoint) {
                ("GET", "vm.info") => serde_json::to_string(&models::VmInfo::new(
                    VmConfig::default(),
                    *state.lock().unwrap(),
                    0,
                ))
                .unwrap(),
                ("PUT", "vm.power-button" | "vm.shutdown") => {
                    served_puts.lock().unwrap().push(endpoint.to_string());
                    if endpoint == "vm.shutdown" || obeys_power_button {
                        // What vm.info reports once the guest is off.
                        *state.lock().unwrap() = models::VmState::Created;
                    }
                    String::new()
                }
                _ => panic!("unexpected request: {method} {endpoint}"),
            },
        );
        add_running_vm(&manager, &vm_id).await;

        manager.stop_vm(&vm_id).await.unwrap();

        assert_eq!(*puts.lock().unwrap(), expected_puts, "{case}");
        assert_eq!(
            manager.lock_vm(&vm_id).await.unwrap().status(),
            VmStatus::Shutdown,
            "{case}"
        );
    }
}

/// Of concurrent adds of one VM id (creates, an incoming migration, a
/// restore), one goes ahead and the others are refused before they make
/// anything. The id is free again once that add fails, or is cancelled as
/// when its request is dropped, and a create of it then adds the VM.
#[tokio::test]
async fn a_vm_id_is_added_once_at_a_time() {
    let directory = TempDir::new().unwrap();
    // Its VMM, /bin/true, exits without serving the API socket: an add waits
    // for the socket, then fails.
    let manager = test_manager(&directory);
    let vm_id = Uuid::new_v4().to_string();
    let config = ProtoVmConfig {
        vm_id: vm_id.clone(),
        ..Default::default()
    };

    let (created, created_again, migrated_in, restored) = tokio::join!(
        manager.create_vm(config.clone()),
        manager.create_vm(config.clone()),
        manager.receive_migration(&vm_id, config.clone(), 0),
        manager.restore_vm(&vm_id, "file:///no-snapshot"),
    );
    let results = [
        created.map(drop),
        created_again.map(drop),
        migrated_in.map(drop),
        restored,
    ];
    let refused = results
        .iter()
        .filter(|result| matches!(result, Err(VmManagerError::VmAlreadyExists(_))))
        .count();
    assert_eq!(refused, results.len() - 1, "{results:?}");

    // Not refused, so still waiting for its VMM when it is cancelled.
    assert!(
        tokio::time::timeout(
            Duration::from_millis(100),
            manager.create_vm(config.clone())
        )
        .await
        .is_err(),
        "a create was refused after the add of its id failed"
    );

    let log = manager.log_path(&vm_id);
    std::fs::remove_file(&log).unwrap();
    let socket = manager.socket_path(&vm_id);
    let (created, ()) = tokio::join!(manager.create_vm(config), async {
        // The create opens its VMM's log before spawning it.
        while !log.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        serve_fake_cloud_hypervisor(
            tokio::net::UnixListener::bind(&socket).unwrap(),
            |_, _, _| String::new(),
        );
    });
    created.expect("a create of a VM whose VMM serves its API failed");
    let listed: Vec<String> = manager
        .list_vms()
        .await
        .into_iter()
        .map(|vm| vm.config.unwrap().vm_id)
        .collect();
    assert_eq!(listed, [vm_id]);
}

/// `send_migration` returns once Cloud Hypervisor reports how the migration
/// ended, not when `vm.send-migration` returns, which is as soon as it starts.
#[tokio::test]
async fn send_migration_waits_for_the_migration_to_end() {
    fn event(source: &str, event: &str) -> String {
        let event = serde_json::json!({
            "timestamp": {"secs": 0, "nanos": 0},
            "source": source,
            "event": event,
            "properties": null,
        });
        format!("{}\n\n", serde_json::to_string_pretty(&event).unwrap())
    }

    struct Case {
        name: &'static str,
        /// Events the VMM reported before.
        earlier_events: &'static [&'static str],
        sent_events: &'static [&'static str],
        vmm_exits: bool,
        expected: Result<(), &'static str>,
    }
    let cases = [
        Case {
            name: "finishes, after an earlier attempt failed",
            earlier_events: &["migration-starting", "migration-failed"],
            sent_events: &[
                "migration-starting",
                "migration-memory-iteration",
                "migration-finished",
            ],
            vmm_exits: true,
            expected: Ok(()),
        },
        Case {
            name: "fails",
            earlier_events: &[],
            sent_events: &["migration-starting", "migration-failed"],
            vmm_exits: false,
            expected: Err("Cloud Hypervisor reported migration-failed"),
        },
        Case {
            name: "VMM exits without an outcome",
            earlier_events: &[],
            sent_events: &["migration-starting"],
            vmm_exits: true,
            expected: Err("Cloud Hypervisor exited before the migration ended"),
        },
    ];
    for Case {
        name: case,
        earlier_events,
        sent_events,
        vmm_exits,
        expected,
    } in cases
    {
        let directory = TempDir::new().unwrap();
        let manager = test_manager(&directory);
        let vm_id = Uuid::new_v4().to_string();
        let socket = manager.socket_path(&vm_id);
        let events_path = manager.events_path(&vm_id);
        let mut events = event("vmm", "starting");
        for name in earlier_events {
            events.push_str(&event("vm", name));
        }
        std::fs::write(&events_path, events).unwrap();

        let sent = Arc::new(tokio::sync::Notify::new());
        let notify_sent = sent.clone();
        let sent_events: String = sent_events.iter().map(|name| event("vm", name)).collect();
        let server = serve_fake_cloud_hypervisor(
            tokio::net::UnixListener::bind(&socket).unwrap(),
            move |method, endpoint, _| match (method, endpoint) {
                ("GET", "vmm.ping") => {
                    r#"{"build_version":"v55.0","version":"v55.0","pid":1,"features":[]}"#
                        .to_string()
                }
                ("PUT", "vm.send-migration") => {
                    let mut events = std::fs::OpenOptions::new()
                        .append(true)
                        .open(&events_path)
                        .unwrap();
                    std::io::Write::write_all(&mut events, sent_events.as_bytes()).unwrap();
                    notify_sent.notify_one();
                    String::new()
                }
                _ => panic!("unexpected request: {method} {endpoint}"),
            },
        );
        add_running_vm(&manager, &vm_id).await;

        let request = ProtoSendMigrationRequest {
            vm_id: vm_id.clone(),
            destination_url: "tcp:destination:49152".to_string(),
            ..Default::default()
        };
        let (result, ()) = tokio::join!(manager.send_migration(&request), async {
            sent.notified().await;
            if vmm_exits {
                server.abort();
            }
        });

        match expected {
            Ok(()) => {
                result.unwrap_or_else(|e| panic!("{case}: {e}"));
                assert_eq!(
                    manager.lock_vm(&vm_id).await.unwrap().status(),
                    VmStatus::Shutdown,
                    "{case}"
                );
            }
            Err(message) => {
                let error = result.expect_err(case).to_string();
                assert!(error.contains(message), "{case}: {error}");
                assert_eq!(
                    manager.lock_vm(&vm_id).await.unwrap().status(),
                    VmStatus::Running,
                    "{case}"
                );
            }
        }
    }
}

/// A VMM slow to answer a ping while it migrates its VM out is still up, and
/// so is the migration: `send_migration` goes on waiting for its outcome
/// rather than taking the VMM to have exited.
#[tokio::test]
async fn send_migration_waits_for_a_vmm_slow_to_answer() {
    let directory = TempDir::new().unwrap();
    let manager = test_manager(&directory);
    let vm_id = Uuid::new_v4().to_string();
    let events_path = manager.events_path(&vm_id);
    std::fs::write(&events_path, "").unwrap();

    let (pinged, mut pings) = tokio::sync::mpsc::unbounded_channel();
    serve_fake_cloud_hypervisor(
        tokio::net::UnixListener::bind(manager.socket_path(&vm_id)).unwrap(),
        move |method, endpoint, _| match (method, endpoint) {
            ("PUT", "vm.send-migration") => Some(String::new()),
            ("GET", "vmm.ping") => {
                pinged.send(()).unwrap();
                None
            }
            _ => panic!("unexpected request: {method} {endpoint}"),
        },
    );
    add_running_vm(&manager, &vm_id).await;

    // Finished once the first ping has gone unanswered and the second is
    // asked, after send_migration has seen no outcome yet.
    tokio::spawn(async move {
        for _ in 0..2 {
            pings.recv().await.unwrap();
        }
        let finished = serde_json::json!({"source": "vm", "event": "migration-starting"})
            .to_string()
            + &serde_json::json!({"source": "vm", "event": "migration-finished"}).to_string();
        std::fs::write(&events_path, finished).unwrap();
    });
    let request = ProtoSendMigrationRequest {
        vm_id: vm_id.clone(),
        destination_url: "tcp:destination:49152".to_string(),
        ..Default::default()
    };
    tokio::time::timeout(
        PAST_VMM_ANSWER_TIMEOUT + VMM_ANSWER_TIMEOUT,
        manager.send_migration(&request),
    )
    .await
    .expect("send_migration went on waiting after the migration finished")
    .expect("send_migration took a VMM slow to answer for one that had exited");
}

/// The migration's settings and this node's TLS certificates reach Cloud
/// Hypervisor's `vm.send-migration`.
#[tokio::test]
async fn send_migration_passes_tls_and_settings_to_cloud_hypervisor() {
    let directory = TempDir::new().unwrap();
    let tls_dir = directory.path().join("migration-tls");
    std::fs::create_dir(&tls_dir).unwrap();
    for file in [
        "ca-cert.pem",
        "server-cert.pem",
        "server-key.pem",
        "client-cert.pem",
        "client-key.pem",
    ] {
        std::fs::write(tls_dir.join(file), "").unwrap();
    }
    let manager = VmManager::with_storage(
        directory.path(),
        "/bin/true",
        StorageBackendRegistry::new(),
        None,
        Duration::from_secs(1),
        Some(MigrationTlsDir::new(tls_dir.clone()).unwrap()),
    );
    let vm_id = Uuid::new_v4().to_string();
    let socket = manager.socket_path(&vm_id);
    let events_path = manager.events_path(&vm_id);
    std::fs::write(&events_path, "").unwrap();

    let sent = Arc::new(std::sync::Mutex::new(None));
    let sent_body = sent.clone();
    serve_fake_cloud_hypervisor(
        tokio::net::UnixListener::bind(&socket).unwrap(),
        move |method, endpoint, body| match (method, endpoint) {
            ("GET", "vmm.ping") => {
                r#"{"build_version":"v55.0","version":"v55.0","pid":1,"features":[]}"#.to_string()
            }
            ("PUT", "vm.send-migration") => {
                *sent_body.lock().unwrap() = Some(body.to_string());
                let finished = serde_json::json!({"source": "vm", "event": "migration-starting"})
                    .to_string()
                    + &serde_json::json!({"source": "vm", "event": "migration-finished"})
                        .to_string();
                std::fs::write(&events_path, finished).unwrap();
                String::new()
            }
            _ => panic!("unexpected request: {method} {endpoint}"),
        },
    );
    add_running_vm(&manager, &vm_id).await;

    manager
        .send_migration(&ProtoSendMigrationRequest {
            vm_id: vm_id.clone(),
            destination_url: "tcp:destination:49152".to_string(),
            max_downtime_ms: Some(500),
            timeout_secs: Some(120),
            on_timeout: ProtoMigrationTimeoutAction::Finish as i32,
            connections: Some(4),
            memory_mode: ProtoMigrationMemoryMode::Postcopy as i32,
        })
        .await
        .unwrap();

    let body: serde_json::Value =
        serde_json::from_str(sent.lock().unwrap().as_deref().unwrap()).unwrap();
    assert_eq!(
        body,
        serde_json::json!({
            "destination_url": "tcp:destination:49152",
            "tls_dir": tls_dir.display().to_string(),
            "downtime_ms": 500,
            "timeout_s": 120,
            "timeout_strategy": "Ignore",
            "connections": 4,
            "memory_mode": "Postcopy",
        })
    );
}

/// A disk's recorded format decides how Cloud Hypervisor opens it, whatever
/// its first bytes say.
#[test]
fn disk_image_type_comes_from_the_recorded_format() {
    let directory = TempDir::new().unwrap();
    // A raw disk whose guest wrote the qcow2 magic to its first sector.
    let image = directory.path().join("disk.img");
    std::fs::write(&image, b"QFI\xfb\0\0\0\x03").unwrap();

    for (format, expected) in [
        (ProtoImageFormat::Raw, ImageType::Raw),
        (ProtoImageFormat::Qcow2, ImageType::Qcow2),
    ] {
        let disk = ProtoDiskConfig {
            id: "disk0".to_string(),
            path: Some(image.display().to_string()),
            image_format: format as i32,
            ..Default::default()
        };
        assert_eq!(
            VmManager::proto_disk_to_sdk(&disk).unwrap().image_type,
            Some(expected),
            "{format:?}"
        );
    }
}

/// Removing a device returns once Cloud Hypervisor has let go of it, which
/// is when the guest ejects it, not when `vm.remove-device` answers: until
/// then the device's id can't be reused.
#[tokio::test]
async fn remove_disk_device_waits_for_the_guest_to_eject_it() {
    let directory = TempDir::new().unwrap();
    let manager = test_manager(&directory);
    let vm_id = Uuid::new_v4().to_string();
    let socket = manager.socket_path(&vm_id);

    // vm.info polls until the guest "ejects" the disk.
    let polls_left = Arc::new(std::sync::atomic::AtomicI32::new(-1));
    let served = polls_left.clone();
    serve_fake_cloud_hypervisor(
        tokio::net::UnixListener::bind(&socket).unwrap(),
        move |method, endpoint, _| match (method, endpoint) {
            ("PUT", "vm.remove-device") => {
                served.store(3, std::sync::atomic::Ordering::SeqCst);
                String::new()
            }
            ("GET", "vm.info") => {
                let mut info = serde_json::to_value(models::VmInfo::new(
                    VmConfig::default(),
                    models::VmState::Running,
                    0,
                ))
                .unwrap();
                if served.fetch_sub(1, std::sync::atomic::Ordering::SeqCst) != 0 {
                    info["device_tree"] = serde_json::json!({"disk0": {"id": "disk0"}});
                }
                info.to_string()
            }
            _ => panic!("unexpected request: {method} {endpoint}"),
        },
    );
    add_running_vm(&manager, &vm_id).await;

    manager.remove_disk_device(&vm_id, "disk0").await.unwrap();
    assert!(
        polls_left.load(std::sync::atomic::Ordering::SeqCst) < 0,
        "returned while the device was still there"
    );
}

#[test]
fn vfio_device_iommu_is_sent_as_iommu_type() {
    for (iommu, expected) in [
        (Some(true), Some("Virtio")),
        (Some(false), Some("Off")),
        (None, None),
    ] {
        let device = ProtoVfioDeviceConfig {
            id: "gpu0".into(),
            path: "/sys/bus/pci/devices/0000:01:00.0".into(),
            iommu,
            ..Default::default()
        };
        let json =
            serde_json::to_value(VmManager::proto_vfio_device_to_sdk(&device).unwrap()).unwrap();
        assert_eq!(
            json.get("iommu").and_then(|v| v.as_str()),
            expected,
            "{iommu:?}"
        );
        assert_eq!(json["path"], "/sys/bus/pci/devices/0000:01:00.0");
    }
}

#[test]
fn pci_segment_must_fit_in_i16() {
    assert_eq!(VmManager::pci_segment_to_sdk(None).unwrap(), None);
    assert_eq!(VmManager::pci_segment_to_sdk(Some(1)).unwrap(), Some(1));

    let disk = ProtoDiskConfig {
        id: "disk0".into(),
        pci_segment: Some(i32::from(i16::MAX) + 1),
        ..Default::default()
    };
    assert_matches!(
        VmManager::proto_disk_to_sdk(&disk),
        Err(VmManagerError::InvalidConfig(_))
    );
}

#[test]
fn num_queues_must_fit_in_u16() {
    assert_eq!(VmManager::num_queues_to_sdk(Some(4)).unwrap(), Some(4));

    let net = ProtoNetConfig {
        id: "net0".into(),
        num_queues: Some(i32::from(u16::MAX) + 1),
        ..Default::default()
    };
    assert_matches!(
        VmManager::proto_net_to_sdk(&net),
        Err(VmManagerError::InvalidConfig(_))
    );
}

/// Cloud Hypervisor takes a topology only with all four counts.
#[test]
fn cpu_topology_needs_every_count() {
    let topology = ProtoCpuTopology {
        threads_per_core: Some(2),
        cores_per_die: Some(2),
        dies_per_package: Some(1),
        packages: Some(1),
    };
    let cpus = ProtoCpusConfig {
        boot_vcpus: 4,
        max_vcpus: 4,
        topology: Some(topology),
        ..Default::default()
    };
    assert_eq!(
        *VmManager::proto_cpus_to_sdk(&cpus)
            .unwrap()
            .topology
            .unwrap(),
        models::CpuTopology::new(2, 2, 1, 1)
    );

    let partial = ProtoCpusConfig {
        topology: Some(ProtoCpuTopology {
            packages: None,
            ..topology
        }),
        ..cpus
    };
    assert_matches!(
        VmManager::proto_cpus_to_sdk(&partial),
        Err(VmManagerError::InvalidConfig(_))
    );
}

#[test]
fn serial_port_config_keeps_mode_and_target() {
    let serial = ProtoConsoleConfig {
        mode: ProtoConsoleMode::File as i32,
        file: Some("/var/log/vm-serial.log".into()),
        ..Default::default()
    };
    let json = serde_json::to_value(VmManager::proto_serial_to_sdk(&serial)).unwrap();
    assert_eq!(json["mode"], "File");
    assert_eq!(json["file"], "/var/log/vm-serial.log");
}

/// Serve `vm_id`'s API socket as a Cloud Hypervisor that pauses and resumes
/// its VM when asked.
fn serve_pausable_cloud_hypervisor(manager: &VmManager, vm_id: &str) -> Arc<PausableVm> {
    let vm = Arc::new(PausableVm::default());
    serve_pausable_vmm(
        tokio::net::UnixListener::bind(manager.socket_path(vm_id)).unwrap(),
        vm.clone(),
        |method, path, _| match (method, path.rsplit('/').next().unwrap()) {
            ("PUT", "vm.pause") => Asked::Pause,
            ("PUT", "vm.resume") => Asked::Resume,
            ("PUT", "vm.snapshot") => Asked::Snapshot,
            ("PUT", "vm.shutdown") => Asked::Shutdown,
            ("GET", "vm.info") => Asked::Status,
            _ => panic!("unexpected request: {method} {path}"),
        },
        |paused| {
            vm_info(if paused {
                models::VmState::Paused
            } else {
                models::VmState::Running
            })
        },
    );
    vm
}

/// A snapshot pauses a running VM for as long as it takes. A status query
/// made meanwhile doesn't report that pause, which the VM monitor would
/// record as the VM's status, and doesn't wait for a long snapshot either: it
/// reports the VM as it last was, running.
#[tokio::test]
async fn a_status_query_during_a_snapshot_finds_the_vm_running() {
    let directory = TempDir::new().unwrap();
    let manager = Arc::new(test_manager(&directory));
    let vm_id = Uuid::new_v4().to_string();
    let vmm = serve_pausable_cloud_hypervisor(&manager, &vm_id);
    add_running_vm(&manager, &vm_id).await;
    let snapshot_url = format!("file://{}", directory.path().join("snapshot").display());

    let snapshot = tokio::spawn({
        let (manager, vm_id) = (manager.clone(), vm_id.clone());
        async move { manager.snapshot_vm(&vm_id, &snapshot_url).await }
    });
    vmm.snapshot_asked.notified().await;
    assert!(vmm.paused.load(Ordering::SeqCst));

    let info = tokio::time::timeout(PAST_VMM_ANSWER_TIMEOUT, manager.get_vm_info(&vm_id))
        .await
        .expect("asking for the VM's status waited for its snapshot")
        .unwrap();
    assert_eq!(info.status(), VmStatus::Running);

    vmm.finish_snapshot.notify_one();
    snapshot.await.unwrap().unwrap();
    assert!(!vmm.paused.load(Ordering::SeqCst));
    let info = manager.get_vm_info(&vm_id).await.unwrap();
    assert_eq!(info.status(), VmStatus::Running);
}

/// A snapshot leaves a paused VM paused: it doesn't pause it again, which
/// Cloud Hypervisor refuses, and doesn't resume it.
#[tokio::test]
async fn a_snapshot_leaves_a_paused_vm_paused() {
    let directory = TempDir::new().unwrap();
    let manager = test_manager(&directory);
    let vm_id = Uuid::new_v4().to_string();
    let vmm = serve_pausable_cloud_hypervisor(&manager, &vm_id);
    add_running_vm(&manager, &vm_id).await;
    manager.pause_vm(&vm_id).await.unwrap();
    let snapshot_url = format!("file://{}", directory.path().join("snapshot").display());

    vmm.finish_snapshot.notify_one();
    manager.snapshot_vm(&vm_id, &snapshot_url).await.unwrap();

    let info = manager.get_vm_info(&vm_id).await.unwrap();
    assert_eq!(info.status(), VmStatus::Paused);
}

/// Make `vm_id` one of `manager`'s VMs, running, with the guest agent and
/// `disk`, a writable disk, on a Cloud Hypervisor that pauses it when asked.
async fn add_vm_with_disk(manager: &VmManager, vm_id: &str, disk: &Path) -> Arc<PausableVm> {
    let vmm = serve_pausable_cloud_hypervisor(manager, vm_id);
    add_running_vm(manager, vm_id).await;
    let mut vm = manager.lock_vm(vm_id).await.unwrap();
    vm.summary.send_modify(|summary| {
        summary.config.vsock = Some(ProtoVsockConfig::default());
        summary.config.disks = vec![crate::rpc::node::DiskConfig {
            id: "data".into(),
            path: Some(disk.display().to_string()),
            ..Default::default()
        }];
    });
    // The process that is stopped with the VM: the test serves its socket.
    vm.vmm = Vmm::Started(
        tokio::process::Command::new("sleep")
            .arg("60")
            .kill_on_drop(true)
            .spawn()
            .unwrap(),
    );
    vmm
}

/// The names of the snapshots of `vm_id` suspended, or being taken for it.
fn suspended_snapshots(manager: &VmManager, vm_id: &str) -> Vec<PathBuf> {
    std::fs::read_dir(&manager.runtime_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_string_lossy();
            name.starts_with(&format!("{vm_id}.suspended"))
        })
        .collect()
}

/// A checkpoint is the snapshot its VM is suspended with, to wake from: the
/// same memory file, not a copy, which outlives the checkpoint. It has the
/// VM's disk as it was in the pause.
#[tokio::test]
async fn a_vm_wakes_from_the_files_of_its_checkpoint() {
    use std::os::unix::fs::MetadataExt;

    let directory = TempDir::new().unwrap();
    let manager = Arc::new(test_manager(&directory));
    let vm_id = Uuid::new_v4().to_string();
    let disk = directory.path().join("disk.raw");
    std::fs::write(&disk, b"before").unwrap();
    let vmm = add_vm_with_disk(&manager, &vm_id, &disk).await;
    let checkpoint = directory.path().join("pool").join("checkpoint");

    let taken = tokio::spawn({
        let (manager, vm_id, dir) = (manager.clone(), vm_id.clone(), checkpoint.clone());
        async move { manager.checkpoint(&vm_id, &dir).await }
    });
    vmm.snapshot_asked.notified().await;
    std::fs::write(&disk, b"in the pause").unwrap();
    let [taking] = &suspended_snapshots(&manager, &vm_id)[..] else {
        panic!("one snapshot being taken");
    };
    for name in ["config.json", "state.json", "memory-ranges"] {
        std::fs::write(taking.join(name), name).unwrap();
    }
    vmm.finish_snapshot.notify_one();
    taken.await.unwrap().unwrap();

    let suspended = manager.suspended_dir(&vm_id);
    assert_eq!(
        suspended_snapshots(&manager, &vm_id),
        std::slice::from_ref(&suspended)
    );
    assert!(manager.list_vms().await.is_empty());
    let inode = |dir: &Path| std::fs::metadata(dir.join("memory-ranges")).unwrap().ino();
    assert_eq!(inode(&checkpoint), inode(&suspended));
    let (config, disks) = crate::snapshot::captured(&checkpoint).unwrap();
    assert_eq!(config.vm_id, vm_id);
    assert_eq!(std::fs::read(&disks[0].copy).unwrap(), b"in the pause");

    let url = checkpoint.display().to_string();
    assert!(crate::snapshot::delete_snapshot_dir(&url).await.unwrap());
    assert_eq!(
        std::fs::read(suspended.join("memory-ranges")).unwrap(),
        b"memory-ranges"
    );
}

/// A VM whose checkpoint fails once it is paused runs on, and nothing of the
/// checkpoint is left.
#[tokio::test]
async fn a_vm_that_fails_to_checkpoint_runs_on() {
    let directory = TempDir::new().unwrap();
    let manager = Arc::new(test_manager(&directory));
    let vm_id = Uuid::new_v4().to_string();
    let disk = directory.path().join("disk.raw");
    std::fs::write(&disk, b"data").unwrap();
    let vmm = add_vm_with_disk(&manager, &vm_id, &disk).await;
    let checkpoint = directory.path().join("checkpoint");

    let taken = tokio::spawn({
        let (manager, vm_id, dir) = (manager.clone(), vm_id.clone(), checkpoint.clone());
        async move { manager.checkpoint(&vm_id, &dir).await }
    });
    vmm.snapshot_asked.notified().await;
    assert!(vmm.paused.load(Ordering::SeqCst));
    // So that copying it fails.
    std::fs::remove_file(&disk).unwrap();
    vmm.finish_snapshot.notify_one();
    assert_matches!(
        taken.await.unwrap(),
        Err(crate::vmm::VmmError::StorageError(_))
    );

    assert!(!vmm.paused.load(Ordering::SeqCst));
    let info = manager.get_vm_info(&vm_id).await.unwrap();
    assert_eq!(info.status(), VmStatus::Running);
    assert!(!checkpoint.exists());
    assert!(suspended_snapshots(&manager, &vm_id).is_empty());
}

/// Cloud Hypervisor gives up a pause that a booting guest's vCPU can't follow
/// in time, and a second one completes.
#[tokio::test]
async fn a_pause_that_cloud_hypervisor_gives_up_is_asked_for_again() {
    let directory = TempDir::new().unwrap();
    let manager = test_manager(&directory);
    let vm_id = Uuid::new_v4().to_string();
    let vmm = serve_pausable_cloud_hypervisor(&manager, &vm_id);
    add_running_vm(&manager, &vm_id).await;
    vmm.refuse_next_pause.store(true, Ordering::SeqCst);

    manager.pause_vm(&vm_id).await.unwrap();

    assert!(vmm.paused.load(Ordering::SeqCst));
    let info = manager.get_vm_info(&vm_id).await.unwrap();
    assert_eq!(info.status(), VmStatus::Paused);
}

/// A TCP socket is found by its port while it listens, and not after.
#[tokio::test]
async fn a_listening_socket_is_found_by_its_port() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    assert!(helpers::listening_on(port).await);
    drop(listener);
    assert!(!helpers::listening_on(port).await);
}
