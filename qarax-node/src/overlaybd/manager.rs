//! OverlayBD manager for lazy block-level OCI image loading.
//!
//! This module manages the lifecycle of OverlayBD block devices:
//! - Copying OCI images to the local registry via `oci-client`
//! - Converting the copied image to OverlayBD format via `convertor`
//! - Mounting images as block devices via overlaybd-tcmu + tcm_loop loopback
//! - Unmounting by tearing down the loopback fabric and TCMU backstore

use std::collections::HashMap;
use std::collections::HashSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use nix::errno::Errno;
use nix::fcntl::OFlag;
use oci_client::Reference;
use oci_client::client::{Client, ClientConfig, ClientProtocol, Config, ImageLayer};
use oci_client::errors::{OciDistributionError, OciErrorCode};
use oci_client::manifest::{OciDescriptor, OciImageManifest};
use oci_client::secrets::RegistryAuth;
use thiserror::Error;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tracing::{info, warn};
use uuid::Uuid;

use crate::image_preflight::{
    PreflightCheckResult, architecture_check, boot_mode_check, guest_command_check,
};
use crate::oci_config::{OciImageConfig, OciImageConfigDetails};

/// Path to the overlaybd-create binary installed by the overlaybd RPM.
const OVERLAYBD_CREATE: &str = "/opt/overlaybd/bin/overlaybd-create";
/// Path to the overlaybd-commit binary, which seals a writable layer.
const OVERLAYBD_COMMIT: &str = "/opt/overlaybd/bin/overlaybd-commit";

/// Virtual disk size presented to Cloud Hypervisor (sparse, so barely uses space).
const DISK_SIZE_GB: u64 = 64;
const DISK_SIZE_BYTES: u64 = DISK_SIZE_GB * 1024 * 1024 * 1024;

/// How long a mount waits for overlaybd-tcmu to open a device, and for the
/// kernel to make its SCSI disk and let go of it, and how often it looks.
/// Each takes some milliseconds.
const MOUNT_WAIT: Duration = Duration::from_secs(10);
const MOUNT_POLL_INTERVAL: Duration = Duration::from_millis(5);

/// How long an import waits out a source registry's rate limit, and its first
/// pause, which doubles each time the registry refuses again. Anonymous pulls
/// from public.ecr.aws are refused after a few a second.
const RATE_LIMIT_WAIT: Duration = Duration::from_secs(30);
const RATE_LIMIT_FIRST_PAUSE: Duration = Duration::from_millis(500);

#[derive(Debug, Error)]
pub enum OverlayBdError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("OCI registry error: {0}")]
    OciError(String),

    #[error("convertor failed: {0}")]
    ConvertorFailed(String),

    #[error("Mount timed out waiting for TCMU device to become LIVE")]
    MountTimeout,

    #[error("Mount failed: {0}")]
    MountFailed(String),

    #[error("Invalid image reference: {0}")]
    InvalidImageRef(String),

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Normalize a registry URL to a bare host[:port] string.
fn registry_host(url: &str) -> String {
    url.trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_string()
}

/// Represents a successfully mounted OverlayBD block device.
#[derive(Debug, Clone)]
pub struct MountedDevice {
    /// Host block device path inside the container, e.g. "/dev/sdb"
    pub device_path: String,
    /// Per-VM config directory (removed on unmount)
    pub config_dir: PathBuf,
    /// TCMU backstore name in configfs (derived from vm_id)
    tcmu_name: String,
    /// Loopback target WWN in configfs (derived from vm_id)
    wwn: String,
}

/// A VM's writable layer as it was when the VM was forked, with the layers
/// it stacked on: each fork of the VM stacks a writable layer of its own on
/// both. Sealed (read-only) before a fork mounts it. Its files go with it:
/// each fork that got a disk on it has its own link to the layer.
#[derive(Debug)]
pub struct FrozenUpper {
    /// In the cache dir, on the forks' filesystem (for reflinks and links).
    dir: PathBuf,
    data: PathBuf,
    index: PathBuf,
    /// The source's TCMU config's `repoBlobUrl` and `lowers`.
    repo_blob_url: serde_json::Value,
    lowers: Vec<serde_json::Value>,
}

impl Drop for FrozenUpper {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.dir) {
            warn!(
                "Failed to remove frozen upper layer {}: {}",
                self.dir.display(),
                e
            );
        }
    }
}

/// What names a frozen layer's directory in the cache dir: `<vm>.fork-<uuid>`.
const FROZEN_INFIX: &str = ".fork-";

/// Manages OverlayBD block devices for VMs.
pub struct OverlayBdManager {
    /// Path to the `convertor` binary (from accelerated-container-image)
    convertor_binary: PathBuf,
    /// Base cache directory, default: /var/lib/qarax/overlaybd/
    cache_dir: PathBuf,
    /// Currently mounted devices, keyed by VM ID
    mounts: Arc<Mutex<HashMap<String, MountedDevice>>>,
    /// Held from listing the existing sd* devices until the new one is found.
    /// The new device is identified as "the sd* that wasn't there before", so
    /// two mounts in flight at once would otherwise both claim whichever
    /// device appeared first, and the second VM fails to lock its disk.
    device_discovery: Mutex<()>,
    /// A lock per image being imported, by the conversion it makes.
    imports: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    clients: RegistryClients,
}

impl OverlayBdManager {
    /// `insecure_registries` are the registries to pull images from over
    /// plain HTTP besides those on localhost or 127.0.0.1.
    pub fn new(
        convertor_binary: impl Into<PathBuf>,
        cache_dir: impl Into<PathBuf>,
        insecure_registries: Vec<String>,
    ) -> Self {
        let convertor_binary = convertor_binary.into();
        let cache_dir = cache_dir.into();
        info!(
            "OverlayBdManager initialized: convertor={}, cache_dir={}",
            convertor_binary.display(),
            cache_dir.display()
        );
        Self {
            convertor_binary,
            cache_dir,
            mounts: Arc::new(Mutex::new(HashMap::new())),
            device_discovery: Mutex::new(()),
            imports: Mutex::default(),
            clients: RegistryClients::new(insecure_registries),
        }
    }

    /// Import an OCI image into the local registry in OverlayBD format.
    ///
    /// The conversion is named by the digest of the manifest the image's
    /// reference names now (see [`Conversion`]), so an image this registry
    /// already has a conversion of is neither copied nor converted again, and
    /// a tag that moved upstream gets a conversion of its own.
    ///
    /// A request the source registry refuses for its rate limit is made
    /// again after a pause (see [`rate_limited`]).
    pub async fn import_image(
        &self,
        image_ref: &str,
        registry_url: &str,
    ) -> Result<ImportedImage, OverlayBdError> {
        let source = Reference::try_from(image_ref)
            .map_err(|e| OverlayBdError::InvalidImageRef(e.to_string()))?;
        let mirror_ref = build_target_ref(image_ref, registry_url)?;

        let client = self
            .clients
            .get(&source, vec![registry_host(registry_url)])
            .await;

        let (manifest, digest) =
            rate_limited(|| client.pull_image_manifest(&source, &RegistryAuth::Anonymous))
                .await
                .map_err(|e| OverlayBdError::OciError(e.to_string()))?;
        let conversion = Conversion::of(&mirror_ref, &digest)?;
        let target_ref = conversion.output_ref();

        // Two imports of one image at once (a template's pool filling up) would
        // both convert it; the second waits for the first and finds its
        // conversion instead.
        let import = self
            .imports
            .lock()
            .await
            .entry(target_ref.clone())
            .or_default()
            .clone();
        let _import = import.lock().await;

        if manifest_exists(&client, &target_ref).await? {
            info!(
                "{} ({}) is already in OverlayBD format as {}",
                image_ref, digest, target_ref
            );
        } else {
            let input_ref = conversion.input_ref();
            info!(
                "Copying OCI image {} ({}) → {}",
                image_ref, digest, input_ref
            );
            Self::copy_image(&client, &source, manifest, &input_ref).await?;
            info!(
                "Converting {} to OverlayBD format as {}",
                input_ref, target_ref
            );
            self.convert_to_overlaybd(&conversion).await?;
        }

        let (converted_digest, size_bytes) = manifest_digest_and_size(&client, &target_ref).await?;
        let imported = ImportedImage {
            image_ref: conversion.pinned_ref(&converted_digest),
            digest: converted_digest,
            size_bytes,
        };
        info!(
            "OverlayBD image ready: {} ({} bytes)",
            imported.image_ref, imported.size_bytes
        );
        Ok(imported)
    }

    /// Copy the image `manifest` describes from `source`'s registry to
    /// `target`, pulling its layers concurrently.
    async fn copy_image(
        client: &Client,
        source: &Reference,
        manifest: OciImageManifest,
        target: &str,
    ) -> Result<(), OverlayBdError> {
        let target_ref = Reference::try_from(target)
            .map_err(|e| OverlayBdError::InvalidImageRef(e.to_string()))?;

        let config_data = rate_limited(|| pull_blob(client, source, &manifest.config))
            .await
            .map_err(|e| OverlayBdError::OciError(e.to_string()))?;

        let config = Config {
            data: config_data.into(),
            media_type: manifest.config.media_type.clone(),
            annotations: manifest.config.annotations.clone(),
        };

        let image_layers =
            futures::future::try_join_all(manifest.layers.iter().map(|layer_desc| async move {
                let buf = rate_limited(|| pull_blob(client, source, layer_desc))
                    .await
                    .map_err(|e| OverlayBdError::OciError(e.to_string()))?;
                info!(
                    "Pulled layer {} ({} bytes)",
                    &layer_desc.digest[..std::cmp::min(16, layer_desc.digest.len())],
                    buf.len()
                );
                Ok::<_, OverlayBdError>(ImageLayer {
                    data: buf.into(),
                    media_type: layer_desc.media_type.clone(),
                    annotations: layer_desc.annotations.clone(),
                })
            }))
            .await?;

        client
            .push(
                &target_ref,
                &image_layers,
                config,
                &RegistryAuth::Anonymous,
                Some(manifest),
            )
            .await
            .map_err(|e| OverlayBdError::OciError(e.to_string()))?;

        info!("Copied OCI image to {}", target);
        Ok(())
    }

    /// Run the convertor for `conversion`.
    async fn convert_to_overlaybd(&self, conversion: &Conversion) -> Result<(), OverlayBdError> {
        let output = tokio::process::Command::new(&self.convertor_binary)
            .args([
                "--repository",
                &conversion.repository,
                "--input-tag",
                &conversion.input_tag,
                "--overlaybd",
                &conversion.output_tag,
                "--plain",
            ])
            .output()
            .await
            .map_err(|e| {
                OverlayBdError::ConvertorFailed(format!("failed to spawn convertor: {}", e))
            })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            return Err(OverlayBdError::ConvertorFailed(format!(
                "convertor exited with {}\nstdout: {}\nstderr: {}",
                output.status, stdout, stderr
            )));
        }

        Ok(())
    }

    /// Mount an OverlayBD image as a block device for the given VM.
    ///
    /// Full flow:
    ///   1. Create writable upper layer files via `overlaybd-create`
    ///   2. Write the overlaybd TCMU config.json
    ///   3. Create a TCMU backstore in configfs and enable it
    ///   4. Wait for overlaybd-tcmu daemon to reach LIVE state
    ///   5. Create a tcm_loop loopback fabric target backed by the TCMU backstore
    ///   6. Find the resulting SCSI block device, create its node in /dev/, return it
    pub async fn mount(
        &self,
        vm_id: &str,
        image_ref: &str,
        registry_url: &str,
        upper_data_path: Option<&str>,
        upper_index_path: Option<&str>,
    ) -> Result<MountedDevice, OverlayBdError> {
        let config_dir = self.cache_dir.join(vm_id);
        tokio::fs::create_dir_all(&config_dir).await.map_err(|e| {
            OverlayBdError::MountFailed(format!("create cache dir {}: {}", config_dir.display(), e))
        })?;

        // Use caller-supplied persistent paths when provided; otherwise fall
        // back to ephemeral paths inside the config_dir (deleted on unmount).
        let upper_index = upper_index_path
            .map(PathBuf::from)
            .unwrap_or_else(|| config_dir.join("upper.index"));
        let upper_data = upper_data_path
            .map(PathBuf::from)
            .unwrap_or_else(|| config_dir.join("upper.data"));

        let repo_blob_url = repo_blob_url(image_ref, registry_url)?;

        // 1. Create the writable upper layer (idempotent: skip if already exists).
        if !upper_data.exists() {
            // For persistent upper layers the parent directory (pool path) may
            // not exist yet on this host — create it if needed.
            if let Some(parent) = upper_data.parent() {
                tokio::fs::create_dir_all(parent).await.map_err(|e| {
                    OverlayBdError::MountFailed(format!(
                        "create upper layer dir {}: {}",
                        parent.display(),
                        e
                    ))
                })?;
            }
            Self::create_upper(vm_id, &upper_data, &upper_index).await?;
        }

        // 2. The TCMU config. Fetch the manifest to build the lowers array
        //    (OverlayBD layer descriptors): overlaybd-tcmu needs these to
        //    lazy-fetch image data from the registry.
        let lowers = self.fetch_lowers(image_ref, registry_url).await?;
        self.attach(
            vm_id,
            &config_dir,
            serde_json::json!({
                "repoBlobUrl": repo_blob_url,
                "lowers": lowers,
                "upper": {
                    "index": upper_index.to_string_lossy(),
                    "data":  upper_data.to_string_lossy()
                },
            }),
        )
        .await
    }

    /// Create an empty writable upper layer at `data` and `index`.
    async fn create_upper(vm_id: &str, data: &Path, index: &Path) -> Result<(), OverlayBdError> {
        info!(
            "Creating OverlayBD upper layer for VM {} ({} GB sparse)",
            vm_id, DISK_SIZE_GB
        );
        let out = tokio::process::Command::new(OVERLAYBD_CREATE)
            .args([
                data.to_str().unwrap_or(""),
                index.to_str().unwrap_or(""),
                &DISK_SIZE_GB.to_string(),
            ])
            .output()
            .await
            .map_err(|e| {
                OverlayBdError::MountFailed(format!("exec {}: {}", OVERLAYBD_CREATE, e))
            })?;
        if !out.status.success() {
            return Err(OverlayBdError::MountFailed(format!(
                "overlaybd-create failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(())
    }

    /// Write `config` as `vm_id`'s TCMU config, in `config_dir`, and present
    /// it as a block device through a TCMU backstore and a tcm_loop LUN.
    async fn attach(
        &self,
        vm_id: &str,
        config_dir: &Path,
        mut config_json: serde_json::Value,
    ) -> Result<MountedDevice, OverlayBdError> {
        let config_file = config_dir.join("config.json");
        config_json["resultFile"] = config_dir.join("result").to_string_lossy().into();
        tokio::fs::write(&config_file, serde_json::to_string_pretty(&config_json)?)
            .await
            .map_err(|e| {
                OverlayBdError::MountFailed(format!(
                    "write config {}: {}",
                    config_file.display(),
                    e
                ))
            })?;

        info!(
            "Wrote OverlayBD TCMU config for VM {} at {}",
            vm_id,
            config_file.display()
        );

        // 3. Create the TCMU backstore in configfs.
        //    Names are derived deterministically from vm_id so they survive restart.
        let (tcmu_name, wwn) = Self::vm_tcmu_names(vm_id);

        let tcmu_base = PathBuf::from("/sys/kernel/config/target/core/user_1");
        let tcmu_dir = tcmu_base.join(&tcmu_name);

        // Ensure the TCMU handler directory exists in configfs (not auto-created
        // by the kernel module — must be mkdir'd to register the handler).
        if !tcmu_base.exists() {
            tokio::fs::create_dir(&tcmu_base).await.map_err(|e| {
                OverlayBdError::MountFailed(format!(
                    "create TCMU handler dir {}: {}",
                    tcmu_base.display(),
                    e
                ))
            })?;
        }

        // A device under these names is a leftover: a mount is only ever for an
        // id with no device (a VM the node is adding, a preflight or commit),
        // so it was left by a failed attempt, or by a VM that died with the
        // node, whose LUN still links its backstore.
        if Self::remove_tcmu_device(&tcmu_name, &wwn).await {
            info!("Removed a stale OverlayBD device of VM {}", vm_id);
        }

        tokio::fs::create_dir(&tcmu_dir).await.map_err(|e| {
            OverlayBdError::MountFailed(format!(
                "create TCMU backstore dir {}: {}",
                tcmu_dir.display(),
                e
            ))
        })?;

        self.wait_for_tcmu_control_files(&tcmu_dir).await?;

        // A serial of its own, so the disk has a SCSI identity of its own:
        // without one every OverlayBD disk reports the same, and a node's
        // multipathd takes two disks that exist at once (a fork's, two image
        // VMs') for paths to one LUN, holds them in a device-mapper map, and
        // claims every later one. Before the LUN is exported, which locks it.
        tokio::fs::write(tcmu_dir.join("wwn").join("vpd_unit_serial"), vm_id)
            .await
            .map_err(|e| {
                OverlayBdError::MountFailed(format!(
                    "write TCMU unit serial for VM {}: {}",
                    vm_id, e
                ))
            })?;

        let dev_config = format!(
            "dev_config=overlaybd/{},dev_size={},dev_max_sectors=128",
            config_file.display(),
            DISK_SIZE_BYTES
        );
        tokio::fs::write(tcmu_dir.join("control"), &dev_config)
            .await
            .map_err(|e| {
                OverlayBdError::MountFailed(format!(
                    "write TCMU control {}: {}",
                    tcmu_dir.join("control").display(),
                    e
                ))
            })?;

        tokio::fs::write(tcmu_dir.join("enable"), "1\n")
            .await
            .map_err(|e| {
                OverlayBdError::MountFailed(format!(
                    "write TCMU enable {}: {}",
                    tcmu_dir.join("enable").display(),
                    e
                ))
            })?;

        info!(
            "TCMU backstore '{}' enabled with config: {}",
            tcmu_name, dev_config
        );

        // 4. Wait for overlaybd-tcmu daemon to open the device.
        //    The TCMU backstore stays in DEACTIVATED state until a loopback fabric
        //    LUN links to it, so we can't wait for LIVE here.  Instead, verify
        //    that the daemon's dev_open callback succeeded by checking that
        //    hw_block_size has been set (non-zero means the kernel processed the
        //    enable and the daemon responded).
        self.wait_for_tcmu_configured(&tcmu_dir).await?;

        // 5 & 6. Set up loopback fabric and obtain the block device path.
        let device_path = self
            .setup_loopback_and_get_device(&wwn, &tcmu_name, &tcmu_dir)
            .await?;

        info!("OverlayBD device for VM {}: {}", vm_id, device_path);

        let mounted = MountedDevice {
            device_path,
            config_dir: config_dir.to_path_buf(),
            tcmu_name,
            wwn,
        };

        self.mounts
            .lock()
            .await
            .insert(vm_id.to_string(), mounted.clone());

        Ok(mounted)
    }

    /// `vm_id`'s TCMU config and the paths of its writable upper layer. Only
    /// an upper in the VM's own config dir is the VM's to fork: a persistent
    /// one belongs to a storage object.
    async fn upper_of(
        &self,
        vm_id: &str,
    ) -> Result<(serde_json::Value, PathBuf, PathBuf), OverlayBdError> {
        let config_dir = self.cache_dir.join(vm_id);
        let config: serde_json::Value =
            serde_json::from_slice(&tokio::fs::read(config_dir.join("config.json")).await?)?;
        let path = |key: &str| {
            config["upper"][key]
                .as_str()
                .map(PathBuf::from)
                .ok_or_else(|| {
                    OverlayBdError::MountFailed(format!(
                        "the TCMU config of VM {vm_id} has no upper {key}"
                    ))
                })
        };
        let (data, index) = (path("data")?, path("index")?);
        if data.parent() != Some(config_dir.as_path()) {
            return Err(OverlayBdError::MountFailed(format!(
                "the disk of VM {vm_id} has a persistent upper layer, which a fork can't share"
            )));
        }
        Ok((config, data, index))
    }

    /// Write back `vm_id`'s writable layer from the page cache, where
    /// overlaybd-tcmu leaves its writes: its device is write-through, so it gets
    /// no cache flushes. Before a VM is paused for a fork, so that the pause
    /// only writes back what came after.
    pub async fn write_back_upper(&self, vm_id: &str) -> Result<(), OverlayBdError> {
        let (_, data, index) = self.upper_of(vm_id).await?;
        for path in [data, index] {
            tokio::task::spawn_blocking(move || crate::storage::files::write_back(&path))
                .await
                .map_err(|e| OverlayBdError::MountFailed(format!("write-back task: {e}")))??;
        }
        Ok(())
    }

    /// Copy `vm_id`'s writable layer as it is now. With the VM paused:
    /// `device`, its disk as the VM sees it, is flushed first, so the layer
    /// holds what the VM wrote. Where the filesystem has reflinks the copy
    /// shares the data, so it takes milliseconds whatever the layer's size.
    pub async fn freeze_upper(
        &self,
        vm_id: &str,
        device: &str,
    ) -> Result<FrozenUpper, OverlayBdError> {
        let (config, data, index) = self.upper_of(vm_id).await?;
        tokio::fs::File::open(device).await?.sync_all().await?;
        self.write_back_upper(vm_id).await?;

        let dir = self
            .cache_dir
            .join(format!("{vm_id}{FROZEN_INFIX}{}", Uuid::new_v4()));
        tokio::fs::create_dir(&dir).await?;
        let frozen = FrozenUpper {
            data: dir.join("upper.data"),
            index: dir.join("upper.index"),
            repo_blob_url: config["repoBlobUrl"].clone(),
            lowers: config["lowers"].as_array().cloned().unwrap_or_default(),
            dir,
        };
        tokio::fs::copy(&data, &frozen.data).await?;
        tokio::fs::copy(&index, &frozen.index).await?;
        Ok(frozen)
    }

    /// Seal a frozen writable layer into a read-only one, in place.
    pub async fn seal(&self, frozen: &FrozenUpper) -> Result<(), OverlayBdError> {
        let out = tokio::process::Command::new(OVERLAYBD_COMMIT)
            .arg("--seal")
            .arg(&frozen.data)
            .arg(&frozen.index)
            .output()
            .await
            .map_err(|e| {
                OverlayBdError::MountFailed(format!("exec {}: {}", OVERLAYBD_COMMIT, e))
            })?;
        if !out.status.success() {
            return Err(OverlayBdError::MountFailed(format!(
                "overlaybd-commit --seal failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(())
    }

    /// Present the disk of `fork_id`, a fork: its source's layers, the sealed
    /// `frozen` layer on top, and a writable layer of its own. The fork's
    /// config dir gets its own link to the frozen layer, so the layer lasts as
    /// long as any fork of that moment does, and unmounting a fork drops its
    /// link with the rest of its dir.
    pub async fn mount_fork(
        &self,
        fork_id: &str,
        frozen: &FrozenUpper,
    ) -> Result<MountedDevice, OverlayBdError> {
        let config_dir = self.cache_dir.join(fork_id);
        tokio::fs::create_dir_all(&config_dir).await?;
        let base = config_dir.join("fork-base.layer");
        tokio::fs::hard_link(&frozen.data, &base).await?;
        let upper_data = config_dir.join("upper.data");
        let upper_index = config_dir.join("upper.index");
        Self::create_upper(fork_id, &upper_data, &upper_index).await?;

        let mut lowers = frozen.lowers.clone();
        lowers.push(serde_json::json!({ "file": base.to_string_lossy() }));
        self.attach(
            fork_id,
            &config_dir,
            serde_json::json!({
                "repoBlobUrl": frozen.repo_blob_url,
                "lowers": lowers,
                "upper": {
                    "index": upper_index.to_string_lossy(),
                    "data":  upper_data.to_string_lossy()
                },
            }),
        )
        .await
    }

    pub async fn preflight_boot(
        &self,
        image_ref: &str,
        registry_url: &str,
        architecture: &str,
        boot_mode: &str,
        qarax_init_binary: Option<&Path>,
    ) -> Result<(String, Vec<PreflightCheckResult>), OverlayBdError> {
        let mut checks = vec![boot_mode_check(boot_mode)];

        let imported = self.import_image(image_ref, registry_url).await?;
        let imported_ref = imported.image_ref;
        checks.push(PreflightCheckResult::ok(
            "overlaybd_import",
            format!(
                "imported image into local registry as {} ({} bytes)",
                imported_ref, imported.size_bytes
            ),
        ));

        let oci_config = self
            .fetch_full_oci_config(&imported_ref, registry_url)
            .await?;
        let manifest_architecture = oci_config
            .architecture
            .as_deref()
            .and_then(common::architecture::normalize_architecture)
            .unwrap_or_else(|| architecture.to_string());
        checks.push(architecture_check(architecture, &manifest_architecture));
        match oci_config.os.as_deref() {
            Some("linux") | None => checks.push(PreflightCheckResult::ok(
                "os",
                format!(
                    "image OS is {}",
                    oci_config.os.as_deref().unwrap_or("linux (unspecified)")
                ),
            )),
            Some(os) => checks.push(PreflightCheckResult::fail(
                "os",
                format!("image OS {} is not supported for VM boot", os),
            )),
        }

        let vm_id = format!("preflight-{}", Uuid::new_v4());
        let mount_result = self
            .mount(&vm_id, &imported_ref, registry_url, None, None)
            .await;
        let mounted = match mount_result {
            Ok(mounted) => mounted,
            Err(e) => {
                checks.push(PreflightCheckResult::fail("overlaybd_mount", e.to_string()));
                self.unmount(&vm_id).await;
                return Ok((imported_ref, checks));
            }
        };

        checks.push(PreflightCheckResult::ok(
            "overlaybd_mount",
            format!("mapped OverlayBD device at {}", mounted.device_path),
        ));

        let mount_dir = self.cache_dir.join(&vm_id).join("rootfs-mount");
        tokio::fs::create_dir_all(&mount_dir).await.map_err(|e| {
            OverlayBdError::MountFailed(format!("create mount dir {}: {}", mount_dir.display(), e))
        })?;

        let out = tokio::process::Command::new("mount")
            .args([
                mounted.device_path.as_str(),
                mount_dir.to_str().unwrap_or(""),
            ])
            .output()
            .await
            .map_err(|e| OverlayBdError::MountFailed(format!("exec mount: {}", e)))?;

        if !out.status.success() {
            checks.push(PreflightCheckResult::fail(
                "rootfs_mount",
                format!(
                    "mount {} on {}: {}",
                    mounted.device_path,
                    mount_dir.display(),
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            ));
            let _ = tokio::fs::remove_dir(&mount_dir).await;
            self.unmount(&vm_id).await;
            return Ok((imported_ref, checks));
        }

        checks.push(guest_command_check(&oci_config.config, &mount_dir).await);

        let init_result = match qarax_init_binary {
            Some(path) if path.exists() => {
                match self
                    .inject_init_inner(&mount_dir, &imported_ref, registry_url, path)
                    .await
                {
                    Ok(()) => PreflightCheckResult::ok(
                        "qarax_init",
                        format!("injected qarax-init from {}", path.display()),
                    ),
                    Err(e) => PreflightCheckResult::fail("qarax_init", e.to_string()),
                }
            }
            Some(path) => PreflightCheckResult::fail(
                "qarax_init",
                format!("qarax-init binary is missing at {}", path.display()),
            ),
            None => PreflightCheckResult::fail(
                "qarax_init",
                "qarax-init binary is not configured on this node",
            ),
        };
        checks.push(init_result);

        let _ = tokio::process::Command::new("umount")
            .arg(mount_dir.to_str().unwrap_or(""))
            .output()
            .await;
        let _ = tokio::fs::remove_dir(&mount_dir).await;
        self.unmount(&vm_id).await;

        Ok((imported_ref, checks))
    }

    /// Unmount the OverlayBD device for the given VM:
    ///   1. Tear down the loopback fabric (disable TPG, remove LUN symlink, remove dirs)
    ///   2. Disable and remove the TCMU backstore
    ///   3. Remove the per-VM config directory
    pub async fn unmount(&self, vm_id: &str) {
        let mount_info = {
            let mut mounts = self.mounts.lock().await;
            mounts.remove(vm_id)
        };

        let (config_dir, tcmu_name, wwn) = if let Some(m) = mount_info {
            (m.config_dir, m.tcmu_name, m.wwn)
        } else {
            // Re-derive names deterministically (no files needed).
            let (tcmu_name, wwn) = Self::vm_tcmu_names(vm_id);
            (self.cache_dir.join(vm_id), tcmu_name, wwn)
        };

        Self::remove_tcmu_device(&tcmu_name, &wwn).await;

        // Remove the per-VM config directory.
        if config_dir.exists() {
            if let Err(e) = tokio::fs::remove_dir_all(&config_dir).await {
                warn!(
                    "Failed to remove OverlayBD config dir for VM {}: {}",
                    vm_id, e
                );
            } else {
                info!("OverlayBD config dir removed for VM {}", vm_id);
            }
        }
    }

    /// Remove the configfs objects of the TCMU device `tcmu_name` / `wwn`:
    /// its loopback fabric first, since a backstore that a LUN still links
    /// can't be removed, then the backstore. Returns whether there were any.
    async fn remove_tcmu_device(tcmu_name: &str, wwn: &str) -> bool {
        let loopback_dir = PathBuf::from(format!("/sys/kernel/config/target/loopback/{}", wwn));
        let tcmu_dir = PathBuf::from(format!(
            "/sys/kernel/config/target/core/user_1/{}",
            tcmu_name
        ));
        let found = loopback_dir.exists() || tcmu_dir.exists();
        if loopback_dir.exists() {
            let tpg_dir = loopback_dir.join("tpgt_1");
            // Disable the TPG first.
            let _ = tokio::fs::write(tpg_dir.join("enable"), "0\n").await;
            // Remove the LUN symlink.
            let lun_dir = tpg_dir.join("lun").join("lun_0");
            if let Ok(mut rd) = tokio::fs::read_dir(&lun_dir).await {
                while let Ok(Some(e)) = rd.next_entry().await {
                    let _ = tokio::fs::remove_file(e.path()).await;
                }
            }
            // Remove directories in reverse order.
            for dir in &[
                lun_dir.clone(),
                tpg_dir.join("lun"),
                tpg_dir.clone(),
                loopback_dir.clone(),
            ] {
                if let Err(e) = tokio::fs::remove_dir(dir).await {
                    warn!("Failed to remove {}: {}", dir.display(), e);
                }
            }
        }

        if tcmu_dir.exists() {
            let _ = tokio::fs::write(tcmu_dir.join("enable"), "0\n").await;
            if let Err(e) = tokio::fs::remove_dir(&tcmu_dir).await {
                warn!(
                    "Failed to remove TCMU backstore dir {}: {}",
                    tcmu_dir.display(),
                    e
                );
            }
        }
        found
    }

    /// The TCMU config is also an ownership record. Its result file can contain
    /// a daemon status (such as "success") instead of a device path. Unmount can
    /// derive the resource names from the VM ID even without an in-memory entry.
    pub async fn has_mapping(&self, vm_id: &str) -> bool {
        self.mounts.lock().await.contains_key(vm_id)
            || self.cache_dir.join(vm_id).join("config.json").is_file()
    }

    /// Scan the cache directory on startup and rebuild the mounts map from any
    /// existing result files left over from a previous run.
    pub async fn recover(&self) {
        let mut read_dir = match tokio::fs::read_dir(&self.cache_dir).await {
            Ok(rd) => rd,
            Err(_) => return,
        };

        while let Ok(Some(entry)) = read_dir.next_entry().await {
            let vm_id = match entry.file_name().into_string() {
                Ok(s) => s,
                Err(_) => continue,
            };
            // A frozen layer of the last run: of a fork round it ended, or a
            // seed's snapshot, which the node no longer keeps. Its forks
            // have links of their own.
            if vm_id.contains(FROZEN_INFIX) {
                if let Err(e) = tokio::fs::remove_dir_all(entry.path()).await {
                    warn!(
                        "Failed to remove stale frozen layer {}: {}",
                        entry.path().display(),
                        e
                    );
                }
                continue;
            }

            let result_file = entry.path().join("result");
            if !result_file.exists() {
                continue;
            }

            let device_path = match tokio::fs::read_to_string(&result_file).await {
                Ok(s) => s.trim().to_string(),
                Err(_) => continue,
            };

            if !looks_like_device_path(&device_path) {
                warn!(
                    "OverlayBD result for VM {} is not a device path ('{}'); preserving mapping metadata",
                    vm_id, device_path
                );
                continue;
            }

            let (tcmu_name, wwn) = Self::vm_tcmu_names(&vm_id);

            info!(
                "Recovered OverlayBD mount for VM {}: {}",
                vm_id, device_path
            );

            let mounted = MountedDevice {
                device_path,
                config_dir: entry.path(),
                tcmu_name,
                wwn,
            };
            self.mounts.lock().await.insert(vm_id, mounted);
        }
    }

    /// Inject the qarax-init binary and config into a mounted OverlayBD block device.
    ///
    /// The block device is temporarily mounted, the init binary and OCI config
    /// (entrypoint/cmd/env) are written to the root, then it's unmounted.
    /// The kernel cmdline should include `init=/.qarax-init` so PID 1 reads the config.
    pub async fn inject_init(
        &self,
        vm_id: &str,
        device_path: &str,
        image_ref: &str,
        registry_url: &str,
        qarax_init_binary: &Path,
    ) -> Result<(), OverlayBdError> {
        let mount_dir = self.cache_dir.join(vm_id).join("rootfs-mount");
        tokio::fs::create_dir_all(&mount_dir).await.map_err(|e| {
            OverlayBdError::MountFailed(format!("create mount dir {}: {}", mount_dir.display(), e))
        })?;

        // Mount the block device
        let out = tokio::process::Command::new("mount")
            .args([device_path, mount_dir.to_str().unwrap_or("")])
            .output()
            .await
            .map_err(|e| OverlayBdError::MountFailed(format!("exec mount: {}", e)))?;

        if !out.status.success() {
            return Err(OverlayBdError::MountFailed(format!(
                "mount {} on {}: {}",
                device_path,
                mount_dir.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }

        // Use a closure-like approach to ensure we unmount even on error
        let result = self
            .inject_init_inner(&mount_dir, image_ref, registry_url, qarax_init_binary)
            .await;

        // Always unmount
        let umount_out = tokio::process::Command::new("umount")
            .arg(mount_dir.to_str().unwrap_or(""))
            .output()
            .await;

        match &umount_out {
            Ok(o) if !o.status.success() => {
                warn!(
                    "umount {} failed: {}",
                    mount_dir.display(),
                    String::from_utf8_lossy(&o.stderr).trim()
                );
            }
            Err(e) => warn!("exec umount: {}", e),
            _ => {}
        }

        // Clean up mount dir
        let _ = tokio::fs::remove_dir(&mount_dir).await;

        result
    }

    async fn inject_init_inner(
        &self,
        mount_dir: &Path,
        image_ref: &str,
        registry_url: &str,
        qarax_init_binary: &Path,
    ) -> Result<(), OverlayBdError> {
        // Fetch OCI config from the local registry to get entrypoint/cmd/env.
        // We need the *original* (non-overlaybd-converted) image's config.
        // The image_ref points to the local registry copy.
        let oci_config = self.fetch_oci_config(image_ref, registry_url).await?;

        // Write /.qarax-config.json
        let config_path = mount_dir.join(".qarax-config.json");
        tokio::fs::write(&config_path, oci_config.qarax_init_config().to_string())
            .await
            .map_err(|e| OverlayBdError::MountFailed(format!("write .qarax-config.json: {}", e)))?;

        // Copy qarax-init binary to /.qarax-init
        let init_dest = mount_dir.join(".qarax-init");
        tokio::fs::copy(qarax_init_binary, &init_dest)
            .await
            .map_err(|e| {
                OverlayBdError::MountFailed(format!(
                    "copy qarax-init from {}: {} — is it installed?",
                    qarax_init_binary.display(),
                    e
                ))
            })?;

        tokio::fs::set_permissions(&init_dest, std::fs::Permissions::from_mode(0o755))
            .await
            .map_err(|e| OverlayBdError::MountFailed(format!("chmod +x .qarax-init: {}", e)))?;

        info!(
            "Injected qarax-init binary and config at {}",
            mount_dir.display()
        );
        Ok(())
    }

    /// Fetch the OCI image config (entrypoint/cmd/env) from the local registry.
    async fn fetch_oci_config(
        &self,
        image_ref: &str,
        registry_url: &str,
    ) -> Result<OciImageConfigDetails, OverlayBdError> {
        Ok(self
            .fetch_full_oci_config(image_ref, registry_url)
            .await?
            .config)
    }

    async fn fetch_full_oci_config(
        &self,
        image_ref: &str,
        registry_url: &str,
    ) -> Result<OciImageConfig, OverlayBdError> {
        let local_ref = local_reference(image_ref, registry_url)?;
        let full_ref_str = local_ref.whole();

        let client = Client::new(ClientConfig {
            protocol: ClientProtocol::HttpsExcept(vec![registry_host(registry_url)]),
            ..Default::default()
        });

        let (manifest, _digest) = client
            .pull_image_manifest(&local_ref, &RegistryAuth::Anonymous)
            .await
            .map_err(|e| {
                OverlayBdError::OciError(format!("fetch manifest for {}: {}", full_ref_str, e))
            })?;

        let mut config_data: Vec<u8> = Vec::new();
        client
            .pull_blob(&local_ref, &manifest.config, &mut config_data)
            .await
            .map_err(|e| {
                OverlayBdError::OciError(format!("fetch config blob for {}: {}", full_ref_str, e))
            })?;

        serde_json::from_slice(&config_data).map_err(|e| {
            OverlayBdError::OciError(format!("parse OCI config for {}: {}", full_ref_str, e))
        })
    }

    /// Fetch layer descriptors from the converted OverlayBD image manifest in the local registry.
    /// These populate the `lowers` array in the TCMU config.json so overlaybd-tcmu knows
    /// which blobs to lazy-fetch from the registry.
    async fn fetch_lowers(
        &self,
        image_ref: &str,
        registry_url: &str,
    ) -> Result<Vec<serde_json::Value>, OverlayBdError> {
        let local_ref = local_reference(image_ref, registry_url)?;
        let full_ref_str = local_ref.whole();

        let client = Client::new(ClientConfig {
            protocol: ClientProtocol::HttpsExcept(vec![registry_host(registry_url)]),
            ..Default::default()
        });

        let (manifest, _digest) = client
            .pull_image_manifest(&local_ref, &RegistryAuth::Anonymous)
            .await
            .map_err(|e| {
                OverlayBdError::OciError(format!(
                    "Failed to fetch manifest for {}: {}",
                    full_ref_str, e
                ))
            })?;

        if manifest.layers.is_empty() {
            return Err(OverlayBdError::MountFailed(format!(
                "Converted OverlayBD image {} has no layers in manifest",
                full_ref_str
            )));
        }

        let lowers = manifest
            .layers
            .iter()
            .map(|layer| {
                serde_json::json!({
                    "digest": layer.digest,
                    "size": layer.size,
                    "dir": ""
                })
            })
            .collect();

        Ok(lowers)
    }

    /// Configfs object creation is asynchronous enough that newly-created TCMU
    /// backstores can briefly exist before their control files appear. Wait for
    /// the writable control surface before writing `control` or `enable`.
    async fn wait_for_tcmu_control_files(&self, tcmu_dir: &Path) -> Result<(), OverlayBdError> {
        let control = tcmu_dir.join("control");
        let enable = tcmu_dir.join("enable");

        for _ in 0..50 {
            if control.exists() && enable.exists() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        Err(OverlayBdError::MountFailed(format!(
            "TCMU control files did not appear under {}",
            tcmu_dir.display()
        )))
    }

    /// Wait for the TCMU backstore to be configured by the overlaybd-tcmu daemon.
    ///
    /// After writing `1` to `enable`, the kernel creates a UIO device and notifies
    /// the daemon.  The daemon calls `dev_open` which reads the image config.  Once
    /// the daemon responds, the kernel sets `hw_block_size` to a non-zero value
    /// (typically 512).  We poll for this as a lightweight check that the daemon
    /// successfully opened the device.
    ///
    /// Note: The backstore remains in DEACTIVATED state until a LUN symlink connects
    /// it to a fabric (loopback).  The ACTIVATED state only appears after that link.
    async fn wait_for_tcmu_configured(&self, tcmu_dir: &Path) -> Result<(), OverlayBdError> {
        let info_file = tcmu_dir.join("info");

        let deadline = Instant::now() + MOUNT_WAIT;
        while Instant::now() < deadline {
            match tokio::fs::read_to_string(&info_file).await {
                Ok(content) if content.contains("SectorSize: 512") => {
                    info!("TCMU backstore configured (sector size set)");
                    return Ok(());
                }
                Ok(content) if content.contains("Status: ACTIVATED") => {
                    return Ok(());
                }
                _ => {}
            }
            tokio::time::sleep(MOUNT_POLL_INTERVAL).await;
        }

        let final_status = tokio::fs::read_to_string(&info_file)
            .await
            .unwrap_or_else(|_| "unable to read info file".into());

        // Emit the overlaybd daemon log to help diagnose the failure.
        let obd_log = tokio::fs::read_to_string("/var/log/overlaybd.log")
            .await
            .unwrap_or_else(|_| "(overlaybd.log not readable)".into());
        let tail: Vec<&str> = obd_log.lines().rev().take(40).collect();
        let tail_str: Vec<&str> = tail.into_iter().rev().collect();
        warn!(
            "overlaybd-tcmu log (last 40 lines):\n{}",
            tail_str.join("\n")
        );

        Err(OverlayBdError::MountFailed(format!(
            "TCMU backstore not configured after 10s. Last info: {}",
            final_status.lines().next().unwrap_or("").trim()
        )))
    }

    /// Set up a tcm_loop loopback fabric target backed by the given TCMU backstore,
    /// wait for the resulting SCSI block device to appear in sysfs, create its
    /// device node in the container's /dev/, and return the device path.
    async fn setup_loopback_and_get_device(
        &self,
        wwn: &str,
        tcmu_name: &str,
        tcmu_dir: &Path,
    ) -> Result<String, OverlayBdError> {
        let _discovery = self.device_discovery.lock().await;
        // Record sd* devices that already exist so we can detect the new one.
        let known = self.list_sd_devices().await?;

        let loopback_base = PathBuf::from("/sys/kernel/config/target/loopback");
        let loopback_dir = loopback_base.join(wwn);
        let tpg_dir = loopback_dir.join("tpgt_1");
        let lun_dir = tpg_dir.join("lun").join("lun_0");

        // Create each configfs directory individually — configfs triggers kernel-side
        // object registration on each mkdir, so create_dir_all does NOT work here.
        for dir in &[
            &loopback_base,
            &loopback_dir,
            &tpg_dir,
            &tpg_dir.join("lun"),
            &lun_dir,
        ] {
            if !dir.exists() {
                tokio::fs::create_dir(dir).await.map_err(|e| {
                    OverlayBdError::MountFailed(format!(
                        "create configfs dir {}: {}",
                        dir.display(),
                        e
                    ))
                })?;
            }
        }

        // Write the nexus (initiator WWN = target WWN for loopback).
        // This creates the SCSI host adapter that connects initiator → target.
        tokio::fs::write(tpg_dir.join("nexus"), wwn)
            .await
            .map_err(|e| {
                OverlayBdError::MountFailed(format!(
                    "write loopback nexus {}: {}",
                    tpg_dir.join("nexus").display(),
                    e
                ))
            })?;

        // Symlink the LUN to the TCMU backstore.
        let tcmu_abs = tokio::fs::canonicalize(tcmu_dir).await.map_err(|e| {
            OverlayBdError::MountFailed(format!(
                "canonicalize TCMU dir {}: {}",
                tcmu_dir.display(),
                e
            ))
        })?;
        let link_path = lun_dir.join(tcmu_name);
        tokio::fs::symlink(&tcmu_abs, &link_path)
            .await
            .map_err(|e| {
                OverlayBdError::MountFailed(format!(
                    "symlink LUN {} -> {}: {}",
                    link_path.display(),
                    tcmu_abs.display(),
                    e
                ))
            })?;

        // Try to enable the TPG.  For tcm_loop, the LUN symlink alone is enough
        // to trigger SCSI device creation; the TPG enable is optional and may
        // return EPERM on some kernel versions.  Log but don't fail.
        match tokio::fs::write(tpg_dir.join("enable"), "1\n").await {
            Ok(()) => info!("Loopback fabric {} enabled", wwn),
            Err(e) => warn!(
                "Loopback TPG enable for {} returned error (non-fatal): {}",
                wwn, e
            ),
        }

        // Wait for a new sd* device to appear in /sys/block/.
        let dev_name = self.wait_for_new_sd_device(&known).await?;

        // Read major:minor from sysfs and create the block device node in the
        // container's /dev/ (the host's udev won't do this for us here).
        let dev_nums_path = format!("/sys/block/{}/dev", dev_name);
        let dev_nums = tokio::fs::read_to_string(&dev_nums_path)
            .await
            .map_err(|e| OverlayBdError::MountFailed(format!("read {}: {}", dev_nums_path, e)))?;
        let dev_nums = dev_nums.trim();
        let (major_str, minor_str) = dev_nums.split_once(':').ok_or_else(|| {
            OverlayBdError::MountFailed(format!("Unexpected sysfs dev content: {}", dev_nums))
        })?;
        let major: u64 = major_str.parse().map_err(|_| {
            OverlayBdError::MountFailed(format!("Invalid major number: {}", major_str))
        })?;
        let minor: u64 = minor_str.parse().map_err(|_| {
            OverlayBdError::MountFailed(format!("Invalid minor number: {}", minor_str))
        })?;

        let dev_path = format!("/dev/{}", dev_name);
        if !std::path::Path::new(&dev_path).exists() {
            let out = tokio::process::Command::new("mknod")
                .args([&dev_path, "b", &major.to_string(), &minor.to_string()])
                .output()
                .await
                .map_err(|e| OverlayBdError::MountFailed(format!("exec mknod: {}", e)))?;
            if !out.status.success() {
                return Err(OverlayBdError::MountFailed(format!(
                    "mknod {} b {} {} failed: {}",
                    dev_path,
                    major,
                    minor,
                    String::from_utf8_lossy(&out.stderr).trim()
                )));
            }
        }

        Self::wait_for_exclusive_open(&dev_path).await?;

        Ok(dev_path)
    }

    /// Wait until `dev_path` can be opened exclusively, as a mount opens it.
    /// A new SCSI disk shows up in /sys/block/ some milliseconds before the
    /// kernel lets it be opened (ENXIO), and then holds it while it scans it
    /// for partitions (EBUSY), when a mount fails with "Can't open blockdev".
    /// (So does one of a disk a host's multipathd claims, which this then
    /// names.)
    async fn wait_for_exclusive_open(dev_path: &str) -> Result<(), OverlayBdError> {
        let deadline = Instant::now() + MOUNT_WAIT;
        loop {
            // O_EXCL without O_CREAT claims a block device: EBUSY while
            // something else has it.
            match tokio::fs::OpenOptions::new()
                .read(true)
                .custom_flags(OFlag::O_EXCL.bits())
                .open(dev_path)
                .await
            {
                Ok(_) => return Ok(()),
                Err(e)
                    if [Errno::ENXIO, Errno::EBUSY]
                        .iter()
                        .any(|errno| e.raw_os_error() == Some(*errno as i32)) =>
                {
                    if Instant::now() >= deadline {
                        return Err(OverlayBdError::MountFailed(format!(
                            "{dev_path} could not be opened exclusively after {}s: {e}",
                            MOUNT_WAIT.as_secs()
                        )));
                    }
                    tokio::time::sleep(MOUNT_POLL_INTERVAL).await;
                }
                Err(e) => {
                    return Err(OverlayBdError::MountFailed(format!("open {dev_path}: {e}")));
                }
            }
        }
    }

    /// Return the set of "sd*" device names currently present in /sys/block/.
    async fn list_sd_devices(&self) -> Result<HashSet<String>, OverlayBdError> {
        let mut devices = HashSet::new();
        let mut rd = match tokio::fs::read_dir("/sys/block").await {
            Ok(r) => r,
            Err(_) => return Ok(devices),
        };
        while let Ok(Some(entry)) = rd.next_entry().await {
            if let Ok(name) = entry.file_name().into_string()
                && name.starts_with("sd")
            {
                devices.insert(name);
            }
        }
        Ok(devices)
    }

    /// Poll /sys/block/ until a new sd* device appears (compared to `known`).
    /// Times out after 10 seconds.
    async fn wait_for_new_sd_device(
        &self,
        known: &HashSet<String>,
    ) -> Result<String, OverlayBdError> {
        let deadline = Instant::now() + MOUNT_WAIT;
        while Instant::now() < deadline {
            let current = self.list_sd_devices().await?;
            for dev in &current {
                if !known.contains(dev) {
                    info!("New SCSI block device detected: {}", dev);
                    return Ok(dev.clone());
                }
            }
            tokio::time::sleep(MOUNT_POLL_INTERVAL).await;
        }
        Err(OverlayBdError::MountFailed(
            "No new sd* block device appeared in /sys/block/ after 10s".into(),
        ))
    }

    /// Derive the deterministic TCMU backstore name and loopback WWN from a VM ID.
    ///
    /// Returns `(tcmu_name, wwn)` where:
    /// - `tcmu_name` is `"obd-<12 hex chars from vm_id>"`
    /// - `wwn` is `"naa.<16 hex chars from vm_id>"`
    fn vm_tcmu_names(vm_id: &str) -> (String, String) {
        let hex_id: String = vm_id
            .chars()
            .filter(|c| c.is_ascii_hexdigit())
            .take(12)
            .collect();
        let tcmu_name = format!("obd-{}", hex_id);
        let wwn_hex: String = vm_id
            .chars()
            .filter(|c| c.is_ascii_hexdigit())
            .take(16)
            .collect();
        let wwn = format!("naa.{}", wwn_hex);
        (tcmu_name, wwn)
    }
}

/// The OverlayBD conversion of one image manifest, named by the manifest's
/// digest: the image is mirrored into the local registry's repository of it
/// as `<algorithm>-<hex>` and converted to `<algorithm>-<hex>_overlaybd` (the
/// convertor's own suffix) beside it. The tags name that content alone, so an
/// image is converted once, and the conversion never reads its own output.
#[derive(Debug, PartialEq, Eq)]
struct Conversion {
    /// `registry/repository`, as the convertor takes it.
    repository: String,
    input_tag: String,
    output_tag: String,
}

impl Conversion {
    fn of(mirror_ref: &str, digest: &str) -> Result<Self, OverlayBdError> {
        let reference = Reference::try_from(mirror_ref)
            .map_err(|e| OverlayBdError::InvalidImageRef(e.to_string()))?;
        let input_tag = digest.replace(':', "-");
        Ok(Self {
            repository: format!("{}/{}", reference.registry(), reference.repository()),
            output_tag: format!("{input_tag}_overlaybd"),
            input_tag,
        })
    }

    fn input_ref(&self) -> String {
        format!("{}:{}", self.repository, self.input_tag)
    }

    fn output_ref(&self) -> String {
        format!("{}:{}", self.repository, self.output_tag)
    }

    /// The conversion's reference with the digest of its manifest, which
    /// a pull of it resolves instead of the tag.
    fn pinned_ref(&self, manifest_digest: &str) -> String {
        format!("{}@{manifest_digest}", self.output_ref())
    }
}

/// An image imported into the local registry in OverlayBD format.
#[derive(Debug)]
pub struct ImportedImage {
    /// The conversion, pinned to its manifest by digest
    /// (`<repository>:<tag>@<digest>`): a disk made from it reads these
    /// layers, whatever is pushed under the tag later, such as another node's
    /// conversion of the same image.
    pub image_ref: String,
    /// The digest of the conversion's manifest.
    pub digest: String,
    /// The sum of the conversion's layer sizes: the space the image takes in
    /// the registry.
    pub size_bytes: i64,
}

/// The digest of the manifest `reference` names, and the sum of its layers'
/// sizes.
async fn manifest_digest_and_size(
    client: &Client,
    reference: &str,
) -> Result<(String, i64), OverlayBdError> {
    let parsed = Reference::try_from(reference)
        .map_err(|e| OverlayBdError::InvalidImageRef(e.to_string()))?;
    let (manifest, digest) = client
        .pull_image_manifest(&parsed, &RegistryAuth::Anonymous)
        .await
        .map_err(|e| OverlayBdError::OciError(format!("fetch manifest of {reference}: {e}")))?;
    Ok((digest, manifest.layers.iter().map(|l| l.size).sum()))
}

/// Registry clients for imports, by the hosts they speak plain HTTP to. A
/// client is kept for the next import, which then reuses its connections and
/// registry tokens: a new client's TLS handshake and token request take about
/// 0.6 s of an import from public.ecr.aws. A client resolves a multi-platform
/// image to the image for this node's platform.
pub(crate) struct RegistryClients {
    /// The registries imports speak plain HTTP to besides those on localhost
    /// or 127.0.0.1: the node's `--insecure-registry`.
    insecure: Vec<String>,
    clients: Mutex<HashMap<Vec<String>, Client>>,
}

impl RegistryClients {
    pub(crate) fn new(insecure: Vec<String>) -> Self {
        Self {
            insecure,
            clients: Mutex::default(),
        }
    }

    /// The client for an import from `source` that also speaks plain HTTP to
    /// `plain_http`.
    pub(crate) async fn get(&self, source: &Reference, mut plain_http: Vec<String>) -> Client {
        plain_http.extend(self.plain_http(source));
        self.clients
            .lock()
            .await
            .entry(plain_http)
            .or_insert_with_key(|hosts| {
                Client::new(ClientConfig {
                    protocol: ClientProtocol::HttpsExcept(hosts.clone()),
                    ..Default::default()
                })
            })
            .clone()
    }

    /// The registry of `source` if imports speak plain HTTP to it.
    fn plain_http(&self, source: &Reference) -> Option<String> {
        let host = source.registry();
        (host.starts_with("localhost")
            || host.starts_with("127.0.0.1")
            || self.insecure.iter().any(|insecure| insecure == host))
        .then(|| host.to_string())
    }
}

pub(crate) async fn pull_blob(
    client: &Client,
    image: &Reference,
    descriptor: &OciDescriptor,
) -> Result<Vec<u8>, OciDistributionError> {
    let mut data = Vec::new();
    client.pull_blob(image, descriptor, &mut data).await?;
    Ok(data)
}

/// Make `request` to a registry, again after a pause while the registry
/// refuses it for its rate limit, for up to [`RATE_LIMIT_WAIT`]; any other
/// answer is the result.
pub(crate) async fn rate_limited<T, F, Fut>(request: F) -> Result<T, OciDistributionError>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<T, OciDistributionError>>,
{
    let deadline = Instant::now() + RATE_LIMIT_WAIT;
    let mut pause = RATE_LIMIT_FIRST_PAUSE;
    loop {
        match request().await {
            Err(e) if is_rate_limit(&e) && Instant::now() + pause <= deadline => {
                warn!("Registry rate limit, trying again in {pause:?}: {e}");
                tokio::time::sleep(pause).await;
                pause *= 2;
            }
            result => return result,
        }
    }
}

/// Whether a registry refused a request for its rate limit: 429, with the
/// distribution spec's error code or none.
fn is_rate_limit(error: &OciDistributionError) -> bool {
    match error {
        OciDistributionError::RegistryError { envelope, .. } => envelope
            .errors
            .iter()
            .any(|e| e.code == OciErrorCode::Toomanyrequests),
        OciDistributionError::ServerError { code, .. } => *code == 429,
        _ => false,
    }
}

/// Whether a registry answered that it has no such tag or repository: the
/// distribution spec's error for one, or a bare 404, which a proxy in front of
/// a registry may send.
pub(crate) fn is_not_found(error: &OciDistributionError) -> bool {
    match error {
        OciDistributionError::RegistryError { envelope, .. } => envelope.errors.iter().any(|e| {
            matches!(
                e.code,
                OciErrorCode::ManifestUnknown | OciErrorCode::NameUnknown
            )
        }),
        OciDistributionError::ServerError { code, .. } => *code == 404,
        _ => false,
    }
}

/// Whether `reference` names a manifest in its registry.
async fn manifest_exists(client: &Client, reference: &str) -> Result<bool, OverlayBdError> {
    let parsed = Reference::try_from(reference)
        .map_err(|e| OverlayBdError::InvalidImageRef(e.to_string()))?;
    match client
        .fetch_manifest_digest(&parsed, &RegistryAuth::Anonymous)
        .await
    {
        Ok(_) => Ok(true),
        Err(e) if is_not_found(&e) => Ok(false),
        Err(e) => Err(OverlayBdError::OciError(format!(
            "look up {reference}: {e}"
        ))),
    }
}

/// Build the target image reference in the local registry.
/// e.g. image_ref = "public.ecr.aws/docker/library/ubuntu:22.04",
///      registry_url = "http://registry:5000"
/// ->   "registry:5000/docker/library/ubuntu:22.04"
fn build_target_ref(image_ref: &str, registry_url: &str) -> Result<String, OverlayBdError> {
    let host_owned = registry_host(registry_url);
    let host = host_owned.as_str();

    if host.is_empty() {
        return Err(OverlayBdError::InvalidImageRef(format!(
            "Empty registry host in URL: {}",
            registry_url
        )));
    }

    let bare = if image_ref.contains('/') {
        // If the first component is a registry hostname (contains . or :), strip it.
        // Otherwise, keep the whole string (it's a namespace/repo like "library/ubuntu")
        let (first, rest) = image_ref.split_once('/').unwrap();
        if first.contains('.') || first.contains(':') || first == "localhost" {
            rest
        } else {
            image_ref
        }
    } else {
        image_ref
    };

    Ok(format!("{}/{}", host, bare))
}

/// `image_ref` in the local registry at `registry_url`, whose host it may
/// leave out.
fn local_reference(image_ref: &str, registry_url: &str) -> Result<Reference, OverlayBdError> {
    let host = registry_host(registry_url);
    let full_ref = if image_ref.starts_with(&host) {
        image_ref.to_string()
    } else {
        format!("{host}/{image_ref}")
    };
    Reference::try_from(full_ref.as_str())
        .map_err(|e| OverlayBdError::InvalidImageRef(e.to_string()))
}

/// Where overlaybd-tcmu fetches the blobs of `image_ref`: its TCMU config's
/// `repoBlobUrl`.
fn repo_blob_url(image_ref: &str, registry_url: &str) -> Result<String, OverlayBdError> {
    Ok(format!(
        "{}/v2/{}/blobs/",
        registry_url.trim_end_matches('/'),
        local_reference(image_ref, registry_url)?.repository()
    ))
}

fn looks_like_device_path(path: &str) -> bool {
    path.starts_with("/dev/") && path.len() > "/dev/".len()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use oci_client::errors::OciDistributionError;

    use super::{
        Conversion, OverlayBdManager, Reference, RegistryClients, looks_like_device_path,
        rate_limited, repo_blob_url,
    };

    #[test]
    fn imports_speak_plain_http_to_local_and_insecure_registries() {
        let clients = RegistryClients::new(vec!["registry:5000".to_string()]);
        for (image, plain_http) in [
            ("registry:5000/test/alpine:latest", Some("registry:5000")),
            ("localhost:5000/img:1", Some("localhost:5000")),
            ("127.0.0.1:5001/img:1", Some("127.0.0.1:5001")),
            ("registry:5001/img:1", None),
            ("docker.io/library/alpine:latest", None),
        ] {
            let source = Reference::try_from(image).unwrap();
            assert_eq!(
                clients.plain_http(&source).as_deref(),
                plain_http,
                "{image}"
            );
        }
    }

    /// A cache dir where `vm` has an OverlayBD disk with the upper `upper_dir`
    /// (its own config dir when `None`).
    async fn cache_with_disk(
        dir: &tempfile::TempDir,
        vm: &str,
        upper_dir: Option<&std::path::Path>,
    ) -> (OverlayBdManager, std::path::PathBuf) {
        let cache = dir.path().join("overlaybd");
        let config_dir = cache.join(vm);
        tokio::fs::create_dir_all(&config_dir).await.unwrap();
        let upper_dir = upper_dir.unwrap_or(&config_dir);
        tokio::fs::write(upper_dir.join("upper.data"), b"what the guest wrote")
            .await
            .unwrap();
        tokio::fs::write(upper_dir.join("upper.index"), b"its index")
            .await
            .unwrap();
        let config = serde_json::json!({
            "repoBlobUrl": "http://registry:5000/v2/test/alpine/blobs/",
            "lowers": [{"digest": "sha256:aa", "size": 1, "dir": ""}],
            "upper": {
                "data": upper_dir.join("upper.data"),
                "index": upper_dir.join("upper.index"),
            },
        });
        tokio::fs::write(config_dir.join("config.json"), config.to_string())
            .await
            .unwrap();
        (
            OverlayBdManager::new("unused-convertor", &cache, Vec::new()),
            cache,
        )
    }

    #[tokio::test]
    async fn freezing_copies_the_writable_layer_and_keeps_the_layers_under_it() {
        let dir = tempfile::TempDir::new().unwrap();
        let (manager, cache) = cache_with_disk(&dir, "source", None).await;
        // Stands in for the block device: flushing a file works the same.
        let device = dir.path().join("device");
        tokio::fs::write(&device, b"").await.unwrap();

        manager.write_back_upper("source").await.unwrap();
        let frozen = manager
            .freeze_upper("source", device.to_str().unwrap())
            .await
            .unwrap();

        assert!(frozen.dir.starts_with(&cache));
        assert_eq!(
            tokio::fs::read(&frozen.data).await.unwrap(),
            b"what the guest wrote"
        );
        assert_eq!(tokio::fs::read(&frozen.index).await.unwrap(), b"its index");
        assert_eq!(
            frozen.repo_blob_url,
            "http://registry:5000/v2/test/alpine/blobs/"
        );
        assert_eq!(
            frozen.lowers,
            vec![serde_json::json!({"digest": "sha256:aa", "size": 1, "dir": ""})]
        );

        let frozen_dir = frozen.dir.clone();
        drop(frozen);
        assert!(!frozen_dir.exists());
    }

    #[tokio::test]
    async fn a_restarted_node_removes_the_frozen_layers_of_its_last_run() {
        let dir = tempfile::TempDir::new().unwrap();
        let (manager, cache) = cache_with_disk(&dir, "source", None).await;
        let device = dir.path().join("device");
        tokio::fs::write(&device, b"").await.unwrap();
        let frozen = manager
            .freeze_upper("source", device.to_str().unwrap())
            .await
            .unwrap();
        let frozen_dir = frozen.dir.clone();
        // The node stopped with it, a seed's say, still there.
        std::mem::forget(frozen);

        let restarted = OverlayBdManager::new("unused-convertor", &cache, Vec::new());
        restarted.recover().await;
        assert!(!frozen_dir.exists());
        // The VM's own config dir stays.
        assert!(cache.join("source").join("config.json").is_file());
    }

    #[tokio::test]
    async fn a_persistent_writable_layer_is_not_frozen() {
        let dir = tempfile::TempDir::new().unwrap();
        let pool = dir.path().join("pool");
        tokio::fs::create_dir(&pool).await.unwrap();
        let (manager, _) = cache_with_disk(&dir, "source", Some(&pool)).await;

        let error = manager.write_back_upper("source").await.unwrap_err();
        assert!(error.to_string().contains("persistent"), "{error}");
    }

    #[test]
    fn a_conversion_is_named_by_the_image_digest() {
        let hex = "0123456789abcdef".repeat(4);
        let digest = format!("sha256:{hex}");
        let conversion = Conversion::of("registry:5000/test/alpine:3.20", &digest).unwrap();
        assert_eq!(
            conversion.input_ref(),
            format!("registry:5000/test/alpine:sha256-{hex}")
        );
        assert_eq!(
            conversion.output_ref(),
            format!("registry:5000/test/alpine:sha256-{hex}_overlaybd")
        );
        // Valid references: a digest's ':' has no place in a tag.
        Reference::try_from(conversion.output_ref()).unwrap();
        // The same image under another tag is the same conversion.
        assert_eq!(
            Conversion::of("registry:5000/test/alpine", &digest).unwrap(),
            conversion
        );
    }

    #[test]
    fn a_pinned_conversion_is_pulled_by_its_manifest_digest() {
        let conversion = Conversion::of(
            "registry:5000/test/alpine:3.20",
            &format!("sha256:{}", "ab".repeat(32)),
        )
        .unwrap();
        let manifest_digest = format!("sha256:{}", "cd".repeat(32));

        let pinned = Reference::try_from(conversion.pinned_ref(&manifest_digest)).unwrap();

        let output = Reference::try_from(conversion.output_ref()).unwrap();
        assert_eq!(pinned.registry(), output.registry());
        assert_eq!(pinned.repository(), output.repository());
        assert_eq!(pinned.digest(), Some(manifest_digest.as_str()));
        // overlaybd-tcmu fetches its blobs from the repository's.
        assert_eq!(
            repo_blob_url(
                &conversion.pinned_ref(&manifest_digest),
                "http://registry:5000/"
            )
            .unwrap(),
            "http://registry:5000/v2/test/alpine/blobs/"
        );
    }

    #[tokio::test]
    async fn a_rate_limited_request_is_made_again() {
        let attempts = AtomicUsize::new(0);
        let result = rate_limited(|| async {
            match attempts.fetch_add(1, Ordering::SeqCst) {
                0 => Err(OciDistributionError::ServerError {
                    code: 429,
                    url: "https://registry.invalid/v2/".into(),
                    message: "Rate exceeded".into(),
                }),
                _ => Ok("manifest"),
            }
        })
        .await;
        assert_eq!(result.unwrap(), "manifest");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);

        let attempts = AtomicUsize::new(0);
        let result: Result<(), _> = rate_limited(|| async {
            attempts.fetch_add(1, Ordering::SeqCst);
            Err(OciDistributionError::ServerError {
                code: 500,
                url: "https://registry.invalid/v2/".into(),
                message: "internal error".into(),
            })
        })
        .await;
        assert!(result.is_err());
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn accepts_dev_paths_for_recovery() {
        assert!(looks_like_device_path("/dev/sdb"));
    }

    #[test]
    fn rejects_non_device_recovery_results() {
        assert!(!looks_like_device_path(""));
        assert!(!looks_like_device_path("success"));
        assert!(!looks_like_device_path("sdb"));
    }
}
