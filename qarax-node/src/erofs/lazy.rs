//! Serving an image before this node has all of it.
//!
//! A lazy image is the image layer of a cached image ([`super::cache`]),
//! fetched in [`CHUNK`]s with HTTP range requests into a sparse file, from
//! which a ublk device ([`super::ublk`]) serves it to the VMs that map it. A
//! read of chunks the file lacks has them fetched ahead of the rest; the rest
//! are fetched in order, [`FETCHERS`] at a time: those of the image's
//! [`BootTrace`] first, when it has one. Once the file has every chunk and
//! hashes to the layer's digest, it becomes the image's file.
//!
//! Which chunks the file has is known only to the process fetching them. A
//! node that restarts while an image fills goes on with the same file: a chunk
//! the file has data for and whose digest it hashes to isn't fetched again.

use std::collections::VecDeque;
use std::fs::File;
use std::io::Read;
use std::num::NonZeroU64;
use std::ops::RangeInclusive;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use futures::TryStreamExt;
use nix::errno::Errno;
use nix::unistd::{Whence, lseek};
use oci_client::Reference;
use oci_client::client::{BlobResponse, Client};
use oci_client::manifest::OciDescriptor;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tracing::warn;

/// How much of an image one range request fetches. Smaller chunks fetch
/// less that the boot doesn't read: booting Python fetched 35 MiB of its
/// 122 MiB image in 256 KiB chunks, 55 MiB in 1 MiB ones.
pub(super) const CHUNK: u64 = 256 * 1024;
const CHUNK_SIZE: NonZeroU64 = NonZeroU64::new(CHUNK).unwrap();

/// How many range requests an image has in flight. Against a registry far
/// away, the number of requests at once limits a fill, not their size.
const FETCHERS: usize = 16;

/// How long a chunk may go on failing to fetch before its image's fill
/// gives up, and the pauses between its tries.
const FETCH_GIVE_UP: Duration = Duration::from_secs(300);
const FETCH_FIRST_PAUSE: Duration = Duration::from_millis(100);
const FETCH_MAX_PAUSE: Duration = Duration::from_secs(10);

/// How long after a VM starts to boot from a lazy image's device the chunks
/// it reads go into the image's boot trace: its boot, and the start of what
/// it runs.
const TRACE_WINDOW: Duration = Duration::from_secs(30);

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
    pub(super) chunk_digests: OciDescriptor,
}

/// Per-chunk SHA-256 digests of an EROFS image, encoded as an 8-byte little-
/// endian `chunk_size` followed by one 32-byte digest per chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ChunkDigests {
    pub(super) chunk_size: u64,
    pub(super) digests: Vec<[u8; 32]>,
}

impl ChunkDigests {
    /// Compute SHA-256 digests of every `chunk_size` slice of the file at `path`.
    pub(super) async fn compute(path: PathBuf, chunk_size: u64) -> Result<Self, String> {
        tokio::task::spawn_blocking(move || {
            let mut file =
                File::open(&path).map_err(|e| format!("open {}: {e}", path.display()))?;
            let chunk_len = usize::try_from(chunk_size)
                .map_err(|_| format!("chunk size {chunk_size} too large"))?;
            let mut buf = vec![0u8; chunk_len];
            let mut digests = Vec::new();
            loop {
                let mut filled = 0;
                while filled < buf.len() {
                    let n = file
                        .read(&mut buf[filled..])
                        .map_err(|e| format!("read {}: {e}", path.display()))?;
                    if n == 0 {
                        break;
                    }
                    filled += n;
                }
                if filled == 0 {
                    break;
                }
                let hash: [u8; 32] = Sha256::digest(&buf[..filled]).into();
                digests.push(hash);
            }
            Ok(Self {
                chunk_size,
                digests,
            })
        })
        .await
        .map_err(|e| e.to_string())?
    }

    pub(super) fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + self.digests.len() * 32);
        out.extend_from_slice(&self.chunk_size.to_le_bytes());
        for digest in &self.digests {
            out.extend_from_slice(digest);
        }
        out
    }

    pub(super) fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < 8 {
            return Err("chunk digests blob is truncated".into());
        }
        let chunk_size = u64::from_le_bytes(bytes[..8].try_into().unwrap());
        if chunk_size == 0 {
            return Err("chunk digests blob has zero chunk_size".into());
        }
        let body = &bytes[8..];
        let (chunks, remainder) = body.as_chunks::<32>();
        if !remainder.is_empty() {
            return Err(format!(
                "chunk digests body length {} is not a multiple of 32",
                body.len()
            ));
        }
        let digests = chunks.to_vec();
        Ok(Self {
            chunk_size,
            digests,
        })
    }

    /// Expected digest for `chunk`, if this table covers `CHUNK`-sized chunks.
    pub(super) fn expected(&self, chunk: usize) -> Option<&[u8; 32]> {
        (self.chunk_size == CHUNK)
            .then(|| self.digests.get(chunk))
            .flatten()
    }
}

/// The chunks a VM's boot read from a lazy image, in the order it first read
/// them. A node notes it from the first boot from an image's device and
/// keeps it beside the image in the cache ([`super::cache`]); a node that
/// serves the image lazily after that fetches those chunks first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct BootTrace {
    /// The size of the chunks `chunks` counts in, which needn't be [`CHUNK`].
    pub(super) chunk_size: NonZeroU64,
    pub(super) chunks: Vec<u64>,
}

impl BootTrace {
    /// The chunks of an image of `size` bytes that the trace names, in its
    /// order. A trace may name chunks past the end of the image: none.
    fn chunks_in(&self, size: u64) -> impl Iterator<Item = usize> + '_ {
        let chunk_size = self.chunk_size.get();
        self.chunks.iter().flat_map(move |&chunk| {
            let start = chunk.checked_mul(chunk_size).filter(|&start| start < size);
            start.into_iter().flat_map(move |start| {
                let end = start.saturating_add(chunk_size).min(size);
                (start / CHUNK) as usize..=((end - 1) / CHUNK) as usize
            })
        })
    }
}

/// How far the noting of a lazy image's boot trace has got.
enum Noting {
    /// No VM has started to boot from the device yet.
    Waiting,
    /// A VM started to boot from the device: the chunks read until `until`
    /// are noted, each once.
    Running {
        until: tokio::time::Instant,
        noted: Vec<bool>,
        chunks: Vec<u64>,
    },
    /// Nothing is noted: the image came whole or with a trace, or its trace
    /// was taken.
    Off,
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
    /// The order the rest are fetched in: those of the boot trace, then the
    /// others from the start.
    order: Vec<usize>,
    /// Where in `order` the next chunk to fetch is, when none is wanted.
    next: AtomicUsize,
    fill: watch::Sender<Fill>,
    noting: Mutex<Noting>,
    /// Optional per-chunk SHA-256 table verified before any chunk becomes PRESENT.
    chunk_digests: Option<ChunkDigests>,
    /// Eventfds woken whenever a chunk becomes PRESENT or the fill ends, so
    /// ublk queues don't poll.
    waiters: Mutex<Vec<Weak<OwnedFd>>>,
}

impl LazyImage {
    /// An image of `size` bytes that `file` doesn't have all of, to be
    /// fetched in the order of its boot trace `trace` if it has one. One
    /// without notes its own.
    pub(super) fn partial(
        file: File,
        size: u64,
        trace: Option<&BootTrace>,
        chunk_digests: Option<ChunkDigests>,
    ) -> Self {
        let chunks = size.div_ceil(CHUNK) as usize;
        let chunk_digests =
            chunk_digests.filter(|d| d.chunk_size == CHUNK && d.digests.len() == chunks);
        let mut ordered = vec![false; chunks];
        let order = trace
            .into_iter()
            .flat_map(|trace| trace.chunks_in(size))
            .chain(0..chunks)
            .filter(|&chunk| !std::mem::replace(&mut ordered[chunk], true))
            .collect();
        Self {
            size,
            file,
            chunks: (0..chunks).map(|_| AtomicU8::new(QUEUED)).collect(),
            wanted: Mutex::default(),
            order,
            next: AtomicUsize::new(0),
            fill: watch::Sender::new(Fill::Running),
            noting: Mutex::new(match trace {
                Some(_) => Noting::Off,
                None => Noting::Waiting,
            }),
            chunk_digests,
            waiters: Mutex::default(),
        }
    }

    /// An image of `size` bytes that `file` has all of.
    pub(super) fn complete(file: File, size: u64) -> Self {
        let chunks = size.div_ceil(CHUNK) as usize;
        Self {
            size,
            file,
            chunks: (0..chunks).map(|_| AtomicU8::new(PRESENT)).collect(),
            wanted: Mutex::default(),
            order: Vec::new(),
            next: AtomicUsize::new(0),
            fill: watch::Sender::new(Fill::Complete),
            noting: Mutex::new(Noting::Off),
            chunk_digests: None,
            waiters: Mutex::default(),
        }
    }

    /// Register an eventfd that is signalled whenever a chunk becomes PRESENT
    /// or the fill finishes/fails.
    pub(super) fn register_notifier(&self, fd: Weak<OwnedFd>) {
        let mut waiters = self.waiters.lock().unwrap();
        waiters.retain(|existing| existing.strong_count() > 0);
        waiters.push(fd);
    }

    /// Signal every live queue eventfd.
    fn notify_waiters(&self) {
        let mut waiters = self.waiters.lock().unwrap();
        let val = 1u64.to_ne_bytes();
        waiters.retain(|weak| {
            let Some(fd) = weak.upgrade() else {
                return false;
            };
            // SAFETY: `fd` is a live eventfd owned by the upgraded Arc, and
            // `val` is an 8-byte buffer. EAGAIN just means the counter is
            // already saturated (still readable).
            let _ = unsafe { libc::write(fd.as_raw_fd(), val.as_ptr().cast(), val.len()) };
            true
        });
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
        self.notify_waiters();
    }

    /// A VM starts to boot from the device: note the chunks reads want for
    /// [`TRACE_WINDOW`] from now as the image's boot trace, if no boot has
    /// before.
    pub(super) fn note_boot(&self) {
        let mut noting = self.noting.lock().unwrap();
        if let Noting::Waiting = *noting {
            *noting = Noting::Running {
                until: tokio::time::Instant::now() + TRACE_WINDOW,
                noted: vec![false; self.chunks.len()],
                chunks: Vec::new(),
            };
        }
    }

    /// Note a read of `chunks` in the boot trace, while it is noted.
    pub(super) fn note_read(&self, chunks: RangeInclusive<usize>) {
        if let Noting::Running {
            until,
            noted,
            chunks: trace,
        } = &mut *self.noting.lock().unwrap()
            && tokio::time::Instant::now() < *until
        {
            trace.extend(
                chunks
                    .filter(|&chunk| !std::mem::replace(&mut noted[chunk], true))
                    .map(|chunk| chunk as u64),
            );
        }
    }

    /// The boot trace noted, once its window is over: none if no VM booted
    /// from the device, or the boot read nothing from it (it mapped the whole
    /// file). Nothing is noted after.
    pub(super) async fn boot_trace(&self) -> Option<BootTrace> {
        let until = match &*self.noting.lock().unwrap() {
            Noting::Running { until, .. } => Some(*until),
            Noting::Waiting | Noting::Off => None,
        };
        if let Some(until) = until {
            tokio::time::sleep_until(until).await;
        }
        match std::mem::replace(&mut *self.noting.lock().unwrap(), Noting::Off) {
            Noting::Running { chunks, .. } if !chunks.is_empty() => Some(BootTrace {
                chunk_size: CHUNK_SIZE,
                chunks,
            }),
            Noting::Running { .. } | Noting::Waiting | Noting::Off => None,
        }
    }

    /// The next chunk to fetch, if any is left: a wanted one first. Each
    /// chunk is taken once, though it may be both wanted and next in order.
    fn take(&self) -> Option<usize> {
        loop {
            let wanted = self.wanted.lock().unwrap().pop_front();
            let chunk = match wanted {
                Some(chunk) => chunk,
                None => *self.order.get(self.next.fetch_add(1, Ordering::AcqRel))?,
            };
            if self.chunks[chunk]
                .compare_exchange(QUEUED, FETCHING, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Some(chunk);
            }
        }
    }

    /// Fetch the first chunk in order now, which also finds out whether the
    /// registry answers range requests: one that doesn't can't serve an image
    /// lazily.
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

    /// Whether the file has `chunk` from a qarax-node before this one, which
    /// makes it present. Without a digest to check it against, a chunk that
    /// node was still writing would look the same.
    async fn keep(self: &Arc<Self>, chunk: usize) -> Result<bool, String> {
        let Some(&expected) = self.chunk_digests.as_ref().and_then(|d| d.expected(chunk)) else {
            return Ok(false);
        };
        let offset = chunk as u64 * CHUNK;
        let len = CHUNK.min(self.size - offset);
        let image = self.clone();
        tokio::task::spawn_blocking(move || {
            if !has_data(&image.file, offset, len)? {
                return Ok(false);
            }
            let mut data = vec![0; len as usize];
            image.file.read_exact_at(&mut data, offset)?;
            let kept = <[u8; 32]>::from(Sha256::digest(&data)) == expected;
            if kept {
                image.arrived(chunk);
            }
            std::io::Result::Ok(kept)
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("read chunk {chunk}: {e}"))
    }

    /// The file has `chunk` now: have the reads that wait for it go on.
    fn arrived(&self, chunk: usize) {
        self.chunks[chunk].store(PRESENT, Ordering::Release);
        self.notify_waiters();
    }

    /// Fetch `chunk` into the file with one range request, unless the file
    /// has it already.
    async fn fetch(self: &Arc<Self>, source: &Source, chunk: usize) -> Result<(), String> {
        if self.keep(chunk).await? {
            return Ok(());
        }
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
        if let Some(expected) = self.chunk_digests.as_ref().and_then(|d| d.expected(chunk)) {
            let actual: [u8; 32] = Sha256::digest(&data).into();
            if &actual != expected {
                return Err(format!(
                    "chunk {chunk} digest mismatch: refusing unverified data from {}",
                    source.reference
                ));
            }
        }
        let image = self.clone();
        tokio::task::spawn_blocking(move || {
            image.file.write_all_at(&data, offset)?;
            image.arrived(chunk);
            std::io::Result::Ok(())
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("write chunk {chunk}: {e}"))
    }
}

/// Whether any of the `len` bytes at `offset` of `file`, a sparse one, was
/// ever written.
fn has_data(file: &File, offset: u64, len: u64) -> std::io::Result<bool> {
    match lseek(file, offset as i64, Whence::SeekData) {
        Ok(data) => Ok((data as u64) < offset + len),
        // Nothing but a hole from `offset` to the end.
        Err(Errno::ENXIO) => Ok(false),
        Err(e) => Err(e.into()),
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
            chunk_digests: OciDescriptor::default(),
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
        (
            path,
            Arc::new(LazyImage::partial(file, size as u64, None, None)),
        )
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

    /// A qarax-node that takes over a half-filled image serves the chunks
    /// the one before it fetched, even from a registry that no longer has
    /// them right, and fetches the others: those missing and those cut short.
    #[tokio::test]
    async fn a_file_keeps_the_chunks_it_has_and_fetches_the_rest() {
        let data = Arc::new(image_data());
        let (first, second) = (CHUNK as usize, 2 * CHUNK as usize);
        let dir = tempfile::tempdir().unwrap();
        let whole = dir.path().join("whole.erofs");
        std::fs::write(&whole, &*data).unwrap();
        let digests = ChunkDigests::compute(whole, CHUNK).await.unwrap();

        let path = dir.path().join("image.partial");
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        file.set_len(data.len() as u64).unwrap();
        file.write_all_at(&data[..first], 0).unwrap();
        file.write_all_at(&data[first..second - 4096], CHUNK)
            .unwrap();

        let mut served = data.to_vec();
        served[..first].fill(0xff);
        let registry = registry(Arc::new(served), true).await;
        let source = source(&registry, data.len(), digest(&data));
        let image = Arc::new(LazyImage::partial(
            file,
            data.len() as u64,
            None,
            Some(digests),
        ));
        for chunk in image.chunks(0, data.len() as u32) {
            image.fetch(&source, chunk).await.unwrap();
        }

        assert!(image.has(image.chunks(0, data.len() as u32)));
        assert_eq!(std::fs::read(&path).unwrap(), *data);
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

    /// After the chunks reads wait for, those of the boot trace, in its
    /// order and in chunks of its size; then the rest from the start.
    #[test]
    fn a_boot_trace_orders_the_chunks_no_read_waits_for() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image.partial");
        let file = std::fs::File::create(&path).unwrap();
        let trace = BootTrace {
            // Chunk 2 of 512 KiB is chunks 4 and 5 of 256 KiB, chunk 9 is
            // past the end, and a chunk this big would overflow.
            chunk_size: NonZeroU64::new(2 * CHUNK).unwrap(),
            chunks: vec![2, 0, 9, u64::MAX],
        };
        let image = LazyImage::partial(file, 10 * CHUNK, Some(&trace), None);
        image.want(7..=7);
        image.want(4..=4);

        let taken: Vec<_> = std::iter::from_fn(|| image.take()).collect();
        assert_eq!(taken, [7, 4, 5, 0, 1, 2, 3, 6, 8, 9]);
    }

    /// A lazy image's boot trace is what reads want in the window after a
    /// VM starts to boot from it, each chunk once, in the order first read.
    #[tokio::test(start_paused = true)]
    async fn the_reads_of_a_boot_are_its_trace() {
        let dir = tempfile::tempdir().unwrap();
        let (_, image) = empty_image(&dir, 8 * CHUNK as usize);
        // The kernel reads a disk as it adds it, before any VM boots.
        image.note_read(7..=7);
        image.note_boot();
        image.note_read(0..=0);
        image.note_read(image.chunks(3 * CHUNK - 10, 20));
        image.note_read(0..=0);
        let trace = image.clone();
        let taken = tokio::spawn(async move { trace.boot_trace().await });
        tokio::time::sleep(TRACE_WINDOW - Duration::from_secs(1)).await;
        image.note_read(5..=5);
        tokio::time::sleep(Duration::from_secs(2)).await;
        image.note_read(6..=6);

        let trace = taken.await.unwrap().unwrap();
        assert_eq!(trace.chunk_size.get(), CHUNK);
        assert_eq!(trace.chunks, [0, 2, 3, 5]);
        assert_eq!(image.boot_trace().await, None);
    }

    /// An image that came with a boot trace doesn't note another.
    #[tokio::test(start_paused = true)]
    async fn an_image_with_a_boot_trace_notes_none() {
        let dir = tempfile::tempdir().unwrap();
        let file = std::fs::File::create(dir.path().join("image.partial")).unwrap();
        let trace = BootTrace {
            chunk_size: CHUNK_SIZE,
            chunks: vec![1],
        };
        let image = LazyImage::partial(file, 2 * CHUNK, Some(&trace), None);
        image.note_boot();
        image.note_read(0..=1);

        assert_eq!(image.boot_trace().await, None);
    }

    #[tokio::test]
    async fn chunk_digests_reject_corrupted_chunk_before_serving() {
        let data = Arc::new(image_data());
        let dir = tempfile::tempdir().unwrap();
        let src_path = dir.path().join("source.erofs");
        std::fs::write(&src_path, &*data).unwrap();
        let mut digests = ChunkDigests::compute(src_path, CHUNK).await.unwrap();
        assert_eq!(ChunkDigests::decode(&digests.encode()).unwrap(), digests);

        // Corrupt the expected digest of chunk 0 so the registry response mismatches.
        digests.digests[0][0] ^= 0xff;

        let registry = registry(data.clone(), true).await;
        let source = source(&registry, data.len(), digest(&data));
        let path = dir.path().join("image.partial");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        file.set_len(data.len() as u64).unwrap();
        let image = Arc::new(LazyImage::partial(
            file,
            data.len() as u64,
            None,
            Some(digests),
        ));

        let err = image.fetch_first(&source).await.unwrap_err();
        assert!(err.contains("digest mismatch"), "{err}");
        assert!(!image.has(0..=0));
    }

    #[test]
    fn chunk_digests_decode_rejects_malformed_inputs() {
        assert!(ChunkDigests::decode(&[]).is_err());
        assert!(ChunkDigests::decode(&0u64.to_le_bytes()).is_err());
        let mut bad_len = CHUNK.to_le_bytes().to_vec();
        bad_len.extend_from_slice(&[1u8; 31]);
        assert!(ChunkDigests::decode(&bad_len).is_err());
    }

    #[tokio::test]
    async fn lazy_image_signals_registered_eventfd_when_chunks_arrive() {
        use std::os::fd::FromRawFd;

        let data = Arc::new(image_data());
        let registry = registry(data.clone(), true).await;
        let source = source(&registry, data.len(), digest(&data));
        let dir = tempfile::tempdir().unwrap();
        let (_, image) = empty_image(&dir, data.len());

        // SAFETY: eventfd with valid flags returns a new fd or -1.
        let raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        assert!(raw >= 0);
        // SAFETY: `raw` is a fresh owned fd.
        let efd = Arc::new(unsafe { OwnedFd::from_raw_fd(raw) });
        image.register_notifier(Arc::downgrade(&efd));

        image.fetch_first(&source).await.unwrap();

        let mut counter = 0u64;
        // SAFETY: reading 8 bytes from a live eventfd into a u64.
        let n = unsafe { libc::read(efd.as_raw_fd(), (&raw mut counter).cast(), 8) };
        assert_eq!(n, 8);
        assert!(counter >= 1);
    }
}
