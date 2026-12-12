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

use std::cell::RefCell;
use std::future::Future;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use io_uring::{opcode, squeue, types};
use libublk::ctrl::{UblkCtrl, UblkCtrlBuilder};
use libublk::helpers::IoBuf;
use libublk::io::{UblkDev, UblkQueue};
use libublk::uring_async::ublk_submit_sqe_async;
use libublk::{BufDesc, UblkError, UblkFlags, UblkUringData, sys};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use tracing::{error, warn};

use super::lazy::LazyImage;

const NAME: &str = "qarax-erofs";
const QUEUE_DEPTH: u16 = 64;
const IO_BUF_BYTES: u32 = 512 * 1024;
/// A server that exits leaves its requests to the next one, and the device
/// waits for it instead of failing them.
const RECOVERY: u64 = (sys::UBLK_F_USER_RECOVERY | sys::UBLK_F_USER_RECOVERY_REISSUE) as u64;

/// How long a read waits for the chunks it needs before failing with EIO.
const READ_WAIT: Duration = Duration::from_secs(60);
/// Cadence of the single per-queue deadline timerfd that checks [`READ_WAIT`]
/// when no chunk arrives.
const DEADLINE_TICK_SECS: i64 = 1;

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
    // Allocate queue wake-up fds before creating or recovering the ublk device:
    // libublk's queue closure cannot return an error, so fd exhaustion after
    // `UblkQueue::new` would strand a live device with no thread serving it.
    let efd = Arc::new(new_eventfd().map_err(|e| format!("create ublk eventfd: {e}"))?);
    let tfd = Arc::new(new_deadline_timerfd().map_err(|e| format!("create ublk timerfd: {e}"))?);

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
            let max_sectors = dev.dev_info.max_io_buf_bytes >> 9;
            let tgt = &mut dev.tgt;
            tgt.fds[tgt.nr_fds as usize] = fd;
            tgt.nr_fds += 1;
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
        move |qid, dev: &_| serve_queue(qid, dev, queue_image, efd, tfd),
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

/// Per-queue wake-up hub driven by a single eventfd `PollAdd` SQE on the
/// queue's io_uring, so tag tasks block without polling while chunks fetch.
struct ChunkWaiters {
    generation: RefCell<u64>,
    wakers: RefCell<Vec<Waker>>,
}

impl ChunkWaiters {
    fn new() -> Self {
        Self {
            generation: RefCell::new(0),
            wakers: RefCell::new(Vec::new()),
        }
    }

    fn generation(&self) -> u64 {
        *self.generation.borrow()
    }

    fn wake_all(&self) {
        *self.generation.borrow_mut() += 1;
        for waker in self.wakers.borrow_mut().drain(..) {
            waker.wake();
        }
    }

    fn wait_after(self: &Rc<Self>, seen: u64) -> WaitNextChange {
        WaitNextChange {
            waiters: self.clone(),
            seen,
        }
    }
}

struct WaitNextChange {
    waiters: Rc<ChunkWaiters>,
    seen: u64,
}

impl Future for WaitNextChange {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.waiters.generation() != self.seen {
            return Poll::Ready(());
        }
        self.waiters.wakers.borrow_mut().push(cx.waker().clone());
        Poll::Pending
    }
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

fn new_deadline_timerfd() -> std::io::Result<OwnedFd> {
    // SAFETY: timerfd_create with valid clock and flags returns a new fd or -1.
    let raw = unsafe {
        libc::timerfd_create(
            libc::CLOCK_MONOTONIC,
            libc::TFD_NONBLOCK | libc::TFD_CLOEXEC,
        )
    };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `raw` is a fresh owned fd.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let spec = libc::itimerspec {
        it_interval: libc::timespec {
            tv_sec: DEADLINE_TICK_SECS,
            tv_nsec: 0,
        },
        it_value: libc::timespec {
            tv_sec: DEADLINE_TICK_SECS,
            tv_nsec: 0,
        },
    };
    // SAFETY: `fd` is a valid timerfd and `spec` is initialized.
    if unsafe { libc::timerfd_settime(fd.as_raw_fd(), 0, &spec, std::ptr::null_mut()) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(fd)
}

/// Serve the queue `qid` of `dev`: a task per tag, each answering its
/// requests one after another.
fn serve_queue(
    qid: u16,
    dev: &UblkDev,
    image: Arc<LazyImage>,
    efd: Arc<OwnedFd>,
    tfd: Arc<OwnedFd>,
) {
    let queue = match UblkQueue::new(qid, dev) {
        Ok(queue) => Rc::new(queue),
        Err(e) => {
            error!(
                "Failed to set up queue {qid} of ublk device {}: {e}",
                dev.dev_info.dev_id
            );
            return;
        }
    };
    image.register_notifier(Arc::downgrade(&efd));
    let waiters = Rc::new(ChunkWaiters::new());

    let executor = Rc::new(smol::LocalExecutor::new());
    let _notifier = {
        let waiters = waiters.clone();
        let efd = efd.clone();
        executor.spawn(async move {
            loop {
                let sqe =
                    opcode::PollAdd::new(types::Fd(efd.as_raw_fd()), libc::POLLIN as u32).build();
                if ublk_submit_sqe_async(sqe, UblkUringData::Target as u64)
                    .await
                    .is_err()
                {
                    break;
                }
                let mut val = 0u64;
                // SAFETY: non-blocking read of 8 bytes from a live eventfd.
                let _ = unsafe { libc::read(efd.as_raw_fd(), (&raw mut val).cast(), 8) };
                waiters.wake_all();
            }
        })
    };
    let _timer = {
        let waiters = waiters.clone();
        executor.spawn(async move {
            loop {
                let sqe =
                    opcode::PollAdd::new(types::Fd(tfd.as_raw_fd()), libc::POLLIN as u32).build();
                if ublk_submit_sqe_async(sqe, UblkUringData::Target as u64)
                    .await
                    .is_err()
                {
                    break;
                }
                let mut expirations = 0u64;
                // SAFETY: non-blocking read of 8 bytes from a live timerfd.
                let _ = unsafe { libc::read(tfd.as_raw_fd(), (&raw mut expirations).cast(), 8) };
                waiters.wake_all();
            }
        })
    };

    let tasks: Vec<_> = queue
        .tags()
        .map(|tag| {
            let queue = queue.clone();
            let image = image.clone();
            let waiters = waiters.clone();
            executor.spawn(async move {
                match serve_tag(&queue, tag, &image, &waiters).await {
                    Ok(()) | Err(UblkError::QueueIsDown) => {}
                    Err(e) => error!("ublk request {tag} failed: {e}"),
                }
            })
        })
        .collect();
    let run = executor.clone();
    smol::block_on(executor.run(async move {
        let run_tasks = || while run.try_tick() {};
        let done = || tasks.iter().all(|task| task.is_finished());
        if let Err(e) = libublk::wait_and_handle_io_events(&queue, Some(20), run_tasks, done).await
        {
            error!("ublk queue {qid} failed: {e}");
        }
    }));
}

async fn serve_tag(
    queue: &UblkQueue<'_>,
    tag: u16,
    image: &LazyImage,
    waiters: &Rc<ChunkWaiters>,
) -> Result<(), UblkError> {
    let mut buf = IoBuf::<u8>::new(queue.dev.dev_info.max_io_buf_bytes as usize);
    queue
        .submit_io_prep_cmd(tag, BufDesc::Slice(buf.as_slice()), 0, Some(&buf))
        .await?;
    loop {
        let iod = queue.get_iod(tag);
        let result = match iod.op_flags & 0xff {
            sys::UBLK_IO_OP_READ => {
                read(
                    image,
                    waiters,
                    iod.start_sector << 9,
                    iod.nr_sectors << 9,
                    buf.as_mut_slice().as_mut_ptr(),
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
    image: &LazyImage,
    waiters: &Rc<ChunkWaiters>,
    offset: u64,
    len: u32,
    buf: *mut u8,
) -> i32 {
    let chunks = image.chunks(offset, len);
    image.note_read(chunks.clone());
    if !image.has(chunks.clone()) {
        image.want(chunks.clone());
        let started = Instant::now();
        loop {
            // Capture the notification generation BEFORE checking `has` so a
            // wakeup racing between the check and registration can't be missed.
            let seen = waiters.generation();
            if image.has(chunks.clone()) {
                break;
            }
            if image.failed() || started.elapsed() >= READ_WAIT {
                warn!("Failing a read of {len} bytes at {offset}: its chunks didn't come");
                return -libc::EIO;
            }
            waiters.wait_after(seen).await;
        }
    }
    let sqe = opcode::Read::new(types::Fixed(1), buf, len)
        .offset(offset)
        .build()
        .flags(squeue::Flags::FIXED_FILE);
    ublk_submit_sqe_async(sqe, UblkUringData::Target as u64)
        .await
        .unwrap_or(-libc::EIO)
}
