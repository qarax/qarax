mod cleanup;

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};

type FileLock = tokio::sync::Mutex<()>;
#[derive(Default)]
struct FileLocks(Mutex<HashMap<PathBuf, Weak<FileLock>>>);

impl FileLocks {
    fn get(&self, path: &Path) -> Arc<FileLock> {
        let mut locks = self.0.lock().unwrap_or_else(|e| e.into_inner());
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(path).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(FileLock::new(()));
        locks.insert(path.to_owned(), Arc::downgrade(&lock));
        lock
    }
}

use futures::StreamExt;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::mpsc;
use tonic::{Request, Response, Status};
use tracing::{debug, error, info, warn};

use crate::erofs::CacheRegistry;
use crate::image_boot::{ImageBoot, create_ext4_disk_file};
use crate::overlaybd::manager::OverlayBdManager;
use crate::rpc::node::{
    CopyFileRequest, CreateDiskRequest, DownloadFileRequest, ErofsDiskSource, OverlayBdDiskSource,
    TransferResponse, create_disk_request::Source,
    file_transfer_service_server::FileTransferService,
};

/// Implementation of the FileTransferService gRPC service.
///
/// Handles file downloads (HTTP(S) → disk), local copies, and disk creation on the node.
/// Optionally holds an OverlayBdManager and ImageBoot for creating disks from OCI images.
#[derive(Clone, Default)]
pub struct FileTransferServiceImpl {
    overlaybd_manager: Option<Arc<OverlayBdManager>>,
    image_boot: Option<Arc<ImageBoot>>,
    file_locks: Arc<FileLocks>,
}

impl FileTransferServiceImpl {
    pub fn with_overlaybd(overlaybd_manager: Option<Arc<OverlayBdManager>>) -> Self {
        Self::with_backends(overlaybd_manager, None)
    }

    pub fn with_backends(
        overlaybd_manager: Option<Arc<OverlayBdManager>>,
        image_boot: Option<Arc<ImageBoot>>,
    ) -> Self {
        Self {
            overlaybd_manager,
            image_boot,
            ..Self::default()
        }
    }
}

#[tonic::async_trait]
impl FileTransferService for FileTransferServiceImpl {
    async fn delete_storage_files(
        &self,
        request: Request<crate::rpc::node::DeleteStorageFilesRequest>,
    ) -> Result<Response<crate::rpc::node::DeleteStorageFilesResponse>, Status> {
        let paths = cleanup::paths(request.into_inner()).await?;
        let lock = self.file_locks.get(&paths[0]);
        let _guard = lock.lock().await;
        for path in paths {
            cleanup::unlink(&path).await?;
        }
        Ok(Response::new(
            crate::rpc::node::DeleteStorageFilesResponse {},
        ))
    }

    async fn download_file(
        &self,
        request: Request<DownloadFileRequest>,
    ) -> Result<Response<TransferResponse>, Status> {
        let req = request.into_inner();
        info!(
            transfer_id = %req.transfer_id,
            source = %req.source_url,
            dest = %req.destination_path,
            "Starting file download"
        );

        match do_download(&req.source_url, &req.destination_path).await {
            Ok(bytes_written) => {
                info!(transfer_id = %req.transfer_id, bytes_written, "Download completed");
                Ok(Response::new(TransferResponse {
                    transfer_id: req.transfer_id,
                    success: true,
                    bytes_written,
                    error: String::new(),
                    is_final: true,
                }))
            }
            Err(e) => {
                error!(transfer_id = %req.transfer_id, error = %e, "Download failed");
                Ok(Response::new(TransferResponse {
                    transfer_id: req.transfer_id,
                    success: false,
                    bytes_written: 0,
                    error: e.to_string(),
                    is_final: true,
                }))
            }
        }
    }

    async fn copy_file(
        &self,
        request: Request<CopyFileRequest>,
    ) -> Result<Response<TransferResponse>, Status> {
        let req = request.into_inner();
        info!(
            transfer_id = %req.transfer_id,
            source = %req.source_path,
            dest = %req.destination_path,
            "Starting local file copy"
        );

        let dest = std::path::Path::new(&req.destination_path);
        if let Some(parent) = dest.parent()
            && let Err(e) = tokio::fs::create_dir_all(parent).await
        {
            error!(error = %e, "Failed to create destination directory");
            return Ok(Response::new(TransferResponse {
                transfer_id: req.transfer_id,
                success: false,
                bytes_written: 0,
                error: format!("Failed to create directory: {e}"),
                is_final: true,
            }));
        }

        match tokio::fs::copy(&req.source_path, &req.destination_path).await {
            Ok(bytes_written) => {
                info!(transfer_id = %req.transfer_id, bytes_written, "Local copy completed");
                Ok(Response::new(TransferResponse {
                    transfer_id: req.transfer_id,
                    success: true,
                    bytes_written: bytes_written as i64,
                    error: String::new(),
                    is_final: true,
                }))
            }
            Err(e) => {
                error!(transfer_id = %req.transfer_id, error = %e, "Local copy failed");
                Ok(Response::new(TransferResponse {
                    transfer_id: req.transfer_id,
                    success: false,
                    bytes_written: 0,
                    error: e.to_string(),
                    is_final: true,
                }))
            }
        }
    }

    type CreateDiskStream =
        Pin<Box<dyn futures::Stream<Item = Result<TransferResponse, Status>> + Send + 'static>>;

    async fn create_disk(
        &self,
        request: Request<CreateDiskRequest>,
    ) -> Result<Response<Self::CreateDiskStream>, Status> {
        let req = request.into_inner();
        // Hold the same per-file lock as deletion, including after the caller
        // disconnects while the spawned copy/download is still running.
        let lock = self.file_locks.get(Path::new(&req.path));
        let guard = lock.lock_owned().await;
        info!(
            dest = %req.path,
            size_bytes = req.size_bytes,
            source = ?req.source,
            "Creating disk"
        );

        let (tx, rx) = mpsc::channel(16);
        let overlaybd_manager = self.overlaybd_manager.clone();
        let image_boot = self.image_boot.clone();

        tokio::spawn(async move {
            let _guard = guard;
            let result = match req.source {
                Some(Source::Overlaybd(ref source)) => {
                    do_create_from_overlaybd(
                        overlaybd_manager.as_ref(),
                        &req.path,
                        req.size_bytes,
                        source,
                        &tx,
                    )
                    .await
                }
                Some(Source::Erofs(ref source)) => {
                    do_create_from_erofs(
                        image_boot.as_ref(),
                        &req.path,
                        req.size_bytes,
                        source,
                        &tx,
                    )
                    .await
                }
                Some(Source::Url(ref source)) => do_download(&source.url, &req.path).await,
                Some(Source::Blank(ref source)) => {
                    do_create_blank(
                        &req.path,
                        req.size_bytes,
                        source.preallocate,
                        source.format_ext4,
                    )
                    .await
                }
                None => do_create_blank(&req.path, req.size_bytes, false, false).await,
            };

            let final_msg = match result {
                Ok(bytes_written) => {
                    info!(dest = %req.path, bytes_written, "Disk created");
                    TransferResponse {
                        transfer_id: String::new(),
                        success: true,
                        bytes_written,
                        error: String::new(),
                        is_final: true,
                    }
                }
                Err(e) => {
                    error!(dest = %req.path, error = %e, "Disk creation failed");
                    let _ = tokio::fs::remove_file(&req.path).await;
                    TransferResponse {
                        transfer_id: String::new(),
                        success: false,
                        bytes_written: 0,
                        error: e.to_string(),
                        is_final: true,
                    }
                }
            };
            let _ = tx.send(Ok(final_msg)).await;
        });

        Ok(Response::new(Box::pin(
            tokio_stream::wrappers::ReceiverStream::new(rx),
        )))
    }
}

/// Mount an OverlayBD TCMU device and copy its contents to a raw disk file.
///
/// Uses a temporary mount ID (`commit-{random}`) so it doesn't collide with any
/// existing VM mount.  The device is unmounted after the copy completes.
async fn do_create_from_overlaybd(
    manager: Option<&Arc<OverlayBdManager>>,
    path: &str,
    size_bytes: i64,
    source: &OverlayBdDiskSource,
    progress_tx: &mpsc::Sender<Result<TransferResponse, Status>>,
) -> anyhow::Result<i64> {
    let mgr = manager.ok_or_else(|| {
        anyhow::anyhow!("OverlayBD manager not available — cannot create disk from OCI image")
    })?;

    let mount_id = format!("commit-{}", uuid::Uuid::new_v4());

    // Mount the OverlayBD TCMU device
    let mounted = mgr
        .mount(
            &mount_id,
            &source.image_ref,
            &source.registry_url,
            source.upper_data.as_deref(),
            source.upper_index.as_deref(),
        )
        .await
        .map_err(|e| anyhow::anyhow!("OverlayBD mount failed: {}", e))?;

    let device_path = mounted.device_path.clone();

    // Ensure the target directory exists
    let dest = std::path::Path::new(path);
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    // Copy block device contents to the target file, then unmount regardless of outcome
    let copy_result = copy_block_device(&device_path, path, size_bytes, progress_tx).await;
    mgr.unmount(&mount_id).await;
    copy_result
}

/// Copy exactly `size_bytes` from a block device to a new file.
///
/// Reads in 4 MiB chunks using async I/O.
/// Sends progress updates (is_final=false) through `progress_tx` every 64 MiB.
async fn copy_block_device(
    device_path: &str,
    dest_path: &str,
    size_bytes: i64,
    progress_tx: &mpsc::Sender<Result<TransferResponse, Status>>,
) -> anyhow::Result<i64> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let size = size_bytes as u64;
    info!(
        src = device_path,
        dest = dest_path,
        size_bytes,
        "Copying block device to raw file"
    );

    let mut src = tokio::fs::File::open(device_path).await?;
    let mut dst = tokio::fs::File::create(dest_path).await?;

    const BUF_SIZE: usize = 4 * 1024 * 1024; // 4 MiB
    const PROGRESS_INTERVAL: u64 = 64 * 1024 * 1024; // report every 64 MiB
    let mut buf = vec![0u8; BUF_SIZE];
    let mut bytes_written: u64 = 0;
    let mut last_reported: u64 = 0;

    while bytes_written < size {
        let to_read = ((size - bytes_written) as usize).min(BUF_SIZE);
        let n = src.read(&mut buf[..to_read]).await?;
        if n == 0 {
            return Err(anyhow::anyhow!(
                "block device {} is smaller than requested size_bytes {} (read {} bytes)",
                device_path,
                size_bytes,
                bytes_written
            ));
        }
        dst.write_all(&buf[..n]).await?;
        bytes_written += n as u64;

        if bytes_written - last_reported >= PROGRESS_INTERVAL {
            last_reported = bytes_written;
            debug!(
                bytes_written,
                total_bytes = size,
                "Block device copy progress"
            );
            let _ = progress_tx
                .send(Ok(TransferResponse {
                    transfer_id: String::new(),
                    success: true,
                    bytes_written: bytes_written as i64,
                    error: String::new(),
                    is_final: false,
                }))
                .await;
        }
    }

    dst.flush().await?;
    info!(dest = dest_path, size_bytes, "Block device copy complete");
    Ok(size_bytes)
}

/// Materialize an EROFS OCI image (and optional persistent ext4 upper disk)
/// into a standalone raw ext4 disk file using read-only kernel mounts:
/// 1. Mount the complete EROFS image read-only (`mount -t erofs -o loop,ro,...`)
/// 2. If `upper_disk_path` is set, replay any dirty ext4 journal via
///    `e2fsck -E journal_only -p` and mount the ext4 upper read-only
/// 3. Populate a private `inject/` layer with `.qarax-init` and `.qarax-config.json`
///    (never writing into the image tree, eliminating symlink attacks)
/// 4. Stack a read-only overlay (`lowerdir=inject[:upper/data]:lower,redirect_dir=follow`)
///    so the kernel resolves whiteouts, opaque dirs, directory renames, uid/gid,
///    timestamps, xattrs, capabilities, and hard links natively
/// 5. Populate the target raw ext4 disk via `mke2fs -t ext4 -F -q -d <merged>`
async fn do_create_from_erofs(
    image_boot: Option<&Arc<ImageBoot>>,
    path: &str,
    size_bytes: i64,
    source: &ErofsDiskSource,
    progress_tx: &mpsc::Sender<Result<TransferResponse, Status>>,
) -> anyhow::Result<i64> {
    let image_boot = image_boot.ok_or_else(|| {
        anyhow::anyhow!("EROFS image boot is not configured on this node — cannot commit EROFS VM")
    })?;
    if size_bytes <= 0 {
        anyhow::bail!("size_bytes must be positive, got {size_bytes}");
    }

    let cache = source
        .cache_registry
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(CacheRegistry::parse)
        .transpose()
        .map_err(|e| anyhow::anyhow!("invalid cache_registry: {e}"))?;

    let (image, _pin) = image_boot
        .images()
        .import_pinned(&source.image_ref, cache.as_ref())
        .await
        .map_err(|e| anyhow::anyhow!("failed to import EROFS image {}: {e}", source.image_ref))?;
    image_boot
        .images()
        .complete(&image.digest)
        .await
        .map_err(|e| anyhow::anyhow!("failed to complete EROFS image {}: {e}", source.image_ref))?;

    send_progress(progress_tx, size_bytes / 10).await;

    let dest = Path::new(path);
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    // Place tiny mountpoint + inject dirs in the node's local EROFS images dir
    // (local disk inside ReadWritePaths, not /tmp tmpfs and not NFS).
    tokio::fs::create_dir_all(image_boot.images().dir()).await?;
    let work_dir = image_boot
        .images()
        .dir()
        .join(format!(".commit-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir(&work_dir).await?;
    let mut guard = CommitMountGuard::new(work_dir);

    let result = async {
        let lower_dir = guard.work_dir.join("lower");
        let upper_dir = guard.work_dir.join("upper");
        let inject_dir = guard.work_dir.join("inject");
        let merged_dir = guard.work_dir.join("merged");
        for dir in [&lower_dir, &upper_dir, &inject_dir, &merged_dir] {
            tokio::fs::create_dir(dir).await?;
        }

        // Write /.qarax-init and /.qarax-config.json into a clean private layer
        // above the image so symlinks in the untrusted image can never redirect writes.
        let init_dest = inject_dir.join(".qarax-init");
        tokio::fs::copy(image_boot.qarax_init(), &init_dest).await?;
        tokio::fs::set_permissions(&init_dest, std::fs::Permissions::from_mode(0o755)).await?;
        let config_dest = inject_dir.join(".qarax-config.json");
        tokio::fs::write(&config_dest, image.config.qarax_init_config().to_string()).await?;
        tokio::fs::set_permissions(&config_dest, std::fs::Permissions::from_mode(0o644)).await?;

        guard
            .mount_ro(
                "erofs",
                "loop,ro,nosuid,nodev,noexec",
                &image.path,
                &lower_dir,
            )
            .await?;

        send_progress(progress_tx, size_bytes / 4).await;

        let upper_data =
            if let Some(upper_path) = source.upper_disk_path.as_deref().filter(|p| !p.is_empty()) {
                let upper_path = Path::new(upper_path);
                // Replay any dirty ext4 journal (e.g. after a VM force-stop) before
                // mounting read-only on a read-only loop device. Also rejects missing
                // or corrupt upper disks instead of silently skipping them.
                replay_ext4_journal(upper_path).await?;
                guard
                    .mount_ro(
                        "ext4",
                        "loop,ro,nosuid,nodev,noexec",
                        upper_path,
                        &upper_dir,
                    )
                    .await?;

                let data_dir = upper_dir.join("data");
                match tokio::fs::symlink_metadata(&data_dir).await {
                    Ok(meta) if meta.is_dir() => Some(data_dir),
                    Ok(meta) => anyhow::bail!(
                        "persistent upper disk {} has non-directory /data ({:?})",
                        upper_path.display(),
                        meta.file_type()
                    ),
                    // Valid freshly formatted ext4 upper disk whose VM never booted yet.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                    Err(e) => {
                        return Err(anyhow::anyhow!(
                            "failed to inspect /data on upper disk {}: {e}",
                            upper_path.display()
                        ));
                    }
                }
            } else {
                None
            };

        let overlay_opts = build_overlay_mount_opts(&inject_dir, upper_data.as_deref(), &lower_dir);
        guard
            .mount_ro("overlay", &overlay_opts, Path::new("overlay"), &merged_dir)
            .await?;

        send_progress(progress_tx, size_bytes / 2).await;

        // Create sparse target file and populate ext4 directly from the merged
        // read-only overlay view (preserving uid/gid, timestamps, xattrs, hard links).
        let file = tokio::fs::File::create(dest).await?;
        file.set_len(size_bytes as u64).await?;
        drop(file);

        let mkfs = Command::new("mke2fs")
            .args(["-t", "ext4", "-F", "-q", "-d"])
            .arg(&merged_dir)
            .arg(dest)
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|e| anyhow::anyhow!("run mke2fs: {e}"))?;
        if !mkfs.status.success() {
            anyhow::bail!(
                "mke2fs -d failed ({}): {}",
                mkfs.status,
                String::from_utf8_lossy(&mkfs.stderr).trim()
            );
        }

        send_progress(progress_tx, (size_bytes * 9) / 10).await;
        Ok::<_, anyhow::Error>(size_bytes)
    }
    .await;

    guard.cleanup().await;

    let written = result?;
    info!(
        dest = path,
        size_bytes = written,
        image_ref = %source.image_ref,
        "EROFS commit to raw ext4 disk complete"
    );
    Ok(written)
}

/// Tracks active read-only mounts during an EROFS commit, unmounting them in
/// reverse order (`merged` -> `upper` -> `lower`) before removing `work_dir`.
/// Never removes `work_dir` if any unmount fails.
struct CommitMountGuard {
    work_dir: PathBuf,
    mounts: Vec<PathBuf>,
    cleaned: bool,
}

impl CommitMountGuard {
    fn new(work_dir: PathBuf) -> Self {
        Self {
            work_dir,
            mounts: Vec::new(),
            cleaned: false,
        }
    }

    async fn mount_ro(
        &mut self,
        fstype: &str,
        options: &str,
        source: &Path,
        target: &Path,
    ) -> anyhow::Result<()> {
        let output = Command::new("mount")
            .args(["-t", fstype, "-o", options])
            .arg(source)
            .arg(target)
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|e| anyhow::anyhow!("run mount -t {fstype}: {e}"))?;
        if !output.status.success() {
            anyhow::bail!(
                "mount -t {fstype} {} -> {} failed ({}): {}",
                source.display(),
                target.display(),
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        self.mounts.push(target.to_path_buf());
        Ok(())
    }

    async fn cleanup(&mut self) {
        if self.cleaned {
            return;
        }
        self.cleaned = true;
        let mut all_unmounted = true;
        while let Some(target) = self.mounts.pop() {
            let mut unmounted = false;
            for attempt in 0..2 {
                match Command::new("umount").arg(&target).output().await {
                    Ok(out) if out.status.success() => {
                        unmounted = true;
                        break;
                    }
                    Ok(out) if attempt == 0 => {
                        debug!(
                            target = %target.display(),
                            stderr = %String::from_utf8_lossy(&out.stderr).trim(),
                            "umount busy, retrying"
                        );
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    }
                    Ok(out) => {
                        warn!(
                            target = %target.display(),
                            status = %out.status,
                            stderr = %String::from_utf8_lossy(&out.stderr).trim(),
                            "Failed to unmount commit mountpoint"
                        );
                    }
                    Err(e) => {
                        warn!(target = %target.display(), error = %e, "Failed to run umount");
                        break;
                    }
                }
            }
            if !unmounted {
                all_unmounted = false;
            }
        }
        if all_unmounted {
            if let Err(e) = tokio::fs::remove_dir_all(&self.work_dir).await
                && e.kind() != std::io::ErrorKind::NotFound
            {
                warn!(
                    dir = %self.work_dir.display(),
                    error = %e,
                    "Failed to remove EROFS commit work dir"
                );
            }
        } else {
            warn!(
                dir = %self.work_dir.display(),
                "Leaving EROFS commit work dir in place because at least one unmount failed"
            );
        }
    }
}

impl Drop for CommitMountGuard {
    fn drop(&mut self) {
        if self.cleaned {
            return;
        }
        self.cleaned = true;
        let mut all_unmounted = true;
        while let Some(target) = self.mounts.pop() {
            let ok = std::process::Command::new("umount")
                .arg(&target)
                .status()
                .is_ok_and(|s| s.success());
            if !ok {
                all_unmounted = false;
                warn!(
                    target = %target.display(),
                    "Failed to unmount commit mountpoint in Drop"
                );
            }
        }
        if all_unmounted {
            let _ = std::fs::remove_dir_all(&self.work_dir);
        }
    }
}

/// Replay any dirty ext4 journal on `upper_disk` without performing repair
/// passes, and fail loudly if the file is missing, unreadable, or corrupt.
///
/// `e2fsck` exit codes: `0` (clean) and `1` (journal replayed) are accepted;
/// all other codes (`4` uncorrected, `8` operational/corrupt/missing, etc.) fail.
async fn replay_ext4_journal(upper_disk: &Path) -> anyhow::Result<()> {
    let output = Command::new("e2fsck")
        .args(["-E", "journal_only", "-p"])
        .arg(upper_disk)
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| anyhow::anyhow!("run e2fsck on {}: {e}", upper_disk.display()))?;
    if !is_e2fsck_journal_ok(output.status.code()) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        anyhow::bail!(
            "ext4 journal replay failed for upper disk {} ({}): {}",
            upper_disk.display(),
            output.status,
            detail
        );
    }
    Ok(())
}

fn is_e2fsck_journal_ok(exit_code: Option<i32>) -> bool {
    matches!(exit_code, Some(0 | 1))
}

/// Escape `\`, `:`, and `,` for Linux overlayfs `lowerdir=` mount options.
fn escape_overlay_dir(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut escaped = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if matches!(ch, '\\' | ':' | ',') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

/// Build the read-only overlayfs mount option string stacking `inject_dir` on
/// top of optional `upper_data` and `lower_dir`, with `redirect_dir=follow` so
/// renamed lower directories in `upper_data` resolve cleanly.
fn build_overlay_mount_opts(
    inject_dir: &Path,
    upper_data: Option<&Path>,
    lower_dir: &Path,
) -> String {
    let mut layers = vec![escape_overlay_dir(inject_dir)];
    if let Some(upper) = upper_data {
        layers.push(escape_overlay_dir(upper));
    }
    layers.push(escape_overlay_dir(lower_dir));
    format!(
        "ro,nosuid,nodev,noexec,redirect_dir=follow,lowerdir={}",
        layers.join(":")
    )
}

async fn send_progress(
    progress_tx: &mpsc::Sender<Result<TransferResponse, Status>>,
    bytes_written: i64,
) {
    let _ = progress_tx
        .send(Ok(TransferResponse {
            transfer_id: String::new(),
            success: true,
            bytes_written,
            error: String::new(),
            is_final: false,
        }))
        .await;
}

/// Create a blank disk file at `path` with logical size `size_bytes`.
///
/// If `preallocate` is true, attempts `fallocate(2)` to reserve blocks upfront.
/// Falls back to sparse (`set_len`) if fallocate is unavailable on the filesystem.
/// If `format_ext4` is true, formats the resulting disk image with ext4 in userspace.
async fn do_create_blank(
    path: &str,
    size_bytes: i64,
    preallocate: bool,
    format_ext4: bool,
) -> anyhow::Result<i64> {
    if format_ext4 {
        create_ext4_disk_file(Path::new(path), size_bytes, preallocate)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        return Ok(size_bytes);
    }

    let dest = std::path::Path::new(path);
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    let file = tokio::fs::File::create(dest).await?;
    let std_file = file.into_std().await;
    let path_owned = path.to_string();

    tokio::task::spawn_blocking(move || -> anyhow::Result<i64> {
        if preallocate {
            use nix::fcntl::{FallocateFlags, fallocate};
            match fallocate(&std_file, FallocateFlags::empty(), 0, size_bytes) {
                Ok(()) => return Ok(size_bytes),
                Err(e) => warn!(path = %path_owned, error = %e, "fallocate failed, falling back to sparse"),
            }
        }
        std_file.set_len(size_bytes as u64)?;
        Ok(size_bytes)
    })
    .await?
}

/// Download a file from `source_url` to `destination_path`, streaming chunks to disk.
///
/// Writes to a `.tmp` sibling file and atomically renames on success.
/// On failure the partial `.tmp` file is cleaned up.
async fn do_download(source_url: &str, destination_path: &str) -> anyhow::Result<i64> {
    let dest = std::path::Path::new(destination_path);
    let tmp_path = dest.with_extension("tmp");

    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    let response = reqwest::get(source_url).await?;
    let status = response.status();
    if !status.is_success() {
        anyhow::bail!("HTTP {status} from {source_url}");
    }

    let mut stream = response.bytes_stream();
    let mut file = tokio::fs::File::create(&tmp_path).await?;
    let mut bytes_written: i64 = 0;

    let result: anyhow::Result<i64> = async {
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            file.write_all(&chunk).await?;
            bytes_written += chunk.len() as i64;
        }
        file.flush().await?;
        Ok(bytes_written)
    }
    .await;

    match result {
        Ok(n) => {
            tokio::fs::rename(&tmp_path, dest).await?;
            debug!(bytes = n, "Download written to {destination_path}");
            Ok(n)
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            Err(e)
        }
    }
}

#[cfg(test)]
mod cleanup_tests {
    use super::*;

    #[tokio::test]
    async fn deletion_waits_for_a_writer_before_unlinking() {
        let directory = tempfile::tempdir().unwrap();
        let object_id = uuid::Uuid::new_v4().to_string();
        let path = directory.path().join(&object_id);
        let service = FileTransferServiceImpl::default();
        let writer = service.file_locks.get(&path).lock_owned().await;
        let req = crate::rpc::node::DeleteStorageFilesRequest {
            pool_id: uuid::Uuid::new_v4().to_string(),
            object_id,
            pool_kind: crate::rpc::node::StoragePoolKind::Local as i32,
            config_json: serde_json::json!({"path": directory.path()}).to_string(),
            upper_layer: false,
        };
        let mut deletion =
            tokio::spawn(async move { service.delete_storage_files(Request::new(req)).await });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut deletion)
                .await
                .is_err()
        );
        tokio::fs::write(&path, b"last write").await.unwrap();
        drop(writer);
        deletion.await.unwrap().unwrap();
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn blank_disk_with_format_ext4_writes_valid_ext4_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        let disk = dir.path().join("upper.raw");
        let size = 16 * 1024 * 1024;

        let written = do_create_blank(disk.to_str().unwrap(), size, false, true)
            .await
            .unwrap();
        assert_eq!(written, size);
        let bytes = std::fs::read(&disk).unwrap();
        assert_eq!(bytes.len(), size as usize);
        assert_eq!(&bytes[1024 + 56..1024 + 58], &[0x53, 0xEF]);
    }

    #[test]
    fn overlay_mount_opts_stacks_inject_upper_lower_and_escapes_special_chars() {
        assert_eq!(
            build_overlay_mount_opts(
                Path::new("/var/lib/qarax/images/.commit-1/inject"),
                Some(Path::new("/var/lib/qarax/images/.commit-1/upper/data")),
                Path::new("/var/lib/qarax/images/.commit-1/lower"),
            ),
            "ro,nosuid,nodev,noexec,redirect_dir=follow,\
             lowerdir=/var/lib/qarax/images/.commit-1/inject:\
             /var/lib/qarax/images/.commit-1/upper/data:\
             /var/lib/qarax/images/.commit-1/lower"
        );

        assert_eq!(
            build_overlay_mount_opts(
                Path::new("/tmp/a:b,c/inject"),
                None,
                Path::new("/tmp/a:b,c/lower"),
            ),
            "ro,nosuid,nodev,noexec,redirect_dir=follow,\
             lowerdir=/tmp/a\\:b\\,c/inject:/tmp/a\\:b\\,c/lower"
        );
    }

    #[test]
    fn e2fsck_journal_exit_codes_only_accept_clean_or_replayed() {
        assert!(is_e2fsck_journal_ok(Some(0)));
        assert!(is_e2fsck_journal_ok(Some(1)));
        assert!(!is_e2fsck_journal_ok(Some(2)));
        assert!(!is_e2fsck_journal_ok(Some(4)));
        assert!(!is_e2fsck_journal_ok(Some(8)));
        assert!(!is_e2fsck_journal_ok(None));
    }

    #[tokio::test]
    async fn replay_ext4_journal_accepts_valid_ext4_and_rejects_missing_or_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let valid = dir.path().join("valid.raw");
        do_create_blank(valid.to_str().unwrap(), 16 * 1024 * 1024, false, true)
            .await
            .unwrap();
        replay_ext4_journal(&valid).await.unwrap();

        let corrupt = dir.path().join("corrupt.raw");
        std::fs::write(&corrupt, vec![0u8; 64 * 1024]).unwrap();
        assert!(replay_ext4_journal(&corrupt).await.is_err());

        let missing = dir.path().join("does-not-exist.raw");
        assert!(replay_ext4_journal(&missing).await.is_err());
    }
}
