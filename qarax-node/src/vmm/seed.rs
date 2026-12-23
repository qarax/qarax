//! A seed's snapshot: what the forks of a seed, a VM forked as a template
//! pool's, load. A seed's first fork as a seed pauses it and takes the
//! snapshot, as a fork of its current state would, and the node keeps it; its
//! forks after that load the kept snapshot without touching the seed. So they
//! all continue from that one moment of the seed, and map one memory image,
//! whose page cache they share, instead of one image per fork round.
//!
//! The snapshot is the hypervisor's (the seed's memory and device state), the
//! seed's config then, and a copy of each of its data disks. Its files live in
//! the runtime directory's `seeds/` until the last of its users lets go of it:
//! the seed holds it until it stops or is deleted, and a fork round in progress
//! holds it until its forks have loaded. The forks don't need them after that:
//! a Firecracker fork maps the memory image, which outlives its name; a Cloud
//! Hypervisor fork and a data disk copy have files of their own.
//!
//! The forks of a snapshot taken through the API load a [`KeptSnapshot`] too,
//! for as long as they take to load: links to the snapshot's files, so that
//! all its forks map one memory image, or a copy of them where its storage
//! pool is on another mount, so that losing the pool doesn't take the forks
//! with it.

use std::path::{Path, PathBuf};

use tracing::warn;

use super::VmmError;
use super::fork::{DataDisk, ForkDisks, blocking, data_disks};
use crate::rpc::node::{Fork, VmConfig as ProtoVmConfig};

/// The runtime directory's directory of seed snapshots.
const SEEDS_DIR: &str = "seeds";

/// Remove the seed snapshots of the node's last run, which no seed has any
/// more: a seed's next fork as a seed takes a new one.
pub async fn remove_stale_snapshots(runtime_dir: &Path) {
    let seeds = runtime_dir.join(SEEDS_DIR);
    if let Err(e) = tokio::fs::remove_dir_all(&seeds).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        warn!(
            "Failed to remove the seed snapshots in {}: {}",
            seeds.display(),
            e
        );
    }
}

/// The directory of a seed's snapshot, removed with it: one being taken, and
/// then the [`KeptSnapshot`]'s.
pub(crate) struct KeptDir(PathBuf);

impl KeptDir {
    /// A new directory for a snapshot of `seed_id`, in `runtime_dir`.
    pub(crate) async fn new(runtime_dir: &Path, seed_id: &str) -> Result<Self, VmmError> {
        let dir = runtime_dir
            .join(SEEDS_DIR)
            .join(format!("{seed_id}-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(dir.join("vm"))
            .await
            .map_err(|e| {
                VmmError::ProcessError(format!(
                    "Failed to create the seed snapshot directory {}: {e}",
                    dir.display()
                ))
            })?;
        Ok(KeptDir(dir))
    }

    /// Where the hypervisor writes its snapshot of the seed.
    pub(crate) fn vm(&self) -> PathBuf {
        self.0.join("vm")
    }

    /// The seed's disks to keep: `data`, its data disks, each copied into
    /// this directory. Returns the copies too.
    pub(crate) fn disks(&self, data: &[DataDisk]) -> (ForkDisks, Vec<DataDisk>) {
        let kept: Vec<DataDisk> = data
            .iter()
            .enumerate()
            .map(|(i, disk)| DataDisk {
                drive_id: disk.drive_id.clone(),
                path: self.0.join(format!("disk-{i}")),
            })
            .collect();
        let copies = data
            .iter()
            .zip(&kept)
            .map(|(disk, copy)| (disk.path.clone(), vec![copy.path.clone()]))
            .collect();
        (ForkDisks::with_copies(copies), kept)
    }

    /// The snapshot of the seed, whose config was `config`, once the
    /// hypervisor has written it here; `data` are the copies [`Self::disks`]
    /// made.
    pub(crate) fn keep(self, config: ProtoVmConfig, data: Vec<DataDisk>) -> KeptSnapshot {
        KeptSnapshot {
            config,
            dir: self,
            data,
        }
    }
}

impl Drop for KeptDir {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            warn!("Failed to remove seed snapshot {}: {}", self.0.display(), e);
        }
    }
}

/// The snapshot a seed's forks load, or a VM's forks from a snapshot of it (see
/// the module's docs).
pub(crate) struct KeptSnapshot {
    /// The source's config when it was taken: its forks' configs are made from
    /// it.
    pub(crate) config: ProtoVmConfig,
    dir: KeptDir,
    /// The source's data disks, each a copy: in `dir`, or in the snapshot this
    /// was made of.
    data: Vec<DataDisk>,
}

impl KeptSnapshot {
    /// The snapshot of `source_id` in `snapshot`, a directory `SnapshotVM` or
    /// `CheckpointVM` wrote, which can go once this is made.
    pub(crate) async fn from_snapshot(
        runtime_dir: &Path,
        source_id: &str,
        snapshot: &Path,
    ) -> Result<Self, VmmError> {
        let (config, disks) = crate::snapshot::captured(snapshot)?;
        let data = disks
            .into_iter()
            .map(|disk| DataDisk {
                drive_id: disk.drive_id,
                path: disk.copy,
            })
            .collect();
        let dir = KeptDir::new(runtime_dir, source_id).await?;
        let (from, to) = (snapshot.to_path_buf(), dir.vm());
        blocking("linking the snapshot", move || {
            crate::snapshot::link_vm_files(&from, &to)
        })
        .await?;
        Ok(dir.keep(config, data))
    }

    /// The hypervisor's snapshot of the source.
    pub(crate) fn vm(&self) -> PathBuf {
        self.dir.vm()
    }

    /// The source's data disks, each fork's copied from the snapshot's.
    pub(crate) fn data(&self) -> &[DataDisk] {
        &self.data
    }

    /// Give each of `forks`, whose configs are `configs`, a copy of each data
    /// disk as it was. The forks must copy the disks the snapshot has.
    pub(crate) async fn give_disks(
        &self,
        forks: &[Fork],
        configs: &[ProtoVmConfig],
    ) -> Result<(), VmmError> {
        let ids = |disks: &[DataDisk]| {
            let mut ids: Vec<String> = disks.iter().map(|disk| disk.drive_id.clone()).collect();
            ids.sort();
            ids
        };
        let copied = ids(&data_disks(&self.config, forks)?);
        if copied != ids(&self.data) {
            return Err(VmmError::InvalidConfig(format!(
                "the forks copy disks {copied:?}, and the snapshot has {:?}",
                ids(&self.data)
            )));
        }
        for disk in &self.data {
            for config in configs {
                let copy = config
                    .disks
                    .iter()
                    .find(|drive| drive.id == disk.drive_id)
                    .and_then(|drive| drive.path.clone())
                    .ok_or_else(|| {
                        VmmError::InvalidConfig(format!(
                            "fork {} has no file for disk {}",
                            config.vm_id, disk.drive_id
                        ))
                    })?;
                let from = disk.path.clone();
                blocking("copying a data disk", move || {
                    crate::storage::files::copy_sparse(&from, Path::new(&copy))
                })
                .await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::node::{DiskConfig, DiskCopy, VsockConfig};
    use crate::vmm::fork::fork_config;

    fn seed_config(disk: &Path) -> ProtoVmConfig {
        ProtoVmConfig {
            vm_id: "seed".into(),
            vsock: Some(VsockConfig::default()),
            disks: vec![DiskConfig {
                id: "data".into(),
                path: Some(disk.display().to_string()),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn fork(vm_id: &str, copies: &[(&str, &Path)]) -> Fork {
        Fork {
            vm_id: vm_id.into(),
            hostname: vm_id.into(),
            disks: copies
                .iter()
                .map(|(drive_id, path)| DiskCopy {
                    drive_id: drive_id.to_string(),
                    path: path.display().to_string(),
                })
                .collect(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_seeds_forks_get_its_data_disks_as_they_were_at_its_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let disk = dir.path().join("seed-disk");
        std::fs::write(&disk, b"at the snapshot").unwrap();
        let config = seed_config(&disk);
        let data = vec![DataDisk {
            drive_id: "data".into(),
            path: disk.clone(),
        }];

        let seed_dir = KeptDir::new(dir.path(), "seed").await.unwrap();
        let (disks, kept) = seed_dir.disks(&data);
        // What the pause does, after the hypervisor's snapshot.
        disks.freeze().await.unwrap();
        let snapshot = seed_dir.keep(config, kept);
        std::fs::write(&disk, b"since").unwrap();

        for round in ["first", "second"] {
            let copies: Vec<_> = (0..2)
                .map(|i| dir.path().join(format!("{round}-{i}")))
                .collect();
            let forks: Vec<Fork> = copies
                .iter()
                .enumerate()
                .map(|(i, copy)| fork(&format!("{round}-{i}"), &[("data", copy)]))
                .collect();
            let configs: Vec<_> = forks
                .iter()
                .map(|fork| fork_config(&snapshot.config, fork).unwrap())
                .collect();
            snapshot.give_disks(&forks, &configs).await.unwrap();
            for copy in &copies {
                assert_eq!(std::fs::read(copy).unwrap(), b"at the snapshot");
            }
        }

        // Forks that copy other disks than the snapshot has.
        let without = [fork("without", &[])];
        let configs = [fork_config(&snapshot.config, &without[0]).unwrap()];
        assert!(matches!(
            snapshot.give_disks(&without, &configs).await,
            Err(VmmError::InvalidConfig(_))
        ));
    }

    #[tokio::test]
    async fn forks_of_a_snapshot_need_nothing_of_it_once_they_have_their_disks() {
        let dir = tempfile::tempdir().unwrap();
        let disk = dir.path().join("disk");
        std::fs::write(&disk, b"at the snapshot").unwrap();
        let config = seed_config(&disk);
        let snapshot = dir.path().join("snapshot");
        std::fs::create_dir(&snapshot).unwrap();
        std::fs::write(snapshot.join("mem.snap"), b"memory").unwrap();
        std::fs::write(snapshot.join("vm.snap"), b"devices").unwrap();
        crate::snapshot::capture(snapshot.to_str().unwrap(), config.clone())
            .await
            .unwrap();
        std::fs::write(&disk, b"since").unwrap();

        let kept = KeptSnapshot::from_snapshot(dir.path(), "source", &snapshot)
            .await
            .unwrap();
        assert_eq!(kept.config, config);
        let own_disk = dir.path().join("fork-disk");
        let forks = [fork("fork", &[("data", &own_disk)])];
        let configs = [fork_config(&kept.config, &forks[0]).unwrap()];
        kept.give_disks(&forks, &configs).await.unwrap();
        std::fs::remove_dir_all(&snapshot).unwrap();

        assert_eq!(std::fs::read(&own_disk).unwrap(), b"at the snapshot");
        let mut files: Vec<_> = std::fs::read_dir(kept.vm())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        files.sort();
        // The hypervisor's files alone: a Cloud Hypervisor fork links them all.
        assert_eq!(files, ["mem.snap", "vm.snap"]);
        assert_eq!(
            std::fs::read(kept.vm().join("mem.snap")).unwrap(),
            b"memory"
        );
    }

    #[tokio::test]
    async fn a_seeds_snapshot_files_go_with_it() {
        let runtime = tempfile::tempdir().unwrap();
        let disk = runtime.path().join("seed-disk");
        std::fs::write(&disk, b"data").unwrap();
        let data = vec![DataDisk {
            drive_id: "data".into(),
            path: disk.clone(),
        }];
        let seeds = runtime.path().join(SEEDS_DIR);

        // One that failed before it was kept.
        let failed = KeptDir::new(runtime.path(), "seed").await.unwrap();
        drop(failed);
        assert_eq!(std::fs::read_dir(&seeds).unwrap().count(), 0);

        let seed_dir = KeptDir::new(runtime.path(), "seed").await.unwrap();
        let (disks, kept) = seed_dir.disks(&data);
        disks.freeze().await.unwrap();
        std::fs::write(seed_dir.vm().join("mem.snap"), b"memory").unwrap();
        let snapshot = seed_dir.keep(seed_config(&disk), kept);
        assert!(snapshot.vm().join("mem.snap").is_file());
        assert!(snapshot.data()[0].path.is_file());
        drop(snapshot);
        assert_eq!(std::fs::read_dir(&seeds).unwrap().count(), 0);

        // Those of the node's last run.
        let stale = KeptDir::new(runtime.path(), "seed").await.unwrap();
        std::mem::forget(stale);
        remove_stale_snapshots(runtime.path()).await;
        assert!(!seeds.exists());
        // The seed's own disk is not the snapshot's.
        assert!(disk.is_file());
    }
}
