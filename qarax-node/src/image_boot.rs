//! Booting a VM from the EROFS image of its OCI image ([`crate::erofs`]).
//!
//! The image is mapped into the guest read-only through virtio-pmem, and the
//! VM boots an initramfs of its own holding qarax-init, as /init, and the
//! image's config. qarax-init mounts the image under an overlay with a tmpfs
//! upper and switches to it (qarax-init's `mount_overlay_root`). The image
//! itself is never written, so every VM of an image on a node maps the same
//! file, and a fork keeps the device of the VM it forks. A lazy image
//! ([`crate::erofs`]) is mapped from its ublk device by a hypervisor that
//! can map a block device, and waited for by one that can't.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::erofs::{ErofsError, ErofsImages};
use crate::oci_config::OciImageConfigDetails;
use crate::rpc::node::{PmemConfig, VmConfig};

/// The id of the device an image boot adds, which the guest sees as
/// /dev/pmem0.
pub const IMAGE_PMEM_ID: &str = "image";

/// What a hypervisor can map as the backing of a pmem device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PmemBacking {
    /// Cloud Hypervisor takes the size of its backing from the end of it.
    FileOrBlockDevice,
    /// Firecracker takes it from the backing's metadata, which has 0 for a
    /// block device.
    File,
}

#[derive(Debug, thiserror::Error)]
pub enum ImageBootError {
    #[error("this node can't boot images from EROFS: it lacks mkfs.erofs or qarax-init")]
    Unavailable,
    #[error("failed to get the EROFS image: {0}")]
    Image(#[from] ErofsError),
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: std::io::Error,
    },
}

pub struct ImageBoot {
    images: Arc<ErofsImages>,
    qarax_init: PathBuf,
}

impl ImageBoot {
    pub fn new(images: Arc<ErofsImages>, qarax_init: PathBuf) -> Self {
        Self { images, qarax_init }
    }

    pub fn images(&self) -> &ErofsImages {
        &self.images
    }

    /// Make `config` boot `image_ref`: get its EROFS image (made now when
    /// this node has none), as `backing` the hypervisor maps, write the VM's
    /// initramfs to `initramfs`, and add the device as /dev/pmem0, which the
    /// control plane's cmdline mounts.
    async fn boot(
        &self,
        image_ref: &str,
        backing: PmemBacking,
        config: &mut VmConfig,
        initramfs: &Path,
    ) -> Result<(), ImageBootError> {
        let image = self.images.import(image_ref, None).await?;
        match backing {
            PmemBacking::File => self.images.complete(&image.digest).await?,
            PmemBacking::FileOrBlockDevice => self.images.booting(&image.digest),
        }

        let init =
            tokio::fs::read(&self.qarax_init)
                .await
                .map_err(|source| ImageBootError::Io {
                    context: format!("read qarax-init at {}", self.qarax_init.display()),
                    source,
                })?;
        tokio::fs::write(initramfs, initramfs_archive(&init, &image.config))
            .await
            .map_err(|source| ImageBootError::Io {
                context: format!("write the initramfs {}", initramfs.display()),
                source,
            })?;

        config.payload.get_or_insert_default().initramfs = Some(initramfs.display().to_string());
        config.pmem.insert(
            0,
            PmemConfig {
                id: IMAGE_PMEM_ID.to_string(),
                path: image.path.display().to_string(),
            },
        );
        Ok(())
    }
}

/// Make `config` boot the image it names, if it names one, through
/// `image_boot`, which a node without mkfs.erofs or qarax-init lacks, for a
/// hypervisor that maps `backing`.
pub async fn prepare(
    image_boot: Option<&ImageBoot>,
    backing: PmemBacking,
    config: &mut VmConfig,
    initramfs: &Path,
) -> Result<(), ImageBootError> {
    let Some(image) = config.image.clone() else {
        return Ok(());
    };
    image_boot
        .ok_or(ImageBootError::Unavailable)?
        .boot(&image.image_ref, backing, config, initramfs)
        .await
}

/// A newc cpio archive, the format the kernel unpacks an initramfs from:
/// `init` as /init, the image's `config` as the /.qarax-config.json
/// qarax-init reads, and the directories it mounts /dev, /proc and /sys on.
fn initramfs_archive(init: &[u8], config: &OciImageConfigDetails) -> Vec<u8> {
    let config = config.qarax_init_config().to_string();
    let mut archive = Vec::with_capacity(init.len() + config.len() + 1024);
    let entries: [(&str, u32, &[u8]); 5] = [
        ("dev", 0o040755, &[]),
        ("proc", 0o040755, &[]),
        ("sys", 0o040755, &[]),
        ("init", 0o100755, init),
        (".qarax-config.json", 0o100644, config.as_bytes()),
    ];
    for (ino, (name, mode, data)) in (1u32..).zip(entries) {
        push_cpio_entry(&mut archive, ino, name, mode, data);
    }
    push_cpio_entry(&mut archive, 0, "TRAILER!!!", 0, &[]);
    archive
}

/// Append one newc entry: its header, its name and its data, each padded to
/// 4 bytes.
fn push_cpio_entry(archive: &mut Vec<u8>, ino: u32, name: &str, mode: u32, data: &[u8]) {
    let nlink = if mode & 0o040000 != 0 { 2 } else { 1 };
    let fields = [
        ino,
        mode,
        0, // uid
        0, // gid
        nlink,
        0, // mtime
        u32::try_from(data.len()).expect("initramfs entries are far below 4 GiB"),
        0, // devmajor
        0, // devminor
        0, // rdevmajor
        0, // rdevminor
        u32::try_from(name.len() + 1).expect("entry names are short"),
        0, // check
    ];
    archive.extend_from_slice(b"070701");
    for field in fields {
        archive.extend_from_slice(format!("{field:08X}").as_bytes());
    }
    archive.extend_from_slice(name.as_bytes());
    archive.push(0);
    pad_to_4(archive);
    archive.extend_from_slice(data);
    pad_to_4(archive);
}

fn pad_to_4(archive: &mut Vec<u8>) {
    archive.resize(archive.len().next_multiple_of(4), 0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// GNU cpio unpacks the archive the way the kernel does: qarax-init as an
    /// executable /init, the config qarax-init reads, and the mount points.
    #[test]
    fn the_initramfs_unpacks_to_init_its_config_and_mount_points() {
        let init = b"\x7fELF pretend qarax-init";
        let config = OciImageConfigDetails {
            env: Some(vec!["PATH=/usr/bin".to_string()]),
            entrypoint: Some(vec!["python3".to_string()]),
            cmd: Some(vec!["-c".to_string(), "print(1)".to_string()]),
            working_dir: Some("/app".to_string()),
        };
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("initramfs.cpio");
        std::fs::write(&archive, initramfs_archive(init, &config)).unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();

        let status = std::process::Command::new("cpio")
            .args(["-i", "--quiet", "--make-directories", "-F"])
            .arg(&archive)
            .current_dir(&root)
            .status()
            .expect("cpio (GNU) is needed to unpack the archive");
        assert!(status.success());

        assert_eq!(std::fs::read(root.join("init")).unwrap(), init);
        let mode = std::fs::metadata(root.join("init"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755);
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.join(".qarax-config.json")).unwrap())
                .unwrap();
        assert_eq!(
            written,
            serde_json::json!({
                "entrypoint": ["python3"],
                "cmd": ["-c", "print(1)"],
                "env": ["PATH=/usr/bin"],
                "working_dir": "/app",
            })
        );
        for dir in ["dev", "proc", "sys"] {
            assert!(root.join(dir).is_dir(), "{dir} is missing");
        }
    }
}
