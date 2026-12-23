//! Booting a VM from the EROFS image of its OCI image ([`crate::erofs`]).
//!
//! The image is attached read-only to the guest through either `virtio-pmem`
//! (DAX, sharing the host page cache) or `virtio-blk` (clean block-device
//! semantics, compatible with Firecracker on `<40`-bit physical address CPUs
//! and with Firecracker lazy `ublk` devices). The VM boots a per-VM initramfs
//! holding `qarax-init` as `/init` and the OCI image's config. `qarax-init`
//! mounts the EROFS image read-only under an overlayfs whose writable upper
//! layer is either:
//! - guest-RAM `tmpfs` (default, ephemeral),
//! - a node-local sparse ext4 disk (`ephemeral_upper_size_bytes`), or
//! - a managed persistent ext4 disk (`upper_disk_id`).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use prost::Message;
use tokio::process::Command;
use tracing::{info, warn};

use crate::erofs::{CacheRegistry, ErofsError, ErofsImages, ImagePin};
use crate::oci_config::OciImageConfigDetails;
use crate::rpc::node::{self, DiskConfig, ErofsTransport, ImageFormat, PmemConfig, VmConfig};
use crate::vmm::{VmmError, VmmManager};

/// The id of the pmem device an image boot adds (`/dev/pmem0`).
pub const IMAGE_PMEM_ID: &str = "image";

/// The id of the read-only virtio-blk device added when booting an EROFS image
/// over `virtio-blk` (appended after user data and upper disks so existing
/// `/dev/vdX` names stay stable across `pmem`/`virtio_blk` transport changes).
pub const IMAGE_DISK_ID: &str = "image";

/// The id of the writable ext4 disk attached as the overlayfs upper layer
/// (either a control-plane managed persistent disk or a node-local ephemeral
/// disk). Firecracker takes only letters, digits and underscores in a drive
/// id.
pub const IMAGE_UPPER_DISK_ID: &str = "image_upper";

/// Capabilities of the hypervisor with respect to EROFS `virtio-pmem` backing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HypervisorCaps {
    /// Cloud Hypervisor sizes pmem by seeking to end, so it can map `/dev/ublkbN`.
    /// Firecracker reads `metadata().len()`, which is 0 for a block device.
    pub supports_block_device_pmem: bool,
    /// Firecracker places `virtio-pmem` above `FIRST_ADDR_PAST_64BITS_MMIO` (512 GiB),
    /// which requires at least 40 bits of host physical address space.
    pub pmem_requires_40bit_pa: bool,
}

impl HypervisorCaps {
    pub const CLOUD_HYPERVISOR: Self = Self {
        supports_block_device_pmem: true,
        pmem_requires_40bit_pa: false,
    };

    pub const FIRECRACKER: Self = Self {
        supports_block_device_pmem: false,
        pmem_requires_40bit_pa: true,
    };
}

/// Concrete transport chosen for an EROFS image on a given host & hypervisor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedTransport {
    Pmem,
    VirtioBlk,
}

#[derive(Debug, thiserror::Error)]
pub enum ImageBootError {
    #[error("this node can't boot images from EROFS: it lacks mkfs.erofs or qarax-init")]
    Unavailable,
    #[error("failed to get the EROFS image: {0}")]
    Image(#[from] ErofsError),
    #[error("invalid EROFS image boot configuration: {0}")]
    InvalidConfig(String),
    #[error("failed to format ext4 upper disk at {path}: {detail}")]
    Ext4Format { path: String, detail: String },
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

    pub fn qarax_init(&self) -> &Path {
        &self.qarax_init
    }

    async fn write_initramfs(
        &self,
        initramfs: &Path,
        config: &OciImageConfigDetails,
        boot: &node::ImageBoot,
    ) -> Result<(), ImageBootError> {
        let init =
            tokio::fs::read(&self.qarax_init)
                .await
                .map_err(|source| ImageBootError::Io {
                    context: format!("read qarax-init at {}", self.qarax_init.display()),
                    source,
                })?;
        tokio::fs::write(initramfs, initramfs_archive(&init, config, boot))
            .await
            .map_err(|source| ImageBootError::Io {
                context: format!("write the initramfs {}", initramfs.display()),
                source,
            })?;
        Ok(())
    }

    /// Make `config` boot `config.image`: get its EROFS image (pinned against
    /// cache GC until the returned [`ImagePin`] is dropped), choose transport
    /// (`virtio-pmem` or `virtio-blk`), attach any persistent or ephemeral
    /// ext4 upper disk, write the VM's initramfs, and rewrite the kernel
    /// command line to match the final device layout.
    async fn boot(
        &self,
        caps: HypervisorCaps,
        config: &mut VmConfig,
        initramfs: &Path,
        ephemeral_upper_path: Option<&Path>,
    ) -> Result<ImagePin, ImageBootError> {
        let image_cfg = config
            .image
            .clone()
            .ok_or_else(|| ImageBootError::InvalidConfig("missing image boot config".into()))?;
        let cache = cache_registry(&image_cfg)?;

        let (image, pin) = self
            .images
            .import_pinned(&image_cfg.image_ref, cache.as_ref())
            .await?;
        let is_lazy = self.images.is_lazy(&image.digest).await;
        let requested =
            ErofsTransport::try_from(image_cfg.transport).unwrap_or(ErofsTransport::Auto);
        let phys_bits = host_phys_bits();
        let transport = select_transport(requested, caps, is_lazy, phys_bits)?;

        match transport {
            ResolvedTransport::Pmem => {
                if caps.supports_block_device_pmem {
                    self.images.booting(&image.digest);
                } else {
                    // Explicit pmem on Firecracker with a lazy image requires
                    // waiting for the regular file to finish downloading.
                    self.images.complete(&image.digest).await?;
                }
            }
            ResolvedTransport::VirtioBlk => {
                // Both Cloud Hypervisor and Firecracker open virtio-blk
                // backing paths as normal fds and support /dev/ublkbN directly.
                self.images.booting(&image.digest);
            }
        }

        self.write_initramfs(initramfs, &image.config, &image_cfg)
            .await?;

        config.payload.get_or_insert_default().initramfs = Some(initramfs.display().to_string());

        // Resolve upper disk BEFORE attaching any virtio-blk EROFS disk so all
        // user data disks and the upper disk keep identical `/dev/vdX` names
        // whether the EROFS image boots over `virtio-pmem` or `virtio-blk`.
        let upper_disk_id = if let Some(ref upper_id) = image_cfg.upper_disk_id {
            if !config.disks.iter().any(|d| d.id == *upper_id) {
                return Err(ImageBootError::InvalidConfig(format!(
                    "upper_disk_id '{upper_id}' was not found in VM disks"
                )));
            }
            Some(upper_id.clone())
        } else if let Some(size_bytes) = image_cfg.ephemeral_upper_size_bytes {
            if size_bytes <= 0 {
                return Err(ImageBootError::InvalidConfig(format!(
                    "ephemeral_upper_size_bytes must be positive, got {size_bytes}"
                )));
            }
            if let Some(upper_path) = ephemeral_upper_path {
                create_ext4_disk_file(upper_path, size_bytes, false).await?;
                config.disks.push(DiskConfig {
                    id: IMAGE_UPPER_DISK_ID.to_string(),
                    path: Some(upper_path.display().to_string()),
                    readonly: Some(false),
                    image_format: ImageFormat::Raw as i32,
                    ..Default::default()
                });
                Some(IMAGE_UPPER_DISK_ID.to_string())
            } else {
                None
            }
        } else {
            None
        };

        let upper_dev = upper_disk_id.as_deref().and_then(|id| {
            config
                .disks
                .iter()
                .position(|d| d.id == id)
                .map(|idx| format!("/dev/{}", virtio_disk_name(idx)))
        });

        let root_dev = match transport {
            ResolvedTransport::Pmem => {
                config.pmem.insert(
                    0,
                    PmemConfig {
                        id: IMAGE_PMEM_ID.to_string(),
                        path: image.path.display().to_string(),
                    },
                );
                "/dev/pmem0".to_string()
            }
            ResolvedTransport::VirtioBlk => {
                let image_idx = config.disks.len();
                let dev = format!("/dev/{}", virtio_disk_name(image_idx));
                info!(
                    vm_id = %config.vm_id,
                    digest = %image.digest,
                    device = %dev,
                    is_lazy,
                    phys_bits = ?phys_bits,
                    "Attaching EROFS image over virtio-blk"
                );
                // Append after user data and upper disks so existing `/dev/vdX`
                // device names never shift when `image_transport=auto` switches
                // between lazy virtio-blk and completed virtio-pmem across boots.
                config.disks.push(DiskConfig {
                    id: IMAGE_DISK_ID.to_string(),
                    path: Some(image.path.display().to_string()),
                    readonly: Some(true),
                    image_format: ImageFormat::Raw as i32,
                    ..Default::default()
                });
                dev
            }
        };

        let payload = config.payload.get_or_insert_default();
        let current = payload.cmdline.as_deref().unwrap_or_default();
        payload.cmdline = Some(rewrite_erofs_cmdline(
            current,
            transport,
            &root_dev,
            upper_dev.as_deref(),
        ));
        Ok(pin)
    }
}

/// Make `config` boot the image it names, if it names one, through
/// `image_boot`, which a node without `mkfs.erofs` or `qarax-init` lacks.
/// Returns an [`ImagePin`] that must be held until the VMM has opened the
/// image (and registered the VM so active-digest GC protection covers it).
pub async fn prepare(
    image_boot: Option<&ImageBoot>,
    caps: HypervisorCaps,
    config: &mut VmConfig,
    initramfs: &Path,
    ephemeral_upper_path: Option<&Path>,
) -> Result<Option<ImagePin>, ImageBootError> {
    if config.image.is_none() {
        return Ok(None);
    }
    image_boot
        .ok_or(ImageBootError::Unavailable)?
        .boot(caps, config, initramfs, ephemeral_upper_path)
        .await
        .map(Some)
}

/// Prepare a destination Cloud Hypervisor host for an incoming live migration
/// of an EROFS VM: ensure the pinned EROFS image is locally imported (pulling
/// from cache if needed), mark lazy boot active if backed by `ublk`, write the
/// per-VM initramfs so subsequent guest reboots work on the destination host,
/// and populate `config` for post-restart recovery.
pub async fn prepare_migration_destination(
    image_boot: Option<&ImageBoot>,
    config: &mut VmConfig,
    initramfs: &Path,
) -> Result<Option<ImagePin>, ImageBootError> {
    if config.image.is_none() {
        return Ok(None);
    }
    // Live migration rejects host-local ephemeral upper disks at plan time;
    // passing None ensures receive_migration never creates one.
    prepare(
        image_boot,
        HypervisorCaps::CLOUD_HYPERVISOR,
        config,
        initramfs,
        None,
    )
    .await
}

/// Have the image `config`'s VM runs from, if it runs from one, in this node's
/// cache, for the VM to be restored from a snapshot, and return the SHA-256 of
/// the image's bytes: a restored guest goes on reading the image it had.
pub async fn image_to_restore(
    image_boot: Option<&ImageBoot>,
    caps: HypervisorCaps,
    config: &VmConfig,
) -> Result<Option<String>, ImageBootError> {
    let Some(image_cfg) = &config.image else {
        return Ok(None);
    };
    let images = image_boot.ok_or(ImageBootError::Unavailable)?.images();
    let cache = cache_registry(image_cfg)?;
    let image = images.import(&image_cfg.image_ref, cache.as_ref()).await?;
    let mapped = config.pmem.iter().any(|pmem| pmem.id == IMAGE_PMEM_ID);
    if mapped && !caps.supports_block_device_pmem {
        images.complete(&image.digest).await?;
    }
    Ok(Some(image.image_sha256))
}

fn cache_registry(image: &node::ImageBoot) -> Result<Option<CacheRegistry>, ImageBootError> {
    image
        .cache_registry
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(CacheRegistry::parse)
        .transpose()
        .map_err(|e| ImageBootError::InvalidConfig(format!("invalid cache_registry: {e}")))
}

/// Select concrete EROFS transport given user preference, hypervisor caps,
/// whether the local image is currently a lazy `ublk` device, and host
/// physical address width.
pub fn select_transport(
    requested: ErofsTransport,
    caps: HypervisorCaps,
    is_lazy: bool,
    phys_bits: Option<u32>,
) -> Result<ResolvedTransport, ImageBootError> {
    match requested {
        ErofsTransport::VirtioBlk => Ok(ResolvedTransport::VirtioBlk),
        ErofsTransport::Pmem => {
            if caps.pmem_requires_40bit_pa && phys_bits.is_some_and(|bits| bits < 40) {
                return Err(ImageBootError::InvalidConfig(format!(
                    "virtio-pmem on Firecracker requires >= 40-bit host physical addressing \
                     (this host has {} bits); use image_transport=auto or virtio_blk",
                    phys_bits.unwrap_or_default()
                )));
            }
            Ok(ResolvedTransport::Pmem)
        }
        ErofsTransport::Auto => {
            if (!caps.supports_block_device_pmem && is_lazy)
                || (caps.pmem_requires_40bit_pa && phys_bits.is_some_and(|bits| bits < 40))
            {
                Ok(ResolvedTransport::VirtioBlk)
            } else {
                Ok(ResolvedTransport::Pmem)
            }
        }
    }
}

/// Return the Linux `virtio-blk` device name for a 0-based disk index
/// (`0 -> "vda"`, `25 -> "vdz"`, `26 -> "vdaa"`).
pub fn virtio_disk_name(mut index: usize) -> String {
    let mut suffix = Vec::new();
    loop {
        suffix.push(b'a' + (index % 26) as u8);
        if index < 26 {
            break;
        }
        index = index / 26 - 1;
    }
    suffix.reverse();
    format!("vd{}", String::from_utf8(suffix).expect("ascii letters"))
}

/// Rewrite an EROFS VM's kernel command line for the resolved root transport,
/// root block/pmem device path, and optional disk-backed overlay upper device.
pub fn rewrite_erofs_cmdline(
    cmdline: &str,
    transport: ResolvedTransport,
    root_dev: &str,
    upper_dev: Option<&str>,
) -> String {
    let mut tokens: Vec<String> = cmdline
        .split_whitespace()
        .filter(|tok| {
            !tok.starts_with("root=")
                && !tok.starts_with("rootfstype=")
                && !tok.starts_with("rootflags=")
                && !tok.starts_with("qarax.upper=")
                && !tok.starts_with("qarax.upper_fstype=")
        })
        .map(str::to_string)
        .collect();

    tokens.push(format!("root={root_dev}"));
    tokens.push("rootfstype=erofs".to_string());
    if transport == ResolvedTransport::Pmem {
        tokens.push("rootflags=dax=always".to_string());
    }
    if let Some(dev) = upper_dev {
        tokens.push(format!("qarax.upper={dev}"));
    }
    tokens.join(" ")
}

/// Host physical address width from `/proc/cpuinfo` on x86_64 (e.g. 39, 46, 48).
/// Returns `None` on architectures or kernels that do not report `address sizes`.
fn host_phys_bits() -> Option<u32> {
    let content = std::fs::read_to_string("/proc/cpuinfo").ok()?;
    parse_cpuinfo_phys_bits(&content)
}

fn parse_cpuinfo_phys_bits(cpuinfo: &str) -> Option<u32> {
    for line in cpuinfo.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        if key.trim() == "address sizes" {
            let first = value.split_whitespace().next()?;
            if let Ok(bits) = first.parse::<u32>() {
                return Some(bits);
            }
        }
    }
    None
}

/// Create a raw file of `size_bytes` at `path` (sparse unless `preallocate` is
/// set) and format it as an ext4 filesystem completely in userspace via `mke2fs`.
pub async fn create_ext4_disk_file(
    path: &Path,
    size_bytes: i64,
    preallocate: bool,
) -> Result<(), ImageBootError> {
    if size_bytes <= 0 {
        return Err(ImageBootError::InvalidConfig(format!(
            "disk size must be positive, got {size_bytes}"
        )));
    }
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|source| ImageBootError::Io {
                context: format!("create directory {}", parent.display()),
                source,
            })?;
    }

    let file = tokio::fs::File::create(path)
        .await
        .map_err(|source| ImageBootError::Io {
            context: format!("create disk file {}", path.display()),
            source,
        })?;
    let std_file = file.into_std().await;
    let path_owned = path.to_path_buf();
    tokio::task::spawn_blocking(move || -> Result<(), std::io::Error> {
        if preallocate {
            use nix::fcntl::{FallocateFlags, fallocate};
            match fallocate(&std_file, FallocateFlags::empty(), 0, size_bytes) {
                Ok(()) => return Ok(()),
                Err(e) => warn!(
                    path = %path_owned.display(),
                    error = %e,
                    "fallocate failed while creating ext4 disk, falling back to sparse"
                ),
            }
        }
        std_file.set_len(size_bytes as u64)?;
        Ok(())
    })
    .await
    .map_err(|e| ImageBootError::Io {
        context: format!("size disk file {}", path.display()),
        source: std::io::Error::other(e.to_string()),
    })?
    .map_err(|source| ImageBootError::Io {
        context: format!("size disk file {}", path.display()),
        source,
    })?;

    let output = Command::new("mke2fs")
        .args(["-t", "ext4", "-F", "-q"])
        .arg(path)
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|source| ImageBootError::Io {
            context: format!("run mke2fs on {}", path.display()),
            source,
        })?;
    if !output.status.success() {
        let _ = tokio::fs::remove_file(path).await;
        return Err(ImageBootError::Ext4Format {
            path: path.display().to_string(),
            detail: format!(
                "{}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        });
    }
    Ok(())
}

/// The manifest digests (`sha256:<hex>`) of the images the VMs of `managers`
/// run from, which the cache has to keep. A suspended VM is one of them: its
/// guest reads on from that very image once it wakes.
pub async fn images_in_use(managers: &[Arc<dyn VmmManager>]) -> Result<HashSet<String>, VmmError> {
    let mut configs = Vec::new();
    for manager in managers {
        let live = async || {
            let vms = manager.list_vms().await;
            vms.into_iter().filter_map(|vm| vm.config)
        };
        configs.extend(live().await);
        for vm_id in manager.suspended_vms().await? {
            let path = manager.suspended_vm(&vm_id).config;
            let config = match tokio::fs::read(&path).await {
                // Being deleted, and it can't wake without.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                config => config.map_err(|e| {
                    VmmError::ProcessError(format!("Failed to read {}: {e}", path.display()))
                })?,
            };
            configs.push(VmConfig::decode(config.as_slice()).map_err(|e| {
                VmmError::InvalidConfig(format!("Failed to decode {}: {e}", path.display()))
            })?);
        }
        // Again, for one that woke before the suspended were listed.
        configs.extend(live().await);
    }
    Ok(configs.iter().filter_map(active_erofs_digest).collect())
}

/// Extract the manifest digest (`sha256:<hex>`) from an EROFS `VmConfig` if
/// present (either from `config.image.image_ref` or from the `.erofs` filename).
fn active_erofs_digest(config: &VmConfig) -> Option<String> {
    if let Some(image) = &config.image
        && let Some((_, digest)) = image.image_ref.rsplit_once('@')
        && digest.starts_with("sha256:")
    {
        return Some(digest.to_string());
    }
    let paths = config
        .pmem
        .iter()
        .map(|p| p.path.as_str())
        .chain(config.disks.iter().filter_map(|d| d.path.as_deref()));
    for path in paths {
        if let Some(name) = Path::new(path).file_name().and_then(|n| n.to_str())
            && let Some(hex) = name
                .strip_prefix("sha256-")
                .and_then(|s| s.strip_suffix(".erofs"))
        {
            return Some(format!("sha256:{hex}"));
        }
    }
    None
}

/// A newc cpio archive, the format the kernel unpacks an initramfs from:
/// `init` as /init, the image's `config` and what `boot` adds to it as the
/// /.qarax-config.json qarax-init reads, and the directories it mounts /dev,
/// /proc and /sys on.
fn initramfs_archive(
    init: &[u8],
    config: &OciImageConfigDetails,
    boot: &node::ImageBoot,
) -> Vec<u8> {
    let config = config.qarax_init_config(boot).to_string();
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
    use std::time::Duration;

    use crate::cloud_hypervisor::VmManager;
    use crate::firecracker::FirecrackerManager;
    use crate::storage::StorageBackendRegistry;

    /// A suspended VM's image is in use on either hypervisor, though the VM is
    /// none of the manager's: the cache would evict it otherwise, and the VM
    /// couldn't wake. The config a VM left when it moved to another host uses
    /// nothing.
    #[tokio::test]
    async fn the_images_of_suspended_vms_are_in_use() {
        let runtime = tempfile::tempdir().unwrap();
        let second = Duration::from_secs(1);
        let managers: [Arc<dyn VmmManager>; 2] = [
            Arc::new(VmManager::with_storage(
                runtime.path(),
                "/bin/true",
                StorageBackendRegistry::new(),
                None,
                second,
                None,
            )),
            Arc::new(FirecrackerManager::new(
                runtime.path(),
                "/bin/true",
                second,
                None,
            )),
        ];
        let digests = ["11", "22"].map(|byte| format!("sha256:{}", byte.repeat(32)));
        let mut snapshots = Vec::new();
        for (manager, digest) in managers.iter().zip(&digests) {
            let vm_id = uuid::Uuid::new_v4().to_string();
            let vm = manager.suspended_vm(&vm_id);
            let config = VmConfig {
                vm_id,
                image: Some(node::ImageBoot {
                    image_ref: format!("registry.invalid/app@{digest}"),
                    ..Default::default()
                }),
                ..Default::default()
            };
            std::fs::write(&vm.config, config.encode_to_vec()).unwrap();
            std::fs::create_dir(&vm.snapshot).unwrap();
            snapshots.push(vm.snapshot);
        }

        assert_eq!(
            images_in_use(&managers).await.unwrap(),
            HashSet::from(digests.clone())
        );

        std::fs::remove_dir(&snapshots[0]).unwrap();
        assert_eq!(
            images_in_use(&managers).await.unwrap(),
            HashSet::from([digests[1].clone()])
        );
    }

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
            user: Some("app:staff".to_string()),
        };
        let boot = node::ImageBoot {
            env: [("API_KEY".to_string(), "placeholder".to_string())].into(),
            trusted_ca: Some("a certificate".to_string()),
            ..Default::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("initramfs.cpio");
        std::fs::write(&archive, initramfs_archive(init, &config, &boot)).unwrap();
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
                "env": ["PATH=/usr/bin", "API_KEY=placeholder"],
                "working_dir": "/app",
                "user": "app:staff",
                "trusted_ca": "a certificate",
            })
        );
        for dir in ["dev", "proc", "sys"] {
            assert!(root.join(dir).is_dir(), "{dir} is missing");
        }
    }

    #[test]
    fn transport_auto_selects_virtio_blk_for_firecracker_lazy_or_narrow_pa() {
        // Cloud Hypervisor always prefers pmem under Auto, even on 39-bit PA or lazy ublk.
        assert_eq!(
            select_transport(
                ErofsTransport::Auto,
                HypervisorCaps::CLOUD_HYPERVISOR,
                true,
                Some(39)
            )
            .unwrap(),
            ResolvedTransport::Pmem
        );
        // Firecracker with >=40-bit PA and local file prefers pmem.
        assert_eq!(
            select_transport(
                ErofsTransport::Auto,
                HypervisorCaps::FIRECRACKER,
                false,
                Some(46)
            )
            .unwrap(),
            ResolvedTransport::Pmem
        );
        // Firecracker with lazy ublk falls back to virtio-blk.
        assert_eq!(
            select_transport(
                ErofsTransport::Auto,
                HypervisorCaps::FIRECRACKER,
                true,
                Some(46)
            )
            .unwrap(),
            ResolvedTransport::VirtioBlk
        );
        // Firecracker on 39-bit PA falls back to virtio-blk under Auto...
        assert_eq!(
            select_transport(
                ErofsTransport::Auto,
                HypervisorCaps::FIRECRACKER,
                false,
                Some(39)
            )
            .unwrap(),
            ResolvedTransport::VirtioBlk
        );
        // ...and rejects explicit Pmem with a clear error.
        assert!(matches!(
            select_transport(
                ErofsTransport::Pmem,
                HypervisorCaps::FIRECRACKER,
                false,
                Some(39)
            ),
            Err(ImageBootError::InvalidConfig(_))
        ));
        // Explicit VirtioBlk works everywhere.
        assert_eq!(
            select_transport(
                ErofsTransport::VirtioBlk,
                HypervisorCaps::CLOUD_HYPERVISOR,
                false,
                Some(48)
            )
            .unwrap(),
            ResolvedTransport::VirtioBlk
        );
    }

    #[test]
    fn cmdline_rewrite_sets_transport_and_upper_device_cleanly() {
        let base = "console=ttyS0 root=/dev/pmem0 rootfstype=erofs rootflags=dax=always net.ifnames=0 ip=10.0.0.2::10.0.0.1:255.255.255.0::eth0:off";
        assert_eq!(
            rewrite_erofs_cmdline(
                base,
                ResolvedTransport::Pmem,
                "/dev/pmem0",
                Some("/dev/vda")
            ),
            "console=ttyS0 net.ifnames=0 ip=10.0.0.2::10.0.0.1:255.255.255.0::eth0:off root=/dev/pmem0 rootfstype=erofs rootflags=dax=always qarax.upper=/dev/vda"
        );
        assert_eq!(
            rewrite_erofs_cmdline(
                base,
                ResolvedTransport::VirtioBlk,
                "/dev/vdc",
                Some("/dev/vdb")
            ),
            "console=ttyS0 net.ifnames=0 ip=10.0.0.2::10.0.0.1:255.255.255.0::eth0:off root=/dev/vdc rootfstype=erofs qarax.upper=/dev/vdb"
        );
        assert_eq!(
            rewrite_erofs_cmdline(base, ResolvedTransport::VirtioBlk, "/dev/vda", None),
            "console=ttyS0 net.ifnames=0 ip=10.0.0.2::10.0.0.1:255.255.255.0::eth0:off root=/dev/vda rootfstype=erofs"
        );
    }

    #[tokio::test]
    async fn virtio_blk_transport_appends_image_disk_so_existing_disk_names_stay_stable() {
        use std::sync::Arc;

        use crate::erofs::ErofsImages;
        use crate::rpc::node::{ImageBoot as ProtoImageBoot, PayloadConfig};

        let dir = tempfile::tempdir().unwrap();
        let hex = "ef".repeat(32);
        std::fs::write(
            dir.path().join(format!("sha256-{hex}.json")),
            r#"{"Cmd":["/bin/sh"]}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join(format!("sha256-{hex}.erofs")),
            vec![0u8; 2 * 1024 * 1024],
        )
        .unwrap();
        let fake_init = dir.path().join("qarax-init");
        std::fs::write(&fake_init, b"init").unwrap();

        let images = Arc::new(ErofsImages::new(
            dir.path().to_path_buf(),
            PathBuf::from("mkfs.erofs"),
            Vec::new(),
            None,
        ));
        let boot = ImageBoot::new(images, fake_init);

        let make_cfg = |transport: ErofsTransport| VmConfig {
            vm_id: "vm-disk-stability".into(),
            payload: Some(PayloadConfig {
                cmdline: Some("console=ttyS0".into()),
                ..Default::default()
            }),
            disks: vec![
                DiskConfig {
                    id: "data0".into(),
                    path: Some("/var/lib/qarax/data0.raw".into()),
                    ..Default::default()
                },
                DiskConfig {
                    id: IMAGE_UPPER_DISK_ID.into(),
                    path: Some("/var/lib/qarax/upper.raw".into()),
                    ..Default::default()
                },
            ],
            image: Some(ProtoImageBoot {
                image_ref: format!("registry.invalid/app@sha256:{hex}"),
                transport: transport as i32,
                upper_disk_id: Some(IMAGE_UPPER_DISK_ID.into()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let mut pmem_cfg = make_cfg(ErofsTransport::Pmem);
        let _pin1 = prepare(
            Some(&boot),
            HypervisorCaps::CLOUD_HYPERVISOR,
            &mut pmem_cfg,
            &dir.path().join("initramfs-pmem"),
            None,
        )
        .await
        .unwrap()
        .unwrap();

        let mut blk_cfg = make_cfg(ErofsTransport::VirtioBlk);
        let _pin2 = prepare(
            Some(&boot),
            HypervisorCaps::FIRECRACKER,
            &mut blk_cfg,
            &dir.path().join("initramfs-blk"),
            None,
        )
        .await
        .unwrap()
        .unwrap();

        // In BOTH transports, data0 is index 0 (/dev/vda) and image_upper is index 1 (/dev/vdb).
        assert_eq!(pmem_cfg.disks[0].id, "data0");
        assert_eq!(pmem_cfg.disks[1].id, IMAGE_UPPER_DISK_ID);
        assert_eq!(blk_cfg.disks[0].id, "data0");
        assert_eq!(blk_cfg.disks[1].id, IMAGE_UPPER_DISK_ID);
        assert_eq!(blk_cfg.disks[2].id, IMAGE_DISK_ID);

        let pmem_cmd = pmem_cfg.payload.unwrap().cmdline.unwrap();
        let blk_cmd = blk_cfg.payload.unwrap().cmdline.unwrap();
        assert!(pmem_cmd.contains("root=/dev/pmem0"));
        assert!(pmem_cmd.contains("qarax.upper=/dev/vdb"));
        assert!(blk_cmd.contains("root=/dev/vdc"));
        assert!(blk_cmd.contains("qarax.upper=/dev/vdb"));
    }

    #[test]
    fn virtio_disk_naming_matches_linux_driver() {
        assert_eq!(virtio_disk_name(0), "vda");
        assert_eq!(virtio_disk_name(1), "vdb");
        assert_eq!(virtio_disk_name(25), "vdz");
        assert_eq!(virtio_disk_name(26), "vdaa");
        assert_eq!(virtio_disk_name(27), "vdab");
    }

    #[test]
    fn parse_cpuinfo_phys_bits_reads_x86_address_sizes() {
        let cpuinfo = "processor\t: 0\nmodel name\t: Intel\naddress sizes\t: 39 bits physical, 48 bits virtual\n";
        assert_eq!(parse_cpuinfo_phys_bits(cpuinfo), Some(39));
        assert_eq!(parse_cpuinfo_phys_bits("processor : 0\n"), None);
    }

    #[tokio::test]
    async fn create_ext4_disk_file_writes_valid_ext4_superblock() {
        let dir = tempfile::tempdir().unwrap();
        let disk = dir.path().join("upper.raw");
        create_ext4_disk_file(&disk, 16 * 1024 * 1024, false)
            .await
            .unwrap();
        let bytes = std::fs::read(&disk).unwrap();
        assert_eq!(bytes.len(), 16 * 1024 * 1024);
        // ext4 superblock magic 0xEF53 sits at byte offset 1024 + 56 (little-endian).
        assert_eq!(&bytes[1024 + 56..1024 + 58], &[0x53, 0xEF]);
    }
}
