//! Flattened EROFS images of OCI images, which VMs boot from through
//! virtio-pmem: the guest mounts one with DAX, under an overlayfs.
//!
//! An image is pulled straight from its own registry and built once per
//! manifest digest, as `<dir>/sha256-<hex>.erofs`, with the Env, Entrypoint and Cmd
//! of its config beside it in `<dir>/sha256-<hex>.json`. Each layer becomes an
//! EROFS image of its own (`mkfs.erofs --tar=f --aufs`, which turns the layer's
//! whiteouts into overlayfs ones), and mkfs.erofs's rebuild mode merges those
//! into one image with their data copied in and the whiteouts applied
//! (`--clean=data --ovlfs-strip=1`). That merge needs erofs-utils 1.9.4: 1.8.10
//! and 1.9.1 fail on the first file with data (EOPNOTSUPP).
//!
//! Every file's data is in whole 4 KiB blocks (`-b4096 -Enoinline_data`): DAX
//! silently reads a file whose tail is inline in its inode through the page
//! cache instead.
//!
//! A cluster can keep the images its nodes build in a registry ([`cache`]), so
//! each is built once. A host with ublk serves an image it gets from there
//! before it has all of it ([`lazy`]): `<dir>/sha256-<hex>.erofs` is then a
//! link to the block device that serves the image ([`ublk`]) until the image
//! is whole in `<dir>/sha256-<hex>.partial`, which then takes its name. VMs
//! and their snapshots only ever name `.erofs`, so each maps whichever there
//! is when it starts.

mod cache;
mod lazy;
mod ublk;

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

pub use cache::CacheRegistry;
use guest_protocol::user::User;
use oci_client::Reference;
use oci_client::client::Client;
use oci_client::manifest::{
    IMAGE_DOCKER_LAYER_GZIP_MEDIA_TYPE, IMAGE_DOCKER_LAYER_TAR_MEDIA_TYPE,
    IMAGE_LAYER_GZIP_MEDIA_TYPE, IMAGE_LAYER_MEDIA_TYPE, OciDescriptor, OciImageManifest,
};
use oci_client::secrets::RegistryAuth;
use thiserror::Error;
use tokio::fs::{File, OpenOptions};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufWriter};
use tokio::process::Command;
use tokio::sync::Mutex;
use tracing::{error, info, warn};
use uuid::Uuid;

use lazy::{Fill, LazyImage, Source};

use crate::image_preflight::{
    PreflightCheckResult, architecture_check, boot_mode_check, configured_or_default_path,
};
use crate::oci_config::{OciImageConfig, OciImageConfigDetails};
use crate::registry::{RegistryClients, pull_blob, rate_limited};

/// What an image's size is a multiple of: virtio-pmem maps a device in 2 MiB
/// sections.
const PMEM_ALIGN: u64 = 2 * 1024 * 1024;

/// Where in an EROFS image its superblock keeps the number of inodes.
const SUPERBLOCK_INODE_COUNT: u64 = 1024 + 16;

/// The oldest erofs-utils whose rebuild mode merges layer images with their
/// data (`--clean=data`): 1.8.10 and 1.9.1 fail on the first file with data.
const MIN_EROFS_UTILS: [u32; 3] = [1, 9, 4];

/// How much of a layer is buffered on its way to disk.
const LAYER_WRITE_BUFFER: usize = 1024 * 1024;

#[derive(Debug, Error)]
pub enum ErofsError {
    #[error("invalid image reference {0}: {1}")]
    InvalidReference(String, String),

    #[error("registry: {0}")]
    Registry(String),

    #[error(
        "layer {digest} is {media_type}; only tar, gzip-compressed tar, and zstd-compressed tar layers are supported"
    )]
    UnsupportedLayer { digest: String, media_type: String },

    #[error("mkfs.erofs: {0}")]
    Mkfs(String),

    #[error("mkfs.erofs made an image with nothing in it")]
    Empty,

    #[error("lazy image: {0}")]
    Lazy(String),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

/// An OCI image as one EROFS image, ready for virtio-pmem.
#[derive(Debug)]
pub struct ErofsImage {
    pub path: PathBuf,
    /// The digest of the manifest it was built from, `sha256:<hex>`.
    pub digest: String,
    /// The size of the file, a multiple of 2 MiB.
    pub size_bytes: u64,
    /// SHA-256 digest (`sha256:<hex>`) of the EROFS image bytes themselves,
    /// used to verify byte-for-byte identity across hosts before live migration.
    pub image_sha256: String,
    pub config: OciImageConfigDetails,
}

/// Keeps a cached EROFS image digest pinned against LRU garbage collection
/// while an in-process consumer (VM boot, preflight, commit, migration receive)
/// is still opening or using its file.
pub struct ImagePin {
    digest: String,
    pins: Arc<std::sync::Mutex<HashMap<String, usize>>>,
}

impl Drop for ImagePin {
    fn drop(&mut self) {
        let mut pins = self.pins.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = pins.get_mut(&self.digest) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                pins.remove(&self.digest);
            }
        }
    }
}

/// Minimum age since last use before LRU cache GC may evict an unreferenced
/// EROFS image. Covers cross-RPC gaps such as `ImportErofsImage` followed by
/// `CreateVm` or `ReceiveMigration`.
const DEFAULT_GC_MIN_AGE: Duration = Duration::from_secs(300);

/// The EROFS images of a node, in one directory.
pub struct ErofsImages {
    dir: PathBuf,
    mkfs_erofs: PathBuf,
    /// A lock per image, by the name of its files: two imports of one image
    /// at once (a template's pool filling up) build it once.
    builds: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    clients: RegistryClients,
    lazy: Option<LazyImages>,
    /// Optional LRU disk budget for cached `.erofs` images in `dir`.
    max_cache_bytes: Option<u64>,
    /// Minimum age since last touch before an unreferenced image can be evicted.
    gc_min_age: Duration,
    /// Active in-process pins protecting images from GC between import and open.
    pins: Arc<std::sync::Mutex<HashMap<String, usize>>>,
}

/// The lazy images a node serves, on a host that can.
pub struct LazyImages {
    /// The newest last: an image whose fill failed is served on to the VMs
    /// that map it while a new one fills.
    served: std::sync::Mutex<Vec<Served>>,
}

/// A lazy image and the device that serves it.
struct Served {
    /// The manifest digest of the image.
    digest: String,
    image: Arc<LazyImage>,
    device: ublk::Device,
}

impl LazyImages {
    /// Serving lazy images takes ublk_drv with user recovery, and root.
    pub fn detect() -> Result<Self, String> {
        ublk::available()?;
        Ok(Self {
            served: std::sync::Mutex::default(),
        })
    }

    fn served(&self) -> std::sync::MutexGuard<'_, Vec<Served>> {
        self.served.lock().unwrap()
    }

    /// The image of the manifest `digest` served last.
    fn image(&self, digest: &str) -> Option<Arc<LazyImage>> {
        self.served()
            .iter()
            .rev()
            .find(|served| served.digest == digest)
            .map(|served| served.image.clone())
    }
}

/// What `<dir>/sha256-<hex>.source.json` keeps of a lazy image still
/// filling, to fetch it again after the host restarts.
#[derive(serde::Serialize, serde::Deserialize)]
struct SourceRecord {
    cache: String,
    reference: String,
    layer: OciDescriptor,
    #[serde(default)]
    chunk_digests: Option<OciDescriptor>,
}

/// The files of an image.
#[derive(Clone)]
struct Files {
    /// The image, or a link to the device serving it while it fills.
    image: PathBuf,
    config: PathBuf,
    /// Cached `sha256:<hex>` digest of the EROFS image bytes.
    sha256: PathBuf,
    /// A lazy image while it fills.
    partial: PathBuf,
    /// Where a lazy image still filling comes from ([`SourceRecord`]).
    source: PathBuf,
    /// Persisted per-chunk SHA-256 digests (`ChunkDigests::encode`) for a lazy
    /// image so recovered devices after a node restart still verify every chunk.
    digests: PathBuf,
}

/// How often unused devices are looked for, and removed.
const DEVICE_COLLECTION_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

impl ErofsImages {
    /// `insecure_registries` are the registries to pull images from over
    /// plain HTTP besides those on localhost or 127.0.0.1. With `lazy`, an
    /// image a cache has is served before it is all here.
    pub fn new(
        dir: PathBuf,
        mkfs_erofs: PathBuf,
        insecure_registries: Vec<String>,
        lazy: Option<LazyImages>,
    ) -> Self {
        Self {
            dir,
            mkfs_erofs,
            builds: Mutex::default(),
            clients: RegistryClients::new(insecure_registries),
            lazy,
            max_cache_bytes: None,
            gc_min_age: DEFAULT_GC_MIN_AGE,
            pins: Arc::default(),
        }
    }

    pub fn with_max_cache_bytes(mut self, max_cache_bytes: Option<u64>) -> Self {
        self.max_cache_bytes = max_cache_bytes.filter(|&bytes| bytes > 0);
        self
    }

    #[cfg(test)]
    pub fn with_gc_min_age(mut self, min_age: Duration) -> Self {
        self.gc_min_age = min_age;
        self
    }

    /// Pin `digest` against LRU cache GC until the returned [`ImagePin`] drops.
    pub fn pin(&self, digest: &str) -> ImagePin {
        let mut pins = self.pins.lock().unwrap_or_else(|e| e.into_inner());
        *pins.entry(digest.to_string()).or_insert(0) += 1;
        ImagePin {
            digest: digest.to_string(),
            pins: self.pins.clone(),
        }
    }

    fn is_pinned(&self, digest: &str) -> bool {
        self.pins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(digest)
    }

    fn is_lazy_served(&self, digest: &str) -> bool {
        self.lazy
            .as_ref()
            .is_some_and(|lazy| lazy.served().iter().any(|s| s.digest == digest))
    }

    /// Directory holding this node's `.erofs` images.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Path to `mkfs.erofs` (used to locate sibling `dump.erofs` / `fsck.erofs`).
    pub fn mkfs_erofs(&self) -> &Path {
        &self.mkfs_erofs
    }

    /// Preflight an OCI image for EROFS boot completely in userspace (no host
    /// kernel filesystem mount).
    pub async fn preflight_boot(
        &self,
        image_ref: &str,
        cache: Option<&CacheRegistry>,
        architecture: &str,
        boot_mode: &str,
        qarax_init_binary: Option<&Path>,
    ) -> Result<(String, Vec<PreflightCheckResult>), ErofsError> {
        let mut checks = vec![boot_mode_check(boot_mode)];

        let source = Reference::try_from(image_ref)
            .map_err(|e| ErofsError::InvalidReference(image_ref.to_string(), e.to_string()))?;
        let client = self.clients.get(&source, Vec::new()).await;
        let (manifest, digest) =
            rate_limited(|| client.pull_image_manifest(&source, &RegistryAuth::Anonymous))
                .await
                .map_err(|e| ErofsError::Registry(format!("pull manifest of {image_ref}: {e}")))?;

        let pinned_ref = Reference::with_digest(
            source.registry().to_string(),
            source.repository().to_string(),
            digest.clone(),
        )
        .whole();

        let config_bytes = rate_limited(|| pull_blob(&client, &source, &manifest.config))
            .await
            .map_err(|e| ErofsError::Registry(format!("pull config of {image_ref}: {e}")))?;
        let oci_config: OciImageConfig = serde_json::from_slice(&config_bytes)?;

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

        let (image, _pin) = match self.import_pinned(&pinned_ref, cache).await {
            Ok((image, pin)) => {
                // Ensure the full EROFS file is locally present and verified before inspecting it.
                if let Err(e) = self.complete(&image.digest).await {
                    checks.push(PreflightCheckResult::fail("erofs_import", e.to_string()));
                    return Ok((pinned_ref, checks));
                }
                checks.push(PreflightCheckResult::ok(
                    "erofs_import",
                    format!(
                        "prepared EROFS image at {} ({} bytes)",
                        image.path.display(),
                        image.size_bytes
                    ),
                ));
                (image, pin)
            }
            Err(e) => {
                checks.push(PreflightCheckResult::fail("erofs_import", e.to_string()));
                return Ok((pinned_ref, checks));
            }
        };

        let dump_erofs = erofs_tool(&self.mkfs_erofs, "dump.erofs");
        checks
            .push(validate_erofs_guest_command(&dump_erofs, &image.path, &oci_config.config).await);
        checks.push(validate_erofs_user(&dump_erofs, &image.path, &oci_config.config).await);

        let init_check = match qarax_init_binary {
            Some(path) if path.is_file() => PreflightCheckResult::ok(
                "qarax_init",
                format!(
                    "qarax-init available at {} (packaged in per-VM initramfs)",
                    path.display()
                ),
            ),
            Some(path) => PreflightCheckResult::fail(
                "qarax_init",
                format!("qarax-init binary is missing at {}", path.display()),
            ),
            None => PreflightCheckResult::fail(
                "qarax_init",
                "qarax-init binary is not configured on this node",
            ),
        };
        checks.push(init_check);

        Ok((pinned_ref, checks))
    }

    /// Whether the image of `digest` is currently a symlink to a lazy ublk
    /// block device rather than a completed regular file.
    pub async fn is_lazy(&self, digest: &str) -> bool {
        self.files(digest).is_ok_and(|files| {
            std::fs::symlink_metadata(&files.image).is_ok_and(|meta| meta.file_type().is_symlink())
        })
    }

    /// Evict oldest unreferenced `.erofs` image files when total disk usage
    /// exceeds `max_cache_bytes`. Never evicts images in `protected_digests`,
    /// images currently pinned or being built, active lazy devices, or images
    /// touched within `gc_min_age`.
    pub async fn gc(&self, protected_digests: &HashSet<String>) -> Result<u64, ErofsError> {
        let Some(budget) = self.max_cache_bytes else {
            return Ok(0);
        };
        let mut active: HashSet<String> = protected_digests.clone();
        if let Some(lazy) = &self.lazy {
            for served in lazy.served().iter() {
                active.insert(served.digest.clone());
            }
        }
        {
            let pins = self.pins.lock().unwrap_or_else(|e| e.into_inner());
            for digest in pins.keys() {
                active.insert(digest.clone());
            }
        }

        let now = SystemTime::now();
        let cutoff = now.checked_sub(self.gc_min_age);
        let mut candidates: Vec<(String, Files, u64, SystemTime)> = Vec::new();
        let mut total_bytes: u64 = 0;
        let mut entries = match tokio::fs::read_dir(&self.dir).await {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e.into()),
        };
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name();
            let Some(hex) = name
                .to_str()
                .and_then(|n| n.strip_prefix("sha256-"))
                .and_then(|n| n.strip_suffix(".erofs"))
            else {
                continue;
            };
            let meta = match tokio::fs::symlink_metadata(entry.path()).await {
                Ok(meta) if meta.is_file() => meta,
                _ => continue,
            };
            let size = meta.len();
            total_bytes = total_bytes.saturating_add(size);
            let digest = format!("sha256:{hex}");
            if active.contains(&digest) {
                continue;
            }
            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            if cutoff.is_some_and(|cutoff| mtime > cutoff) {
                continue;
            }
            if let Ok(files) = self.files(&digest) {
                candidates.push((digest, files, size, mtime));
            }
        }
        if total_bytes <= budget {
            return Ok(0);
        }

        // Oldest touched images first.
        candidates.sort_by_key(|(_, _, _, mtime)| *mtime);
        let mut reclaimed: u64 = 0;
        for (digest, files, size, _) in candidates {
            if total_bytes <= budget {
                break;
            }
            let Ok(lock) = self.try_lock(&digest).await else {
                continue;
            };
            let Some(_guard) = lock else {
                continue;
            };
            // Re-check under the per-digest lock to close TOCTOU races with
            // concurrent imports, preflight, commits, or VM boots.
            if self.is_pinned(&digest) || self.is_lazy_served(&digest) {
                continue;
            }
            let Ok(meta) = tokio::fs::symlink_metadata(&files.image).await else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let fresh_cutoff = SystemTime::now().checked_sub(self.gc_min_age);
            if let Ok(mtime) = meta.modified()
                && fresh_cutoff.is_some_and(|c| mtime > c)
            {
                continue;
            }
            remove_if_there(&files.image).await;
            remove_if_there(&files.config).await;
            remove_if_there(&files.sha256).await;
            remove_if_there(&files.digests).await;
            total_bytes = total_bytes.saturating_sub(size);
            reclaimed = reclaimed.saturating_add(size);
            info!("Evicted cached EROFS image {digest} ({size} bytes) to stay under cache budget");
        }
        Ok(reclaimed)
    }

    async fn try_lock(
        &self,
        digest: &str,
    ) -> Result<Option<tokio::sync::OwnedMutexGuard<()>>, ErofsError> {
        let lock = self
            .builds
            .lock()
            .await
            .entry(file_name(digest)?)
            .or_default()
            .clone();
        Ok(lock.try_lock_owned().ok())
    }

    /// The flattened EROFS image of `image_ref`, pulled straight from its own
    /// registry. A multi-platform image is the one for this node's platform.
    ///
    /// The image is built once per digest of the manifest its reference
    /// names now: a tag that moved upstream gets an image of its own. A
    /// reference pinned to a manifest this node has built needs no registry,
    /// so a VM whose image is here starts while its registry is unreachable.
    ///
    /// With a `cache`, the image is downloaded from it when it has one, and
    /// an image built here is pushed to it. The cache only saves building the
    /// image: an import whose cache fails builds the image, or keeps it
    /// unpushed, and logs why. On a host that serves lazy images, an image
    /// from the cache is served at once, while it downloads.
    pub async fn import(
        &self,
        image_ref: &str,
        cache: Option<&CacheRegistry>,
    ) -> Result<ErofsImage, ErofsError> {
        self.import_pinned(image_ref, cache)
            .await
            .map(|(image, _pin)| image)
    }

    /// Like [`Self::import`], but also returns an [`ImagePin`] acquired before
    /// the build lock is released so cache GC cannot evict the image before
    /// the caller opens or mounts it.
    pub async fn import_pinned(
        &self,
        image_ref: &str,
        cache: Option<&CacheRegistry>,
    ) -> Result<(ErofsImage, ImagePin), ErofsError> {
        let source = Reference::try_from(image_ref)
            .map_err(|e| ErofsError::InvalidReference(image_ref.to_string(), e.to_string()))?;
        if let Some(digest) = source.digest() {
            let pin = self.pin(digest);
            if let Some(image) = self.built(digest).await? {
                return Ok((image, pin));
            }
        }

        let client = self.clients.get(&source, Vec::new()).await;
        let (manifest, digest) =
            rate_limited(|| client.pull_image_manifest(&source, &RegistryAuth::Anonymous))
                .await
                .map_err(|e| {
                    ErofsError::Registry(format!("fetch the manifest of {image_ref}: {e}"))
                })?;

        let pin = self.pin(&digest);
        let _build = self.lock(&digest).await?;

        if let Some(image) = self.built(&digest).await? {
            info!(
                "{image_ref} ({digest}) is already built as {}",
                image.path.display()
            );
            return Ok((image, pin));
        }
        if let Some(cache) = cache {
            let started = Instant::now();
            match self.download(cache, &source, &digest).await {
                Ok(Some(image)) => {
                    info!(
                        "Got {image_ref} ({digest}) from {cache} as {} in {:?}",
                        image.path.display(),
                        started.elapsed()
                    );
                    return Ok((image, pin));
                }
                Ok(None) => info!("{cache} has no EROFS image of {image_ref} ({digest}) yet"),
                Err(e) => warn!(
                    "Failed to download {image_ref} ({digest}) from {cache}, building it instead: {e}"
                ),
            }
        }

        let started = Instant::now();
        let image = self.build(&client, &source, &manifest, digest).await?;
        info!(
            "Built {image_ref} ({}) as {} in {:?}",
            image.digest,
            image.path.display(),
            started.elapsed()
        );

        if let Some(cache) = cache {
            let started = Instant::now();
            match self.publish(cache, &source, &image).await {
                Ok(()) => info!(
                    "Pushed {image_ref} ({}) to {cache} in {:?}",
                    image.digest,
                    started.elapsed()
                ),
                Err(e) => warn!(
                    "Failed to push {image_ref} ({}) to {cache}: {e}",
                    image.digest
                ),
            }
        }
        Ok((image, pin))
    }

    /// Hold the lock of the image of the manifest `digest`.
    async fn lock(&self, digest: &str) -> Result<tokio::sync::OwnedMutexGuard<()>, ErofsError> {
        let lock = self
            .builds
            .lock()
            .await
            .entry(file_name(digest)?)
            .or_default()
            .clone();
        Ok(lock.lock_owned().await)
    }

    /// The image built from the manifest `digest` of `source`, downloaded
    /// from `cache` into place, or served lazily while it downloads; `None`
    /// if the cache doesn't have it.
    async fn download(
        &self,
        cache: &CacheRegistry,
        source: &Reference,
        digest: &str,
    ) -> Result<Option<ErofsImage>, ErofsError> {
        let reference = cache.reference(source, digest)?;
        let client = self.clients.get(&reference, cache.plain_http()).await;
        let Some(artifact) = cache::lookup(&client, &reference).await? else {
            return Ok(None);
        };
        if let Some(lazy) = &self.lazy {
            match self
                .serve_lazily(lazy, cache, &client, &reference, &artifact, digest)
                .await
            {
                Ok(image) => return Ok(Some(image)),
                Err(e) => warn!("Failed to serve {reference} lazily, downloading it instead: {e}"),
            }
        }
        let work = self.work_dir("download", digest).await?;
        let image = work.0.join("image.erofs");
        let config = cache::download(&client, &reference, &artifact, &image).await?;
        self.install(
            digest.to_string(),
            config,
            &work,
            &image,
            Some(artifact.image.digest.clone()),
        )
        .await
        .map(Some)
    }

    /// Push `image`, built from the manifest of `source` it names, to
    /// `cache`.
    async fn publish(
        &self,
        cache: &CacheRegistry,
        source: &Reference,
        image: &ErofsImage,
    ) -> Result<(), ErofsError> {
        let reference = cache.reference(source, &image.digest)?;
        let client = self.clients.get(&reference, cache.plain_http()).await;
        cache::publish(&client, &reference, image).await
    }

    /// The files of the image built from the manifest with `digest`.
    fn files(&self, digest: &str) -> Result<Files, ErofsError> {
        let name = file_name(digest)?;
        Ok(Files {
            image: self.dir.join(format!("{name}.erofs")),
            config: self.dir.join(format!("{name}.json")),
            sha256: self.dir.join(format!("{name}.erofs.sha256")),
            partial: self.dir.join(format!("{name}.partial")),
            source: self.dir.join(format!("{name}.source.json")),
            digests: self.dir.join(format!("{name}.digests")),
        })
    }

    /// The image built from the manifest with `digest`, if this node has it,
    /// or serves it lazily. [`Self::install`] and [`Self::serve_lazily`]
    /// move the config into place before the image, so an image whose file
    /// is there has its config too.
    async fn built(&self, digest: &str) -> Result<Option<ErofsImage>, ErofsError> {
        let files = self.files(digest)?;
        // A link to a device that is gone (the host restarted) is no image.
        if !tokio::fs::try_exists(&files.image).await? {
            return Ok(None);
        }
        // The size of a device is no file's.
        let lazy_size = self
            .lazy
            .as_ref()
            .and_then(|lazy| lazy.image(digest))
            .map(|image| image.size);
        let (size_bytes, image_sha256) = match lazy_size {
            Some(size) => {
                let sha = match read_cached_sha256(&files.sha256).await {
                    Some(sha) => sha,
                    None => self
                        .source(&files)
                        .await
                        .map(|s| s.layer.digest)
                        .unwrap_or_default(),
                };
                (size, sha)
            }
            None => {
                touch_mtime(&files.image);
                let size = tokio::fs::metadata(&files.image).await?.len();
                let sha = match read_cached_sha256(&files.sha256).await {
                    Some(sha) => sha,
                    None => {
                        let sha = sha256_file(files.image.clone()).await?;
                        if let Err(e) = write_synced(&files.sha256, sha.as_bytes()).await {
                            warn!(
                                "Failed to cache EROFS sha256 at {}: {e}",
                                files.sha256.display()
                            );
                        }
                        sha
                    }
                };
                (size, sha)
            }
        };
        Ok(Some(ErofsImage {
            size_bytes,
            image_sha256,
            config: serde_json::from_slice(&tokio::fs::read(&files.config).await?)?,
            path: files.image,
            digest: digest.to_string(),
        }))
    }

    /// A VM that maps the device of a lazy image starts to boot from the
    /// image of the manifest `digest`: the first such boot's reads become the
    /// image's boot trace.
    pub fn booting(&self, digest: &str) {
        if let Some(image) = self.lazy.as_ref().and_then(|lazy| lazy.image(digest)) {
            image.note_boot();
        }
    }

    /// Wait until the image of the manifest `digest` is whole in its file,
    /// for a hypervisor that can't map a block device: at once, unless the
    /// image is lazy and still filling.
    pub async fn complete(&self, digest: &str) -> Result<(), ErofsError> {
        let files = self.files(digest)?;
        if tokio::fs::symlink_metadata(&files.image)
            .await
            .is_ok_and(|metadata| metadata.is_file())
        {
            return Ok(());
        }
        let Some(mut fill) = self
            .lazy
            .as_ref()
            .and_then(|lazy| lazy.image(digest))
            .map(|image| image.watch())
        else {
            return Err(ErofsError::Lazy(format!(
                "{digest} is neither here whole nor served"
            )));
        };
        let fill = fill
            .wait_for(|fill| *fill != Fill::Running)
            .await
            .map_err(|_| ErofsError::Lazy(format!("{digest} is no longer served")))?
            .clone();
        match fill {
            Fill::Complete => Ok(()),
            Fill::Failed(e) => Err(ErofsError::Lazy(e)),
            Fill::Running => unreachable!("waited for the fill to end"),
        }
    }

    /// Serve the cached image `artifact` of the manifest `digest` lazily:
    /// with its config in place, from a device its image file links to,
    /// while it downloads.
    async fn serve_lazily(
        &self,
        lazy: &LazyImages,
        cache: &CacheRegistry,
        client: &Client,
        reference: &Reference,
        artifact: &cache::Artifact,
        digest: &str,
    ) -> Result<ErofsImage, ErofsError> {
        let files = self.files(digest)?;
        let config = cache::config(client, reference, artifact).await?;
        write_synced(&files.config, &serde_json::to_vec(&config)?).await?;
        let image_sha256 = artifact.image.digest.clone();
        write_synced(&files.sha256, image_sha256.as_bytes()).await?;
        let record = SourceRecord {
            cache: cache.to_string(),
            reference: reference.to_string(),
            layer: artifact.image.clone(),
            chunk_digests: artifact.chunk_digests.clone(),
        };
        write_synced(&files.source, &serde_json::to_vec(&record)?).await?;
        let source = Source {
            client: client.clone(),
            reference: reference.clone(),
            layer: artifact.image.clone(),
            chunk_digests: artifact.chunk_digests.clone(),
        };
        match self.start_lazy(lazy, digest, &files, source).await {
            Ok(size_bytes) => Ok(ErofsImage {
                path: files.image,
                digest: digest.to_string(),
                size_bytes,
                image_sha256,
                config,
            }),
            Err(e) => {
                remove_if_there(&files.source).await;
                remove_if_there(&files.partial).await;
                remove_if_there(&files.digests).await;
                remove_if_there(&files.sha256).await;
                Err(e)
            }
        }
    }

    /// Serve the image of the manifest `digest` from `source`, from the
    /// start: a device for an empty `.partial`, linked to as its `.erofs`,
    /// and a fill. Returns the image's size.
    async fn start_lazy(
        &self,
        lazy: &LazyImages,
        digest: &str,
        files: &Files,
        source: Source,
    ) -> Result<u64, ErofsError> {
        let size = u64::try_from(source.layer.size).unwrap_or(0);
        if size == 0 || !size.is_multiple_of(PMEM_ALIGN) {
            return Err(ErofsError::Lazy(format!(
                "the image of {} is {size} bytes, not a whole number of 2 MiB sections",
                source.reference
            )));
        }
        // A new file: a device whose image failed may still serve the old one.
        remove_if_there(&files.partial).await;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&files.partial)?;
        file.set_len(size)?;
        let trace = boot_trace(&source, digest).await;
        let digests = match load_chunk_digests(&files.digests).await {
            Some(digests) => Some(digests),
            None => {
                let fetched = chunk_digests(&source).await;
                if let Some(ref table) = fetched
                    && let Err(e) = write_synced(&files.digests, &table.encode()).await
                {
                    warn!(
                        "Failed to persist chunk digests at {}: {e}",
                        files.digests.display()
                    );
                }
                fetched
            }
        };
        let image = Arc::new(LazyImage::empty(file, size, trace.as_ref(), digests));
        image.fetch_first(&source).await.map_err(ErofsError::Lazy)?;
        let device = ublk::add(
            ublk::Record {
                erofs_image: digest.to_string(),
            },
            image.clone(),
        )
        .await
        .map_err(ErofsError::Lazy)?;
        if let Err(e) = link(&device.path, &files.image).await {
            if let Err(e) = ublk::remove(device.id) {
                warn!("{e}");
            }
            return Err(e.into());
        }
        info!(
            "Serving {} lazily from {}, fetching it from {}",
            files.image.display(),
            device.path.display(),
            source.reference
        );
        if let Some(trace) = &trace {
            info!(
                "Fetching the {} chunks the boot trace of {} names first",
                trace.chunks.len(),
                files.image.display()
            );
        }
        lazy.served().push(Served {
            digest: digest.to_string(),
            image: image.clone(),
            device,
        });
        tokio::spawn(fill(digest.to_string(), image, source, files.clone()));
        Ok(size)
    }

    /// Take over the lazy images the qarax-node before this one served: each
    /// device of ours is recovered now, so the VMs that map it go on, and
    /// each image still filling is fetched again from the start, on a new
    /// device, in the background, if its device went with a host restart.
    pub async fn resume_lazy(self: &Arc<Self>) {
        let Some(lazy) = &self.lazy else {
            return;
        };
        let devices = tokio::task::spawn_blocking(ublk::ours)
            .await
            .unwrap_or_default();
        let mut resumed = HashSet::new();
        for (id, record) in devices {
            let digest = record.erofs_image.clone();
            match self.recover_device(lazy, id, record).await {
                Ok(()) => {
                    info!("Recovered ublk device {id} of {digest}");
                    resumed.insert(digest);
                }
                Err(e) => {
                    warn!("Failed to recover ublk device {id} of {digest}, deleting it: {e}");
                    if let Err(e) = ublk::delete(id) {
                        warn!("{e}");
                    }
                }
            }
        }

        let images = self.clone();
        tokio::spawn(async move { images.restart_lazy_images(resumed).await });
    }

    /// Serve again, from the start, the lazy images still filling whose
    /// devices are gone, all but those `resumed`.
    async fn restart_lazy_images(&self, resumed: HashSet<String>) {
        let Some(lazy) = &self.lazy else {
            return;
        };
        let mut entries = match tokio::fs::read_dir(&self.dir).await {
            Ok(entries) => entries,
            Err(e) => {
                warn!("Failed to list {}: {e}", self.dir.display());
                return;
            }
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name();
            let Some(hex) = name
                .to_str()
                .and_then(|name| name.strip_prefix("sha256-"))
                .and_then(|name| name.strip_suffix(".source.json"))
            else {
                continue;
            };
            let digest = format!("sha256:{hex}");
            if resumed.contains(&digest) {
                continue;
            }
            if let Err(e) = self.restart_lazy(lazy, &digest).await {
                warn!("Failed to serve {digest} lazily again: {e}");
                if let Ok(files) = self.files(&digest) {
                    remove_if_there(&files.source).await;
                    remove_if_there(&files.partial).await;
                    remove_if_there(&files.digests).await;
                    remove_link(&files.image).await;
                }
            }
        }
    }

    /// Serve the device `id`, which a qarax-node before this one served, from
    /// its image's file: the whole image, or the `.partial` of one still
    /// filling, which is fetched again.
    async fn recover_device(
        &self,
        lazy: &LazyImages,
        id: u32,
        record: ublk::Record,
    ) -> Result<(), ErofsError> {
        let digest = record.erofs_image.clone();
        let files = self.files(&digest)?;
        let whole = tokio::fs::symlink_metadata(&files.image)
            .await
            .is_ok_and(|metadata| metadata.is_file());
        let (image, source) = if whole {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&files.image)?;
            let size = file.metadata()?.len();
            (Arc::new(LazyImage::complete(file, size)), None)
        } else {
            let source = self.source(&files).await?;
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&files.partial)?;
            let size = file.metadata()?.len();
            // No boot trace: the VMs that map the device wait for its
            // recovery, which mustn't wait on the cache. Load persisted
            // chunk digests from local disk so recovered chunks remain verified.
            let digests = load_chunk_digests(&files.digests).await;
            (
                Arc::new(LazyImage::empty(file, size, None, digests)),
                Some(source),
            )
        };
        let device = ublk::recover(id, record, image.clone())
            .await
            .map_err(ErofsError::Lazy)?;
        lazy.served().push(Served {
            digest: digest.clone(),
            image: image.clone(),
            device,
        });
        if let Some(source) = source {
            tokio::spawn(fill(digest, image, source, files));
        }
        Ok(())
    }

    /// Serve the lazy image of the manifest `digest` again, from the start:
    /// its device went with a host restart. An import may have got the image
    /// meanwhile.
    async fn restart_lazy(&self, lazy: &LazyImages, digest: &str) -> Result<(), ErofsError> {
        let _lock = self.lock(digest).await?;
        if self.built(digest).await?.is_some() {
            return Ok(());
        }
        let files = self.files(digest)?;
        let source = self.source(&files).await?;
        self.start_lazy(lazy, digest, &files, source)
            .await
            .map(drop)
    }

    /// Where the lazy image whose files are `files` comes from.
    async fn source(&self, files: &Files) -> Result<Source, ErofsError> {
        let record: SourceRecord = serde_json::from_slice(&tokio::fs::read(&files.source).await?)?;
        let cache = CacheRegistry::parse(&record.cache).map_err(ErofsError::Lazy)?;
        let reference = Reference::try_from(record.reference.as_str())
            .map_err(|e| ErofsError::InvalidReference(record.reference.clone(), e.to_string()))?;
        let client = self.clients.get(&reference, cache.plain_http()).await;
        Ok(Source {
            client,
            reference,
            layer: record.layer,
            chunk_digests: record.chunk_digests,
        })
    }

    /// Remove, every [`DEVICE_COLLECTION_INTERVAL`], the devices of lazy
    /// images that no longer fill and that no VM maps. The file of a whole
    /// image has taken the name VMs map, so none maps its device again.
    pub async fn collect_devices(self: Arc<Self>) {
        let Some(lazy) = &self.lazy else {
            return;
        };
        loop {
            tokio::time::sleep(DEVICE_COLLECTION_INTERVAL).await;
            let done: Vec<_> = lazy
                .served()
                .iter()
                .filter(|served| served.image.fill() != Fill::Running)
                .map(|served| (served.digest.clone(), served.device.clone()))
                .collect();
            for (digest, device) in done {
                let path = device.path.clone();
                if tokio::task::spawn_blocking(move || ublk::mapped(&path))
                    .await
                    .unwrap_or(true)
                {
                    continue;
                }
                if let Err(e) = ublk::remove(device.id) {
                    warn!("{e}");
                    continue;
                }
                lazy.served().retain(|served| served.device.id != device.id);
                info!(
                    "Removed ublk device {} of {digest}, which no VM maps",
                    device.id
                );
            }
        }
    }

    /// Build the image `manifest` (with `digest`) describes in a directory of
    /// its own, and move it into place.
    async fn build(
        &self,
        client: &Client,
        source: &Reference,
        manifest: &OciImageManifest,
        digest: String,
    ) -> Result<ErofsImage, ErofsError> {
        // Refuse a layer mkfs.erofs can't unpack before pulling any.
        let compressions = manifest
            .layers
            .iter()
            .map(Compression::of)
            .collect::<Result<Vec<_>, _>>()?;

        let work = self.work_dir("build", &digest).await?;

        let config = rate_limited(|| pull_blob(client, source, &manifest.config))
            .await
            .map_err(|e| ErofsError::Registry(format!("pull the config of {source}: {e}")))?;
        let config: OciImageConfig = serde_json::from_slice(&config)?;

        let layers = futures::future::try_join_all(
            manifest.layers.iter().zip(compressions).enumerate().map(
                |(i, (layer, compression))| {
                    let path = work.0.join(format!("layer-{i}.tar"));
                    async move {
                        rate_limited(|| async {
                            let file = File::create(&path).await?;
                            client
                                .pull_blob(
                                    source,
                                    layer,
                                    BufWriter::with_capacity(LAYER_WRITE_BUFFER, file),
                                )
                                .await
                        })
                        .await
                        .map_err(|e| {
                            ErofsError::Registry(format!(
                                "pull layer {} of {source}: {e}",
                                layer.digest
                            ))
                        })?;
                        Ok::<_, ErofsError>(LayerTar { path, compression })
                    }
                },
            ),
        )
        .await?;

        let built = work.0.join("image.erofs");
        flatten(&self.mkfs_erofs, &layers, &work.0, &built).await?;
        self.install(digest, config.config, &work, &built, None)
            .await
    }

    /// A directory of its own for making the image of the manifest `digest`
    /// (`purpose` names how), removed when it is dropped.
    async fn work_dir(&self, purpose: &str, digest: &str) -> Result<WorkDir, ErofsError> {
        let name = file_name(digest)?;
        tokio::fs::create_dir_all(&self.dir).await?;
        Ok(WorkDir::create(
            self.dir
                .join(format!(".{purpose}-{name}-{}", Uuid::new_v4())),
        )
        .await?)
    }

    /// Move `image`, made in `work`, into place as the image of the manifest
    /// `digest`, with `config` and `sha256` beside it: the metadata first, so
    /// an image whose file is there has its metadata too.
    async fn install(
        &self,
        digest: String,
        config: OciImageConfigDetails,
        work: &WorkDir,
        image: &Path,
        known_sha256: Option<String>,
    ) -> Result<ErofsImage, ErofsError> {
        let files = self.files(&digest)?;
        let image_sha256 = match known_sha256 {
            Some(sha) => sha,
            None => sha256_file(image.to_path_buf()).await?,
        };
        let staged_config = work.0.join("config.json");
        let mut file = File::create(&staged_config).await?;
        file.write_all(&serde_json::to_vec(&config)?).await?;
        file.sync_all().await?;
        tokio::fs::rename(&staged_config, &files.config).await?;
        write_synced(&files.sha256, image_sha256.as_bytes()).await?;
        tokio::fs::rename(image, &files.image).await?;
        Ok(ErofsImage {
            size_bytes: tokio::fs::metadata(&files.image).await?.len(),
            image_sha256,
            config,
            path: files.image,
            digest,
        })
    }
}

/// Check that `mkfs_erofs` is there and new enough to build images: CentOS
/// Stream 10 and Ubuntu 26.04 ship erofs-utils that can't merge layers.
pub async fn check_mkfs_erofs(mkfs_erofs: &Path) -> Result<(), ErofsError> {
    let output = Command::new(mkfs_erofs)
        .arg("--version")
        .output()
        .await
        .map_err(|e| ErofsError::Mkfs(format!("run {}: {e}", mkfs_erofs.display())))?;
    // "mkfs.erofs (erofs-utils) 1.9.4", then the compressors it has.
    let stdout = String::from_utf8_lossy(&output.stdout);
    let first_line = stdout.lines().next().unwrap_or_default();
    let version = first_line.split_whitespace().last().unwrap_or_default();
    if erofs_utils_version(version) < MIN_EROFS_UTILS {
        return Err(ErofsError::Mkfs(format!(
            "{} is {first_line:?}; booting images from EROFS needs erofs-utils 1.9.4 or later",
            mkfs_erofs.display()
        )));
    }
    Ok(())
}

/// A version such as "1.9.4" as [1, 9, 4]: the leading digits of each part,
/// 0 for a part that has none or isn't there.
fn erofs_utils_version(version: &str) -> [u32; 3] {
    let mut parts = version.split('.').map(|part| {
        let digits = part.bytes().take_while(u8::is_ascii_digit).count();
        part[..digits].parse().unwrap_or(0)
    });
    [0; 3].map(|_| parts.next().unwrap_or(0))
}

/// The boot trace of the image of the manifest `digest` that `source` has,
/// from beside it in the cache: none if there is none or it can't be got,
/// and the image is fetched from the start then.
async fn boot_trace(source: &Source, digest: &str) -> Option<lazy::BootTrace> {
    cache::boot_trace(&source.client, &source.reference, digest)
        .await
        .unwrap_or_else(|e| {
            warn!("Failed to get the boot trace of {}: {e}", source.reference);
            None
        })
}

/// Per-chunk SHA-256 digests of `source`, if its cached artifact provides them.
async fn chunk_digests(source: &Source) -> Option<lazy::ChunkDigests> {
    let descriptor = source.chunk_digests.as_ref()?;
    match cache::chunk_digests(&source.client, &source.reference, descriptor).await {
        Ok(digests) => Some(digests),
        Err(e) => {
            warn!(
                "Failed to fetch chunk digests of {}, falling back to end-of-fill verification: {e}",
                source.reference
            );
            None
        }
    }
}

/// Load persisted per-chunk SHA-256 digests from local disk (no network I/O).
async fn load_chunk_digests(path: &Path) -> Option<lazy::ChunkDigests> {
    let bytes = match tokio::fs::read(path).await {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            warn!(
                "Failed to read persisted chunk digests {}: {e}",
                path.display()
            );
            return None;
        }
    };
    match lazy::ChunkDigests::decode(&bytes) {
        Ok(digests) => Some(digests),
        Err(e) => {
            warn!(
                "Ignoring malformed persisted chunk digests {}: {e}",
                path.display()
            );
            None
        }
    }
}

async fn read_cached_sha256(path: &Path) -> Option<String> {
    let raw = tokio::fs::read_to_string(path).await.ok()?;
    let trimmed = raw.trim();
    file_name(trimmed).ok()?;
    Some(trimmed.to_string())
}

async fn sha256_file(path: PathBuf) -> Result<String, ErofsError> {
    tokio::task::spawn_blocking(move || {
        use sha2::{Digest, Sha256};
        use std::io::Read;

        let mut file = std::fs::File::open(&path)?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        let hex: String = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Ok::<_, std::io::Error>(format!("sha256:{hex}"))
    })
    .await
    .map_err(|e| ErofsError::Io(std::io::Error::other(e.to_string())))?
    .map_err(ErofsError::Io)
}

/// Best-effort mtime bump so LRU cache eviction keeps recently used images.
fn touch_mtime(path: &Path) {
    if let Ok(file) = std::fs::File::options().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

/// Fetch the rest of the lazy image `image`, of the manifest `digest`, from
/// `source`, check it and give it its image's name, then push the boot
/// trace it noted; or, if that fails, remove its files so that the next
/// import gets the image again, from scratch. The device goes on serving the
/// VMs that map it, from the file it has open.
async fn fill(digest: String, image: Arc<LazyImage>, source: Source, files: Files) {
    let started = Instant::now();
    let filled = async {
        image.fetch_all(&source).await?;
        lazy::verify(files.partial.clone(), source.layer.digest.clone()).await?;
        tokio::fs::rename(&files.partial, &files.image)
            .await
            .map_err(|e| format!("rename {}: {e}", files.partial.display()))?;
        remove_if_there(&files.source).await;
        remove_if_there(&files.digests).await;
        Ok::<_, String>(())
    }
    .await;
    match filled {
        Ok(()) => {
            info!(
                "Fetched all of {} into {} in {:?}",
                source.reference,
                files.image.display(),
                started.elapsed()
            );
            image.finish(Fill::Complete);
            if let Some(trace) = image.boot_trace().await {
                match cache::publish_boot_trace(&source.client, &source.reference, &digest, &trace)
                    .await
                {
                    Ok(()) => info!(
                        "Pushed the boot trace of {}: {} chunks",
                        source.reference,
                        trace.chunks.len()
                    ),
                    Err(e) => warn!("Failed to push the boot trace of {}: {e}", source.reference),
                }
            }
        }
        Err(e) => {
            error!("Failed to fetch {}: {e}", source.reference);
            remove_link(&files.image).await;
            remove_if_there(&files.source).await;
            remove_if_there(&files.partial).await;
            remove_if_there(&files.digests).await;
            remove_if_there(&files.sha256).await;
            image.finish(Fill::Failed(e));
        }
    }
}

/// Make `link` a link to `device`, in place of a link left from before a
/// host restart.
async fn link(device: &Path, link: &Path) -> std::io::Result<()> {
    remove_link(link).await;
    tokio::fs::symlink(device, link).await
}

/// Remove `path` if it is a link (a lazy image's), and not an image.
async fn remove_link(path: &Path) {
    if tokio::fs::symlink_metadata(path)
        .await
        .is_ok_and(|metadata| metadata.is_symlink())
    {
        remove_if_there(path).await;
    }
}

async fn remove_if_there(path: &Path) {
    match tokio::fs::remove_file(path).await {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => warn!("Failed to remove {}: {e}", path.display()),
    }
}

/// Write `data` to `path` whole or not at all: to a file beside it, synced,
/// and renamed over it.
async fn write_synced(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let staged = path.with_extension(format!("tmp-{}", Uuid::new_v4()));
    let mut file = File::create(&staged).await?;
    file.write_all(data).await?;
    file.sync_all().await?;
    tokio::fs::rename(&staged, path).await
}

/// The name of the files of the image built from the manifest with
/// `digest` (`sha256:<hex>`): `sha256-<hex>`.
fn file_name(digest: &str) -> Result<String, ErofsError> {
    match digest.strip_prefix("sha256:") {
        Some(hex) if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) => {
            Ok(format!("sha256-{hex}"))
        }
        _ => Err(ErofsError::Registry(format!(
            "unsupported manifest digest {digest}"
        ))),
    }
}

/// A build's directory, removed with everything in it when the build ends,
/// however it ends.
struct WorkDir(PathBuf);

impl WorkDir {
    async fn create(path: PathBuf) -> std::io::Result<Self> {
        tokio::fs::create_dir(&path).await?;
        Ok(Self(path))
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0) {
            warn!("Failed to remove {}: {e}", self.0.display());
        }
    }
}

/// OCI / Docker media types for zstd-compressed tar layers.
const IMAGE_LAYER_ZSTD_MEDIA_TYPE: &str = "application/vnd.oci.image.layer.v1.tar+zstd";
const IMAGE_DOCKER_LAYER_ZSTD_MEDIA_TYPE: &str =
    "application/vnd.docker.image.rootfs.diff.tar.zstd";

/// How a layer's tarball is compressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Compression {
    None,
    Gzip,
    Zstd,
}

impl Compression {
    /// The compression of `layer`, which its media type names.
    fn of(layer: &OciDescriptor) -> Result<Self, ErofsError> {
        match layer.media_type.as_str() {
            IMAGE_LAYER_MEDIA_TYPE | IMAGE_DOCKER_LAYER_TAR_MEDIA_TYPE => Ok(Self::None),
            IMAGE_LAYER_GZIP_MEDIA_TYPE | IMAGE_DOCKER_LAYER_GZIP_MEDIA_TYPE => Ok(Self::Gzip),
            IMAGE_LAYER_ZSTD_MEDIA_TYPE | IMAGE_DOCKER_LAYER_ZSTD_MEDIA_TYPE => Ok(Self::Zstd),
            _ => Err(ErofsError::UnsupportedLayer {
                digest: layer.digest.clone(),
                media_type: layer.media_type.clone(),
            }),
        }
    }
}

/// Decompress a zstd-compressed tarball at `src` into an uncompressed tarball
/// at `dst` (erofs-utils 1.9.4 has `--ungzip` and `--unxz` but not `--unzstd`).
///
/// Decodes all frames in a multi-frame stream and skips zstd skippable frames
/// (`0x184D2A50..=0x184D2A5F`), as produced by `pzstd` and `zstd:chunked` OCI
/// layers.
async fn decompress_zstd(src: PathBuf, dst: PathBuf) -> Result<(), ErofsError> {
    tokio::task::spawn_blocking(move || {
        use std::io::{BufRead, Read, Write};

        use ruzstd::decoding::errors::{FrameDecoderError, ReadFrameHeaderError};
        use ruzstd::decoding::{FrameDecoder, StreamingDecoder};

        let input = std::fs::File::open(&src)?;
        let mut reader = std::io::BufReader::new(input);
        let output = std::fs::File::create(&dst)?;
        let mut writer = std::io::BufWriter::with_capacity(LAYER_WRITE_BUFFER, output);
        let mut frame_decoder = FrameDecoder::new();
        let mut saw_frame = false;

        while !reader.fill_buf()?.is_empty() {
            match StreamingDecoder::new_with_decoder(&mut reader, &mut frame_decoder) {
                Ok(mut decoder) => {
                    saw_frame = true;
                    std::io::copy(&mut decoder, &mut writer)?;
                }
                Err(FrameDecoderError::ReadFrameHeaderError(
                    ReadFrameHeaderError::SkipFrame { length, .. },
                )) => {
                    saw_frame = true;
                    let expected = u64::from(length);
                    let skipped =
                        std::io::copy(&mut (&mut reader).take(expected), &mut std::io::sink())?;
                    if skipped != expected {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            format!(
                                "truncated zstd skippable frame: expected {expected} bytes, got {skipped}"
                            ),
                        ));
                    }
                }
                Err(e) => {
                    return Err(std::io::Error::other(format!("zstd frame decode: {e}")));
                }
            }
        }

        if !saw_frame {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "empty zstd stream",
            ));
        }

        writer.flush()?;
        Ok::<_, std::io::Error>(())
    })
    .await
    .map_err(|e| ErofsError::Io(std::io::Error::other(e.to_string())))?
    .map_err(ErofsError::Io)
}

/// A layer's tarball, pulled.
struct LayerTar {
    path: PathBuf,
    compression: Compression,
}

/// Flatten `layers`, the lowest first, into one EROFS image at `image`,
/// padded for virtio-pmem and synced. Each layer's own image is made in
/// `work`.
async fn flatten(
    mkfs_erofs: &Path,
    layers: &[LayerTar],
    work: &Path,
    image: &Path,
) -> Result<(), ErofsError> {
    let layer_images =
        futures::future::try_join_all(layers.iter().enumerate().map(|(i, layer)| async move {
            let layer_image = work.join(format!("layer-{i}.erofs"));
            let input_path = match layer.compression {
                Compression::Zstd => {
                    let tar_path = work.join(format!("layer-{i}.uncompressed.tar"));
                    decompress_zstd(layer.path.clone(), tar_path.clone()).await?;
                    tar_path
                }
                Compression::None | Compression::Gzip => layer.path.clone(),
            };
            let mut args: Vec<&OsStr> = vec!["--tar=f".as_ref(), "--aufs".as_ref()];
            match layer.compression {
                Compression::None | Compression::Zstd => {}
                // Not with --gzinfo, with which erofs-utils 1.9.4 crashes.
                Compression::Gzip => args.push("--ungzip".as_ref()),
            }
            args.extend([layer_image.as_os_str(), input_path.as_os_str()]);
            mkfs(mkfs_erofs, &args).await?;
            Ok::<_, ErofsError>(layer_image)
        }))
        .await?;

    // Each layer over the ones before it on the command line.
    let mut args: Vec<&OsStr> = vec![
        "--clean=data".as_ref(),
        "--ovlfs-strip=1".as_ref(),
        image.as_os_str(),
    ];
    args.extend(layer_images.iter().map(|path| path.as_os_str()));
    mkfs(mkfs_erofs, &args).await?;

    // mkfs.erofs makes an empty image of a gzip-compressed tarball it isn't
    // told to decompress, and says nothing.
    if inode_count(image).await? <= 1 {
        return Err(ErofsError::Empty);
    }

    let file = OpenOptions::new().write(true).open(image).await?;
    let size = file.metadata().await?.len();
    file.set_len(size.next_multiple_of(PMEM_ALIGN)).await?;
    file.sync_all().await?;
    Ok(())
}

/// Locate a sibling erofs-utils binary (`dump.erofs`, `fsck.erofs`) next to
/// `mkfs_erofs`, falling back to `PATH` when `mkfs_erofs` has no parent or the
/// sibling does not exist there.
pub fn erofs_tool(mkfs_erofs: &Path, name: &str) -> PathBuf {
    if let Some(parent) = mkfs_erofs.parent()
        && !parent.as_os_str().is_empty()
    {
        let sibling = parent.join(name);
        if sibling.exists() {
            return sibling;
        }
    }
    PathBuf::from(name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ErofsInodeKind {
    RegularFile,
    Directory,
    Symlink,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ErofsInodeInfo {
    kind: ErofsInodeKind,
    mode: u32,
}

/// Parse `dump.erofs --path=<p>` stdout.
///
/// NOTE: `dump.erofs` v1.9.4 exits with status 0 even when `erofs_ilookup`
/// fails, printing only an error on stderr and omitting `Size:`/`Access:` on
/// stdout. Returning `None` when either field is absent avoids false positives.
fn parse_dump_erofs_inode(stdout: &str) -> Option<ErofsInodeInfo> {
    let mut kind = None;
    let mut mode = None;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("Size:") {
            kind = Some(if trimmed.ends_with("regular file") {
                ErofsInodeKind::RegularFile
            } else if trimmed.ends_with("directory") {
                ErofsInodeKind::Directory
            } else if trimmed.ends_with("symlink file") {
                ErofsInodeKind::Symlink
            } else {
                ErofsInodeKind::Other
            });
        } else if let Some((_, rest)) = trimmed.split_once("Access:") {
            let octal = rest.trim().split('/').next().unwrap_or_default();
            if let Ok(parsed) = u32::from_str_radix(octal, 8) {
                mode = Some(parsed);
            }
        }
    }
    Some(ErofsInodeInfo {
        kind: kind?,
        mode: mode?,
    })
}

/// Normalize an absolute POSIX path within the guest rootfs (resolving `.` and
/// `..` without ever escaping `/`).
fn normalize_posix_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

async fn dump_erofs_stat(dump_erofs: &Path, image: &Path, path: &str) -> Option<ErofsInodeInfo> {
    let output = Command::new(dump_erofs)
        .arg(format!("--path={path}"))
        .arg(image)
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_dump_erofs_inode(&String::from_utf8_lossy(&output.stdout))
}

/// What the file at `path` holds, or the target of the symlink there; None if
/// that is nothing.
async fn dump_erofs_cat(dump_erofs: &Path, image: &Path, path: &str) -> Option<String> {
    let output = Command::new(dump_erofs)
        .arg("--cat")
        .arg(format!("--path={path}"))
        .arg(image)
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let contents = String::from_utf8_lossy(&output.stdout)
        .trim_end_matches('\0')
        .to_string();
    (!contents.is_empty()).then_some(contents)
}

/// Resolve `path` inside an EROFS image in userspace, following both file and
/// intermediate directory symlinks (e.g. usrmerge `/bin -> usr/bin`, Alpine
/// `/bin/sh -> /bin/busybox`), to the path and mode of a regular file, if that
/// is what it leads to.
async fn erofs_regular_file(dump_erofs: &Path, image: &Path, path: &str) -> Option<(String, u32)> {
    const MAX_SYMLINKS: usize = 16;

    let mut current = normalize_posix_path(path);
    for _ in 0..MAX_SYMLINKS {
        if let Some(info) = dump_erofs_stat(dump_erofs, image, &current).await {
            match info.kind {
                ErofsInodeKind::RegularFile => return Some((current, info.mode)),
                ErofsInodeKind::Symlink => {
                    let target = dump_erofs_cat(dump_erofs, image, &current).await?;
                    current = resolve_symlink_target(&current, &target);
                    continue;
                }
                ErofsInodeKind::Directory | ErofsInodeKind::Other => return None,
            }
        }

        // Direct lookup failed — check if an intermediate directory component
        // (such as `/bin` -> `usr/bin` on usrmerge distros) is a symlink.
        let components: Vec<&str> = current.split('/').filter(|c| !c.is_empty()).collect();
        let mut prefix = String::new();
        let mut expanded = false;
        for (i, comp) in components.iter().enumerate() {
            prefix.push('/');
            prefix.push_str(comp);
            let info = dump_erofs_stat(dump_erofs, image, &prefix).await?;
            if info.kind == ErofsInodeKind::Symlink {
                let target = dump_erofs_cat(dump_erofs, image, &prefix).await?;
                let resolved_prefix = resolve_symlink_target(&prefix, &target);
                let rest = components[i + 1..].join("/");
                current = if rest.is_empty() {
                    resolved_prefix
                } else {
                    normalize_posix_path(&format!("{resolved_prefix}/{rest}"))
                };
                expanded = true;
                break;
            }
        }
        if !expanded {
            return None;
        }
    }
    None
}

async fn erofs_is_executable(dump_erofs: &Path, image: &Path, path: &str) -> bool {
    erofs_regular_file(dump_erofs, image, path)
        .await
        .is_some_and(|(_, mode)| mode & 0o111 != 0)
}

/// The text of the file `path` leads to in an EROFS image, empty if there is
/// none.
async fn erofs_text(dump_erofs: &Path, image: &Path, path: &str) -> String {
    match erofs_regular_file(dump_erofs, image, path).await {
        Some((path, _)) => dump_erofs_cat(dump_erofs, image, &path)
            .await
            .unwrap_or_default(),
        None => String::new(),
    }
}

/// Whether the image has the user and group its config names: qarax-init
/// looks them up in the guest the same way, and can't start the workload
/// without them.
async fn validate_erofs_user(
    dump_erofs: &Path,
    image: &Path,
    config: &OciImageConfigDetails,
) -> PreflightCheckResult {
    let Some(spec) = config.named_user() else {
        return PreflightCheckResult::ok("user", "the image names no user: it runs as root");
    };
    let passwd = erofs_text(dump_erofs, image, "/etc/passwd").await;
    let group = erofs_text(dump_erofs, image, "/etc/group").await;
    match User::resolve(spec, &passwd, &group) {
        Ok(user) => PreflightCheckResult::ok(
            "user",
            format!("user {spec} is uid {}, gid {}", user.uid, user.gid),
        ),
        Err(e) => PreflightCheckResult::fail("user", e),
    }
}

fn resolve_symlink_target(link_path: &str, target: &str) -> String {
    if target.starts_with('/') {
        normalize_posix_path(target)
    } else {
        let parent = link_path
            .rsplit_once('/')
            .map(|(dir, _)| if dir.is_empty() { "/" } else { dir })
            .unwrap_or("/");
        normalize_posix_path(&format!("{parent}/{target}"))
    }
}

async fn validate_erofs_guest_command(
    dump_erofs: &Path,
    image: &Path,
    config: &OciImageConfigDetails,
) -> PreflightCheckResult {
    // Verify dump.erofs itself is invocable so a missing binary reports clearly.
    if let Err(e) = Command::new(dump_erofs)
        .arg("--version")
        .kill_on_drop(true)
        .output()
        .await
    {
        return PreflightCheckResult::fail(
            "guest_command",
            format!("failed to execute {}: {e}", dump_erofs.display()),
        );
    }

    let mut argv = config.entrypoint.clone().unwrap_or_default();
    argv.extend(config.cmd.clone().unwrap_or_default());

    if argv.is_empty() {
        return if erofs_is_executable(dump_erofs, image, "/bin/sh").await {
            PreflightCheckResult::ok(
                "guest_command",
                "image provides executable /bin/sh for Qarax fallback",
            )
        } else {
            PreflightCheckResult::fail(
                "guest_command",
                "image config has no entrypoint/cmd and rootfs does not contain executable /bin/sh",
            )
        };
    }

    let program = &argv[0];
    if program.contains('/') {
        let candidate = normalize_posix_path(&format!("/{}", program.trim_start_matches('/')));
        return if erofs_is_executable(dump_erofs, image, &candidate).await {
            PreflightCheckResult::ok(
                "guest_command",
                format!("guest command resolves to {candidate}"),
            )
        } else {
            PreflightCheckResult::fail(
                "guest_command",
                format!(
                    "configured executable '{}' was not found in the guest rootfs",
                    program
                ),
            )
        };
    }

    let search_path = configured_or_default_path(config.env.as_deref());
    for entry in &search_path {
        let relative = entry.trim_start_matches('/');
        let candidate = if relative.is_empty() {
            format!("/{program}")
        } else {
            format!("/{relative}/{program}")
        };
        if erofs_is_executable(dump_erofs, image, &candidate).await {
            return PreflightCheckResult::ok(
                "guest_command",
                format!("guest command resolves to {candidate}"),
            );
        }
    }

    PreflightCheckResult::fail(
        "guest_command",
        format!(
            "command '{}' was not found in PATH ({}) inside the guest rootfs",
            program,
            search_path.join(":")
        ),
    )
}

/// Run mkfs.erofs with `args`, putting every file's data in whole 4 KiB
/// blocks and fixing superblock build_time + UUID so two hosts building the
/// same pinned OCI digest produce bit-for-bit identical EROFS images (safe for
/// live migration even without a shared cache registry).
async fn mkfs(mkfs_erofs: &Path, args: &[&OsStr]) -> Result<(), ErofsError> {
    let output = Command::new(mkfs_erofs)
        .args([
            "--quiet",
            "-b4096",
            "-Enoinline_data",
            "-T0",
            "--mkfs-time",
            "-U",
            "clear",
        ])
        .args(args)
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| ErofsError::Mkfs(format!("run {}: {e}", mkfs_erofs.display())))?;
    if !output.status.success() {
        return Err(ErofsError::Mkfs(format!(
            "{}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

/// The number of inodes in the EROFS image at `path`, from its superblock.
async fn inode_count(path: &Path) -> std::io::Result<u64> {
    let mut file = File::open(path).await?;
    file.seek(SeekFrom::Start(SUPERBLOCK_INODE_COUNT)).await?;
    let mut count = [0; 8];
    file.read_exact(&mut count).await?;
    Ok(u64::from_le_bytes(count))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;
    use std::process::Command;

    use super::{
        Compression, ErofsError, ErofsImages, LayerTar, PMEM_ALIGN, check_mkfs_erofs, flatten,
    };

    /// From erofs-utils, on PATH, as are fsck.erofs and dump.erofs.
    const MKFS_EROFS: &str = "mkfs.erofs";

    /// Write `contents` to `path` under `root`, making its directories.
    fn put(root: &Path, path: &str, contents: &str) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    /// A layer of the files `make` puts in a directory, packed by GNU tar.
    fn layer(
        dir: &Path,
        name: &str,
        compression: Compression,
        make: impl FnOnce(&Path),
    ) -> LayerTar {
        let root = dir.join(name);
        std::fs::create_dir(&root).unwrap();
        make(&root);
        let path = dir.join(format!("{name}.tar"));
        let mut tar = Command::new("tar");
        tar.args(["--numeric-owner", "--owner=0", "--group=0", "-C"])
            .arg(&root);
        match compression {
            Compression::None => {}
            Compression::Gzip => {
                tar.arg("--gzip");
            }
            Compression::Zstd => {
                tar.arg("--zstd");
            }
        }
        let status = tar.arg("-cf").arg(&path).arg(".").status().unwrap();
        assert!(status.success());
        LayerTar { path, compression }
    }

    /// Every path in the tree at `root`, sorted.
    fn tree(root: &Path) -> Vec<String> {
        fn walk(root: &Path, dir: &Path, paths: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                paths.push(path.strip_prefix(root).unwrap().display().to_string());
                if entry.file_type().unwrap().is_dir() {
                    walk(root, &path, paths);
                }
            }
        }
        let mut paths = Vec::new();
        walk(root, root, &mut paths);
        paths.sort();
        paths
    }

    /// The value dump.erofs gives for `field` of the file at `path` in `image`.
    fn dump_field(image: &Path, path: &str, field: &str) -> String {
        let output = Command::new("dump.erofs")
            .arg(format!("--path={path}"))
            .arg(image)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let dump = String::from_utf8(output.stdout).unwrap();
        let (_, rest) = dump
            .split_once(&format!("{field}: "))
            .unwrap_or_else(|| panic!("no {field} in {dump}"));
        rest.split_whitespace().next().unwrap().to_string()
    }

    #[tokio::test]
    async fn flattening_applies_each_layer_over_the_ones_below() {
        let dir = tempfile::tempdir().unwrap();
        let base = layer(dir.path(), "base", Compression::Gzip, |root| {
            put(root, "etc/kept", "kept");
            put(root, "etc/deleted", "deleted");
            put(root, "deleted-dir/file", "deleted");
            put(root, "opaque/old", "old");
            put(root, "opaque/sub/old", "old");
            put(root, "replaced", "base");
            put(root, "bin/tool", "tool");
            std::fs::hard_link(root.join("bin/tool"), root.join("bin/tool-link")).unwrap();
            std::os::unix::fs::symlink("etc/kept", root.join("link")).unwrap();
        });
        let top = layer(dir.path(), "top", Compression::None, |root| {
            put(root, "etc/.wh.deleted", "");
            put(root, ".wh.deleted-dir", "");
            put(root, "opaque/.wh..wh..opq", "");
            put(root, "opaque/new", "new");
            put(root, "replaced", "top");
        });
        let image = dir.path().join("image.erofs");

        flatten(Path::new(MKFS_EROFS), &[base, top], dir.path(), &image)
            .await
            .unwrap();

        // fsck.erofs checks the image as it extracts it.
        let out = dir.path().join("out");
        let fsck = Command::new("fsck.erofs")
            .arg(format!("--extract={}", out.display()))
            .arg(&image)
            .status()
            .unwrap();
        assert!(fsck.success());
        assert_eq!(
            tree(&out),
            [
                "bin",
                "bin/tool",
                "bin/tool-link",
                "etc",
                "etc/kept",
                "link",
                "opaque",
                "opaque/new",
                "replaced",
            ]
        );
        assert_eq!(
            std::fs::read_to_string(out.join("replaced")).unwrap(),
            "top"
        );
        assert_eq!(
            std::fs::read_to_string(out.join("etc/kept")).unwrap(),
            "kept"
        );
        assert_eq!(
            std::fs::metadata(out.join("bin/tool")).unwrap().ino(),
            std::fs::metadata(out.join("bin/tool-link")).unwrap().ino()
        );
        assert_eq!(
            std::fs::read_link(out.join("link")).unwrap(),
            Path::new("etc/kept")
        );
        // Even a 4-byte file's data is in a block of its own
        // (EROFS_INODE_FLAT_PLAIN), which DAX maps.
        assert_eq!(dump_field(&image, "/etc/kept", "Layout"), "0");
        assert_eq!(std::fs::metadata(&image).unwrap().len() % PMEM_ALIGN, 0);
    }

    #[tokio::test]
    async fn a_gzip_layer_taken_for_a_tarball_is_not_flattened_into_an_empty_image() {
        let dir = tempfile::tempdir().unwrap();
        let mut layer = layer(dir.path(), "layer", Compression::Gzip, |root| {
            put(root, "file", "data");
        });
        layer.compression = Compression::None;

        let error = flatten(
            Path::new(MKFS_EROFS),
            &[layer],
            dir.path(),
            &dir.path().join("image.erofs"),
        )
        .await
        .unwrap_err();

        assert!(matches!(error, ErofsError::Empty), "{error}");
    }

    /// A VM whose image this node has starts while the image's registry is
    /// unreachable: a reference pinned to the manifest the image was built
    /// from is answered from the node's own copy.
    #[tokio::test]
    async fn a_pinned_reference_to_a_built_image_needs_no_registry() {
        let dir = tempfile::tempdir().unwrap();
        let hex = "ab".repeat(32);
        std::fs::write(
            dir.path().join(format!("sha256-{hex}.json")),
            r#"{"Cmd":["sh"]}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join(format!("sha256-{hex}.erofs")),
            vec![0; PMEM_ALIGN as usize],
        )
        .unwrap();
        let images = ErofsImages::new(
            dir.path().to_path_buf(),
            MKFS_EROFS.into(),
            Vec::new(),
            None,
        );

        let image = images
            .import(&format!("registry.invalid/app@sha256:{hex}"), None)
            .await
            .unwrap();

        assert_eq!(image.digest, format!("sha256:{hex}"));
        assert_eq!(image.size_bytes, PMEM_ALIGN);
        assert!(image.image_sha256.starts_with("sha256:"));
        assert_eq!(image.image_sha256.len(), 7 + 64);
        assert_eq!(
            std::fs::read_to_string(dir.path().join(format!("sha256-{hex}.erofs.sha256"))).unwrap(),
            image.image_sha256
        );
        assert_eq!(image.config.cmd, Some(vec!["sh".to_string()]));
    }

    /// A mkfs.erofs that says it is erofs-utils `version`.
    fn fake_mkfs_erofs(dir: &Path, version: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(format!("mkfs.erofs-{version}"));
        std::fs::write(
            &path,
            format!("#!/bin/sh\necho 'mkfs.erofs (erofs-utils) {version}'\necho 'available compressors: lz4'\n"),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// A node boots images from EROFS only with a mkfs.erofs that can merge
    /// layers: 1.9.4 or later, where 1.10 is later than 1.9.
    #[tokio::test]
    async fn image_boot_needs_erofs_utils_1_9_4_or_later() {
        let dir = tempfile::tempdir().unwrap();
        for version in ["1.9.4", "1.10.0", "2.0"] {
            check_mkfs_erofs(&fake_mkfs_erofs(dir.path(), version))
                .await
                .unwrap_or_else(|e| panic!("{version}: {e}"));
        }
        for version in ["1.8.10", "1.9.1", "1.7.1"] {
            let error = check_mkfs_erofs(&fake_mkfs_erofs(dir.path(), version))
                .await
                .unwrap_err();
            assert!(error.to_string().contains(version), "{error}");
        }
        assert!(check_mkfs_erofs(&dir.path().join("missing")).await.is_err());
    }

    #[test]
    fn zstd_layer_media_types_are_recognized() {
        for media_type in [
            super::IMAGE_LAYER_ZSTD_MEDIA_TYPE,
            super::IMAGE_DOCKER_LAYER_ZSTD_MEDIA_TYPE,
        ] {
            let desc = super::OciDescriptor {
                media_type: media_type.to_string(),
                digest: "sha256:00".to_string(),
                ..Default::default()
            };
            assert_eq!(Compression::of(&desc).unwrap(), Compression::Zstd);
        }
    }

    #[tokio::test]
    async fn decompress_zstd_decodes_a_valid_zstd_frame() {
        // Minimal valid single-segment raw zstd frame for "hello erofs\n":
        // Magic (28 B5 2F FD), Frame_Header_Descriptor (0x20 = single segment, 1-byte FCS),
        // Frame_Content_Size (0x0c = 12), Block_Header (last=1, type=raw(0), size=12 -> 0x61 0x00 0x00),
        // followed by the 12 raw bytes.
        let mut frame = vec![0x28, 0xb5, 0x2f, 0xfd, 0x20, 0x0c, 0x61, 0x00, 0x00];
        frame.extend_from_slice(b"hello erofs\n");

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("layer.tar.zst");
        let dst = dir.path().join("layer.tar");
        std::fs::write(&src, &frame).unwrap();

        super::decompress_zstd(src, dst.clone()).await.unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"hello erofs\n");
    }

    #[tokio::test]
    async fn decompress_zstd_decodes_multi_frame_and_skippable_frames() {
        let raw_frame = |payload: &[u8]| -> Vec<u8> {
            assert!(payload.len() < 32);
            let block_hdr = ((payload.len() as u32) << 3) | 1; // last=1, raw=0
            let mut out = vec![0x28, 0xb5, 0x2f, 0xfd, 0x20, payload.len() as u8];
            out.extend_from_slice(&block_hdr.to_le_bytes()[..3]);
            out.extend_from_slice(payload);
            out
        };
        let skippable_frame = |payload: &[u8]| -> Vec<u8> {
            let mut out = Vec::new();
            out.extend_from_slice(&0x184D_2A50u32.to_le_bytes());
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(payload);
            out
        };

        // Two data frames with a zstd:chunked-style skippable metadata frame in between.
        let mut stream = Vec::new();
        stream.extend_from_slice(&raw_frame(b"first-"));
        stream.extend_from_slice(&skippable_frame(b"zstd:chunked-toc"));
        stream.extend_from_slice(&raw_frame(b"second\n"));

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("multi.tar.zst");
        let dst = dir.path().join("multi.tar");
        std::fs::write(&src, &stream).unwrap();

        super::decompress_zstd(src, dst.clone()).await.unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"first-second\n");

        // Truncated skippable frame must fail instead of silently succeeding.
        let bad_src = dir.path().join("bad.tar.zst");
        let mut bad = Vec::new();
        bad.extend_from_slice(&0x184D_2A50u32.to_le_bytes());
        bad.extend_from_slice(&100u32.to_le_bytes());
        bad.extend_from_slice(b"short");
        std::fs::write(&bad_src, &bad).unwrap();
        assert!(
            super::decompress_zstd(bad_src, dir.path().join("bad.tar"))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn gc_evicts_oldest_unreferenced_images_until_under_budget() {
        use std::collections::HashSet;
        use std::time::{Duration, SystemTime};

        let dir = tempfile::tempdir().unwrap();
        let make = |hex: &str, size: usize, age_secs: u64| {
            let img = dir.path().join(format!("sha256-{hex}.erofs"));
            let cfg = dir.path().join(format!("sha256-{hex}.json"));
            let sha = dir.path().join(format!("sha256-{hex}.erofs.sha256"));
            std::fs::write(&img, vec![0u8; size]).unwrap();
            std::fs::write(&cfg, b"{}").unwrap();
            std::fs::write(&sha, format!("sha256:{hex}")).unwrap();
            let ts = SystemTime::now() - Duration::from_secs(age_secs);
            std::fs::File::options()
                .write(true)
                .open(&img)
                .unwrap()
                .set_modified(ts)
                .unwrap();
        };

        let oldest_protected = "11".repeat(32);
        let pinned_evict_candidate = "22".repeat(32);
        let unpinned_evict = "33".repeat(32);
        let fresh_keep = "44".repeat(32);
        make(&oldest_protected, 1024, 600);
        make(&pinned_evict_candidate, 1024, 500);
        make(&unpinned_evict, 1024, 400);
        make(&fresh_keep, 1024, 10);

        let images = ErofsImages::new(
            dir.path().to_path_buf(),
            MKFS_EROFS.into(),
            Vec::new(),
            None,
        )
        .with_max_cache_bytes(Some(2048))
        .with_gc_min_age(Duration::from_secs(60));

        let mut protected = HashSet::new();
        protected.insert(format!("sha256:{oldest_protected}"));
        let pin = images.pin(&format!("sha256:{pinned_evict_candidate}"));

        // Only `unpinned_evict` can be evicted: `oldest_protected` is protected,
        // `pinned_evict_candidate` is pinned, and `fresh_keep` is within gc_min_age.
        let reclaimed = images.gc(&protected).await.unwrap();
        assert_eq!(reclaimed, 1024);
        assert!(
            dir.path()
                .join(format!("sha256-{oldest_protected}.erofs"))
                .exists()
        );
        assert!(
            dir.path()
                .join(format!("sha256-{pinned_evict_candidate}.erofs"))
                .exists()
        );
        assert!(
            !dir.path()
                .join(format!("sha256-{unpinned_evict}.erofs"))
                .exists()
        );
        assert!(
            !dir.path()
                .join(format!("sha256-{unpinned_evict}.json"))
                .exists()
        );
        assert!(
            !dir.path()
                .join(format!("sha256-{unpinned_evict}.erofs.sha256"))
                .exists()
        );
        assert!(
            dir.path()
                .join(format!("sha256-{fresh_keep}.erofs"))
                .exists()
        );

        // Once the pin drops, GC can evict `pinned_evict_candidate` to reach budget.
        drop(pin);
        let reclaimed2 = images.gc(&protected).await.unwrap();
        assert_eq!(reclaimed2, 1024);
        assert!(
            !dir.path()
                .join(format!("sha256-{pinned_evict_candidate}.erofs"))
                .exists()
        );
    }

    #[tokio::test]
    async fn persisted_chunk_digests_round_trip_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("img.erofs");
        std::fs::write(&src, vec![0x5au8; 512 * 1024]).unwrap();
        let digests = super::lazy::ChunkDigests::compute(src, super::lazy::CHUNK)
            .await
            .unwrap();
        let path = dir.path().join("sha256-test.digests");
        super::write_synced(&path, &digests.encode()).await.unwrap();

        let loaded = super::load_chunk_digests(&path).await.unwrap();
        assert_eq!(loaded, digests);
    }

    #[test]
    fn parse_dump_erofs_inode_extracts_type_and_octal_mode() {
        let regular = "\
Path : /usr/bin/python3
Size: 12345  On-disk size: 16384  regular file
NID: 42   Links: 1   Layout: 2   Compression ratio: 100.00%
Uid: 0   Gid: 0  Access: 0755/rwxr-xr-x
";
        assert_eq!(
            super::parse_dump_erofs_inode(regular),
            Some(super::ErofsInodeInfo {
                kind: super::ErofsInodeKind::RegularFile,
                mode: 0o755,
            })
        );

        let symlink = "\
Path : /bin/sh
Size: 7  On-disk size: 7  symlink file
Uid: 0   Gid: 0  Access: 0777/rwxrwxrwx
";
        assert_eq!(
            super::parse_dump_erofs_inode(symlink),
            Some(super::ErofsInodeInfo {
                kind: super::ErofsInodeKind::Symlink,
                mode: 0o777,
            })
        );

        // Missing file produces empty stdout (dump.erofs exits 0 with stderr error).
        assert_eq!(super::parse_dump_erofs_inode(""), None);
    }

    #[test]
    fn posix_path_and_symlink_resolution_handle_usrmerge_and_parent_refs() {
        assert_eq!(super::normalize_posix_path("/usr//bin/./sh"), "/usr/bin/sh");
        assert_eq!(
            super::normalize_posix_path("/../../etc/passwd"),
            "/etc/passwd"
        );
        assert_eq!(super::resolve_symlink_target("/bin", "usr/bin"), "/usr/bin");
        assert_eq!(
            super::resolve_symlink_target("/bin/sh", "busybox"),
            "/bin/busybox"
        );
        assert_eq!(
            super::resolve_symlink_target("/usr/bin/sh", "/bin/dash"),
            "/bin/dash"
        );
    }

    #[tokio::test]
    async fn zstd_layer_flattens_into_valid_erofs_image() {
        let dir = tempfile::tempdir().unwrap();
        let zstd_layer = layer(dir.path(), "zstd", Compression::Zstd, |root| {
            put(root, "etc/from-zstd", "compressed-with-zstd\n");
        });
        let image = dir.path().join("zstd.erofs");

        flatten(Path::new(MKFS_EROFS), &[zstd_layer], dir.path(), &image)
            .await
            .unwrap();

        let out = dir.path().join("out");
        let fsck = Command::new("fsck.erofs")
            .arg(format!("--extract={}", out.display()))
            .arg(&image)
            .status()
            .unwrap();
        assert!(fsck.success());
        assert_eq!(
            std::fs::read_to_string(out.join("etc/from-zstd")).unwrap(),
            "compressed-with-zstd\n"
        );
    }

    #[tokio::test]
    async fn flattening_is_deterministic_across_builds() {
        let dir = tempfile::tempdir().unwrap();
        let base = layer(dir.path(), "base", Compression::Gzip, |root| {
            put(root, "etc/a", "alpha");
            put(root, "usr/bin/app", "#!/bin/sh\n");
        });
        let work1 = dir.path().join("work1");
        let work2 = dir.path().join("work2");
        std::fs::create_dir(&work1).unwrap();
        std::fs::create_dir(&work2).unwrap();
        let img1 = dir.path().join("img1.erofs");
        let img2 = dir.path().join("img2.erofs");

        flatten(
            Path::new(MKFS_EROFS),
            &[LayerTar {
                path: base.path.clone(),
                compression: base.compression,
            }],
            &work1,
            &img1,
        )
        .await
        .unwrap();
        flatten(Path::new(MKFS_EROFS), &[base], &work2, &img2)
            .await
            .unwrap();

        assert_eq!(std::fs::read(&img1).unwrap(), std::fs::read(&img2).unwrap());
    }

    #[tokio::test]
    async fn validate_erofs_guest_command_runs_real_dump_erofs_with_usrmerge_symlinks() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let l = layer(dir.path(), "usrmerge", Compression::None, |root| {
            put(root, "usr/bin/busybox", "#!/bin/sh\n");
            std::fs::set_permissions(
                root.join("usr/bin/busybox"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
            put(root, "usr/bin/readme", "not executable\n");
            std::fs::set_permissions(
                root.join("usr/bin/readme"),
                std::fs::Permissions::from_mode(0o644),
            )
            .unwrap();
            std::os::unix::fs::symlink("usr/bin", root.join("bin")).unwrap();
            std::os::unix::fs::symlink("busybox", root.join("usr/bin/sh")).unwrap();
        });
        let image = dir.path().join("usrmerge.erofs");
        flatten(Path::new(MKFS_EROFS), &[l], dir.path(), &image)
            .await
            .unwrap();

        let dump = Path::new("dump.erofs");

        // Fallback /bin/sh resolves through usrmerge dir symlink /bin -> usr/bin
        // and file symlink /usr/bin/sh -> busybox.
        let empty_cfg = super::OciImageConfigDetails::default();
        assert!(
            super::validate_erofs_guest_command(dump, &image, &empty_cfg)
                .await
                .ok
        );

        // PATH lookup for bare command name succeeds.
        let bare_cfg = super::OciImageConfigDetails {
            cmd: Some(vec!["sh".to_string()]),
            ..Default::default()
        };
        assert!(
            super::validate_erofs_guest_command(dump, &image, &bare_cfg)
                .await
                .ok
        );

        // Non-executable file fails.
        let non_exec = super::OciImageConfigDetails {
            entrypoint: Some(vec!["/bin/readme".to_string()]),
            ..Default::default()
        };
        assert!(
            !super::validate_erofs_guest_command(dump, &image, &non_exec)
                .await
                .ok
        );

        // Missing binary fails.
        let missing = super::OciImageConfigDetails {
            entrypoint: Some(vec!["/bin/does-not-exist".to_string()]),
            ..Default::default()
        };
        assert!(
            !super::validate_erofs_guest_command(dump, &image, &missing)
                .await
                .ok
        );
    }

    #[tokio::test]
    async fn the_user_an_image_names_must_be_in_its_passwd_file() {
        let dir = tempfile::tempdir().unwrap();
        // Behind a link, as images built by Nix have it.
        let l = layer(dir.path(), "users", Compression::None, |root| {
            put(root, "store/passwd", "app:x:1234:2345::/home/app:/bin/sh\n");
            std::fs::create_dir_all(root.join("etc")).unwrap();
            std::os::unix::fs::symlink("/store/passwd", root.join("etc/passwd")).unwrap();
        });
        let image = dir.path().join("users.erofs");
        flatten(Path::new(MKFS_EROFS), &[l], dir.path(), &image)
            .await
            .unwrap();

        for (user, ok) in [
            (None, true),
            (Some(""), true),
            (Some("app"), true),
            (Some("4321"), true),
            (Some("nobody"), false),
            // The image has no /etc/group.
            (Some("app:staff"), false),
        ] {
            let config = super::OciImageConfigDetails {
                user: user.map(str::to_string),
                ..Default::default()
            };
            let check = super::validate_erofs_user(Path::new("dump.erofs"), &image, &config).await;
            assert_eq!(check.ok, ok, "{user:?}: {}", check.detail);
        }
    }
}
