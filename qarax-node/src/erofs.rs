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
use std::time::Instant;

pub use cache::CacheRegistry;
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

use crate::oci_config::{OciImageConfig, OciImageConfigDetails};
use crate::overlaybd::manager::{RegistryClients, pull_blob, rate_limited};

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
        "layer {digest} is {media_type}; only tar and gzip-compressed tar layers are supported"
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
    pub config: OciImageConfigDetails,
}

/// The EROFS images of a node, in one directory.
pub struct ErofsImages {
    dir: PathBuf,
    mkfs_erofs: PathBuf,
    /// A lock per image, by the name of its files: two imports of one image
    /// at once (a template's pool filling up) build it once.
    builds: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    clients: RegistryClients,
    lazy: Option<LazyImages>,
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
}

/// The files of an image.
#[derive(Clone)]
struct Files {
    /// The image, or a link to the device serving it while it fills.
    image: PathBuf,
    config: PathBuf,
    /// A lazy image while it fills.
    partial: PathBuf,
    /// Where a lazy image still filling comes from ([`SourceRecord`]).
    source: PathBuf,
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
        }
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
        let source = Reference::try_from(image_ref)
            .map_err(|e| ErofsError::InvalidReference(image_ref.to_string(), e.to_string()))?;
        if let Some(digest) = source.digest()
            && let Some(image) = self.built(digest).await?
        {
            return Ok(image);
        }

        let client = self.clients.get(&source, Vec::new()).await;
        let (manifest, digest) =
            rate_limited(|| client.pull_image_manifest(&source, &RegistryAuth::Anonymous))
                .await
                .map_err(|e| {
                    ErofsError::Registry(format!("fetch the manifest of {image_ref}: {e}"))
                })?;

        let _build = self.lock(&digest).await?;

        if let Some(image) = self.built(&digest).await? {
            info!(
                "{image_ref} ({digest}) is already built as {}",
                image.path.display()
            );
            return Ok(image);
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
                    return Ok(image);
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
        Ok(image)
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
        self.install(digest.to_string(), config, &work, &image)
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
            partial: self.dir.join(format!("{name}.partial")),
            source: self.dir.join(format!("{name}.source.json")),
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
        let size_bytes = match lazy_size {
            Some(size) => size,
            None => tokio::fs::metadata(&files.image).await?.len(),
        };
        Ok(Some(ErofsImage {
            size_bytes,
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
        let record = SourceRecord {
            cache: cache.to_string(),
            reference: reference.to_string(),
            layer: artifact.image.clone(),
        };
        write_synced(&files.source, &serde_json::to_vec(&record)?).await?;
        let source = Source {
            client: client.clone(),
            reference: reference.clone(),
            layer: artifact.image.clone(),
        };
        match self.start_lazy(lazy, digest, &files, source).await {
            Ok(size_bytes) => Ok(ErofsImage {
                path: files.image,
                digest: digest.to_string(),
                size_bytes,
                config,
            }),
            Err(e) => {
                remove_if_there(&files.source).await;
                remove_if_there(&files.partial).await;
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
        let image = Arc::new(LazyImage::empty(file, size, trace.as_ref()));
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
            // recovery, which mustn't wait on the cache.
            (Arc::new(LazyImage::empty(file, size, None)), Some(source))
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
        self.install(digest, config.config, &work, &built).await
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
    /// `digest`, with `config` beside it: the config first, so an image whose
    /// file is there has its config too.
    async fn install(
        &self,
        digest: String,
        config: OciImageConfigDetails,
        work: &WorkDir,
        image: &Path,
    ) -> Result<ErofsImage, ErofsError> {
        let files = self.files(&digest)?;
        let staged_config = work.0.join("config.json");
        let mut file = File::create(&staged_config).await?;
        file.write_all(&serde_json::to_vec(&config)?).await?;
        file.sync_all().await?;
        tokio::fs::rename(&staged_config, &files.config).await?;
        tokio::fs::rename(image, &files.image).await?;
        Ok(ErofsImage {
            size_bytes: tokio::fs::metadata(&files.image).await?.len(),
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

/// How a layer's tarball is compressed.
#[derive(Debug, Clone, Copy)]
enum Compression {
    None,
    Gzip,
}

impl Compression {
    /// The compression of `layer`, which its media type names.
    fn of(layer: &OciDescriptor) -> Result<Self, ErofsError> {
        match layer.media_type.as_str() {
            IMAGE_LAYER_MEDIA_TYPE | IMAGE_DOCKER_LAYER_TAR_MEDIA_TYPE => Ok(Self::None),
            IMAGE_LAYER_GZIP_MEDIA_TYPE | IMAGE_DOCKER_LAYER_GZIP_MEDIA_TYPE => Ok(Self::Gzip),
            _ => Err(ErofsError::UnsupportedLayer {
                digest: layer.digest.clone(),
                media_type: layer.media_type.clone(),
            }),
        }
    }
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
            let mut args: Vec<&OsStr> = vec!["--tar=f".as_ref(), "--aufs".as_ref()];
            match layer.compression {
                Compression::None => {}
                // Not with --gzinfo, with which erofs-utils 1.9.4 crashes.
                Compression::Gzip => args.push("--ungzip".as_ref()),
            }
            args.extend([layer_image.as_os_str(), layer.path.as_os_str()]);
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

/// Run mkfs.erofs with `args`, putting every file's data in whole 4 KiB
/// blocks.
async fn mkfs(mkfs_erofs: &Path, args: &[&OsStr]) -> Result<(), ErofsError> {
    let output = Command::new(mkfs_erofs)
        .args(["--quiet", "-b4096", "-Enoinline_data"])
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
}
