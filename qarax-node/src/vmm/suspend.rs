//! Suspending a VM: its memory and device state go to the node's disk, and
//! its VMM stops, which frees the memory it held. Its files stay: its config,
//! disks, cloud-init seed and initramfs. Waking it restores it from there
//! copy-on-write, as a fork is restored from its source's snapshot
//! ([`super::fork`]), and its guest agent gets the notice a fork's does,
//! which sets the clock its guest stopped with. So only a VM with the guest
//! agent can be suspended.
//!
//! The snapshot is written next to the directory it goes in, and moved there
//! once it is on the disk: until then the VM can run on, and a node that
//! restarts meanwhile finds nothing half written where a suspended VM's
//! snapshot belongs.

use std::path::{Path, PathBuf};

use tracing::warn;

use super::VmmError;
use super::fork::blocking;

/// A suspended VM's snapshot being taken: a directory next to `dir`, which it
/// becomes once [`Taking::keep`] has it on the disk. Removed unless kept.
pub(crate) struct Taking {
    path: PathBuf,
    dir: PathBuf,
    kept: bool,
}

impl Taking {
    /// A new directory for the snapshot of a VM to be suspended into `dir`.
    pub(crate) async fn new(dir: &Path) -> Result<Self, VmmError> {
        let mut path = dir.as_os_str().to_owned();
        path.push(format!(".taking-{}", uuid::Uuid::new_v4()));
        let path = PathBuf::from(path);
        tokio::fs::create_dir(&path).await.map_err(|e| {
            VmmError::ProcessError(format!(
                "Failed to create the snapshot directory {}: {e}",
                path.display()
            ))
        })?;
        Ok(Self {
            path,
            dir: dir.to_path_buf(),
            kept: false,
        })
    }

    /// Where the hypervisor writes the snapshot.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Make the snapshot the suspended VM's, its files on the disk first: the
    /// VM's memory is about to be nowhere else. One already there, which a
    /// node that stopped halfway through a suspend left, goes.
    pub(crate) async fn keep(mut self) -> Result<(), VmmError> {
        let (path, dir) = (self.path.clone(), self.dir.clone());
        blocking("keeping the suspended VM's snapshot", move || {
            for entry in std::fs::read_dir(&path)? {
                std::fs::File::open(entry?.path())?.sync_all()?;
            }
            if let Err(e) = std::fs::remove_dir_all(&dir)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return Err(e);
            }
            std::fs::rename(&path, &dir)?;
            // The rename too, which a failure here only leaves to the next
            // write-back.
            if let Some(parent) = dir.parent()
                && let Err(e) = std::fs::File::open(parent).and_then(|parent| parent.sync_all())
            {
                warn!("Failed to sync {}: {e}", parent.display());
            }
            Ok(())
        })
        .await?;
        self.kept = true;
        Ok(())
    }
}

impl Drop for Taking {
    fn drop(&mut self) {
        if !self.kept
            && let Err(e) = std::fs::remove_dir_all(&self.path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            warn!(
                "Failed to remove snapshot directory {}: {}",
                self.path.display(),
                e
            );
        }
    }
}

/// Remove a suspended VM's snapshot, `dir`: the VM woke and runs, or is
/// deleted.
pub(crate) async fn remove(dir: &Path) -> Result<(), VmmError> {
    match tokio::fs::remove_dir_all(dir).await {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(VmmError::ProcessError(format!(
            "Failed to remove the suspended VM's snapshot {}: {e}",
            dir.display()
        ))),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_kept_snapshot_replaces_the_one_before() {
        let runtime = tempfile::tempdir().unwrap();
        let dir = runtime.path().join("vm.suspended");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("stale"), b"before").unwrap();

        let taking = Taking::new(&dir).await.unwrap();
        std::fs::write(taking.path().join("memory"), b"now").unwrap();
        taking.keep().await.unwrap();

        let mut names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["memory"]);
        assert_eq!(std::fs::read_dir(runtime.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn a_snapshot_not_kept_leaves_nothing() {
        let runtime = tempfile::tempdir().unwrap();
        let dir = runtime.path().join("vm.suspended");

        let taking = Taking::new(&dir).await.unwrap();
        std::fs::write(taking.path().join("memory"), b"half").unwrap();
        drop(taking);

        assert_eq!(std::fs::read_dir(runtime.path()).unwrap().count(), 0);
    }
}
