//! A registry that keeps the EROFS images nodes build ([`super`]), so each
//! image is built once and other nodes download it instead of pulling its
//! layers and running mkfs.erofs.
//!
//! The image built from the manifest `sha256:<hex>` of `<registry>/<repository>`
//! is kept as `<cache>/<repository>:sha256-<hex>.erofs`, an OCI artifact
//! ([`ARTIFACT_TYPE`]) with three layers: the image, padded for virtio-pmem and
//! compressed a chunk at a time, its config and the table of its chunks
//! ([`ChunkTable`]). The tag names the source manifest,
//! so an image of one manifest pulled from two registries is cached once, as it
//! is the same image.
//!
//! Beside it, `<cache>/<repository>:sha256-<hex>.boot-trace` is the image's
//! boot trace ([`BootTrace`]), an artifact ([`BOOT_TRACE_ARTIFACT_TYPE`])
//! with one layer, which a node that served the image lazily pushes.

use std::fmt;
use std::path::Path;

use bytes::Bytes;
use futures::Stream;
use oci_client::Reference;
use oci_client::client::Client;
use oci_client::errors::OciDistributionError;
use oci_client::manifest::{OCI_IMAGE_MEDIA_TYPE, OciDescriptor, OciImageManifest, OciManifest};
use oci_client::secrets::RegistryAuth;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, BufWriter};

use super::lazy::{BootTrace, ChunkTable};
use super::{ErofsError, LAYER_WRITE_BUFFER, file_name};
use crate::oci_config::OciImageConfigDetails;
use crate::registry::is_not_found;

/// The artifact type of a cached image's manifest.
pub(super) const ARTIFACT_TYPE: &str = "application/vnd.qarax.erofs.v1";
/// The layer that is the image, in zstd frames.
const IMAGE_MEDIA_TYPE: &str = "application/vnd.qarax.erofs.image.v1+zstd";
/// The layer that is the image's config: its Env, Entrypoint, Cmd and
/// WorkingDir, as the node keeps them beside the image.
const CONFIG_MEDIA_TYPE: &str = "application/vnd.qarax.erofs.config.v1+json";
/// The layer that is the table of the image's chunks, as JSON.
const CHUNK_TABLE_MEDIA_TYPE: &str = "application/vnd.qarax.erofs.chunk-table.v1+json";
/// The largest chunk table a node takes: that of a 16 GiB image is about 7 MiB.
const CHUNK_TABLE_MAX_BYTES: i64 = 16 * 1024 * 1024;
/// The artifact type of a cached image's boot trace.
const BOOT_TRACE_ARTIFACT_TYPE: &str = "application/vnd.qarax.erofs.boot-trace.v1";
/// The layer that is the boot trace, as JSON.
const BOOT_TRACE_MEDIA_TYPE: &str = "application/vnd.qarax.erofs.boot-trace.v1+json";
/// The largest boot trace a node takes: that of a 4 GiB image whose every
/// chunk the boot read is about 100 KiB.
const BOOT_TRACE_MAX_BYTES: i64 = 1024 * 1024;
/// The config of an artifact that needs none, `{}` (OCI image spec 1.1).
const EMPTY_MEDIA_TYPE: &str = "application/vnd.oci.empty.v1+json";

/// How much of the layer each request of its upload reads from disk.
const UPLOAD_READ: usize = 4 * 1024 * 1024;

/// A cache registry, from its URL: `http://host[:port]` is spoken to in
/// plain HTTP, `https://host[:port]` over TLS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheRegistry {
    host: String,
    plain_http: bool,
}

impl CacheRegistry {
    pub fn parse(url: &str) -> Result<Self, String> {
        let (plain_http, host) = if let Some(host) = url.strip_prefix("http://") {
            (true, host)
        } else if let Some(host) = url.strip_prefix("https://") {
            (false, host)
        } else {
            return Err(format!("{url} is not an http:// or https:// URL"));
        };
        let host = host.trim_end_matches('/');
        if host.is_empty() || host.contains('/') {
            return Err(format!(
                "{url} is not a registry's URL: http(s)://host[:port]"
            ));
        }
        Ok(Self {
            host: host.to_string(),
            plain_http,
        })
    }

    /// The hosts a client for this cache speaks plain HTTP to.
    pub(super) fn plain_http(&self) -> Vec<String> {
        self.plain_http
            .then(|| self.host.clone())
            .into_iter()
            .collect()
    }

    /// Where the image built from the manifest `digest` of `source` is kept.
    pub(super) fn reference(
        &self,
        source: &Reference,
        digest: &str,
    ) -> Result<Reference, ErofsError> {
        Ok(Reference::with_tag(
            self.host.clone(),
            source.repository().to_string(),
            format!("{}.erofs", file_name(digest)?),
        ))
    }
}

impl fmt::Display for CacheRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let scheme = if self.plain_http { "http" } else { "https" };
        write!(f, "{scheme}://{}", self.host)
    }
}

/// The layers of a cached image.
pub(super) struct Artifact {
    pub(super) image: OciDescriptor,
    config: OciDescriptor,
    chunk_table: OciDescriptor,
}

/// The cached image `reference` names, if the cache has it.
pub(super) async fn lookup(
    client: &Client,
    reference: &Reference,
) -> Result<Option<Artifact>, ErofsError> {
    let Some(manifest) = manifest(client, reference, ARTIFACT_TYPE).await? else {
        return Ok(None);
    };
    Ok(Some(Artifact {
        image: layer(reference, &manifest, IMAGE_MEDIA_TYPE)?,
        config: layer(reference, &manifest, CONFIG_MEDIA_TYPE)?,
        chunk_table: layer(reference, &manifest, CHUNK_TABLE_MEDIA_TYPE)?,
    }))
}

/// The manifest of the artifact of `artifact_type` that `reference` names,
/// if the cache has it.
async fn manifest(
    client: &Client,
    reference: &Reference,
    artifact_type: &str,
) -> Result<Option<OciImageManifest>, ErofsError> {
    let manifest = match client
        .pull_image_manifest(reference, &RegistryAuth::Anonymous)
        .await
    {
        Ok((manifest, _)) => manifest,
        Err(e) if is_not_found(&e) => return Ok(None),
        Err(e) => return Err(registry_error(&format!("look up {reference}"), e)),
    };
    if manifest.artifact_type.as_deref() != Some(artifact_type) {
        return Err(ErofsError::Registry(format!(
            "{reference} is not a {artifact_type}: its artifact type is {:?}",
            manifest.artifact_type
        )));
    }
    Ok(Some(manifest))
}

/// The layer of `media_type` in `manifest`, `reference`'s.
fn layer(
    reference: &Reference,
    manifest: &OciImageManifest,
    media_type: &str,
) -> Result<OciDescriptor, ErofsError> {
    manifest
        .layers
        .iter()
        .find(|layer| layer.media_type == media_type)
        .cloned()
        .ok_or_else(|| ErofsError::Registry(format!("{reference} has no {media_type} layer")))
}

/// Where the boot trace of the cached image `image`, of the manifest
/// `digest`, is kept: beside it.
fn boot_trace_reference(image: &Reference, digest: &str) -> Result<Reference, ErofsError> {
    Ok(Reference::with_tag(
        image.registry().to_string(),
        image.repository().to_string(),
        format!("{}.boot-trace", file_name(digest)?),
    ))
}

/// The boot trace of the cached image `image`, of the manifest `digest`, if
/// the cache has one.
pub(super) async fn boot_trace(
    client: &Client,
    image: &Reference,
    digest: &str,
) -> Result<Option<BootTrace>, ErofsError> {
    let reference = boot_trace_reference(image, digest)?;
    let Some(manifest) = manifest(client, &reference, BOOT_TRACE_ARTIFACT_TYPE).await? else {
        return Ok(None);
    };
    let layer = layer(&reference, &manifest, BOOT_TRACE_MEDIA_TYPE)?;
    if layer.size > BOOT_TRACE_MAX_BYTES {
        return Err(ErofsError::Registry(format!(
            "the boot trace {reference} is {} bytes, more than the {BOOT_TRACE_MAX_BYTES} a node takes",
            layer.size
        )));
    }
    let mut trace = Vec::new();
    client
        .pull_blob(&reference, &layer, &mut trace)
        .await
        .map_err(|e| registry_error(&format!("pull {reference}"), e))?;
    Ok(Some(serde_json::from_slice(&trace)?))
}

/// Push `trace` to the cache as the boot trace of the cached image `image`,
/// of the manifest `digest`, in place of any it has.
pub(super) async fn publish_boot_trace(
    client: &Client,
    image: &Reference,
    digest: &str,
    trace: &BootTrace,
) -> Result<(), ErofsError> {
    let reference = boot_trace_reference(image, digest)?;
    let empty = push(
        client,
        &reference,
        EMPTY_MEDIA_TYPE,
        one_chunk(b"{}".to_vec()),
    )
    .await?;
    let layer = push(
        client,
        &reference,
        BOOT_TRACE_MEDIA_TYPE,
        one_chunk(serde_json::to_vec(trace)?),
    )
    .await?;
    push_manifest(
        client,
        &reference,
        BOOT_TRACE_ARTIFACT_TYPE,
        empty,
        vec![layer],
    )
    .await
}

/// Download the image layer `layer` of the cached image `reference` to
/// `path`, as it is: compressed.
pub(super) async fn download(
    client: &Client,
    reference: &Reference,
    layer: &OciDescriptor,
    path: &Path,
) -> Result<(), ErofsError> {
    // pull_blob checks the layer against its digest as it writes it.
    let file = File::create(path).await?;
    client
        .pull_blob(
            reference,
            layer,
            BufWriter::with_capacity(LAYER_WRITE_BUFFER, file),
        )
        .await
        .map_err(|e| registry_error(&format!("pull the image of {reference}"), e))
}

/// The config of the cached image `artifact`, from `reference`.
pub(super) async fn config(
    client: &Client,
    reference: &Reference,
    artifact: &Artifact,
) -> Result<OciImageConfigDetails, ErofsError> {
    let mut config = Vec::new();
    client
        .pull_blob(reference, &artifact.config, &mut config)
        .await
        .map_err(|e| registry_error(&format!("pull the config of {reference}"), e))?;
    Ok(serde_json::from_slice(&config)?)
}

/// The table of the chunks of the cached image `artifact`, from
/// `reference`.
pub(super) async fn chunk_table(
    client: &Client,
    reference: &Reference,
    artifact: &Artifact,
) -> Result<ChunkTable, ErofsError> {
    let layer = &artifact.chunk_table;
    if layer.size > CHUNK_TABLE_MAX_BYTES {
        return Err(ErofsError::Registry(format!(
            "the chunk table of {reference} is {} bytes, more than the {CHUNK_TABLE_MAX_BYTES} a node takes",
            layer.size
        )));
    }
    let mut table = Vec::new();
    client
        .pull_blob(reference, layer, &mut table)
        .await
        .map_err(|e| registry_error(&format!("pull the chunk table of {reference}"), e))?;
    let table: ChunkTable = serde_json::from_slice(&table)?;
    table
        .check()
        .map_err(|e| ErofsError::Registry(format!("the image of {reference}: {e}")))?;
    Ok(table)
}

/// Push an image to the cache as `reference`: its layer, the file at
/// `layer`, with the table of the chunks in it and the image's config.
pub(super) async fn publish(
    client: &Client,
    reference: &Reference,
    layer: &Path,
    table: &ChunkTable,
    config: &OciImageConfigDetails,
) -> Result<(), ErofsError> {
    let empty = push(
        client,
        reference,
        EMPTY_MEDIA_TYPE,
        one_chunk(b"{}".to_vec()),
    )
    .await?;
    let config = push(
        client,
        reference,
        CONFIG_MEDIA_TYPE,
        one_chunk(serde_json::to_vec(config)?),
    )
    .await?;
    let table = push(
        client,
        reference,
        CHUNK_TABLE_MEDIA_TYPE,
        one_chunk(serde_json::to_vec(table)?),
    )
    .await?;
    let layer = File::open(layer).await?;
    let image = push(client, reference, IMAGE_MEDIA_TYPE, file_chunks(layer)).await?;
    push_manifest(
        client,
        reference,
        ARTIFACT_TYPE,
        empty,
        vec![image, config, table],
    )
    .await
}

/// Push the manifest of an artifact of `artifact_type` with `config` and
/// `layers`, pushed before, as `reference`.
async fn push_manifest(
    client: &Client,
    reference: &Reference,
    artifact_type: &str,
    config: OciDescriptor,
    layers: Vec<OciDescriptor>,
) -> Result<(), ErofsError> {
    let manifest = OciImageManifest {
        media_type: Some(OCI_IMAGE_MEDIA_TYPE.to_string()),
        config,
        layers,
        artifact_type: Some(artifact_type.to_string()),
        ..Default::default()
    };
    client
        .push_manifest(reference, &OciManifest::Image(manifest))
        .await
        .map_err(|e| registry_error(&format!("push the manifest of {reference}"), e))?;
    Ok(())
}

/// Push the blob `data` streams to `reference`'s repository, as
/// `media_type`.
async fn push(
    client: &Client,
    reference: &Reference,
    media_type: &str,
    data: impl Stream<Item = Result<Bytes, OciDistributionError>> + Send + 'static,
) -> Result<OciDescriptor, ErofsError> {
    let pushed = client
        .push_blob_stream_chunked(reference, data)
        .await
        .map_err(|e| registry_error(&format!("push a {media_type} blob to {reference}"), e))?;
    Ok(OciDescriptor {
        media_type: media_type.to_string(),
        digest: pushed.blob_digest,
        size: i64::try_from(pushed.size).expect("a blob is far below 8 EiB"),
        ..Default::default()
    })
}

fn one_chunk(data: Vec<u8>) -> impl Stream<Item = Result<Bytes, OciDistributionError>> {
    futures::stream::iter([Ok(Bytes::from(data))])
}

/// `file`, read [`UPLOAD_READ`] at a time.
fn file_chunks(file: File) -> impl Stream<Item = Result<Bytes, OciDistributionError>> {
    futures::stream::try_unfold(file, |mut file| async move {
        let mut chunk = Vec::with_capacity(UPLOAD_READ);
        while chunk.len() < UPLOAD_READ {
            if (&mut file)
                .take((UPLOAD_READ - chunk.len()) as u64)
                .read_to_end(&mut chunk)
                .await?
                == 0
            {
                break;
            }
        }
        Ok((!chunk.is_empty()).then(|| (Bytes::from(chunk), file)))
    })
}

fn registry_error(context: &str, error: OciDistributionError) -> ErofsError {
    ErofsError::Registry(format!("{context}: {error}"))
}

#[cfg(test)]
mod tests {
    use super::CacheRegistry;

    #[test]
    fn a_cache_url_says_whether_its_registry_speaks_plain_http() {
        let plain = CacheRegistry::parse("http://registry:5000/").unwrap();
        assert_eq!(plain.plain_http(), ["registry:5000"]);
        assert_eq!(plain.to_string(), "http://registry:5000");

        let tls = CacheRegistry::parse("https://images.example.com").unwrap();
        assert!(tls.plain_http().is_empty());

        for bad in [
            "registry:5000",
            "ftp://registry",
            "http://",
            "http://host/path",
        ] {
            assert!(CacheRegistry::parse(bad).is_err(), "{bad}");
        }
    }
}
