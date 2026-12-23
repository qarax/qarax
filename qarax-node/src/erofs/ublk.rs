//! The ublk devices that serve lazy images ([`super::lazy`]): a read-only
//! block device per image, which Cloud Hypervisor maps as the image's
//! virtio-pmem device, served by a thread of this process.
//!
//! A device outlives the process that serves it. One whose server exits
//! holds its requests (`UBLK_F_USER_RECOVERY_REISSUE`) until a new server
//! takes it over, so the VMs that map it wait out a qarax-node restart: the
//! next qarax-node finds its devices by the JSON libublk keeps for each
//! under /run ([`ours`]), which a host restart clears, and [`recover`]s
//! them.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use libublk::ctrl::{UblkCtrl, UblkCtrlBuilder};
use libublk::helpers::IoBuf;
use libublk::io::{UblkDev, UblkQueue};
use libublk::ops::{self, TgtFd};
use libublk::{BufDesc, UblkError, UblkFlags, UblkRuntime, sys};
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, oneshot};
use tracing::{error, warn};

use super::lazy::LazyImage;

const NAME: &str = "qarax-erofs";
/// The image among the files the device's queue reads from: the first after
/// the device itself.
const IMAGE_FD: u16 = 1;
const QUEUE_DEPTH: u16 = 64;
const IO_BUF_BYTES: u32 = 512 * 1024;
/// A server that exits leaves its requests to the next one, and the device
/// waits for it instead of failing them.
const RECOVERY: u64 = (sys::UBLK_F_USER_RECOVERY | sys::UBLK_F_USER_RECOVERY_REISSUE) as u64;

/// How long a read waits for the chunks it needs before failing with EIO.
const READ_WAIT: Duration = Duration::from_secs(60);

/// How long udev may take to make a new device's node.
const NODE_WAIT: Duration = Duration::from_secs(10);

/// What a device of ours keeps in its JSON: the manifest digest of the image
/// it serves.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Record {
    pub(super) erofs_image: String,
}

/// A device this process serves.
#[derive(Debug, Clone)]
pub(super) struct Device {
    pub(super) id: u32,
    /// Its block device, `/dev/ublkb<id>`.
    pub(super) path: PathBuf,
}

/// Whether this host can serve lazy images: ublk_drv is loaded and lets a
/// device outlive its server.
pub(super) fn available() -> Result<(), String> {
    let features = UblkCtrl::get_features()
        .ok_or("there is no /dev/ublk-control: ublk_drv isn't loaded, or this isn't root")?;
    if features & RECOVERY != RECOVERY {
        return Err(format!(
            "ublk_drv lacks user recovery (features {features:#x})"
        ));
    }
    Ok(())
}

/// Add a device serving `image`, recorded as `record`.
pub(super) async fn add(record: Record, image: Arc<LazyImage>) -> Result<Device, String> {
    serve(None, record, image).await
}

/// Take over the device `id`, which a server before this one left, to serve
/// `image`.
pub(super) async fn recover(
    id: u32,
    record: Record,
    image: Arc<LazyImage>,
) -> Result<Device, String> {
    serve(Some(id), record, image).await
}

/// Stop the device `id`. Its server deletes it once its queue stops.
pub(super) fn remove(id: u32) -> Result<(), String> {
    ctrl(id)?
        .kill_dev()
        .map(drop)
        .map_err(|e| format!("stop ublk device {id}: {e}"))
}

/// Delete the device `id`, which no server of this process serves.
pub(super) fn delete(id: u32) -> Result<(), String> {
    ctrl(id)?
        .del_dev()
        .map(drop)
        .map_err(|e| format!("delete ublk device {id}: {e}"))
}

fn ctrl(id: u32) -> Result<UblkCtrl, String> {
    let id = i32::try_from(id).map_err(|_| format!("no ublk device {id}"))?;
    UblkCtrl::new_simple(id).map_err(|e| format!("open ublk device {id}: {e}"))
}

/// The devices of ours this host has, with their records.
pub(super) fn ours() -> Vec<(u32, Record)> {
    let Ok(entries) = std::fs::read_dir("/sys/class/ublk-char") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            entry
                .file_name()
                .to_str()?
                .strip_prefix("ublkc")?
                .parse()
                .ok()
        })
        .filter_map(|id: u32| {
            let record = ctrl(id).ok()?.get_target_data_from_json()?;
            Some((id, serde_json::from_value(record).ok()?))
        })
        .collect()
}

/// Whether any process has `device` memory-mapped (virtio-pmem) or open via
/// a file descriptor (virtio-blk). Both resolve symlinks to the device's node.
pub(super) fn mapped(device: &Path) -> bool {
    let device = std::fs::canonicalize(device).unwrap_or_else(|_| device.to_path_buf());
    let Some(device_str) = device.to_str() else {
        return false;
    };
    let Ok(processes) = std::fs::read_dir("/proc") else {
        return false;
    };
    processes.flatten().any(|process| {
        let is_pid = process
            .file_name()
            .to_str()
            .is_some_and(|name| name.bytes().all(|b| b.is_ascii_digit()));
        if !is_pid {
            return false;
        }
        // A process that exits meanwhile maps/opens nothing.
        if std::fs::read_to_string(process.path().join("maps"))
            .is_ok_and(|maps| maps.lines().any(|line| line.ends_with(device_str)))
        {
            return true;
        }
        std::fs::read_dir(process.path().join("fd")).is_ok_and(|fds| {
            fds.flatten()
                .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|target| target == device))
        })
    })
}

/// Serve `image` on a thread of its own: on a new device, or on the device
/// `recover` names. Returns once the device's node exists.
async fn serve(
    recover: Option<u32>,
    record: Record,
    image: Arc<LazyImage>,
) -> Result<Device, String> {
    let record = serde_json::to_value(&record).map_err(|e| e.to_string())?;
    let (started, device) = oneshot::channel();
    let started = Arc::new(Mutex::new(Some(started)));
    let on_exit = started.clone();
    std::thread::Builder::new()
        .name(NAME.to_string())
        .spawn(move || {
            let result = run(recover, record, image, started);
            match (on_exit.lock().unwrap().take(), result) {
                (Some(started), result) => {
                    let e = result
                        .err()
                        .map_or("the device stopped".to_string(), |e| e.to_string());
                    let _ = started.send(Err(e));
                }
                (None, Err(e)) => error!("ublk device server failed: {e}"),
                (None, Ok(())) => {}
            }
        })
        .map_err(|e| format!("start a ublk server thread: {e}"))?;
    let device = device
        .await
        .map_err(|_| "the ublk server thread ended".to_string())??;
    let started = Instant::now();
    while !tokio::fs::try_exists(&device.path).await.unwrap_or(false) {
        if started.elapsed() > NODE_WAIT {
            return Err(format!(
                "{} didn't appear within {NODE_WAIT:?}: is udev running?",
                device.path.display()
            ));
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(device)
}

type Started = Arc<Mutex<Option<oneshot::Sender<Result<Device, String>>>>>;

/// Serve `image` until the device stops, then delete the device.
fn run(
    recover: Option<u32>,
    record: serde_json::Value,
    image: Arc<LazyImage>,
    started: Started,
) -> Result<(), String> {
    // Before there is a device: the queue's closure can't return an error, so
    // running out of file descriptors there would leave a device unserved.
    let arrival = Arc::new(new_eventfd().map_err(|e| format!("create ublk eventfd: {e}"))?);

    let (id, dev_flags) = match recover {
        Some(id) => (id as i32, UblkFlags::UBLK_DEV_F_RECOVER_DEV),
        None => (-1, UblkFlags::UBLK_DEV_F_ADD_DEV),
    };
    let ctrl = UblkCtrlBuilder::default()
        .name(NAME)
        .id(id)
        .nr_queues(1)
        .depth(QUEUE_DEPTH)
        .io_buf_bytes(IO_BUF_BYTES)
        .ctrl_flags(RECOVERY)
        .dev_flags(dev_flags)
        .build()
        .map_err(|e| e.to_string())?;
    if recover.is_some() {
        // libublk's recovery sends END_USER_RECOVERY only. Without
        // START_USER_RECOVERY first, EL10's ublk_drv (6.12, without upstream
        // 432a9b2780c0) can go live before this server's queue is ready and
        // strand the requests the last server left, for good.
        ctrl.start_user_recover().map_err(|e| e.to_string())?;
    }

    let size = image.size;
    let fd = image.file.as_raw_fd();
    let queue_image = image.clone();
    ctrl.run_target(
        move |dev: &mut UblkDev| {
            let max_sectors = dev.dev_info().max_io_buf_bytes >> 9;
            let tgt = &mut dev.tgt;
            let image_fd = tgt.add_fd(fd)?;
            assert_eq!(image_fd, IMAGE_FD);
            tgt.dev_size = size;
            tgt.params = sys::ublk_params {
                types: sys::UBLK_PARAM_TYPE_BASIC,
                basic: sys::ublk_param_basic {
                    attrs: sys::UBLK_ATTR_READ_ONLY,
                    logical_bs_shift: 9,
                    physical_bs_shift: 12,
                    io_opt_shift: 12,
                    io_min_shift: 12,
                    max_sectors,
                    dev_sectors: size >> 9,
                    ..Default::default()
                },
                ..Default::default()
            };
            dev.set_target_json(record);
            Ok(())
        },
        move |qid, dev: &_| serve_queue(qid, dev, queue_image, arrival),
        move |ctrl: &UblkCtrl| {
            if let Some(started) = started.lock().unwrap().take() {
                let _ = started.send(Ok(Device {
                    id: ctrl.dev_info().dev_id,
                    path: PathBuf::from(ctrl.get_bdev_path()),
                }));
            }
        },
    )
    .map_err(|e| e.to_string())?;
    // Stopped by [`remove`]. A device this server added would also go when
    // `ctrl` drops; a recovered one wouldn't.
    ctrl.del_dev().map_err(|e| e.to_string())?;
    Ok(())
}

fn new_eventfd() -> std::io::Result<OwnedFd> {
    // SAFETY: eventfd with valid flags returns a new fd or -1.
    let raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `raw` is a fresh owned fd.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

/// Serve the queue `qid` of `dev`: a task per tag, each answering its
/// requests one after another, and one that tells those waiting for chunks
/// that some came, which the fetchers signal on `arrival` from their threads.
fn serve_queue(qid: u16, dev: &Arc<UblkDev>, image: Arc<LazyImage>, arrival: Arc<OwnedFd>) {
    image.register_notifier(Arc::downgrade(&arrival));
    let arrivals = Rc::new(Notify::new());
    let served = UblkRuntime::run_io_tasks(dev, qid, move |queue, tag| {
        // Once per queue. It ends with the queue's runtime.
        if tag == 0 {
            libublk::spawn_local(announce(arrival.clone(), arrivals.clone()));
        }
        serve_tag(queue, tag, image.clone(), arrivals.clone())
    });
    if let Err(e) = served {
        error!(
            "Queue {qid} of ublk device {} failed: {e}",
            dev.dev_info().dev_id
        );
    }
}

/// Wake the reads waiting on `arrivals` each time `arrival` is signalled.
async fn announce(arrival: Arc<OwnedFd>, arrivals: Rc<Notify>) {
    let fd = arrival.as_raw_fd();
    while let Ok(signalled) = ops::poll_add(TgtFd::Raw(fd), libc::POLLIN as u32)
        && signalled.await >= 0
    {
        let mut count = 0u64;
        // SAFETY: a non-blocking read of 8 bytes from a live eventfd.
        let _ = unsafe { libc::read(fd, (&raw mut count).cast(), 8) };
        arrivals.notify_waiters();
    }
}

async fn serve_tag(
    queue: Rc<UblkQueue>,
    tag: u16,
    image: Arc<LazyImage>,
    arrivals: Rc<Notify>,
) -> Result<(), UblkError> {
    // Not `IoBuf::new`, which writes zeroes to all of it: at 512 KiB for each
    // of 64 tags, 32 MiB of memory for each image, most of which no request
    // ever uses.
    // SAFETY: nothing reads the buffer but the kernel, for a read that
    // succeeded, which filled what it copies.
    let buf = unsafe { IoBuf::<u8>::new_uninit(queue.dev().dev_info().max_io_buf_bytes as usize) };
    queue
        .submit_io_prep_cmd(tag, BufDesc::Slice(buf.as_slice()))
        .await?;
    loop {
        let iod = queue.get_iod(tag);
        let result = match iod.op_flags & 0xff {
            sys::UBLK_IO_OP_READ => {
                read(
                    &queue,
                    &image,
                    &arrivals,
                    iod.start_sector << 9,
                    iod.nr_sectors << 9,
                    buf.as_mut_ptr(),
                )
                .await
            }
            sys::UBLK_IO_OP_FLUSH => 0,
            _ => -libc::EROFS,
        };
        queue
            .submit_io_commit_cmd(tag, BufDesc::Slice(buf.as_slice()), result)
            .await?;
    }
}

/// Read `len` bytes at `offset` into `buf`, once the file has them.
async fn read(
    queue: &UblkQueue,
    image: &LazyImage,
    arrivals: &Notify,
    offset: u64,
    len: u32,
    buf: *mut u8,
) -> i32 {
    let chunks = image.chunks(offset, len);
    image.note_read(chunks.clone());
    if !image.has(chunks.clone()) {
        image.want(chunks.clone());
        let deadline = match ops::sleep(READ_WAIT) {
            Ok(deadline) => deadline,
            Err(e) => return e.errno(),
        };
        let came = async {
            loop {
                // Before looking, so that one that comes meanwhile counts.
                let arrival = arrivals.notified();
                if image.has(chunks.clone()) {
                    return true;
                }
                if image.failed() {
                    return false;
                }
                arrival.await;
            }
        };
        let came = tokio::select! {
            came = came => came,
            _ = deadline => false,
        };
        if !came {
            warn!("Failing a read of {len} bytes at {offset}: its chunks didn't come");
            return -libc::EIO;
        }
    }
    // SAFETY: `buf` is the tag's buffer, as long as the longest request, and
    // its task, which awaits this, keeps it.
    match unsafe { ops::read_at_raw(queue.fixed_fd(IMAGE_FD), buf, len, offset) } {
        Ok(read) => read.await,
        Err(e) => e.errno(),
    }
}
