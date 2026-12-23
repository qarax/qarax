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
//!
//! Its pages that hold only zeros take no disk. A guest's balloon gives the
//! pages it frees back to the node (free page reporting), which read as zeros
//! from then on, so they are most of an idle guest's memory: a 256 MiB guest
//! that uses 70 MiB of it takes about 70 MiB of disk instead of 256.
//!
//! A checkpoint is a suspend whose snapshot is kept in a storage pool too, and
//! which the VM is woken from at once. It isn't synced to the disk first, nor
//! are its zero pages left out: the guest is stopped meanwhile.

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

    /// [`Self::place`] the snapshot, its files on the disk first, without
    /// their zero pages: the VM's memory is about to be nowhere else.
    pub(crate) async fn keep(self) -> Result<(), VmmError> {
        let (path, dir) = (self.path.clone(), self.dir.clone());
        blocking(
            "writing the suspended VM's snapshot to the disk",
            move || {
                for entry in std::fs::read_dir(&path)? {
                    let path = entry?.path();
                    let file = std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(&path)?;
                    match punch_zero_pages(&file) {
                        // A filesystem that can't punch holes (NFS before 4.2,
                        // say) keeps the snapshot whole.
                        Err(e) if e.raw_os_error() == Some(nix::libc::EOPNOTSUPP) => {
                            warn!("Kept {} with its zero pages: {e}", path.display())
                        }
                        result => result?,
                    }
                    file.sync_all()?;
                }
                Ok(())
            },
        )
        .await?;
        self.place().await?;
        blocking("syncing the rename", move || {
            // A failure here only leaves it to the next write-back.
            if let Some(parent) = dir.parent()
                && let Err(e) = std::fs::File::open(parent).and_then(|parent| parent.sync_all())
            {
                warn!("Failed to sync {}: {e}", parent.display());
            }
            Ok(())
        })
        .await
    }

    /// Make the snapshot the suspended VM's, its files as the hypervisor wrote
    /// them: a VM woken from it at once doesn't wait for the disk. One already
    /// there, which a node that stopped halfway through a suspend left, goes.
    pub(crate) async fn place(mut self) -> Result<(), VmmError> {
        let (path, dir) = (self.path.clone(), self.dir.clone());
        blocking("keeping the suspended VM's snapshot", move || {
            if let Err(e) = std::fs::remove_dir_all(&dir)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return Err(e);
            }
            std::fs::rename(&path, &dir)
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

/// A guest page: the unit [`punch_zero_pages`] looks for zeros in.
const PAGE: usize = 4096;

/// Deallocate the pages of `file` that hold only zeros: they take no disk
/// then, and read as before.
fn punch_zero_pages(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;

    let mut chunk = vec![0; 512 * PAGE];
    // Where the run of zero pages that reaches `offset` starts, if one does.
    let mut zeros_from = None;
    let mut offset = 0;
    loop {
        let mut read = 0;
        while read < chunk.len() {
            match file.read_at(&mut chunk[read..], offset + read as u64)? {
                0 => break,
                n => read += n,
            }
        }
        if read == 0 {
            break;
        }
        for page in chunk[..read].chunks(PAGE) {
            // A fold, not any(): it reads the whole page, which vectorizes.
            if page.iter().fold(0, |bits, byte| bits | byte) == 0 {
                zeros_from.get_or_insert(offset);
            } else if let Some(start) = zeros_from.take() {
                punch_hole(file, start, offset)?;
            }
            offset += page.len() as u64;
        }
    }
    if let Some(start) = zeros_from {
        punch_hole(file, start, offset)?;
    }
    Ok(())
}

/// Deallocate `start..end` of `file`, which then reads as zeros.
fn punch_hole(file: &std::fs::File, start: u64, end: u64) -> std::io::Result<()> {
    use nix::fcntl::{FallocateFlags, fallocate};

    fallocate(
        file,
        FallocateFlags::FALLOC_FL_PUNCH_HOLE | FallocateFlags::FALLOC_FL_KEEP_SIZE,
        start as nix::libc::off_t,
        (end - start) as nix::libc::off_t,
    )
    .map_err(std::io::Error::from)
}

/// The VMs with a snapshot in `runtime_dir`, the directory `<vm><suffix>`.
pub(crate) async fn vms_in(
    runtime_dir: &Path,
    suffix: &'static str,
) -> Result<Vec<String>, VmmError> {
    let runtime_dir = runtime_dir.to_path_buf();
    blocking("listing the suspended VMs", move || {
        let entries = match std::fs::read_dir(&runtime_dir) {
            // Made with the node's first VM.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            entries => entries?,
        };
        let mut vms = Vec::new();
        for entry in entries {
            let name = entry?.file_name();
            // Firecracker's `.fc.suspended` ends in Cloud Hypervisor's too.
            if let Some(vm_id) = name.to_str().and_then(|name| name.strip_suffix(suffix))
                && uuid::Uuid::parse_str(vm_id).is_ok()
            {
                vms.push(vm_id.to_string());
            }
        }
        Ok(vms)
    })
    .await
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

    /// The pages of a kept snapshot that hold only zeros take no disk, and
    /// every page reads as it was written: zeros that run across a chunk the
    /// file is read in, end it, or end in a page cut short.
    #[tokio::test]
    async fn a_kept_snapshots_zero_pages_take_no_disk() {
        use std::os::unix::fs::MetadataExt;

        let runtime = tempfile::tempdir().unwrap();
        let dir = runtime.path().join("vm.suspended");
        let mut memory = vec![0; 768 * PAGE + 100];
        memory[8 * PAGE..10 * PAGE].fill(0xaa);
        memory[40 * PAGE + 17] = 1;
        memory[701 * PAGE - 1] = 1;

        let taking = Taking::new(&dir).await.unwrap();
        std::fs::write(taking.path().join("memory"), &memory).unwrap();
        taking.keep().await.unwrap();

        let kept = dir.join("memory");
        assert_eq!(std::fs::read(&kept).unwrap(), memory);
        // The 4 pages written to, and room for the filesystem's own blocks.
        let on_disk = std::fs::metadata(&kept).unwrap().blocks() * 512;
        assert!(on_disk <= 16 * PAGE as u64, "{on_disk} bytes on disk");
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
