//! Serving an image before this node has all of it.
//!
//! A lazy image is the image layer of a cached image ([`super::cache`]),
//! fetched in [`CHUNK`]s with HTTP range requests into a sparse file, from
//! which a ublk device ([`super::ublk`]) serves it to the VMs that map it. The
//! layer has each chunk compressed by itself, and a [`ChunkTable`] tells where
//! and what each is: none is written to the file before it matches its digest.
//! A read of chunks the file lacks has them fetched ahead of the rest; the
//! rest are fetched in order, [`FETCHERS`] at a time: those of the image's
//! [`BootTrace`] first, when it has one. Once the file has every chunk, it
//! becomes the image's file.
//!
//! Which chunks the file has is known only to the process fetching them. A
//! node that restarts while an image fills goes on with the same file: a chunk
//! the file has data for and whose digest it hashes to isn't fetched again.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufWriter, Write};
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

use super::PMEM_ALIGN;

/// How much of an image one range request fetches. Smaller chunks fetch
/// less that the boot doesn't read: booting Python fetched 35 MiB of its
/// 122 MiB image in 256 KiB chunks, 55 MiB in 1 MiB ones.
pub(super) const CHUNK: u64 = 256 * 1024;
const CHUNK_SIZE: NonZeroU64 = NonZeroU64::new(CHUNK).unwrap();

/// How many range requests an image has in flight. Against a registry far
/// away, the number of requests at once limits a fill, not their size.
const FETCHERS: usize = 32;

/// How long a chunk may go on failing to fetch before its image's fill
/// gives up, and the pauses between its tries.
const FETCH_GIVE_UP: Duration = Duration::from_secs(300);
const FETCH_FIRST_PAUSE: Duration = Duration::from_millis(100);
const FETCH_MAX_PAUSE: Duration = Duration::from_secs(10);

/// How long after a VM starts to boot from a lazy image's device the chunks
/// it reads go into the image's boot trace: its boot, and the start of what
/// it runs.
const TRACE_WINDOW: Duration = Duration::from_secs(30);

/// The zstd level chunks are compressed at: 3 gets the Python image from 122
/// MiB to 40 at 220 MiB/s, 1 to 42 and 9 to 37 at a quarter of that speed.
const COMPRESSION_LEVEL: i32 = 3;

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

/// What the image layer of a cached image has: the image's chunks one after
/// another, each a zstd frame of its own, so that each can be fetched and
/// checked by itself, and the whole is a zstd stream of the image.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ChunkTable {
    /// The size of every chunk but the last: [`CHUNK`].
    chunk_size: u64,
    /// The image's size.
    pub(super) size: u64,
    /// The image's digest, `sha256:<hex>`.
    pub(super) sha256: String,
    chunks: Vec<Chunk>,
}

/// A chunk of an image, as its layer has it.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Chunk {
    /// Where in the layer its frame starts, and the frame's length.
    offset: u64,
    len: u32,
    /// The SHA-256 of the chunk, decompressed, in hex.
    sha256: String,
}

impl ChunkTable {
    /// Compress the image at `image`, whose digest is `sha256`, into the
    /// layer `layer`.
    pub(super) async fn compress(
        image: PathBuf,
        sha256: String,
        layer: PathBuf,
    ) -> std::io::Result<Self> {
        tokio::task::spawn_blocking(move || {
            let image = File::open(image)?;
            let size = image.metadata()?.len();
            let mut layer = BufWriter::new(File::create(layer)?);
            let mut compressor = zstd::bulk::Compressor::new(COMPRESSION_LEVEL)?;
            let mut buffer = vec![0; CHUNK as usize];
            let mut chunks = Vec::new();
            let mut offset = 0;
            for start in (0..size).step_by(CHUNK as usize) {
                let data = &mut buffer[..CHUNK.min(size - start) as usize];
                image.read_exact_at(data, start)?;
                let frame = compressor.compress(data)?;
                layer.write_all(&frame)?;
                let len = frame.len() as u32;
                chunks.push(Chunk {
                    offset,
                    len,
                    sha256: sha256_hex(data),
                });
                offset += u64::from(len);
            }
            layer.flush()?;
            Ok(Self {
                chunk_size: CHUNK,
                size,
                sha256,
                chunks,
            })
        })
        .await
        .map_err(std::io::Error::other)?
    }

    /// Check a table from a registry: that it has the chunks, of the size
    /// this node fetches, of an image that virtio-pmem can map.
    pub(super) fn check(&self) -> Result<(), String> {
        if self.chunk_size != CHUNK {
            return Err(format!(
                "its chunks are {} bytes, not {CHUNK}",
                self.chunk_size
            ));
        }
        if self.size == 0 || !self.size.is_multiple_of(PMEM_ALIGN) {
            return Err(format!(
                "it is {} bytes, not a whole number of 2 MiB sections",
                self.size
            ));
        }
        if self.chunks.len() as u64 != self.size / CHUNK {
            return Err(format!(
                "it has {} chunks for {} bytes",
                self.chunks.len(),
                self.size
            ));
        }
        Ok(())
    }
}

fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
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
    /// A chunk failed to fetch for good.
    Failed(String),
}

/// An image whose chunks come in while a device serves it.
pub(super) struct LazyImage {
    /// The image's size, a whole number of 2 MiB sections.
    pub(super) size: u64,
    /// The file the device serves.
    pub(super) file: File,
    chunks: Vec<AtomicU8>,
    /// Where each chunk comes from and what it is: none for an image that
    /// came whole.
    table: Vec<Chunk>,
    /// Chunks reads wait for, fetched ahead of the rest.
    wanted: Mutex<VecDeque<usize>>,
    /// The order the rest are fetched in: those of the boot trace, then the
    /// others from the start.
    order: Vec<usize>,
    /// Where in `order` the next chunk to fetch is, when none is wanted.
    next: AtomicUsize,
    fill: watch::Sender<Fill>,
    noting: Mutex<Noting>,
    /// Eventfds woken whenever a chunk becomes PRESENT or the fill ends, so
    /// ublk queues don't poll.
    waiters: Mutex<Vec<Weak<OwnedFd>>>,
}

impl LazyImage {
    /// The image of `table`, which `file` doesn't have all of, to be fetched
    /// in the order of its boot trace `trace` if it has one. One without
    /// notes its own.
    pub(super) fn partial(file: File, table: ChunkTable, trace: Option<&BootTrace>) -> Self {
        let size = table.size;
        let chunks = table.chunks.len();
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
            table: table.chunks,
            wanted: Mutex::default(),
            order,
            next: AtomicUsize::new(0),
            fill: watch::Sender::new(Fill::Running),
            noting: Mutex::new(match trace {
                Some(_) => Noting::Off,
                None => Noting::Waiting,
            }),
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
            table: Vec::new(),
            wanted: Mutex::default(),
            order: Vec::new(),
            next: AtomicUsize::new(0),
            fill: watch::Sender::new(Fill::Complete),
            noting: Mutex::new(Noting::Off),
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
    /// makes it present.
    async fn keep(self: &Arc<Self>, chunk: usize) -> Result<bool, String> {
        let image = self.clone();
        tokio::task::spawn_blocking(move || {
            let (offset, len) = image.extent(chunk);
            if !has_data(&image.file, offset, len as u64)? {
                return Ok(false);
            }
            let mut data = vec![0; len];
            image.file.read_exact_at(&mut data, offset)?;
            let kept = sha256_hex(&data) == image.table[chunk].sha256;
            if kept {
                image.arrived(chunk);
            }
            std::io::Result::Ok(kept)
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("read chunk {chunk}: {e}"))
    }

    /// Where in the image `chunk` starts, and its length.
    fn extent(&self, chunk: usize) -> (u64, usize) {
        let offset = chunk as u64 * CHUNK;
        (offset, CHUNK.min(self.size - offset) as usize)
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
        let Chunk { offset, len, .. } = self.table[chunk];
        let response = source
            .client
            .pull_blob_stream_partial(
                &source.reference,
                &source.layer,
                offset,
                Some(u64::from(len)),
            )
            .await
            .map_err(|e| e.to_string())?;
        let BlobResponse::Partial(blob) = response else {
            return Err(format!(
                "{} answered a range request with the whole blob",
                source.reference.registry()
            ));
        };
        let frame = blob
            .stream
            .try_fold(
                Vec::with_capacity(len as usize),
                |mut frame, bytes| async move {
                    frame.extend_from_slice(&bytes);
                    Ok(frame)
                },
            )
            .await
            .map_err(|e| e.to_string())?;
        let image = self.clone();
        tokio::task::spawn_blocking(move || {
            let (offset, len) = image.extent(chunk);
            let data = zstd::bulk::decompress(&frame, len)
                .map_err(|e| format!("decompress chunk {chunk}: {e}"))?;
            if sha256_hex(&data) != image.table[chunk].sha256 {
                return Err(format!("chunk {chunk} doesn't match its digest"));
            }
            image
                .file
                .write_all_at(&data, offset)
                .map_err(|e| format!("write chunk {chunk}: {e}"))?;
            image.arrived(chunk);
            Ok(())
        })
        .await
        .map_err(|e| e.to_string())?
    }

    /// Have what the file has on disk.
    pub(super) async fn sync(self: &Arc<Self>) -> std::io::Result<()> {
        let image = self.clone();
        tokio::task::spawn_blocking(move || image.file.sync_all())
            .await
            .map_err(std::io::Error::other)?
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

    /// A source in `registry`, whose only blob is the layer.
    fn source(registry: &str) -> Source {
        Source {
            client: Client::new(ClientConfig {
                protocol: ClientProtocol::Http,
                ..Default::default()
            }),
            reference: Reference::try_from(format!("{registry}/test/image:latest")).unwrap(),
            layer: OciDescriptor {
                digest: format!("sha256:{}", "0".repeat(64)),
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

    /// `data` as a cache keeps it: its layer, and the table of its chunks.
    async fn cached(dir: &tempfile::TempDir, data: &[u8]) -> (Vec<u8>, ChunkTable) {
        let image = dir.path().join("whole.erofs");
        let layer = dir.path().join("layer.zst");
        std::fs::write(&image, data).unwrap();
        let table = ChunkTable::compress(image, "sha256:unused".to_string(), layer.clone())
            .await
            .unwrap();
        (std::fs::read(layer).unwrap(), table)
    }

    /// A table of `chunks` chunks, for an image that fetches none.
    fn unfetched(chunks: usize) -> ChunkTable {
        let chunk = Chunk {
            offset: 0,
            len: 0,
            sha256: String::new(),
        };
        ChunkTable {
            chunk_size: CHUNK,
            size: chunks as u64 * CHUNK,
            sha256: String::new(),
            chunks: vec![chunk; chunks],
        }
    }

    /// An image whose file has none of `table`'s chunks yet.
    fn empty_image(dir: &tempfile::TempDir, table: ChunkTable) -> (PathBuf, Arc<LazyImage>) {
        let path = dir.path().join("image.partial");
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        file.set_len(table.size).unwrap();
        (path, Arc::new(LazyImage::partial(file, table, None)))
    }

    #[tokio::test]
    async fn a_lazy_image_fills_by_range_requests() {
        let data = image_data();
        let dir = tempfile::tempdir().unwrap();
        let (layer, table) = cached(&dir, &data).await;
        let source = source(&registry(Arc::new(layer), true).await);
        let (path, image) = empty_image(&dir, table);

        image.fetch_first(&source).await.unwrap();
        assert!(image.has(0..=0));
        assert!(!image.has(image.chunks(0, data.len() as u32)));

        image.fetch_all(&source).await.unwrap();
        assert!(image.has(image.chunks(0, data.len() as u32)));
        assert_eq!(std::fs::read(&path).unwrap(), data);
    }

    #[tokio::test]
    async fn a_registry_that_ignores_ranges_cant_serve_an_image_lazily() {
        let dir = tempfile::tempdir().unwrap();
        let (layer, table) = cached(&dir, &image_data()).await;
        let source = source(&registry(Arc::new(layer), false).await);
        let (_, image) = empty_image(&dir, table);

        let error = image.fetch_first(&source).await.unwrap_err();
        assert!(error.contains("whole blob"), "{error}");
    }

    /// A qarax-node that takes over a half-filled image serves the chunks
    /// the one before it fetched, even from a registry that no longer has
    /// them right, and fetches the others: those missing and those cut short.
    #[tokio::test]
    async fn a_file_keeps_the_chunks_it_has_and_fetches_the_rest() {
        let data = image_data();
        let (first, second) = (CHUNK as usize, 2 * CHUNK as usize);
        let dir = tempfile::tempdir().unwrap();
        let (mut layer, table) = cached(&dir, &data).await;
        layer[..table.chunks[0].len as usize].fill(0xff);
        let source = source(&registry(Arc::new(layer), true).await);
        let (path, image) = empty_image(&dir, table);
        image.file.write_all_at(&data[..first], 0).unwrap();
        image
            .file
            .write_all_at(&data[first..second - 4096], CHUNK)
            .unwrap();

        for chunk in image.chunks(0, data.len() as u32) {
            image.fetch(&source, chunk).await.unwrap();
        }

        assert!(image.has(image.chunks(0, data.len() as u32)));
        assert_eq!(std::fs::read(&path).unwrap(), data);
    }

    /// The chunks a read waits for come before the rest, and every chunk is
    /// fetched once.
    #[test]
    fn wanted_chunks_are_taken_first_and_each_chunk_once() {
        let dir = tempfile::tempdir().unwrap();
        let (_, image) = empty_image(&dir, unfetched(6));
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
        let image = LazyImage::partial(file, unfetched(10), Some(&trace));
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
        let (_, image) = empty_image(&dir, unfetched(8));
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
        let image = LazyImage::partial(file, unfetched(2), Some(&trace));
        image.note_boot();
        image.note_read(0..=1);

        assert_eq!(image.boot_trace().await, None);
    }

    /// A guest never reads what the registry has in a chunk's place: here
    /// another chunk, a frame as good as the right one.
    #[tokio::test]
    async fn a_chunk_that_doesnt_match_its_digest_isnt_served() {
        let dir = tempfile::tempdir().unwrap();
        let (layer, mut table) = cached(&dir, &image_data()).await;
        table.chunks[0].offset = table.chunks[1].offset;
        table.chunks[0].len = table.chunks[1].len;
        let source = source(&registry(Arc::new(layer), true).await);
        let (_, image) = empty_image(&dir, table);

        let error = image.fetch_first(&source).await.unwrap_err();
        assert!(error.contains("doesn't match its digest"), "{error}");
        assert!(!image.has(0..=0));
    }

    #[test]
    fn a_table_that_isnt_of_a_whole_image_is_refused() {
        let good = unfetched(8);
        good.check().unwrap();
        for bad in [
            ChunkTable {
                chunk_size: 2 * CHUNK,
                ..good.clone()
            },
            unfetched(0),
            unfetched(7),
            ChunkTable {
                chunks: unfetched(7).chunks,
                ..good
            },
        ] {
            assert!(bad.check().is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn lazy_image_signals_registered_eventfd_when_chunks_arrive() {
        use std::os::fd::FromRawFd;

        let dir = tempfile::tempdir().unwrap();
        let (layer, table) = cached(&dir, &image_data()).await;
        let source = source(&registry(Arc::new(layer), true).await);
        let (_, image) = empty_image(&dir, table);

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
