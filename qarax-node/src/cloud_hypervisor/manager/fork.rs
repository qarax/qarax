//! Forking a Cloud Hypervisor VM ([`crate::vmm::fork`] has what doesn't
//! depend on the hypervisor).
//!
//! The source is paused, snapshotted and resumed. Each fork is a new Cloud
//! Hypervisor process that restores the snapshot copy-on-write
//! (`memory_restore_mode=copyonwrite`): its memory maps the snapshot's memory
//! file privately, so the forks share the source's pages until they write
//! them, and the file has to stay as it is for as long as the fork runs. Each
//! fork restores from a directory of its own, `<fork>.fork`, which holds hard
//! links to the snapshot's memory and device state, and the snapshot's config
//! rewritten for the fork: its own vsock socket, TAPs and disk files. The
//! directory goes with the fork.
//!
//! A seed (see [`crate::vmm::seed`]) keeps the snapshot its first fork as a
//! seed takes, and its forks from then on restore that one: their directories
//! link its memory file, which they all map. The forks of a snapshot taken
//! through the API restore that one the same way.
//!
//! Cloud Hypervisor restores a VM paused: the forks are resumed in a second
//! step, so that their firewall is in place before they run.

use futures::future::join_all;

use super::*;
use crate::rpc::node::Fork;
use crate::vmm::VmmError;
use crate::vmm::fork::{
    ForkDisks, check_fork_disks, check_forkable, data_disks, fork_config, give_fork_its_initramfs,
    give_fork_its_seed, identity_request, readdress_request, tell_fork,
    with_ephemeral_upper_copies,
};
use crate::vmm::seed::{KeptDir, KeptSnapshot};
use crate::vmm::vms::Adding;

/// The snapshot config a fork restores from: its source's, `snapshot`, on the
/// fork's own vsock socket, TAPs (with their host-side addresses) and disk
/// files, from `fork`, its config. Its NICs' MACs, kernel command line and
/// initramfs are the fork's too, for when its guest boots again; until then the restored
/// devices keep what the guest had. A serial port or console on a PTY gets a
/// PTY of its own, and one on a file or socket the fork's, the source's ID in
/// its name replaced by the fork's.
fn fork_snapshot_config(
    mut snapshot: serde_json::Value,
    source_id: &str,
    fork: &ProtoVmConfig,
    vsock_socket: &Path,
) -> Result<serde_json::Value, VmmError> {
    let invalid = |what: String| VmmError::InvalidConfig(format!("fork {}: {what}", fork.vm_id));
    // `get_mut`, not `[]`, which would add a missing list as null: Cloud
    // Hypervisor after v55 leaves an empty list out of a snapshot, and rejects
    // a null one.
    for disk in snapshot
        .get_mut("disks")
        .and_then(serde_json::Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        let id = disk["id"].as_str().unwrap_or_default().to_string();
        let path = fork
            .disks
            .iter()
            .find(|drive| drive.id == id)
            .and_then(|drive| drive.path.clone())
            .ok_or_else(|| invalid(format!("no file for disk {id:?}")))?;
        disk["path"] = path.into();
    }
    for net in snapshot
        .get_mut("net")
        .and_then(serde_json::Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        let id = net["id"].as_str().unwrap_or_default().to_string();
        let nic = fork
            .networks
            .iter()
            .find(|nic| nic.id == id)
            .ok_or_else(|| invalid(format!("no NIC {id:?}")))?;
        let entry = net
            .as_object_mut()
            .ok_or_else(|| invalid(format!("NIC {id:?}")))?;
        for (key, value) in [
            ("tap", &nic.tap),
            ("mac", &nic.mac),
            ("ip", &nic.ip),
            ("mask", &nic.mask),
            ("host_mac", &nic.host_mac),
        ] {
            match value {
                Some(value) => entry.insert(key.into(), value.clone().into()),
                None => entry.remove(key),
            };
        }
    }
    if let Some(payload) = fork.payload.as_ref()
        && snapshot["payload"].is_object()
    {
        for (key, value) in [
            ("cmdline", &payload.cmdline),
            ("initramfs", &payload.initramfs),
        ] {
            if let Some(value) = value {
                snapshot["payload"][key] = value.clone().into();
            }
        }
    }
    if let Some(vsock) = snapshot.get_mut("vsock").filter(|vsock| !vsock.is_null()) {
        vsock["socket"] = vsock_socket.display().to_string().into();
    }
    for device in ["serial", "console"] {
        let entry = &mut snapshot[device];
        match entry["mode"].as_str() {
            // A PTY of its own: Cloud Hypervisor records the one it opened.
            Some("Pty") => {
                if let Some(entry) = entry.as_object_mut() {
                    entry.remove("file");
                }
            }
            Some("File" | "Socket") => {
                for key in ["file", "socket"] {
                    if let Some(path) = entry[key].as_str() {
                        if !path.contains(source_id) {
                            return Err(invalid(format!(
                                "its {device} writes to {path}, which isn't named for its source"
                            )));
                        }
                        entry[key] = path.replace(source_id, &fork.vm_id).into();
                    }
                }
            }
            _ => {}
        }
    }
    Ok(snapshot)
}

impl VmManager {
    /// The directory a fork restored from, which it needs for as long as it
    /// runs: its memory maps the snapshot's memory file there.
    pub(super) fn fork_dir(&self, vm_id: &str) -> PathBuf {
        self.runtime_dir.join(format!("{vm_id}.fork"))
    }

    pub(super) async fn fork(
        &self,
        source_id: &str,
        forks: &[Fork],
    ) -> Result<ProtoVmConfig, VmmError> {
        let adding = self.begin_fork(source_id, forks)?;
        let source_config = self.lock_vm(source_id).await?.config();
        check_forkable(&source_config)?;
        let forks =
            with_ephemeral_upper_copies(&source_config, forks, |id| self.ephemeral_upper_path(id));
        let configs = forks
            .iter()
            .map(|fork| fork_config(&source_config, fork))
            .collect::<Result<Vec<_>, _>>()?;
        let data = data_disks(&source_config, &forks)?;
        check_fork_disks(&source_config, &data)?;
        let disks = ForkDisks::new(&data, &configs);

        let snapshot_dir = self
            .runtime_dir
            .join(format!("{source_id}.fork-{}", Uuid::new_v4()));
        let forked = async {
            disks.write_back().await?;
            self.snapshot_for_fork(source_id, &disks, &snapshot_dir)
                .await?;
            disks.finish().await?;
            self.restore_forks(source_id, configs, &snapshot_dir).await
        }
        .await;
        // Each fork has links to the snapshot's files in a directory of its own.
        if let Err(e) = tokio::fs::remove_dir_all(&snapshot_dir).await
            && e.kind() != std::io::ErrorKind::NotFound
        {
            warn!(
                "Failed to remove fork snapshot {}: {}",
                snapshot_dir.display(),
                e
            );
        }
        self.add_forks(source_id, adding, forked?).await;
        Ok(source_config)
    }

    /// Fork `seed_id`, a seed, into `forks`, paused: from the snapshot of it
    /// the node keeps, which its first fork as a seed takes.
    pub(super) async fn fork_seed(
        &self,
        seed_id: &str,
        forks: &[Fork],
    ) -> Result<ProtoVmConfig, VmmError> {
        let adding = self.begin_fork(seed_id, forks)?;
        let seed = self.seed_snapshot(seed_id, forks).await?;
        self.fork_kept(seed_id, adding, &seed, forks).await
    }

    /// Fork `source_id` into `forks`, paused, from `snapshot`, the directory
    /// of a snapshot of it.
    pub(super) async fn fork_snapshot(
        &self,
        source_id: &str,
        snapshot: &Path,
        forks: &[Fork],
    ) -> Result<ProtoVmConfig, VmmError> {
        let adding = self.begin_fork(source_id, forks)?;
        let kept = KeptSnapshot::from_snapshot(&self.runtime_dir, source_id, snapshot).await?;
        self.fork_kept(source_id, adding, &kept, forks).await
    }

    /// Restore `forks` of `source_id`, paused, from `kept`.
    async fn fork_kept(
        &self,
        source_id: &str,
        adding: Adding<'_, ManagedVm>,
        kept: &KeptSnapshot,
        forks: &[Fork],
    ) -> Result<ProtoVmConfig, VmmError> {
        let source = &kept.config;
        check_forkable(source)?;
        let forks = with_ephemeral_upper_copies(source, forks, |id| self.ephemeral_upper_path(id));
        check_fork_disks(source, &data_disks(source, &forks)?)?;
        let configs = forks
            .iter()
            .map(|fork| fork_config(source, fork))
            .collect::<Result<Vec<_>, _>>()?;
        kept.give_disks(&forks, &configs).await?;
        let forked = self.restore_forks(source_id, configs, &kept.vm()).await?;
        self.add_forks(source_id, adding, forked).await;
        Ok(source.clone())
    }

    /// `seed_id`'s snapshot as a seed: the one it has, or a new one, taken
    /// with the seed's lock held so that its forks as a seed take one at a
    /// time.
    async fn seed_snapshot(
        &self,
        seed_id: &str,
        forks: &[Fork],
    ) -> Result<Arc<KeptSnapshot>, VmmError> {
        let mut seed = self.lock_vm(seed_id).await?;
        let config = seed.config();
        // A seed resized, or with a device added or removed, since its
        // snapshot gets a new one: its forks have its config as it is.
        if let Some(snapshot) = seed
            .seed_snapshot
            .as_ref()
            .filter(|snapshot| snapshot.config == config)
        {
            return Ok(snapshot.clone());
        }
        check_forkable(&config)?;
        let forks = with_ephemeral_upper_copies(&config, forks, |id| self.ephemeral_upper_path(id));
        let data = data_disks(&config, &forks)?;
        check_fork_disks(&config, &data)?;
        let dir = KeptDir::new(&self.runtime_dir, seed_id).await?;
        let (disks, kept) = dir.disks(&data);
        disks.write_back().await?;
        Self::pause_for_snapshot(&seed, &disks, &dir.vm()).await?;
        let snapshot = Arc::new(dir.keep(config, kept));
        info!("Took the snapshot of VM {seed_id} its forks as a seed restore");
        seed.seed_snapshot = Some(snapshot.clone());
        Ok(snapshot)
    }

    /// Start a fork round of `source_id` into `forks`: reserve their IDs.
    fn begin_fork(
        &self,
        source_id: &str,
        forks: &[Fork],
    ) -> Result<Adding<'_, ManagedVm>, VmmError> {
        let fork_ids: Vec<String> = forks.iter().map(|fork| fork.vm_id.clone()).collect();
        info!("Forking VM {} into {:?}", source_id, fork_ids);
        if fork_ids.is_empty() {
            return Err(VmmError::InvalidConfig("no VMs to fork into".into()));
        }
        self.vms
            .reserve(fork_ids)
            .map_err(VmmError::VmAlreadyExists)
    }

    /// Make `forks`, restored from `source_id`, the manager's VMs.
    async fn add_forks(
        &self,
        source_id: &str,
        adding: Adding<'_, ManagedVm>,
        forks: Vec<(String, VmInstance)>,
    ) {
        for (fork_id, instance) in &forks {
            self.persist_config(fork_id, &instance.config()).await;
        }
        let count = forks.len();
        adding.finish(
            forks
                .into_iter()
                .map(|(fork_id, instance)| (fork_id, ManagedVm::new(instance))),
        );
        info!("VM {} forked into {} VMs, paused", source_id, count);
    }

    /// Resume `forks`, which [`Self::fork`] restored, and tell each one's
    /// guest that it is a fork, its NICs' addresses if it has NICs, and its
    /// identity.
    pub(super) async fn resume_forks(
        &self,
        source: &ProtoVmConfig,
        forks: &[Fork],
    ) -> Result<(), VmmError> {
        let config = |vm_id: &str| {
            self.vms
                .get(vm_id, |vm| vm.summary.borrow().config.clone())
                .ok_or_else(|| VmmError::VmNotFound(vm_id.to_string()))
        };
        let guests = forks
            .iter()
            .enumerate()
            .map(|(index, fork)| {
                Ok((
                    fork.vm_id.as_str(),
                    self.vsock_socket_path(&fork.vm_id),
                    readdress_request(source, &config(&fork.vm_id)?)?,
                    identity_request(fork, index, forks.len())?,
                ))
            })
            .collect::<Result<Vec<_>, VmmError>>()?;
        join_all(
            guests
                .into_iter()
                .map(|(fork_id, vsock_path, readdress, identity)| async move {
                    VmManager::resume_vm(self, fork_id).await?;
                    tell_fork(&vsock_path, readdress.as_deref(), &identity).await
                }),
        )
        .await
        .into_iter()
        .collect()
    }

    /// Pause `source_id` if it runs, snapshot it into `dir`, freeze its
    /// `disks`, and resume it.
    async fn snapshot_for_fork(
        &self,
        source_id: &str,
        disks: &ForkDisks,
        dir: &Path,
    ) -> Result<(), VmmError> {
        tokio::fs::create_dir_all(dir).await.map_err(|e| {
            VmmError::ProcessError(format!(
                "Failed to create snapshot directory {}: {}",
                dir.display(),
                e
            ))
        })?;

        let source = self.lock_vm(source_id).await?;
        Self::pause_for_snapshot(&source, disks, dir).await
    }

    /// Pause `source`, a VM with its lock held, if it runs, snapshot it into
    /// `dir`, freeze its `disks`, and resume it.
    async fn pause_for_snapshot(
        source: &VmInstance,
        disks: &ForkDisks,
        dir: &Path,
    ) -> Result<(), VmmError> {
        Self::while_paused(source, async || {
            let body =
                serde_json::json!({ "destination_url": format!("file://{}", dir.display()) })
                    .to_string();
            Self::send_api_request_without_deadline(
                &source.socket_path,
                "PUT",
                "/api/v1/vm.snapshot",
                Some(&body),
            )
            .await?;
            disks.freeze().await
        })
        .await
    }

    /// Restore every fork, `configs`, from the snapshot in `dir`, paused.
    /// Either all of them are restored, or none is left.
    async fn restore_forks(
        &self,
        source_id: &str,
        configs: Vec<ProtoVmConfig>,
        dir: &Path,
    ) -> Result<Vec<(String, VmInstance)>, VmmError> {
        let fork_ids: Vec<String> = configs.iter().map(|config| config.vm_id.clone()).collect();
        let restored = join_all(
            configs
                .into_iter()
                .map(|config| self.restore_fork(source_id, config, dir)),
        )
        .await;
        let mut forks = Vec::with_capacity(restored.len());
        let mut first_error = None;
        for (fork_id, result) in fork_ids.iter().zip(restored) {
            match result {
                Ok(instance) => forks.push((fork_id.clone(), instance)),
                Err(e) => {
                    warn!("Fork {} of VM {} failed: {}", fork_id, source_id, e);
                    first_error.get_or_insert(e);
                }
            }
        }
        if let Some(e) = first_error {
            for (fork_id, mut instance) in forks {
                self.discard_fork(&fork_id, instance.vmm.take(), &instance.tap_devices)
                    .await;
            }
            return Err(e);
        }
        Ok(forks)
    }

    /// Restore one fork, `config`, paused, from the snapshot in `dir`: with
    /// a cloud-init seed and initramfs of its own, onto TAPs of its own.
    async fn restore_fork(
        &self,
        source_id: &str,
        mut config: ProtoVmConfig,
        dir: &Path,
    ) -> Result<VmInstance, VmmError> {
        let fork_id = config.vm_id.clone();
        let restored = async {
            give_fork_its_seed(&mut config, &self.cloud_init_seed_path(&fork_id)).await?;
            give_fork_its_initramfs(&mut config, &self.initramfs_path(&fork_id)).await?;
            self.restore_paused(source_id, config, dir).await
        }
        .await;
        if restored.is_err() {
            self.remove_fork_files(&fork_id).await;
        }
        restored
    }

    /// Restore `config`'s VM, paused, from `source_id`'s snapshot in `dir`
    /// (its own, for a VM that wakes), copy-on-write, onto TAPs of its own.
    /// Nothing it made is left if it fails.
    pub(super) async fn restore_paused(
        &self,
        source_id: &str,
        mut config: ProtoVmConfig,
        dir: &Path,
    ) -> Result<VmInstance, VmmError> {
        let vm_id = config.vm_id.clone();
        let vsock_path = self.vsock_socket_path(&vm_id);
        if let Some(vsock) = config.vsock.as_mut() {
            vsock.socket = Some(vsock_path.display().to_string());
        }
        let tap_devices = self.create_fork_taps(&vm_id, &mut config.networks).await?;

        let mut vmm = Vmm::Gone;
        let restored = async {
            let fork_dir = self.fork_dir(&vm_id);
            self.link_snapshot(dir, &fork_dir, source_id, &config, &vsock_path)
                .await?;

            let socket_path = self.socket_path(&vm_id);
            // Appended to: a VM that wakes keeps the log of its runs before.
            let log_file = tokio::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.log_path(&vm_id))
                .await
                .map_err(VmmError::SpawnError)?
                .into_std()
                .await;
            vmm = Vmm::Started(
                self.spawn_cloud_hypervisor(&vm_id, log_file)
                    .map_err(VmmError::SpawnError)?,
            );
            Self::wait_for_api_socket(&socket_path).await?;
            // Copy-on-write: the forks share the snapshot's memory pages.
            let body = serde_json::json!({
                "source_url": format!("file://{}", fork_dir.display()),
                "memory_restore_mode": "CopyOnWrite",
                "resume": false,
            })
            .to_string();
            Self::send_api_request_without_deadline(
                &socket_path,
                "PUT",
                "/api/v1/vm.restore",
                Some(&body),
            )
            .await?;

            let vm = Machine::connect(MachineConfig {
                vm_id: Uuid::parse_str(&vm_id)
                    .map_err(|e| VmmError::InvalidConfig(format!("Invalid VM ID: {e}")))?,
                socket_path: Cow::Owned(socket_path.clone()),
                exec_path: Cow::Owned(self.ch_binary.clone()),
            })
            .await
            .map_err(VmManagerError::SdkError)?;
            let (serial_pty_path, console_pty_path) =
                self.query_pty_paths(&socket_path, &config).await;
            Ok::<_, VmmError>((vm, socket_path, serial_pty_path, console_pty_path))
        }
        .await;

        match restored {
            Ok((vm, socket_path, serial_pty_path, console_pty_path)) => Ok(VmInstance {
                summary: watch::Sender::new(VmSummary {
                    config,
                    status: VmStatus::Paused,
                }),
                vmm,
                vm,
                socket_path,
                tap_devices,
                passt_processes: vec![],
                serial_pty_path,
                console_pty_path,
                vsock_socket_path: Some(vsock_path),
                seed_snapshot: None,
                woken: false,
            }),
            Err(e) => {
                self.discard_restored(&vm_id, vmm, &tap_devices).await;
                Err(e)
            }
        }
    }

    /// Create a TAP for each of a fork's `networks`, named for `fork_id`, and
    /// attach the TAPs to their bridges. Returns the TAPs, of which none is
    /// left if it fails.
    async fn create_fork_taps(
        &self,
        fork_id: &str,
        networks: &mut [ProtoNetConfig],
    ) -> Result<Vec<String>, VmmError> {
        let mut tap_devices = Vec::new();
        let created = async {
            for (i, net) in networks.iter_mut().enumerate() {
                let tap_name = Self::tap_name_for_net(fork_id, i);
                Self::create_tap_device(&tap_name).await?;
                net.tap = Some(tap_name.clone());
                tap_devices.push(tap_name);
            }
            for net in networks.iter() {
                if let (Some(tap_name), Some(bridge_name)) = (&net.tap, &net.bridge) {
                    crate::networking::bridge::attach_to_bridge(tap_name, bridge_name)
                        .await
                        .map_err(|e| {
                            VmmError::TapError(format!(
                                "Failed to attach TAP {tap_name} to bridge {bridge_name}: {e}"
                            ))
                        })?;
                }
            }
            Ok::<_, VmmError>(())
        }
        .await;
        if let Err(e) = created {
            for tap in &tap_devices {
                Self::delete_tap_device(tap).await;
            }
            return Err(e);
        }
        Ok(tap_devices)
    }

    /// Make `fork_dir`, which a fork restores from: hard links to the files of
    /// the snapshot in `dir` (its memory, which the fork maps, and its device
    /// state), and the snapshot's config for the fork.
    async fn link_snapshot(
        &self,
        dir: &Path,
        fork_dir: &Path,
        source_id: &str,
        config: &ProtoVmConfig,
        vsock_socket: &Path,
    ) -> Result<(), VmmError> {
        let io = |what: &str, e: std::io::Error| {
            VmmError::ProcessError(format!("Failed to {what} for fork {}: {e}", config.vm_id))
        };
        tokio::fs::create_dir(fork_dir)
            .await
            .map_err(|e| io("create its snapshot directory", e))?;
        let mut entries = tokio::fs::read_dir(dir)
            .await
            .map_err(|e| io("read the snapshot", e))?;
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|e| io("read the snapshot", e))?
        {
            if entry.file_name() != "config.json" {
                tokio::fs::hard_link(entry.path(), fork_dir.join(entry.file_name()))
                    .await
                    .map_err(|e| io("link the snapshot", e))?;
            }
        }
        let snapshot: serde_json::Value = serde_json::from_slice(
            &tokio::fs::read(dir.join("config.json"))
                .await
                .map_err(|e| io("read the snapshot's config", e))?,
        )
        .map_err(|e| VmmError::ProcessError(format!("Invalid snapshot config: {e}")))?;
        let forked = fork_snapshot_config(snapshot, source_id, config, vsock_socket)?;
        tokio::fs::write(
            fork_dir.join("config.json"),
            serde_json::to_vec(&forked)
                .map_err(|e| VmmError::ProcessError(format!("Invalid fork config: {e}")))?,
        )
        .await
        .map_err(|e| io("write its config", e))
    }

    /// Stop a fork that won't be kept, and remove its TAPs, sockets, snapshot
    /// directory, seed, initramfs and image upper disk. Its log stays, as a
    /// deleted VM's does.
    async fn discard_fork(&self, fork_id: &str, vmm: Vmm, taps: &[String]) {
        self.discard_restored(fork_id, vmm, taps).await;
        self.remove_fork_files(fork_id).await;
    }

    /// Stop a VM [`Self::restore_paused`] restored, and remove its TAPs,
    /// sockets and snapshot directory.
    async fn discard_restored(&self, vm_id: &str, vmm: Vmm, taps: &[String]) {
        vmm.kill(&self.socket_path(vm_id)).await;
        for tap in taps {
            Self::delete_tap_device(tap).await;
        }
        for path in [self.socket_path(vm_id), self.vsock_socket_path(vm_id)] {
            if let Err(e) = tokio::fs::remove_file(&path).await
                && e.kind() != std::io::ErrorKind::NotFound
            {
                warn!("Failed to remove {}: {}", path.display(), e);
            }
        }
        if let Err(e) = tokio::fs::remove_dir_all(self.fork_dir(vm_id)).await
            && e.kind() != std::io::ErrorKind::NotFound
        {
            warn!("Failed to remove the snapshot of VM {}: {}", vm_id, e);
        }
    }

    /// Remove the files a fork got of its own: its seed, initramfs and image
    /// upper disk.
    async fn remove_fork_files(&self, fork_id: &str) {
        for path in [
            self.cloud_init_seed_path(fork_id),
            self.initramfs_path(fork_id),
            self.ephemeral_upper_path(fork_id),
        ] {
            if let Err(e) = tokio::fs::remove_file(&path).await
                && e.kind() != std::io::ErrorKind::NotFound
            {
                warn!("Failed to remove {}: {}", path.display(), e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::node::DiskConfig;

    #[test]
    fn a_fork_restores_on_its_own_socket_taps_and_disks() {
        let snapshot = serde_json::json!({
            "cpus": {"boot_vcpus": 1},
            "payload": {"kernel": "/vmlinux", "cmdline": "ip=10.0.0.2::10.0.0.1:255.255.255.0::eth0:off:",
                        "initramfs": "/run/source-initramfs.cpio"},
            "disks": [{"id": "rootfs", "path": "/dev/sda"}, {"id": "data", "path": "/pool/a"}],
            "net": [{"id": "net0", "tap": "qtsource0", "ip": "10.0.0.2", "mask": "255.255.255.0",
                     "mac": "02:00:00:00:00:01", "host_mac": "02:00:00:00:01:01"}],
            "vsock": {"cid": 3, "socket": "/run/source.vsock"},
            "serial": {"mode": "Pty", "file": "/dev/pts/0"},
            "console": {"mode": "File", "file": "/run/source.console.log"},
        });
        let disk = |id: &str, path: &str| DiskConfig {
            id: id.into(),
            path: Some(path.into()),
            ..Default::default()
        };
        let fork = ProtoVmConfig {
            vm_id: "fork".into(),
            disks: vec![disk("rootfs", "/dev/sdb"), disk("data", "/pool/b")],
            networks: vec![ProtoNetConfig {
                id: "net0".into(),
                tap: Some("qtfork0".into()),
                ip: Some("10.0.0.3".into()),
                mask: Some("255.255.255.0".into()),
                mac: Some("02:00:00:00:00:02".into()),
                ..Default::default()
            }],
            payload: Some(crate::rpc::node::PayloadConfig {
                cmdline: Some("ip=10.0.0.3::10.0.0.1:255.255.255.0::eth0:off:".into()),
                initramfs: Some("/run/fork-initramfs.cpio".into()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let config = fork_snapshot_config(
            snapshot.clone(),
            "source",
            &fork,
            Path::new("/run/fork.vsock"),
        )
        .unwrap();
        assert_eq!(config["disks"][0]["path"], "/dev/sdb");
        assert_eq!(config["disks"][1]["path"], "/pool/b");
        assert_eq!(config["net"][0]["tap"], "qtfork0");
        assert_eq!(config["net"][0]["ip"], "10.0.0.3");
        // For when it boots again; the TAP has a MAC of its own.
        assert_eq!(config["net"][0]["mac"], "02:00:00:00:00:02");
        assert!(config["net"][0].get("host_mac").is_none());
        assert_eq!(
            config["payload"]["cmdline"],
            "ip=10.0.0.3::10.0.0.1:255.255.255.0::eth0:off:"
        );
        assert_eq!(config["payload"]["initramfs"], "/run/fork-initramfs.cpio");
        assert_eq!(config["payload"]["kernel"], "/vmlinux");
        assert_eq!(config["vsock"]["socket"], "/run/fork.vsock");
        assert!(config["serial"].get("file").is_none());
        assert_eq!(config["console"]["file"], "/run/fork.console.log");
        assert_eq!(config["cpus"], snapshot["cpus"]);

        // A disk the fork has no file for, or a log not named for the source.
        let missing = ProtoVmConfig {
            disks: vec![disk("rootfs", "/dev/sdb")],
            ..fork.clone()
        };
        let mut shared_log = snapshot.clone();
        shared_log["console"]["file"] = "/run/console.log".into();
        for (snapshot, fork) in [(snapshot, &missing), (shared_log, &fork)] {
            assert!(matches!(
                fork_snapshot_config(snapshot, "source", fork, Path::new("/run/fork.vsock")),
                Err(VmmError::InvalidConfig(_))
            ));
        }
    }

    #[test]
    fn a_vm_without_disks_or_nics_forks_without_them() {
        let snapshot = serde_json::json!({
            "cpus": {"boot_vcpus": 1},
            "serial": {"mode": "Null"},
            "console": {"mode": "Off"},
        });
        let fork = ProtoVmConfig {
            vm_id: "fork".into(),
            ..Default::default()
        };

        let config = fork_snapshot_config(
            snapshot.clone(),
            "source",
            &fork,
            Path::new("/run/fork.vsock"),
        )
        .unwrap();
        assert_eq!(config, snapshot);
    }
}
