//! Copies of suspended VMs in a storage pool, for another node to wake them.
//!
//! A suspended VM is its node's files ([`super::suspend`]): its snapshot, its
//! config, cloud-init seed and initramfs. A copy has all of them; its disks
//! are on storage both nodes have. The node that takes a copy has the VM
//! suspended as if it had suspended it itself, but for its memory, which stays
//! in the pool: the snapshot's memory file is a link to the copy's, which the
//! VM's hypervisor then maps, so the VM wakes before its memory has come over
//! the network and reads what it touches.
//!
//! What it doesn't touch comes in the background ([`read_memory`]). A
//! hypervisor that writes a snapshot of the VM reads all of its memory through
//! that mapping, a fault at a time, which over a network takes minutes for
//! what a plain read of the file gets in seconds.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use tracing::{debug, warn};

use super::VmmError;
use super::fork::blocking;
use crate::storage::files::copy_sparse;

/// Where the files of a suspended VM are on its node.
#[derive(Debug, Clone)]
pub struct SuspendedVm {
    /// The directory of its snapshot, which is there while it is suspended.
    pub snapshot: PathBuf,
    /// The name of the file in it that holds the VM's memory.
    pub memory: &'static str,
    /// Its persisted config.
    pub config: PathBuf,
    /// Its cloud-init seed and its initramfs, which not every VM has.
    pub optional: [PathBuf; 2],
}

/// The directory in a copy's with the VM's files besides its snapshot.
const VM_DIR: &str = "vm";
/// The file in it with the digest of the EROFS image the VM runs from, if it
/// runs from one.
const IMAGE_DIGEST: &str = "image-sha256";

/// How long after a VM wakes from a copy the rest of its memory is read, so
/// that what the guest waits for has the network to itself first.
const READ_MEMORY_AFTER: Duration = Duration::from_secs(5);

/// Copy the suspended `vm`, which runs from the image `image_sha256` if it
/// boots one, to `dir`, a new directory. Nothing is at `dir` if this fails.
pub async fn copy(
    vm: SuspendedVm,
    image_sha256: Option<String>,
    dir: PathBuf,
) -> Result<(), VmmError> {
    blocking("copying the suspended VM", move || {
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Under another name until all of it is there: the one an unfinished
        // file of a storage object has, which goes when the object does.
        let copying = with_suffix(&dir, ".tmp");
        std::fs::create_dir(&copying)?;
        or_remove(&copying, || {
            // First, for [`is_copy`] to know what a node that stops now leaves.
            let own = copying.join(VM_DIR);
            std::fs::create_dir(&own)?;
            for entry in std::fs::read_dir(&vm.snapshot)? {
                let entry = entry?;
                copy_synced(&entry.path(), &copying.join(entry.file_name()))?;
            }
            copy_synced(&vm.config, &own.join(name(&vm.config)?))?;
            for file in &vm.optional {
                if_found(copy_synced(file, &own.join(name(file)?)))?;
            }
            if let Some(sha256) = image_sha256 {
                std::fs::write(own.join(IMAGE_DIGEST), sha256)?;
            }
            std::fs::rename(&copying, &dir)
        })
    })
    .await
}

/// Whether `path` is a directory [`copy`] made, finished or not.
pub fn is_copy(path: &Path) -> bool {
    let is_dir = |path: &Path| path.symlink_metadata().is_ok_and(|found| found.is_dir());
    is_dir(path) && is_dir(&path.join(VM_DIR))
}

/// The digest of the EROFS image that the VM of the copy in `dir` runs from.
pub async fn image_sha256(dir: &Path) -> io::Result<Option<String>> {
    if_found(tokio::fs::read_to_string(dir.join(VM_DIR).join(IMAGE_DIGEST)).await)
}

/// The config in the copy in `dir` of the VM whose files are to be `vm`.
pub async fn config(vm: &SuspendedVm, dir: &Path) -> io::Result<Vec<u8>> {
    tokio::fs::read(dir.join(VM_DIR).join(name(&vm.config)?)).await
}

/// Make the VM of the copy in `dir` one suspended here, as `vm`, with the
/// persisted config `config`, in place of what is left here of it. Nothing of
/// it is here if this fails.
pub async fn take(vm: SuspendedVm, config: Vec<u8>, dir: PathBuf) -> Result<(), VmmError> {
    blocking("taking the suspended VM", move || {
        let files = [&vm.config, &vm.optional[0], &vm.optional[1]];
        if_found(std::fs::remove_dir_all(&vm.snapshot))?;
        for file in files {
            if_found(std::fs::remove_file(file))?;
        }
        // Its snapshot makes it suspended here: it comes last, and whole.
        let taking = with_suffix(&vm.snapshot, ".taking");
        if_found(std::fs::remove_dir_all(&taking))?;
        std::fs::create_dir(&taking)?;
        or_remove(&taking, || {
            let taken = (|| {
                let own = dir.join(VM_DIR);
                std::fs::write(&vm.config, &config)?;
                for file in &vm.optional {
                    if_found(copy_sparse(&own.join(name(file)?), file))?;
                }
                for entry in std::fs::read_dir(&dir)? {
                    let entry = entry?;
                    let to = taking.join(entry.file_name());
                    if entry.file_name() == vm.memory {
                        std::os::unix::fs::symlink(entry.path(), to)?;
                    } else if entry.file_type()?.is_file() {
                        copy_sparse(&entry.path(), &to)?;
                    }
                }
                std::fs::rename(&taking, &vm.snapshot)
            })();
            if taken.is_err() {
                for file in files {
                    if_found(std::fs::remove_file(file))?;
                }
            }
            taken
        })
    })
    .await
}

/// The memory file in a pool that the suspended `vm` is to run from, if this
/// node took it from a copy, and it hasn't run since: its snapshot goes when it
/// does, and the next one has its memory.
pub async fn memory_in_pool(vm: &SuspendedVm) -> Option<PathBuf> {
    // A node's own snapshot has a file there, not a link.
    tokio::fs::read_link(vm.snapshot.join(vm.memory)).await.ok()
}

/// Read `memory`, the memory file in a pool that a VM just woke from, into
/// the page cache, one read at a time: what the guest waits for goes along
/// with it.
pub async fn read_memory(memory: PathBuf) {
    tokio::time::sleep(READ_MEMORY_AFTER).await;
    let read = blocking("reading the VM's memory from the pool", move || {
        let mut file = File::open(&memory)?;
        let mut buffer = vec![0; 1024 * 1024];
        while file.read(&mut buffer)? > 0 {}
        Ok(())
    })
    .await;
    // The VM reads what it needs itself, and may be gone, its copy with it.
    if let Err(e) = read {
        debug!("{e}");
    }
}

/// Copy the file `src` to `dst`, a new file, onto the storage there.
fn copy_synced(src: &Path, dst: &Path) -> io::Result<()> {
    copy_sparse(src, dst)?;
    File::open(dst)?.sync_all()
}

/// Run `make`, which makes something of the directory `dir`, and remove it if
/// that fails.
fn or_remove(dir: &Path, make: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    let made = make();
    if made.is_err()
        && let Err(e) = std::fs::remove_dir_all(dir)
    {
        warn!("Failed to remove {}: {e}", dir.display());
    }
    made
}

/// `None` for a file that isn't there.
fn if_found<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(found) => Ok(Some(found)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn name(path: &Path) -> io::Result<&OsStr> {
    path.file_name()
        .ok_or_else(|| io::Error::other(format!("{} names no file", path.display())))
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut path = path.as_os_str().to_owned();
    path.push(suffix);
    path.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The files of a VM on a node whose runtime directory is `runtime`.
    fn vm(runtime: &Path) -> SuspendedVm {
        SuspendedVm {
            snapshot: runtime.join("vm.suspended"),
            memory: "memory-ranges",
            config: runtime.join("vm.json"),
            optional: [runtime.join("vm-cidata.img"), runtime.join("vm.cpio")],
        }
    }

    /// Suspend a VM without a cloud-init seed on the node at `runtime`.
    fn suspend(runtime: &Path) -> SuspendedVm {
        let vm = vm(runtime);
        std::fs::create_dir(&vm.snapshot).unwrap();
        std::fs::write(vm.snapshot.join("memory-ranges"), b"memory").unwrap();
        std::fs::write(vm.snapshot.join("state.json"), b"state").unwrap();
        std::fs::write(&vm.config, b"config").unwrap();
        std::fs::write(&vm.optional[1], b"initramfs").unwrap();
        vm
    }

    fn read(path: PathBuf) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    /// Another node has all of the VM, in place of what it had left of it, its
    /// memory still in the pool.
    #[tokio::test]
    async fn another_node_takes_the_copy_of_a_suspended_vm() {
        let (here, there, pool) = (
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
        );
        let dir = pool.path().join("snapshots/copy");
        copy(suspend(here.path()), Some("abc".into()), dir.clone())
            .await
            .unwrap();
        assert_eq!(image_sha256(&dir).await.unwrap().as_deref(), Some("abc"));

        let taken = vm(there.path());
        std::fs::create_dir(&taken.snapshot).unwrap();
        std::fs::write(taken.snapshot.join("stale"), b"before").unwrap();
        std::fs::write(&taken.optional[0], b"stale").unwrap();
        assert_eq!(config(&taken, &dir).await.unwrap(), b"config");
        take(taken.clone(), b"config here".into(), dir.clone())
            .await
            .unwrap();

        assert_eq!(read(taken.snapshot.join("state.json")), "state");
        assert_eq!(read(taken.snapshot.join("memory-ranges")), "memory");
        assert_eq!(read(taken.config.clone()), "config here");
        assert_eq!(read(taken.optional[1].clone()), "initramfs");
        assert!(!taken.snapshot.join("stale").exists());
        assert!(!taken.optional[0].exists());
        assert_eq!(
            memory_in_pool(&taken).await,
            Some(dir.join("memory-ranges"))
        );
        assert_eq!(memory_in_pool(&vm(here.path())).await, None);
    }

    /// A VM that wakes while it is copied takes its snapshot with it: no copy
    /// is left that another node could take.
    #[tokio::test]
    async fn a_copy_that_fails_leaves_nothing() {
        let (here, pool) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let vm = suspend(here.path());
        std::fs::remove_file(&vm.config).unwrap();
        let dir = pool.path().join("copy");

        copy(vm, None, dir).await.unwrap_err();
        assert_eq!(std::fs::read_dir(pool.path()).unwrap().count(), 0);
    }

    /// A node that can't take all of a VM has none of it.
    #[tokio::test]
    async fn a_vm_whose_copy_is_gone_is_not_suspended_there() {
        let (there, pool) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());

        take(vm(there.path()), b"config".into(), pool.path().join("gone"))
            .await
            .unwrap_err();
        assert_eq!(std::fs::read_dir(there.path()).unwrap().count(), 0);
    }
}
