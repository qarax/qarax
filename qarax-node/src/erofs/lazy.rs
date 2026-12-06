//! Serving an image before this node has all of it.
//!
//! A lazy image is the image layer of a cached image ([`super::cache`]),
//! fetched in [`CHUNK`]s with HTTP range requests into a sparse file, from
//! which a ublk device ([`super::ublk`]) serves it to the VMs that map it. A
//! read of chunks the file lacks has them fetched ahead of the rest; the rest
//! are fetched in order, [`FETCHERS`] at a time. Once the file has every
//! chunk and hashes to the layer's digest, it becomes the image's file.
//!
//! Which chunks the file has is known only to the process fetching them: a
//! node that restarts while an image fills fetches all of it again.

use std::collections::VecDeque;
use std::fs::File;
use std::io::Read;
use std::ops::RangeInclusive;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::TryStreamExt;
use oci_client::Reference;
use oci_client::client::{BlobResponse, Client};
use oci_client::manifest::OciDescriptor;
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tracing::warn;

/// How much of an image one range request fetches. Smaller chunks fetch
/// less that the boot doesn't read: booting Python fetched 35 MiB of its
/// 122 MiB image in 256 KiB chunks, 55 MiB in 1 MiB ones.
pub(super) const CHUNK: u64 = 256 * 1024;

/// How many range requests an image has in flight. Against a registry far
/// away, the number of requests at once limits a fill, not their size.
const FETCHERS: usize = 16;

/// How long a chunk may go on failing to fetch before its image's fill
/// gives up, and the pauses between its tries.
const FETCH_GIVE_UP: Duration = Duration::from_secs(300);
const FETCH_FIRST_PAUSE: Duration = Duration::from_millis(100);
const FETCH_MAX_PAUSE: Duration = Duration::from_secs(10);

/// How much of the file its check against the layer's digest reads at once.
const VERIFY_READ: usize = 1024 * 1024;

const QUEUED: u8 = 0;
const FETCHING: u8 = 1;
const PRESENT: u8 = 2;

/// Where a lazy image comes from: the image layer of a cached image.
#[derive(Clone)]
pub(super) struct Source {
    pub(super) client: Client,
    pub(super) reference: Reference,
    pub(super) layer: OciDescriptor,
}

/// How far a lazy image has got.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Fill {
    /// Chunks are still being fetched.
    Running,
    /// The file has the whole image, under the image's own name.
    Complete,
    /// A chunk failed to fetch for good, or the whole didn't hash to the
    /// layer's digest.
    Failed(String),
}

/// An image whose chunks come in while a device serves it.
pub(super) struct LazyImage {
    /// The layer's size, a whole number of 2 MiB sections.
    pub(super) size: u64,
    /// The file the device serves.
    pub(super) file: File,
    chunks: Vec<AtomicU8>,
    /// Chunks reads wait for, fetched ahead of the rest.
    wanted: Mutex<VecDeque<usize>>,
    /// The next chunk to fetch in order, when none is wanted.
    next: AtomicUsize,
    fill: watch::Sender<Fill>,
}

impl LazyImage {
    /// An image of `size` bytes none of whose chunks `file` has yet.
    pub(super) fn empty(file: File, size: u64) -> Self {
        Self::new(file, size, QUEUED, Fill::Running)
    }

    /// An image of `size` bytes that `file` has all of.
    pub(super) fn complete(file: File, size: u64) -> Self {
        Self::new(file, size, PRESENT, Fill::Complete)
    }

    fn new(file: File, size: u64, chunk: u8, fill: Fill) -> Self {
        let chunks = size.div_ceil(CHUNK) as usize;
        Self {
            size,
            file,
            chunks: (0..chunks).map(|_| AtomicU8::new(chunk)).collect(),
            wanted: Mutex::default(),
            next: AtomicUsize::new(if chunk == PRESENT { chunks } else { 0 }),
            fill: watch::Sender::new(fill),
        }
    }

    /// The chunks `len` bytes at `offset` are in.
    pub(super) fn chunks(&self, offset: u64, len: u32) -> RangeInclusive<usize> {
        (offset / CHUNK) as usize..=((offset + u64::from(len).max(1) - 1) / CHUNK) as usize
    }

    /// Whether the file has all of `chunks`.
    pub(super) fn has(&self, chunks: RangeInclusive<usize>) -> bool {
        chunks
            .into_iter()
            .all(|chunk| self.chunks[chunk].load(Ordering::Acquire) == PRESENT)
    }

    /// Have `chunks` fetched before the rest.
    pub(super) fn want(&self, chunks: RangeInclusive<usize>) {
        if self.failed() {
            return;
        }
        let mut wanted = self.wanted.lock().unwrap();
        wanted.extend(chunks.filter(|&chunk| self.chunks[chunk].load(Ordering::Acquire) == QUEUED));
    }

    pub(super) fn fill(&self) -> Fill {
        self.fill.borrow().clone()
    }

    pub(super) fn failed(&self) -> bool {
        matches!(*self.fill.borrow(), Fill::Failed(_))
    }

    pub(super) fn watch(&self) -> watch::Receiver<Fill> {
        self.fill.subscribe()
    }

    pub(super) fn finish(&self, fill: Fill) {
        self.fill.send_replace(fill);
    }

    /// The next chunk to fetch, if any is left: a wanted one first. Each
    /// chunk is taken once, though it may be both wanted and next in order.
    fn take(&self) -> Option<usize> {
        loop {
            let wanted = self.wanted.lock().unwrap().pop_front();
            let chunk = match wanted {
                Some(chunk) => chunk,
                None => {
                    let chunk = self.next.fetch_add(1, Ordering::AcqRel);
                    if chunk >= self.chunks.len() {
                        return None;
                    }
                    chunk
                }
            };
            if self.chunks[chunk]
                .compare_exchange(QUEUED, FETCHING, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Some(chunk);
            }
        }
    }

    /// Fetch the first chunk now, which also finds out whether the registry
    /// answers range requests: one that doesn't can't serve an image lazily.
    pub(super) async fn fetch_first(self: &Arc<Self>, source: &Source) -> Result<(), String> {
        let chunk = self.take().expect("an image has a first chunk");
        self.fetch(source, chunk).await
    }

    /// Fetch every chunk the file lacks, [`FETCHERS`] at a time.
    pub(super) async fn fetch_all(self: &Arc<Self>, source: &Source) -> Result<(), String> {
        let fetchers: Vec<_> = (0..FETCHERS)
            .map(|_| {
                let image = self.clone();
                let source = source.clone();
                tokio::spawn(async move { image.fetch_chunks(&source).await })
            })
            .collect();
        for fetcher in fetchers {
            fetcher
                .await
                .map_err(|e| format!("a fetcher stopped: {e}"))??;
        }
        Ok(())
    }

    /// Fetch chunks until none is left, trying each again after a pause
    /// until it has failed for [`FETCH_GIVE_UP`]. A chunk that fails for
    /// good fails the image's fill, which stops the other fetchers too.
    async fn fetch_chunks(self: &Arc<Self>, source: &Source) -> Result<(), String> {
        while !self.failed()
            && let Some(chunk) = self.take()
        {
            let started = Instant::now();
            let mut pause = FETCH_FIRST_PAUSE;
            while let Err(e) = self.fetch(source, chunk).await {
                if started.elapsed() >= FETCH_GIVE_UP {
                    let e = format!("chunk {chunk} of {}: {e}", source.reference);
                    self.finish(Fill::Failed(e.clone()));
                    return Err(e);
                }
                warn!(
                    "Failed to fetch chunk {chunk} of {}, trying again in {pause:?}: {e}",
                    source.reference
                );
                tokio::time::sleep(pause).await;
                pause = (pause * 2).min(FETCH_MAX_PAUSE);
            }
        }
        Ok(())
    }

    /// Fetch `chunk` into the file with one range request.
    async fn fetch(self: &Arc<Self>, source: &Source, chunk: usize) -> Result<(), String> {
        let offset = chunk as u64 * CHUNK;
        let len = CHUNK.min(self.size - offset);
        let response = source
            .client
            .pull_blob_stream_partial(&source.reference, &source.layer, offset, Some(len))
            .await
            .map_err(|e| e.to_string())?;
        let BlobResponse::Partial(blob) = response else {
            return Err(format!(
                "{} answered a range request with the whole blob",
                source.reference.registry()
            ));
        };
        let data = blob
            .stream
            .try_fold(
                Vec::with_capacity(len as usize),
                |mut data, bytes| async move {
                    data.extend_from_slice(&bytes);
                    Ok(data)
                },
            )
            .await
            .map_err(|e| e.to_string())?;
        if data.len() as u64 != len {
            return Err(format!("got {} bytes of {len}", data.len()));
        }
        let image = self.clone();
        tokio::task::spawn_blocking(move || {
            image.file.write_all_at(&data, offset)?;
            image.chunks[chunk].store(PRESENT, Ordering::Release);
            std::io::Result::Ok(())
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("write chunk {chunk}: {e}"))
    }
}

/// Check that the file at `path` hashes to `digest` (`sha256:<hex>`), and
/// sync it.
pub(super) async fn verify(path: PathBuf, digest: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        let mut file = File::open(&path).map_err(|e| format!("open {}: {e}", path.display()))?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0; VERIFY_READ];
        loop {
            let read = file
                .read(&mut buffer)
                .map_err(|e| format!("read {}: {e}", path.display()))?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        let hex: String = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let actual = format!("sha256:{hex}");
        if actual != digest {
            return Err(format!("the image hashes to {actual}, not {digest}"));
        }
        file.sync_all()
            .map_err(|e| format!("sync {}: {e}", path.display()))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;
    use oci_client::client::{ClientConfig, ClientProtocol};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    /// A registry, over plain HTTP, whose every blob is `data`: a range of it
    /// for a range request when it `answers_ranges`, all of it otherwise.
    async fn registry(data: Arc<Vec<u8>>, answers_ranges: bool) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let data = data.clone();
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut read = BufReader::new(read);
                    let mut line = String::new();
                    // One request after another on a kept-alive connection.
                    while read.read_line(&mut line).await.unwrap_or(0) > 0 {
                        let mut range = None;
                        loop {
                            line.clear();
                            read.read_line(&mut line).await.unwrap();
                            if line == "\r\n" {
                                break;
                            }
                            if let Some(bytes) =
                                line.to_ascii_lowercase().strip_prefix("range: bytes=")
                            {
                                let (start, end) = bytes.trim().split_once('-').unwrap();
                                range = Some((
                                    start.parse::<usize>().unwrap(),
                                    end.parse::<usize>().unwrap(),
                                ));
                            }
                        }
                        let (status, body, content_range) = match range {
                            Some((start, end)) if answers_ranges => (
                                "206 Partial Content",
                                &data[start..=end],
                                format!("Content-Range: bytes {start}-{end}/{}\r\n", data.len()),
                            ),
                            _ => ("200 OK", &data[..], String::new()),
                        };
                        let head = format!(
                            "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{content_range}\r\n",
                            body.len()
                        );
                        write.write_all(head.as_bytes()).await.unwrap();
                        write.write_all(body).await.unwrap();
                        line.clear();
                    }
                });
            }
        });
        address
    }

    fn digest(data: &[u8]) -> String {
        let hex: String = Sha256::digest(data)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        format!("sha256:{hex}")
    }

    /// A source in `registry` for a layer of `size` bytes with `digest`.
    fn source(registry: &str, size: usize, digest: String) -> Source {
        Source {
            client: Client::new(ClientConfig {
                protocol: ClientProtocol::Http,
                ..Default::default()
            }),
            reference: Reference::try_from(format!("{registry}/test/image:latest")).unwrap(),
            layer: OciDescriptor {
                media_type: "application/vnd.qarax.erofs.image.v1".to_string(),
                digest,
                size: size as i64,
                ..Default::default()
            },
        }
    }

    /// Bytes no two chunks share, ending in a short chunk.
    fn image_data() -> Vec<u8> {
        let size = 4 * CHUNK as usize + 100 * 1024;
        (0..size)
            .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
            .collect()
    }

    fn empty_image(dir: &tempfile::TempDir, size: usize) -> (PathBuf, Arc<LazyImage>) {
        let path = dir.path().join("image.partial");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        file.set_len(size as u64).unwrap();
        (path, Arc::new(LazyImage::empty(file, size as u64)))
    }

    #[tokio::test]
    async fn a_lazy_image_fills_by_range_requests_and_hashes_to_its_layer() {
        let data = Arc::new(image_data());
        let registry = registry(data.clone(), true).await;
        let source = source(&registry, data.len(), digest(&data));
        let dir = tempfile::tempdir().unwrap();
        let (path, image) = empty_image(&dir, data.len());

        image.fetch_first(&source).await.unwrap();
        assert!(image.has(0..=0));
        assert!(!image.has(image.chunks(0, data.len() as u32)));

        image.fetch_all(&source).await.unwrap();
        assert!(image.has(image.chunks(0, data.len() as u32)));
        verify(path.clone(), source.layer.digest.clone())
            .await
            .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), *data);
    }

    #[tokio::test]
    async fn a_registry_that_ignores_ranges_cant_serve_an_image_lazily() {
        let data = Arc::new(image_data());
        let registry = registry(data.clone(), false).await;
        let source = source(&registry, data.len(), digest(&data));
        let dir = tempfile::tempdir().unwrap();
        let (_, image) = empty_image(&dir, data.len());

        let error = image.fetch_first(&source).await.unwrap_err();
        assert!(error.contains("whole blob"), "{error}");
    }

    /// Range responses can't be checked against the layer's digest one by
    /// one: the whole is, once it is in.
    #[tokio::test]
    async fn an_image_whose_chunks_hash_to_another_digest_fails_its_check() {
        let data = Arc::new(image_data());
        let registry = registry(data.clone(), true).await;
        let source = source(&registry, data.len(), digest(b"another image"));
        let dir = tempfile::tempdir().unwrap();
        let (path, image) = empty_image(&dir, data.len());

        image.fetch_all(&source).await.unwrap();
        let error = verify(path, source.layer.digest.clone()).await.unwrap_err();
        assert!(error.contains("hashes to"), "{error}");
    }

    /// The chunks a read waits for come before the rest, and every chunk is
    /// fetched once.
    #[test]
    fn wanted_chunks_are_taken_first_and_each_chunk_once() {
        let dir = tempfile::tempdir().unwrap();
        let (_, image) = empty_image(&dir, 6 * CHUNK as usize);
        image.want(image.chunks(4 * CHUNK + 10, 1));
        image.want(2..=3);

        let taken: Vec<_> = std::iter::from_fn(|| image.take()).collect();
        assert_eq!(taken, [4, 2, 3, 0, 1, 5]);
    }
}
