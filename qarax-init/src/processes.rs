//! The processes the guest agent starts, and their output.
//!
//! A process's stdout and stderr are one pipe, which one thread, the pump,
//! copies into the process's log, a file, as output arrives. The pump keeps
//! the logs within their space, as it writes: a process never fails a write
//! for want of room, nor blocks for longer than the pump takes to catch up,
//! and the logs never take more of the guest's memory than they may. A
//! process is done once it has exited and the pump has copied all it wrote,
//! whatever it left running in the background with the pipe open, whose
//! output goes on to its log.
//!
//! Each process leads a process group of its own, so signals reach what it
//! started too. The main loop reaps every child, ours or orphaned, through
//! [`Processes::reap`].

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt, fchown};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use guest_protocol::{self as proto, ErrorKind as Kind, ErrorReply};
use nix::sys::epoll::{Epoll, EpollCreateFlags, EpollEvent, EpollFlags, EpollTimeout};
use nix::sys::eventfd::{EfdFlags, EventFd};
use nix::sys::signal::{Signal, kill};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::Pid;

use crate::user;

/// The most processes running at once.
const MAX_RUNNING: usize = 256;
/// The most processes remembered, running or not; the oldest finished ones
/// are forgotten first.
const MAX_RECORDS: usize = 1024;
/// How long a timed-out process has between SIGTERM and SIGKILL.
const TERM_GRACE: Duration = Duration::from_secs(3);
/// Logs are made smaller in whole pages.
const PAGE: u64 = 4096;
/// The most the pump reads from one pipe before it turns to the others.
const READ_CHUNK: usize = 64 * 1024;
const CHUNKS_PER_TURN: usize = 16;
/// The pump's epoll token for its wake-up eventfd; the others are ids.
const WAKE: u64 = u64::MAX;

pub struct Processes {
    dir: PathBuf,
    /// The most space logs take.
    budget: u64,
    /// The working directory of a process that doesn't name one.
    default_cwd: PathBuf,
    /// Who a process that doesn't name a user runs as, and who owns new files:
    /// the image's user.
    default_user: String,
    table: Mutex<Table>,
    /// Notified when a process has finished, or its output grows.
    changed: Condvar,
    /// Notified when a deadline is added.
    timers: Condvar,
    /// Wakes the pump for new pipes and exits.
    wake: EventFd,
}

#[derive(Default)]
struct Table {
    next_id: u64,
    records: BTreeMap<u64, Record>,
    deadlines: Vec<Deadline>,
    /// Pipes the pump hasn't taken yet.
    new_pipes: Vec<(u64, File)>,
    /// The bytes the kept logs hold.
    used: u64,
}

struct Deadline {
    at: Instant,
    id: u64,
    signal: Signal,
}

struct Record {
    argv: Vec<String>,
    cwd: String,
    started_at: SystemTime,
    started: Instant,
    /// The process, which leads its group; None if it couldn't be started.
    pgid: Option<Pid>,
    status: Status,
    timed_out: bool,
    log: Log,
}

#[derive(Clone, Copy)]
enum Status {
    Running,
    /// Exited, but the pump has yet to copy the last it wrote.
    Exiting(Exit),
    /// Exited, and its log holds all it wrote.
    Finished(Exit),
}

#[derive(Clone, Copy)]
struct Exit {
    code: i32,
    signal: Option<i32>,
    at: Instant,
}

enum Log {
    /// The file holds the output from `from` to `end`; what came before
    /// `from` was dropped to make room.
    Kept { file: File, from: u64, end: u64 },
    /// Deleted to make room for newer output.
    Evicted,
}

/// What a log holds.
pub struct LogWindow {
    pub from: u64,
    pub end: u64,
    pub running: bool,
}

pub enum LogRead {
    /// The output from the offset asked for to `next` was dropped to make
    /// room for newer output.
    Dropped { next: u64 },
    /// This many bytes were read.
    Bytes(usize),
    /// Nothing more came while the read waited.
    Quiet,
    /// The process has finished and this is all its output.
    Finished,
}

fn err(kind: Kind, message: impl Into<String>) -> ErrorReply {
    ErrorReply {
        kind,
        message: message.into(),
    }
}

fn internal(context: &str, e: impl std::fmt::Display) -> ErrorReply {
    err(Kind::Internal, format!("{context}: {e}"))
}

impl Table {
    fn record(&self, id: u64) -> Result<&Record, ErrorReply> {
        self.records.get(&id).ok_or_else(|| not_found(id))
    }
}

impl Processes {
    /// Processes whose logs go under `dir`, which they may fill to `budget`
    /// bytes, and which start in `default_cwd` as `default_user` unless told
    /// otherwise; with the threads that copy their output and time them out.
    pub fn start(
        dir: PathBuf,
        budget: u64,
        default_cwd: PathBuf,
        default_user: String,
    ) -> io::Result<Arc<Self>> {
        let epoll = Epoll::new(EpollCreateFlags::EPOLL_CLOEXEC)?;
        let wake =
            EventFd::from_value_and_flags(0, EfdFlags::EFD_CLOEXEC | EfdFlags::EFD_NONBLOCK)?;
        epoll.add(&wake, EpollEvent::new(EpollFlags::EPOLLIN, WAKE))?;
        let processes = Arc::new(Processes {
            dir,
            budget,
            default_cwd,
            default_user,
            table: Mutex::new(Table {
                next_id: 1,
                ..Table::default()
            }),
            changed: Condvar::new(),
            timers: Condvar::new(),
            wake,
        });
        let pump = Arc::clone(&processes);
        thread::spawn(move || pump.pump(&epoll));
        let timers = Arc::clone(&processes);
        thread::spawn(move || timers.run_timers());
        Ok(processes)
    }

    pub fn default_user(&self) -> &str {
        &self.default_user
    }

    /// A thread that dies mid-update leaves the table as consistent as each
    /// single assignment is: carry on rather than take PID 1 down.
    fn table(&self) -> MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait_changed<'a>(
        &self,
        table: MutexGuard<'a, Table>,
        timeout: Duration,
    ) -> MutexGuard<'a, Table> {
        self.changed
            .wait_timeout(table, timeout)
            .unwrap_or_else(PoisonError::into_inner)
            .0
    }

    fn wake_pump(&self) {
        if let Err(e) = self.wake.write(1) {
            crate::log(format!("guest agent: waking the output pump: {e}"));
        }
    }

    fn log_path(&self, id: u64) -> PathBuf {
        self.dir.join(id.to_string()).join("output")
    }

    /// Start `exec`'s command. A command that can't be started still gets a
    /// process, exited with 127 (126 when it isn't executable) and why in its
    /// output, as a shell reports it.
    pub fn spawn(&self, exec: &proto::Exec) -> Result<u64, ErrorReply> {
        let argv = exec.command.argv();
        let cwd = exec
            .cwd
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| self.default_cwd.clone());
        let user = user::find(exec.user.as_deref().unwrap_or(&self.default_user))
            .map_err(|message| err(Kind::Invalid, message))?;

        let mut table = self.table();
        let running = table
            .records
            .values()
            .filter(|r| matches!(r.status, Status::Running))
            .count();
        if running >= MAX_RUNNING {
            return Err(err(
                Kind::Busy,
                format!("{MAX_RUNNING} processes are running already"),
            ));
        }
        self.forget_oldest(&mut table);
        let id = table.next_id;
        table.next_id += 1;

        let dir = self.dir.join(id.to_string());
        fs::create_dir(&dir).map_err(|e| internal("making the process's directory", e))?;
        let mut log = OpenOptions::new()
            .create_new(true)
            .read(true)
            .append(true)
            .mode(0o644)
            .open(dir.join("output"))
            .map_err(|e| internal("making the process's log", e))?;
        let stdin = match &exec.stdin {
            Some(text) => {
                let path = dir.join("stdin");
                fs::write(&path, text).map_err(|e| internal("writing stdin", e))?;
                let file = File::open(&path).map_err(|e| internal("opening stdin", e))?;
                // The process gets it open: it needs no name.
                let _ = fs::remove_file(&path);
                Stdio::from(file)
            }
            None => Stdio::null(),
        };
        // Both ends close on exec; the process gets the write end as its
        // stdout and stderr.
        let (output, output_writer) = io::pipe().map_err(|e| internal("making a pipe", e))?;
        // The process has to own it to open it anew, as /dev/stdout.
        fchown(&output_writer, Some(user.uid), None).map_err(|e| internal("making a pipe", e))?;
        let stderr = output_writer
            .try_clone()
            .map_err(|e| internal("making a pipe", e))?;
        let output = File::from(std::os::fd::OwnedFd::from(output));
        set_nonblocking(&output).map_err(|e| internal("making a pipe", e))?;

        let mut command = Command::new(&argv[0]);
        command
            .args(&argv[1..])
            .current_dir(&cwd)
            .stdin(stdin)
            .stdout(output_writer)
            .stderr(stderr)
            .process_group(0);
        user::run_as(&mut command, &user);
        command.envs(&exec.env);

        let started_at = SystemTime::now();
        let started = Instant::now();
        // Spawned with the table locked: the main loop takes the lock before
        // it reaps, so the process is in the table by the time its exit is
        // recorded, and Command::spawn's own wait, on a command that fails
        // to start, can't race with the main loop's.
        let spawned = command.spawn();
        // Its copies of the pipe's write end: the pump sees the pipe close
        // once the process and what it started have closed theirs.
        drop(command);
        let (pgid, status, end) = match spawned {
            Ok(child) => (Some(Pid::from_raw(child.id() as i32)), Status::Running, 0),
            Err(e) => {
                let code = if e.kind() == ErrorKind::PermissionDenied {
                    126
                } else {
                    127
                };
                let message = format!("qarax: can't run {} in {}: {e}\n", argv[0], cwd.display());
                let _ = log.write_all(message.as_bytes());
                let exit = Exit {
                    code,
                    signal: None,
                    at: started,
                };
                (None, Status::Finished(exit), message.len() as u64)
            }
        };
        table.used += end;
        table.records.insert(
            id,
            Record {
                argv,
                cwd: cwd.to_string_lossy().into_owned(),
                started_at,
                started,
                pgid,
                status,
                timed_out: false,
                log: Log::Kept {
                    file: log,
                    from: 0,
                    end,
                },
            },
        );
        if pgid.is_some() {
            table.new_pipes.push((id, output));
            self.wake_pump();
            if let Some(secs) = exec.kill_after_secs {
                table.deadlines.push(Deadline {
                    at: started + Duration::from_secs(secs.into()),
                    id,
                    signal: Signal::SIGTERM,
                });
                self.timers.notify_all();
            }
        }
        Ok(id)
    }

    /// Past MAX_RECORDS, forget the oldest finished processes and delete
    /// their logs.
    fn forget_oldest(&self, table: &mut Table) {
        while table.records.len() >= MAX_RECORDS {
            let Some(id) = table
                .records
                .iter()
                .find(|(_, r)| matches!(r.status, Status::Finished(_)))
                .map(|(id, _)| *id)
            else {
                return;
            };
            if let Some(Record {
                log: Log::Kept { from, end, .. },
                ..
            }) = table.records.remove(&id)
            {
                table.used -= end - from;
            }
            let _ = fs::remove_dir_all(self.dir.join(id.to_string()));
        }
    }

    /// Reap `pid`, a child that has exited, and record its exit if it is one
    /// of ours. It may have been reaped already: Command::spawn reaps a
    /// command it couldn't start.
    pub fn reap(&self, pid: Pid) {
        let mut table = self.table();
        let Some((code, signal)) = waitpid(pid, Some(WaitPidFlag::WNOHANG))
            .ok()
            .and_then(exit_status)
        else {
            return;
        };
        if let Some(record) = table
            .records
            .values_mut()
            .find(|r| matches!(r.status, Status::Running) && r.pgid == Some(pid))
        {
            record.status = Status::Exiting(Exit {
                code,
                signal,
                at: Instant::now(),
            });
            // The pump copies the rest of its output, then finishes it.
            self.wake_pump();
        }
    }

    /// Wait up to `timeout` for process `id` to finish.
    pub fn wait(&self, id: u64, timeout: Duration) -> Result<(), ErrorReply> {
        let deadline = Instant::now() + timeout;
        let mut table = self.table();
        loop {
            let record = table.record(id)?;
            let now = Instant::now();
            if matches!(record.status, Status::Finished(_)) || now >= deadline {
                return Ok(());
            }
            table = self.wait_changed(table, deadline - now);
        }
    }

    /// Process `id`, with its output from `since` if `max_output_bytes` is
    /// set.
    pub fn describe(
        &self,
        id: u64,
        since: u64,
        max_output_bytes: Option<u32>,
    ) -> Result<proto::Process, ErrorReply> {
        let table = self.table();
        let record = table.record(id)?;
        let mut process = record.describe(id);
        if let Some(max) = max_output_bytes {
            process.output = Some(match &record.log {
                Log::Kept { file, from, end } => {
                    excerpt(file, *from, *end, since, max, &self.log_path(id))
                        .map_err(|e| internal("reading the log", e))?
                }
                Log::Evicted => proto::Output {
                    text: String::new(),
                    from: 0,
                    next_offset: 0,
                    omitted_bytes: 0,
                    log_path: None,
                },
            });
        }
        Ok(process)
    }

    /// Processes, newest first.
    pub fn list(&self, list: &proto::List) -> Vec<proto::Process> {
        let table = self.table();
        table
            .records
            .range(..list.before.unwrap_or(u64::MAX))
            .rev()
            .filter(|(_, r)| !list.running_only || matches!(r.status, Status::Running))
            .take(list.limit as usize)
            .map(|(id, r)| r.describe(*id))
            .collect()
    }

    /// Send `signal` to process `id`'s group: to the process if it is still
    /// running, and to whatever it left running in the background.
    pub fn signal(&self, id: u64, signal: proto::Signal) -> Result<(), ErrorReply> {
        let table = self.table();
        let record = table.record(id)?;
        let signal = Signal::try_from(signal.number())
            .map_err(|e| err(Kind::Invalid, format!("signal: {e}")))?;
        if let Some(pgid) = record.pgid {
            signal_group(pgid, signal);
        }
        Ok(())
    }

    /// What process `id`'s log holds now.
    pub fn log_window(&self, id: u64) -> Result<LogWindow, ErrorReply> {
        let table = self.table();
        let record = table.record(id)?;
        match &record.log {
            Log::Kept { from, end, .. } => Ok(LogWindow {
                from: *from,
                end: *end,
                running: !matches!(record.status, Status::Finished(_)),
            }),
            Log::Evicted => Err(evicted(id)),
        }
    }

    /// Read process `id`'s log from `pos` into `buf`, waiting up to `wait` for
    /// output there if there is none yet.
    pub fn read_log(
        &self,
        id: u64,
        pos: u64,
        buf: &mut [u8],
        wait: Duration,
    ) -> Result<LogRead, ErrorReply> {
        let deadline = Instant::now() + wait;
        let mut table = self.table();
        loop {
            let record = table.record(id)?;
            let Log::Kept { file, from, end } = &record.log else {
                return Err(evicted(id));
            };
            if *from > pos {
                return Ok(LogRead::Dropped { next: *from });
            }
            if *end > pos {
                let len = buf.len().min((*end - pos) as usize);
                return file
                    .read_at(&mut buf[..len], pos)
                    .map(LogRead::Bytes)
                    .map_err(|e| internal("reading the log", e));
            }
            if matches!(record.status, Status::Finished(_)) {
                return Ok(LogRead::Finished);
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(LogRead::Quiet);
            }
            table = self.wait_changed(table, deadline - now);
        }
    }

    /// Copy the processes' output from their pipes to their logs, for as
    /// long as the guest runs.
    fn pump(&self, epoll: &Epoll) {
        let mut pipes: HashMap<u64, File> = HashMap::new();
        let mut buf = vec![0; READ_CHUNK];
        let mut events = [EpollEvent::empty(); 64];
        loop {
            let ready = match epoll.wait(&mut events, EpollTimeout::NONE) {
                Ok(ready) => ready,
                Err(nix::errno::Errno::EINTR) => continue,
                Err(e) => {
                    crate::log(format!("guest agent: epoll_wait: {e}"));
                    thread::sleep(Duration::from_millis(100));
                    continue;
                }
            };
            for event in &events[..ready] {
                let id = event.data();
                if id != WAKE {
                    self.copy(id, &mut pipes, epoll, &mut buf, Copy::Turn);
                    continue;
                }
                let _ = self.wake.read();
                // New pipes before exits: a process's pipe was queued before
                // its exit could be recorded.
                let (new_pipes, exiting) = {
                    let mut table = self.table();
                    let exiting: Vec<u64> = table
                        .records
                        .iter()
                        .filter(|(_, r)| matches!(r.status, Status::Exiting(_)))
                        .map(|(id, _)| *id)
                        .collect();
                    (std::mem::take(&mut table.new_pipes), exiting)
                };
                for (id, pipe) in new_pipes {
                    match epoll.add(&pipe, EpollEvent::new(EpollFlags::EPOLLIN, id)) {
                        Ok(()) => {
                            pipes.insert(id, pipe);
                        }
                        Err(e) => crate::log(format!("guest agent: watching a pipe: {e}")),
                    }
                }
                for id in exiting {
                    self.copy(id, &mut pipes, epoll, &mut buf, Copy::Exited);
                    let mut table = self.table();
                    if let Some(record) = table.records.get_mut(&id)
                        && let Status::Exiting(exit) = record.status
                    {
                        record.status = Status::Finished(exit);
                    }
                    self.changed.notify_all();
                }
            }
        }
    }

    /// Copy what process `id`'s pipe holds to its log, as `how` says.
    fn copy(
        &self,
        id: u64,
        pipes: &mut HashMap<u64, File>,
        epoll: &Epoll,
        buf: &mut [u8],
        how: Copy,
    ) {
        let Some(pipe) = pipes.get_mut(&id) else {
            return;
        };
        let mut left = match how {
            Copy::Turn => (CHUNKS_PER_TURN * buf.len()) as u64,
            // All the process wrote is in the pipe by now; children it left
            // may add more, but they can wait their turn.
            Copy::Exited => pending(pipe),
        };
        let closed = loop {
            if left == 0 {
                break false;
            }
            let want = buf.len().min(left as usize);
            match pipe.read(&mut buf[..want]) {
                Ok(0) => break true,
                Ok(n) => {
                    left -= n as u64;
                    self.append(id, &buf[..n]);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break false,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => {
                    crate::log(format!("guest agent: reading process {id}'s output: {e}"));
                    break true;
                }
            }
        };
        if closed && let Some(pipe) = pipes.remove(&id) {
            let _ = epoll.delete(&pipe);
        }
    }

    /// Append `data` to process `id`'s log, and make room as it takes.
    fn append(&self, id: u64, data: &[u8]) {
        let mut guard = self.table();
        let table = &mut *guard;
        let Some(Record {
            log: Log::Kept { file, from, end },
            ..
        }) = table.records.get_mut(&id)
        else {
            // Forgotten or evicted: what its children write goes nowhere.
            return;
        };
        let size = match file.write_all(data) {
            Ok(()) => *end + data.len() as u64,
            Err(e) => {
                crate::log(format!("guest agent: writing process {id}'s log: {e}"));
                // What it wrote before it failed is in the file all the same.
                file.metadata().map(|m| m.len()).unwrap_or(*end)
            }
        };
        table.used += size - *end;
        *end = size;
        // One log keeps at most a quarter of the space, so that one process
        // can't push the others' out.
        let most = self.budget / 4;
        if *end - *from > most {
            table.used -= drop_before(file, from, *end - most / 2);
        }
        if table.used > self.budget / 4 * 3 {
            self.make_room(table);
        }
        self.changed.notify_all();
    }

    /// Bring the logs down to half their space: delete the logs of finished
    /// processes, oldest first, then drop the oldest output of the largest
    /// others.
    fn make_room(&self, table: &mut Table) {
        let target = self.budget / 2;
        for (id, record) in table.records.iter_mut() {
            if table.used <= target {
                return;
            }
            if let (Status::Finished(_), Log::Kept { from, end, .. }) = (record.status, &record.log)
            {
                table.used -= end - from;
                record.log = Log::Evicted;
                let _ = fs::remove_dir_all(self.dir.join(id.to_string()));
            }
        }
        let mut largest: Vec<(u64, u64)> = table
            .records
            .iter()
            .filter_map(|(id, r)| match &r.log {
                Log::Kept { from, end, .. } => Some((end - from, *id)),
                Log::Evicted => None,
            })
            .collect();
        largest.sort_unstable_by(|a, b| b.cmp(a));
        let keep = self.budget / 16;
        for (_, id) in largest {
            if table.used <= target {
                return;
            }
            if let Some(Record {
                log: Log::Kept { file, from, end },
                ..
            }) = table.records.get_mut(&id)
            {
                table.used -= drop_before(file, from, end.saturating_sub(keep));
            }
        }
    }

    /// Send timed-out processes their signals, for as long as the guest
    /// runs.
    fn run_timers(&self) {
        let mut table = self.table();
        loop {
            let now = Instant::now();
            let (due, later): (Vec<_>, Vec<_>) =
                table.deadlines.drain(..).partition(|d| d.at <= now);
            table.deadlines = later;
            for deadline in due {
                fire(&mut table, deadline);
            }
            table = match table.deadlines.iter().map(|d| d.at).min() {
                Some(at) => {
                    self.timers
                        .wait_timeout(table, at.saturating_duration_since(Instant::now()))
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
                None => self
                    .timers
                    .wait(table)
                    .unwrap_or_else(PoisonError::into_inner),
            };
        }
    }
}

#[derive(Clone, Copy)]
enum Copy {
    /// A turn: a bounded amount, so that no pipe starves the others.
    Turn,
    /// What the pipe holds when its process has exited.
    Exited,
}

fn fire(table: &mut Table, deadline: Deadline) {
    let Some(record) = table.records.get_mut(&deadline.id) else {
        return;
    };
    let Some(pgid) = record.pgid else {
        return;
    };
    match deadline.signal {
        // A process that exited in time leaves what it started in the
        // background alone.
        Signal::SIGTERM if matches!(record.status, Status::Running) => {
            record.timed_out = true;
            signal_group(pgid, Signal::SIGTERM);
            table.deadlines.push(Deadline {
                at: Instant::now() + TERM_GRACE,
                id: deadline.id,
                signal: Signal::SIGKILL,
            });
        }
        Signal::SIGKILL => signal_group(pgid, Signal::SIGKILL),
        _ => {}
    }
}

impl Record {
    fn describe(&self, id: u64) -> proto::Process {
        let (state, ended) = match self.status {
            Status::Running => (proto::State::Running, Instant::now()),
            Status::Exiting(exit) | Status::Finished(exit) => (
                proto::State::Exited {
                    exit_code: exit.code,
                    signal: exit.signal,
                    timed_out: self.timed_out,
                },
                exit.at,
            ),
        };
        proto::Process {
            id,
            argv: self.argv.clone(),
            cwd: self.cwd.clone(),
            state,
            started_at_ms: self
                .started_at
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            duration_ms: ended.duration_since(self.started).as_millis() as u64,
            output: None,
        }
    }
}

/// The exit code of an exited process, as a shell reports it, and the
/// signal that ended it, if one did.
pub fn exit_status(status: WaitStatus) -> Option<(i32, Option<i32>)> {
    match status {
        WaitStatus::Exited(_, code) => Some((code, None)),
        WaitStatus::Signaled(_, signal, _) => Some((128 + signal as i32, Some(signal as i32))),
        _ => None,
    }
}

fn not_found(id: u64) -> ErrorReply {
    err(Kind::NotFound, format!("no process {id}"))
}

fn evicted(id: u64) -> ErrorReply {
    err(
        Kind::Evicted,
        format!("process {id}'s output was deleted to make room for newer output"),
    )
}

/// Signal every process in group `pgid`. The group's number can't be reused
/// while any member lives; once none does, a new process could take the
/// number only after the kernel has handed out every other free one, and
/// qarax-init raises pid_max so that that takes millions of processes.
fn signal_group(pgid: Pid, signal: Signal) {
    let _ = kill(Pid::from_raw(-pgid.as_raw()), signal);
}

fn set_nonblocking(file: &File) -> io::Result<()> {
    // SAFETY: fcntl on an open descriptor.
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    if flags < 0
        || unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// How many bytes `pipe` holds.
fn pending(pipe: &File) -> u64 {
    let mut bytes: libc::c_int = 0;
    // SAFETY: FIONREAD writes an int.
    if unsafe { libc::ioctl(pipe.as_raw_fd(), libc::FIONREAD, &mut bytes) } < 0 {
        return 0;
    }
    bytes as u64
}

/// Free a log's output before `before`, down to a page, and move its
/// start, `from`, there. Offsets stay as they were. Returns how many bytes
/// it dropped.
fn drop_before(file: &File, from: &mut u64, before: u64) -> u64 {
    let to = before / PAGE * PAGE;
    if to <= *from {
        return 0;
    }
    // SAFETY: fallocate on an open descriptor.
    let punched = unsafe {
        libc::fallocate(
            file.as_raw_fd(),
            libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE,
            *from as libc::off_t,
            (to - *from) as libc::off_t,
        )
    };
    if punched < 0 {
        crate::log(format!(
            "guest agent: dropping old output: {}",
            io::Error::last_os_error()
        ));
        return 0;
    }
    let dropped = to - *from;
    *from = to;
    dropped
}

/// What a reply quotes of a log, `file`, which holds the output from `from`
/// to `end`, from `since` on: all of it when it fits in `max` bytes, its start
/// and end otherwise.
fn excerpt(
    file: &File,
    from: u64,
    end: u64,
    since: u64,
    max: u32,
    path: &Path,
) -> io::Result<proto::Output> {
    let mut start = since.clamp(from, end);
    if start > since {
        // The bytes asked for are gone: start at the next whole line.
        let probe = read_range(file, start, (end - start).min(4096))?;
        if let Some(newline) = probe.iter().position(|&b| b == b'\n') {
            start += newline as u64 + 1;
        }
    }
    let len = end - start;
    let max = u64::from(max);
    let log_path = path.to_string_lossy().into_owned();
    let (text, omitted_bytes) = if len <= max {
        (
            String::from_utf8_lossy(&read_range(file, start, len)?).into_owned(),
            0,
        )
    } else {
        let head = read_range(file, start, max / 4)?;
        let tail_len = max - max / 4;
        let tail = read_range(file, end - tail_len, tail_len)?;
        proto::excerpt(&head, &tail, len, &log_path)
    };
    Ok(proto::Output {
        text,
        from: start,
        next_offset: end,
        omitted_bytes,
        log_path: Some(log_path),
    })
}

fn read_range(file: &File, offset: u64, len: u64) -> io::Result<Vec<u8>> {
    let mut buf = vec![0; len as usize];
    let mut filled = 0;
    while filled < buf.len() {
        match file.read_at(&mut buf[filled..], offset + filled as u64)? {
            0 => break,
            n => filled += n,
        }
    }
    buf.truncate(filled);
    Ok(buf)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Mutex, Once};

    use guest_protocol::{Command, Exec, State};
    use nix::sys::resource::{Resource, setrlimit};
    use nix::sys::wait::{Id, waitid};

    use super::*;

    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    static CURRENT: Mutex<Option<Arc<Processes>>> = Mutex::new(None);
    static REAPER: Once = Once::new();

    /// Processes in a fresh directory, reaped as the main loop reaps them.
    /// Tests that start processes run one at a time: a reaper reaps every
    /// child of the test binary.
    pub(crate) fn processes(
        budget: u64,
    ) -> (MutexGuard<'static, ()>, Arc<Processes>, tempdir::Dir) {
        let guard = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
        let dir = tempdir::Dir::new();
        fs::create_dir(dir.path().join("processes")).unwrap();
        let processes = Processes::start(
            dir.path().join("processes"),
            budget,
            PathBuf::from("/"),
            own_user(),
        )
        .unwrap();
        *CURRENT.lock().unwrap() = Some(Arc::clone(&processes));
        REAPER.call_once(|| {
            std::thread::spawn(|| {
                loop {
                    let Ok(status) = waitid(Id::All, WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT)
                    else {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    };
                    let Some(pid) = status.pid() else { continue };
                    let current = CURRENT.lock().unwrap().clone();
                    match current {
                        Some(processes) => {
                            processes.reap(pid);
                        }
                        None => {
                            let _ = waitpid(pid, None);
                        }
                    }
                }
            });
        });
        (guard, processes, dir)
    }

    /// Who the tests run as: only root can run a process as another user.
    pub(crate) fn own_user() -> String {
        format!("{}:{}", nix::unistd::geteuid(), nix::unistd::getegid())
    }

    /// A temporary directory, removed when dropped.
    pub(crate) mod tempdir {
        use std::path::{Path, PathBuf};
        use std::sync::atomic::{AtomicU64, Ordering};

        pub struct Dir(PathBuf);
        static NEXT: AtomicU64 = AtomicU64::new(0);

        impl Dir {
            pub fn new() -> Self {
                let path = std::env::temp_dir().join(format!(
                    "qarax-init-test-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                std::fs::create_dir_all(&path).unwrap();
                Dir(path)
            }
            pub fn path(&self) -> &Path {
                &self.0
            }
        }

        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }

    pub(crate) fn shell(script: &str, wait_secs: u32) -> Exec {
        Exec {
            command: Command::Shell(script.into()),
            cwd: None,
            user: None,
            env: BTreeMap::new(),
            stdin: None,
            wait_secs,
            kill_after_secs: None,
            max_output_bytes: proto::DEFAULT_OUTPUT_BYTES,
        }
    }

    fn run(processes: &Processes, exec: &Exec) -> proto::Process {
        let id = processes.spawn(exec).unwrap();
        processes
            .wait(id, Duration::from_secs(exec.wait_secs.into()))
            .unwrap();
        processes
            .describe(id, 0, Some(exec.max_output_bytes))
            .unwrap()
    }

    fn exit_code(process: &proto::Process) -> i32 {
        match process.state {
            State::Exited { exit_code, .. } => exit_code,
            State::Running => panic!("process {} still runs", process.id),
        }
    }

    fn text(process: &proto::Process) -> &str {
        &process.output.as_ref().unwrap().text
    }

    #[test]
    fn stdout_and_stderr_are_one_log_in_the_order_written() {
        let (_guard, processes, _dir) = processes(64 << 20);
        let process = run(
            &processes,
            &shell("echo out; echo err >&2; echo out again; exit 3", 10),
        );
        assert_eq!(exit_code(&process), 3);
        assert_eq!(text(&process), "out\nerr\nout again\n");
    }

    #[test]
    fn a_user_the_guest_lacks_is_refused() {
        let (_guard, processes, _dir) = processes(64 << 20);
        let mut exec = shell("true", 10);
        exec.user = Some("no-such-user".into());
        let refused = processes.spawn(&exec).unwrap_err();
        assert_eq!(refused.kind, Kind::Invalid);
        assert!(refused.message.contains("no-such-user"), "{refused:?}");
    }

    #[test]
    fn a_background_child_does_not_hold_up_its_command() {
        let (_guard, processes, _dir) = processes(64 << 20);
        let started = Instant::now();
        let process = run(&processes, &shell("sleep 30 & echo started", 20));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(exit_code(&process), 0);
        assert_eq!(text(&process), "started\n");
        // The sleep still runs, in the command's group.
        let id = process.id;
        processes.signal(id, proto::Signal::Sigkill).unwrap();
    }

    #[test]
    fn a_timed_out_command_and_its_children_are_killed() {
        let (_guard, processes, _dir) = processes(64 << 20);
        let mut exec = shell("sleep 60 & echo $! > child; sleep 60", 20);
        let dir = tempdir::Dir::new();
        exec.cwd = Some(dir.path().to_string_lossy().into_owned());
        exec.kill_after_secs = Some(1);
        let started = Instant::now();
        let process = run(&processes, &exec);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        let State::Exited {
            signal, timed_out, ..
        } = process.state
        else {
            panic!("still running");
        };
        assert!(timed_out);
        assert_eq!(signal, Some(15));
        let child: i32 = fs::read_to_string(dir.path().join("child"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // The background sleep got SIGTERM with its group.
        let deadline = Instant::now() + Duration::from_secs(5);
        while kill(Pid::from_raw(child), None).is_ok() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            kill(Pid::from_raw(child), None).is_err(),
            "child {child} survived"
        );
    }

    #[test]
    fn a_wait_that_runs_out_leaves_the_process_running_and_a_later_get_quotes_only_new_output() {
        let (_guard, processes, _dir) = processes(64 << 20);
        let process = run(&processes, &shell("echo first; sleep 2; echo second", 1));
        assert_eq!(process.state, State::Running);
        assert_eq!(text(&process), "first\n");
        let since = process.output.unwrap().next_offset;
        processes.wait(process.id, Duration::from_secs(10)).unwrap();
        let later = processes.describe(process.id, since, Some(4096)).unwrap();
        assert_eq!(exit_code(&later), 0);
        assert_eq!(text(&later), "second\n");
    }

    #[test]
    fn stdin_cwd_and_env_reach_the_command() {
        let (_guard, processes, _dir) = processes(64 << 20);
        let mut exec = shell("cat; pwd; echo \"$GREETING\"", 10);
        exec.stdin = Some("from stdin\n".into());
        exec.cwd = Some("/tmp".into());
        exec.env.insert("GREETING".into(), "hello".into());
        assert_eq!(text(&run(&processes, &exec)), "from stdin\n/tmp\nhello\n");
        // Without stdin a command reads nothing rather than hanging.
        assert_eq!(
            text(&run(&processes, &shell("cat; echo done", 10))),
            "done\n"
        );
    }

    #[test]
    fn a_command_that_cannot_start_exits_127_and_says_why() {
        let (_guard, processes, _dir) = processes(64 << 20);
        let mut exec = shell("", 10);
        exec.command = Command::Argv(vec!["/no/such/program".into()]);
        let process = run(&processes, &exec);
        assert_eq!(exit_code(&process), 127);
        assert!(
            text(&process).contains("/no/such/program"),
            "{}",
            text(&process)
        );
    }

    #[test]
    fn long_output_is_quoted_by_its_start_and_end() {
        let (_guard, processes, _dir) = processes(64 << 20);
        let mut exec = shell("seq 1 100000", 10);
        exec.max_output_bytes = 4096;
        let process = run(&processes, &exec);
        let output = process.output.unwrap();
        assert!(output.text.starts_with("1\n2\n"));
        assert!(output.text.ends_with("99999\n100000\n"));
        assert!(
            output
                .text
                .contains(&format!("{} bytes left out", output.omitted_bytes))
        );
        assert!(output.text.len() < 4096 + 200);
        assert_eq!(
            fs::read(output.log_path.unwrap()).unwrap().len() as u64,
            output.next_offset
        );
    }

    #[test]
    fn finished_logs_make_room_for_new_ones_oldest_first() {
        let (_guard, processes, _dir) = processes(4 << 20);
        let ids: Vec<u64> = (0..6)
            .map(|_| run(&processes, &shell("head -c 900000 /dev/zero", 10)).id)
            .collect();
        let oldest = processes.describe(ids[0], 0, Some(4096)).unwrap();
        assert_eq!(oldest.output.unwrap().log_path, None);
        let newest = processes.describe(ids[5], 0, Some(4096)).unwrap();
        assert!(newest.output.unwrap().log_path.is_some());
        assert_eq!(
            processes.log_window(ids[0]).err().unwrap().kind,
            Kind::Evicted
        );
    }

    /// With the limits on open files that the kernel starts a guest's PID 1
    /// with, and a log open for each process remembered.
    #[test]
    fn commands_still_run_once_the_most_processes_are_remembered() {
        setrlimit(Resource::RLIMIT_NOFILE, 1024, 4096).unwrap();
        crate::raise_open_files_limit().unwrap();
        let (_guard, processes, _dir) = processes(64 << 20);
        let exec = Exec {
            command: Command::Argv(vec!["true".into()]),
            ..shell("", 10)
        };
        for _ in 0..=MAX_RECORDS {
            let process = run(&processes, &exec);
            assert_eq!(exit_code(&process), 0, "{}", text(&process));
        }
    }

    #[test]
    fn a_running_log_over_budget_keeps_its_newest_output() {
        let (_guard, processes, _dir) = processes(4 << 20);
        let exec = shell(
            "i=0; while [ $i -lt 6 ]; do seq 1 200000; i=$((i+1)); sleep 0.3; done; sleep 2",
            0,
        );
        let id = processes.spawn(&exec).unwrap();
        processes.wait(id, Duration::from_secs(20)).unwrap();
        let output = processes
            .describe(id, 0, Some(4096))
            .unwrap()
            .output
            .unwrap();
        assert!(output.from > 0, "nothing was dropped: {output:?}");
        // It starts at a whole line.
        assert!(
            output
                .text
                .split('\n')
                .next()
                .unwrap()
                .parse::<u64>()
                .is_ok(),
            "{}",
            &output.text[..40]
        );
    }

    #[test]
    fn a_flood_of_output_neither_fails_its_writer_nor_outgrows_the_space() {
        let (_guard, processes, dir) = processes(4 << 20);
        let mut exec = shell("yes 0123456789 | head -c 50000000; echo END", 60);
        exec.max_output_bytes = 4096;
        let process = run(&processes, &exec);
        assert_eq!(exit_code(&process), 0, "{}", text(&process));
        let output = process.output.unwrap();
        // 50,000,000 bytes of 11-byte lines end in part of one.
        assert!(output.text.ends_with("\n012345END\n"), "{}", output.text);
        assert!(output.from > 0);
        assert_eq!(output.next_offset, 50_000_004);
        let on_disk = std::process::Command::new("du")
            .args(["-sk", dir.path().to_str().unwrap()])
            .output()
            .unwrap();
        let kib: u64 = String::from_utf8_lossy(&on_disk.stdout)
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert!(kib <= 4096, "the logs take {kib} KiB");
    }

    #[test]
    fn output_is_whole_once_finished_though_a_background_child_holds_the_pipe() {
        let (_guard, processes, _dir) = processes(64 << 20);
        let started = Instant::now();
        let process = run(&processes, &shell("sleep 5 & seq 1 100000", 10));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        let output = process.output.unwrap();
        assert_eq!(output.next_offset, 588_895);
        processes
            .signal(process.id, proto::Signal::Sigkill)
            .unwrap();
    }

    #[test]
    fn signals_reach_a_running_process() {
        let (_guard, processes, _dir) = processes(64 << 20);
        let id = processes.spawn(&shell("sleep 60", 0)).unwrap();
        processes.signal(id, proto::Signal::Sigint).unwrap();
        processes.wait(id, Duration::from_secs(5)).unwrap();
        let process = processes.describe(id, 0, None).unwrap();
        assert_eq!(
            process.state,
            State::Exited {
                exit_code: 130,
                signal: Some(2),
                timed_out: false
            }
        );
    }

    #[test]
    fn processes_are_listed_newest_first() {
        let (_guard, processes, _dir) = processes(64 << 20);
        let done = run(&processes, &shell("true", 5)).id;
        let running = processes.spawn(&shell("sleep 60", 0)).unwrap();
        let all = processes.list(&proto::List {
            running_only: false,
            before: None,
            limit: 10,
        });
        assert_eq!(
            all.iter().map(|p| p.id).collect::<Vec<_>>(),
            vec![running, done]
        );
        let only_running = processes.list(&proto::List {
            running_only: true,
            before: None,
            limit: 10,
        });
        assert_eq!(
            only_running.iter().map(|p| p.id).collect::<Vec<_>>(),
            vec![running]
        );
        let page = processes.list(&proto::List {
            running_only: false,
            before: Some(running),
            limit: 10,
        });
        assert_eq!(page.iter().map(|p| p.id).collect::<Vec<_>>(), vec![done]);
        processes.signal(running, proto::Signal::Sigkill).unwrap();
    }
}
