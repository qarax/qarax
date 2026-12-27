//! The guest agent: what qarax and qarax-node ask of the guest, over vsock.
//!
//! A connection's first line is either one of qarax-node's control requests
//! ([`ControlRequest`]), answered with a line of JSON, or a call of
//! [`guest_protocol`].

use std::io::{BufRead, BufReader, Read, Write};
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use guest_protocol::{self as proto, ErrorKind as Kind, ErrorReply, Op};
use nix::sys::socket::{
    AddressFamily, Backlog, SockFlag, SockType, VsockAddr, accept4, bind, listen, socket,
};
use serde::{Deserialize, Serialize};

use crate::files;
use crate::fork_point::ForkPoint;
use crate::forward;
use crate::identity::{self, ForkIdentity};
use crate::processes::{LogRead, LogWindow, Processes};
use crate::{Ending, log, readdress, resume_as_fork, shut_down};

/// The most calls served at once, not counting connections to the guest's
/// servers, which have a limit of their own: a busy server doesn't keep qarax
/// from running commands. Control requests don't count: a shutdown is never
/// turned away.
const MAX_CALLS: usize = 64;
const MAX_CONNECTIONS: usize = 256;
/// How long a client has to send its request line.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a followed log or a connection may go quiet before an empty frame
/// tells the node the call is alive.
pub(crate) const KEEPALIVE: Duration = Duration::from_secs(10);

/// One of qarax-node's own requests: `{"shutdown": {"reboot": false}}`.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ControlRequest {
    /// Stop every process, then power off or reboot, as the power button
    /// does. qarax-node sends it to Firecracker guests, which have no power
    /// button.
    Shutdown {
        #[serde(default)]
        reboot: bool,
    },
    /// This guest is a fork: it resumed from another VM's snapshot, with
    /// that VM's random generator state and clock. Mix in `entropy` (hex,
    /// fresh from the node), reseed the kernel's generator, and set the clock
    /// to `unix_time_ns`.
    Forked { entropy: String, unix_time_ns: u64 },
    /// qarax-node asks whether the agent is up before it reports a VM ready.
    Ping {},
    /// This guest is a fork with NICs of its own, which still have their
    /// source's addresses: give each the fork's.
    Readdress(Vec<NicAddress>),
    /// This guest is a fork, told it is one and given its addresses: take
    /// its identity ([`identity::take`]), then release the workload waiting
    /// at its fork point, if one is ([`crate::fork_point`]).
    Identity(ForkIdentity),
}

/// A NIC of a fork's guest, found by its source's MAC (`from`), and the
/// fork's MAC and IPv4 address for it.
#[derive(Deserialize)]
pub(crate) struct NicAddress {
    pub(crate) from: String,
    pub(crate) mac: String,
    pub(crate) ip: Ipv4Addr,
    pub(crate) mask: Ipv4Addr,
}

/// The answer to a control request.
#[derive(Serialize)]
struct ControlAnswer {
    /// Why it wasn't done; null when it was.
    error: Option<String>,
    /// Whether the workload waits at its fork point, in the answer to a ping.
    #[serde(skip_serializing_if = "Option::is_none")]
    fork_point: Option<bool>,
}

impl ControlAnswer {
    fn of(result: Result<(), String>) -> Self {
        ControlAnswer {
            error: result.err(),
            fork_point: None,
        }
    }
}

pub(crate) fn spawn_server(processes: Arc<Processes>, fork_point: Arc<ForkPoint>) {
    thread::spawn(move || {
        // CLOEXEC, or every process started would hold the listening socket.
        let listener = match socket(
            AddressFamily::Vsock,
            SockType::Stream,
            SockFlag::SOCK_CLOEXEC,
            None,
        ) {
            Ok(fd) => fd,
            Err(e) => {
                log(format!("guest agent: vsock socket failed: {e}"));
                return;
            }
        };
        let addr = VsockAddr::new(libc::VMADDR_CID_ANY, proto::PORT);
        if let Err(e) = bind(listener.as_raw_fd(), &addr) {
            log(format!("guest agent: vsock bind failed: {e}"));
            return;
        }
        if let Err(e) = listen(&listener, Backlog::new(64).unwrap()) {
            log(format!("guest agent: vsock listen failed: {e}"));
            return;
        }
        log(format!(
            "guest agent listening on vsock port {}",
            proto::PORT
        ));

        let calls = Arc::new(Calls::default());
        loop {
            match accept4(&listener, SockFlag::SOCK_CLOEXEC) {
                Ok(fd) => {
                    let processes = Arc::clone(&processes);
                    let fork_point = Arc::clone(&fork_point);
                    let calls = Arc::clone(&calls);
                    thread::spawn(move || serve(fd, &processes, &fork_point, &calls));
                }
                Err(e) => log(format!("guest agent: accept failed: {e}")),
            }
        }
    });
}

fn serve(fd: OwnedFd, processes: &Processes, fork_point: &ForkPoint, calls: &Calls) {
    let stream = UnixStream::from(fd);
    let _ = stream.set_read_timeout(Some(REQUEST_TIMEOUT));
    // For the whole call: reading the request line may read on into the
    // bytes of a file that follow it.
    let mut input = BufReader::new(&stream);
    let mut out = &stream;
    let mut line = String::new();
    let read = (&mut input)
        .take(proto::MAX_REQUEST_BYTES as u64 + 1)
        .read_line(&mut line);
    match read {
        Ok(0) => return,
        Ok(_) if !line.ends_with('\n') => {
            let _ = proto::write_error(
                &mut out,
                Kind::Invalid,
                &format!(
                    "the request is over {} bytes or has no newline",
                    proto::MAX_REQUEST_BYTES
                ),
            );
            return;
        }
        Ok(_) => {}
        Err(e) => {
            log(format!("guest agent: reading a request failed: {e}"));
            return;
        }
    }
    let _ = stream.set_read_timeout(None);

    let request: serde_json::Value = match serde_json::from_str(&line) {
        Ok(request) => request,
        Err(e) => {
            let _ = proto::write_error(&mut out, Kind::Invalid, &format!("{e}"));
            return;
        }
    };
    if request.get("op").is_none() {
        control(&stream, request, processes, fork_point);
        return;
    }

    let result = serde_json::from_value(request)
        .map_err(|e| invalid(e.to_string()))
        .and_then(|op| {
            let _call = calls.start(&op)?;
            call(&mut out, &mut input, processes, op)
        });
    if let Err(e) = result {
        let _ = proto::write_error(&mut out, e.kind, &e.message);
    }
}

/// How many calls are in progress.
#[derive(Default)]
struct Calls {
    connections: AtomicUsize,
    others: AtomicUsize,
}

impl Calls {
    fn start(&self, op: &Op) -> Result<Call<'_>, ErrorReply> {
        let (count, max, what) = match op {
            Op::Connect(_) => (&self.connections, MAX_CONNECTIONS, "connections"),
            _ => (&self.others, MAX_CALLS, "calls"),
        };
        // Counts it down again if it is turned away.
        let call = Call(count);
        if count.fetch_add(1, Ordering::SeqCst) >= max {
            return Err(ErrorReply {
                kind: Kind::Busy,
                message: format!("{max} {what} are in progress already"),
            });
        }
        Ok(call)
    }
}

/// A call in progress, counted until dropped.
struct Call<'a>(&'a AtomicUsize);

impl Drop for Call<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn invalid(message: impl Into<String>) -> ErrorReply {
    ErrorReply {
        kind: Kind::Invalid,
        message: message.into(),
    }
}

fn call(
    stream: &mut impl Write,
    input: &mut (impl Read + Send),
    processes: &Processes,
    op: Op,
) -> Result<(), ErrorReply> {
    let wrote = |result: std::io::Result<()>| {
        // The caller went away: nothing to tell it.
        let _ = result;
        Ok(())
    };
    match op {
        Op::Exec(exec) => {
            exec.check().map_err(invalid)?;
            let id = processes.spawn(&exec)?;
            processes.wait(id, Duration::from_secs(exec.wait_secs.into()))?;
            let process = processes.describe(id, 0, Some(exec.max_output_bytes))?;
            wrote(proto::write_reply(stream, &process))
        }
        Op::Get(get) => {
            proto::check_wait(get.wait_secs).map_err(invalid)?;
            proto::check_output_bytes(get.max_output_bytes).map_err(invalid)?;
            processes.wait(get.id, Duration::from_secs(get.wait_secs.into()))?;
            let process = processes.describe(get.id, get.since, Some(get.max_output_bytes))?;
            wrote(proto::write_reply(stream, &process))
        }
        Op::List(list) => {
            // One more than a page holds, which tells the caller whether
            // another page follows.
            let list = proto::List {
                limit: list.limit.clamp(1, proto::MAX_LIST + 1),
                ..list
            };
            let processes = processes.list(&list);
            wrote(proto::write_reply(
                stream,
                &proto::ProcessList { processes },
            ))
        }
        Op::Signal(signal) => {
            processes.signal(signal.id, signal.signal)?;
            let process = processes.describe(signal.id, 0, None)?;
            wrote(proto::write_reply(stream, &process))
        }
        Op::Output(read) => {
            let start = processes.log_window(read.id)?;
            stream_output(stream, processes, &read, start)
        }
        Op::Stat(file) => wrote(proto::write_reply(stream, &files::stat(&file.path)?)),
        Op::ReadFile(file) => files::read(&file.path, stream),
        Op::WriteFile(write) => {
            files::write(&write, processes.default_user(), input, stream);
            Ok(())
        }
        Op::Connect(connect) => forward::connect(connect.port, input, stream),
    }
}

/// Send process `read.id`'s output as `read` asks, from what its log holds at
/// `start`.
fn stream_output(
    stream: &mut impl Write,
    processes: &Processes,
    read: &proto::ReadOutput,
    start: LogWindow,
) -> Result<(), ErrorReply> {
    let mut pos = if read.offset < 0 {
        start.end.saturating_sub(read.offset.unsigned_abs())
    } else {
        (read.offset as u64).min(start.end)
    }
    .max(start.from);
    let reply = proto::OutputStart {
        from: pos,
        size: start.end,
        running: start.running,
    };
    // Once the reply is out, the caller gets the output or the stream ends
    // early: an error frame would come too late to read as one.
    if proto::write_reply(stream, &reply).is_err() {
        return Ok(());
    }
    let end = read.limit.map(|limit| pos.saturating_add(limit));
    let wait = if read.follow {
        KEEPALIVE
    } else {
        Duration::ZERO
    };
    let mut buf = vec![0; proto::MAX_DATA_FRAME];
    loop {
        let want = match end {
            Some(end) if pos >= end => break,
            Some(end) => ((end - pos) as usize).min(buf.len()),
            None => buf.len(),
        };
        let wrote = match processes.read_log(read.id, pos, &mut buf[..want], wait) {
            Ok(LogRead::Bytes(len)) => {
                pos += len as u64;
                proto::write_data(stream, &buf[..len])
            }
            Ok(LogRead::Dropped { next }) => {
                let skipped = next - pos;
                pos = next;
                proto::write_data(
                    stream,
                    format!("\n[... {skipped} bytes dropped to make room for newer output ...]\n")
                        .as_bytes(),
                )
            }
            Ok(LogRead::Quiet) if read.follow => proto::write_keepalive(stream),
            Ok(LogRead::Quiet | LogRead::Finished) => break,
            // Deleted or forgotten mid-read: the stream ends where it got to.
            Err(_) => break,
        };
        if wrote.is_err() {
            return Ok(());
        }
    }
    let _ = stream.write_all(&proto::encode_frame(proto::FrameKind::End, b""));
    Ok(())
}

fn control(
    mut stream: &UnixStream,
    request: serde_json::Value,
    processes: &Processes,
    fork_point: &ForkPoint,
) {
    let request = match serde_json::from_value::<ControlRequest>(request) {
        Ok(request) => request,
        Err(e) => {
            let answer = ControlAnswer::of(Err(format!("invalid request: {e}")));
            let _ = stream.write_all(&serde_json::to_vec(&answer).unwrap_or_default());
            return;
        }
    };
    let answer = match request {
        ControlRequest::Shutdown { reboot } => {
            let _ = stream
                .write_all(&serde_json::to_vec(&ControlAnswer::of(Ok(()))).unwrap_or_default());
            // The node reads the answer to its end before the guest goes.
            let _ = stream.shutdown(std::net::Shutdown::Both);
            let ending = if reboot {
                Ending::Reboot
            } else {
                Ending::PowerOff
            };
            shut_down("qarax-node asked to shut down", ending);
            return;
        }
        ControlRequest::Ping {} => ControlAnswer {
            fork_point: Some(fork_point.reached()),
            ..ControlAnswer::of(Ok(()))
        },
        ControlRequest::Readdress(nics) => {
            let result = readdress(&nics);
            match &result {
                Ok(()) => log("forked: took the fork's network addresses"),
                Err(e) => log(format!("taking the fork's network addresses failed: {e}")),
            }
            ControlAnswer::of(result)
        }
        ControlRequest::Forked {
            entropy,
            unix_time_ns,
        } => {
            let result = resume_as_fork(&entropy, unix_time_ns);
            match &result {
                Ok(()) => log("forked: reseeded the random generator and set the clock"),
                Err(e) => log(format!("fork notice failed: {e}")),
            }
            ControlAnswer::of(result)
        }
        ControlRequest::Identity(fork) => {
            let result = identity::take(&fork, processes);
            match &result {
                Ok(()) => {
                    log(format!("forked: took the identity of VM {}", fork.vm_id));
                    fork_point.release(fork.env());
                }
                Err(e) => log(format!("taking the fork's identity failed: {e}")),
            }
            ControlAnswer::of(result)
        }
    };
    let _ = stream.write_all(&serde_json::to_vec(&answer).unwrap_or_default());
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::net::{TcpListener, TcpStream};

    use guest_protocol::{Command, Exec, FrameKind};

    use super::*;
    use crate::processes::tests::{processes, shell};

    #[test]
    fn a_fork_notice_is_a_control_request() {
        let line = r#"{"forked":{"entropy":"00ff10","unix_time_ns":1763568000000000000}}"#;
        let Ok(ControlRequest::Forked {
            entropy,
            unix_time_ns,
        }) = serde_json::from_str(line)
        else {
            panic!("not a fork notice");
        };
        assert_eq!(crate::decode_hex(&entropy), Some(vec![0x00, 0xff, 0x10]));
        assert_eq!(unix_time_ns, 1_763_568_000_000_000_000);
    }

    #[test]
    fn a_forks_identity_is_a_control_request() {
        let line =
            r#"{"identity":{"vm_id":"5f0c","hostname":"worker-1","fork_index":1,"fork_count":2}}"#;
        let Ok(ControlRequest::Identity(fork)) = serde_json::from_str(line) else {
            panic!("not a fork's identity");
        };
        assert_eq!(
            fork.env().into_iter().collect::<Vec<_>>(),
            [
                ("QARAX_FORK_COUNT".to_string(), "2".to_string()),
                ("QARAX_FORK_INDEX".to_string(), "1".to_string()),
                ("QARAX_VM_ID".to_string(), "5f0c".to_string()),
            ]
        );
        assert_eq!(fork.hostname, "worker-1");
    }

    #[test]
    fn a_forks_addresses_are_a_control_request() {
        let line = r#"{"readdress":[{"from":"02:00:00:00:00:01","mac":"02:00:00:00:00:02","ip":"10.97.0.3","mask":"255.255.255.0"}]}"#;
        let Ok(ControlRequest::Readdress(nics)) = serde_json::from_str(line) else {
            panic!("not a fork's addresses");
        };
        let [nic] = nics.as_slice() else {
            panic!("{} NICs", nics.len());
        };
        assert_eq!(nic.from, "02:00:00:00:00:01");
        assert_eq!(crate::parse_mac(&nic.mac), Some([2, 0, 0, 0, 0, 2]));
        assert_eq!(
            (nic.ip, nic.mask),
            (Ipv4Addr::new(10, 97, 0, 3), Ipv4Addr::new(255, 255, 255, 0))
        );
    }

    /// Serve one connection whose first line is `line`, and return the bytes
    /// the agent wrote back.
    fn exchange(processes: &Processes, line: &[u8]) -> Vec<u8> {
        let (client, agent) = UnixStream::pair().unwrap();
        let calls = Calls::default();
        let mut client = client;
        client.write_all(line).unwrap();
        serve(
            OwnedFd::from(agent),
            processes,
            &ForkPoint::default(),
            &calls,
        );
        let mut answer = Vec::new();
        client.read_to_end(&mut answer).unwrap();
        answer
    }

    fn frames(mut bytes: &[u8]) -> Vec<proto::Frame> {
        let mut frames = Vec::new();
        while let Some(frame) = proto::read_frame(&mut bytes).unwrap() {
            frames.push(frame);
        }
        frames
    }

    #[test]
    fn a_ping_is_answered_with_whether_the_workload_is_at_its_fork_point() {
        let (_guard, processes, _dir) = processes(64 << 20);
        let answer: serde_json::Value =
            serde_json::from_slice(&exchange(&processes, b"{\"ping\":{}}\n")).unwrap();
        assert_eq!(
            answer,
            serde_json::json!({ "error": null, "fork_point": false })
        );
    }

    #[test]
    fn an_exec_call_replies_with_the_process() {
        let (_guard, processes, _dir) = processes(64 << 20);
        let request = Op::Exec(shell("echo hi; exit 4", 10)).to_line();
        let frames = frames(&exchange(&processes, &request));
        let [reply] = frames.as_slice() else {
            panic!("{frames:?}");
        };
        assert_eq!(reply.kind, FrameKind::Reply);
        let process: proto::Process = serde_json::from_slice(&reply.payload).unwrap();
        assert_eq!(process.output.unwrap().text, "hi\n");
        assert!(matches!(
            process.state,
            proto::State::Exited { exit_code: 4, .. }
        ));
    }

    #[test]
    fn a_call_the_agent_cannot_serve_ends_with_why() {
        let (_guard, processes, _dir) = processes(64 << 20);
        let kind = |line: &[u8]| {
            let frames = frames(&exchange(&processes, line));
            assert_eq!(frames[0].kind, FrameKind::Error);
            serde_json::from_slice::<ErrorReply>(&frames[0].payload)
                .unwrap()
                .kind
        };
        assert_eq!(kind(b"{\"op\":\"upload\"}\n"), Kind::Invalid);
        assert_eq!(kind(b"{\"op\":\"exec\"}\n"), Kind::Invalid);
        assert_eq!(kind(b"{\"op\":\"get\",\"id\":99,\"wait_secs\":0,\"since\":0,\"max_output_bytes\":4096}\n"), Kind::NotFound);
        let mut empty = shell("", 1);
        empty.command = Command::Argv(vec![]);
        assert_eq!(kind(&Op::Exec(empty).to_line()), Kind::Invalid);
    }

    #[test]
    fn a_file_written_with_its_request_is_read_back_whole() {
        let (_guard, processes, _dir) = processes(64 << 20);
        let dir = crate::processes::tests::tempdir::Dir::new();
        let path = dir.path().join("new/dirs/data.bin").display().to_string();
        // Every byte value, over more than one frame.
        let bytes: Vec<u8> = (0..=255u8).cycle().take(150_000).collect();

        let mut request = Op::WriteFile(proto::WriteFile {
            path: path.clone(),
            mode: Some(0o755),
        })
        .to_line();
        proto::write_data(&mut request, &bytes).unwrap();
        request.extend(proto::encode_frame(FrameKind::End, b""));
        let written = frames(&exchange(&processes, &request));
        let [reply] = written.as_slice() else {
            panic!("{written:?}");
        };
        assert_eq!(reply.kind, FrameKind::Reply);
        let info: proto::FileInfo = serde_json::from_slice(&reply.payload).unwrap();
        assert_eq!((info.size, info.mode), (150_000, 0o755));

        let request = Op::ReadFile(proto::FilePath { path }).to_line();
        let frames = frames(&exchange(&processes, &request));
        assert_eq!(frames.first().unwrap().kind, FrameKind::Reply);
        assert_eq!(frames.last().unwrap().kind, FrameKind::End);
        let read: Vec<u8> = frames
            .iter()
            .filter(|f| f.kind == FrameKind::Data)
            .flat_map(|f| f.payload.clone())
            .collect();
        assert!(read == bytes, "the file read back differs");
    }

    /// A server on the guest's loopback that takes one connection, and its port.
    fn server<T: Send + 'static>(
        serve: impl FnOnce(TcpStream) -> T + Send + 'static,
    ) -> (u16, thread::JoinHandle<T>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        (
            port,
            thread::spawn(move || serve(listener.accept().unwrap().0)),
        )
    }

    #[test]
    fn a_connection_carries_bytes_both_ways_to_each_sides_end() {
        let (_guard, processes, _dir) = processes(64 << 20);
        let (port, served) = server(|mut stream| {
            // The answer waits for the end of what the caller sends.
            let mut sent = Vec::new();
            stream.read_to_end(&mut sent).unwrap();
            stream.write_all(&sent).unwrap();
        });
        let bytes: Vec<u8> = (0..=255u8).cycle().take(150_000).collect();

        let mut request = Op::Connect(proto::Connect { port }).to_line();
        proto::write_data(&mut request, &bytes).unwrap();
        request.extend(proto::encode_frame(FrameKind::End, b""));
        let (mut client, agent) = UnixStream::pair().unwrap();
        let agent = thread::spawn(move || {
            serve(
                OwnedFd::from(agent),
                &processes,
                &ForkPoint::default(),
                &Calls::default(),
            )
        });
        client.write_all(&request).unwrap();

        let mut frames = Vec::new();
        while frames
            .last()
            .is_none_or(|frame: &proto::Frame| frame.kind != FrameKind::End)
        {
            frames.push(proto::read_frame(&mut client).unwrap().unwrap());
        }
        assert_eq!(frames[0].kind, FrameKind::Reply);
        assert_eq!(frames[0].payload, b"null");
        let answered: Vec<u8> = frames[1..]
            .iter()
            .flat_map(|frame| frame.payload.clone())
            .collect();
        assert!(answered == bytes, "the server's answer differs");
        served.join().unwrap();
        // The call lasts until its caller hangs up.
        drop(client);
        agent.join().unwrap();
    }

    #[test]
    fn a_server_sees_its_caller_hang_up() {
        let (_guard, processes, _dir) = processes(64 << 20);
        let (port, served) = server(|mut stream| stream.read(&mut [0; 1]).unwrap());
        let (mut client, agent) = UnixStream::pair().unwrap();
        client
            .write_all(&Op::Connect(proto::Connect { port }).to_line())
            .unwrap();
        let agent = thread::spawn(move || {
            serve(
                OwnedFd::from(agent),
                &processes,
                &ForkPoint::default(),
                &Calls::default(),
            )
        });
        let reply = proto::read_frame(&mut client).unwrap().unwrap();
        assert_eq!(reply.kind, FrameKind::Reply);
        // With no end frame, as when its own caller goes away mid-request.
        drop(client);
        assert_eq!(served.join().unwrap(), 0);
        agent.join().unwrap();
    }

    #[test]
    fn a_port_nothing_listens_on_is_refused() {
        let (_guard, processes, _dir) = processes(64 << 20);
        let port = {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            listener.local_addr().unwrap().port()
        };
        let request = Op::Connect(proto::Connect { port }).to_line();
        let frames = frames(&exchange(&processes, &request));
        let [refusal] = frames.as_slice() else {
            panic!("{frames:?}");
        };
        let refusal: ErrorReply = serde_json::from_slice(&refusal.payload).unwrap();
        assert_eq!(refusal.kind, Kind::Refused);
    }

    #[test]
    fn a_busy_server_leaves_calls_room() {
        let calls = Calls::default();
        let connect = Op::Connect(proto::Connect { port: 80 });
        let mut connections: Vec<_> = (0..MAX_CONNECTIONS)
            .map(|_| calls.start(&connect).unwrap())
            .collect();
        assert_eq!(calls.start(&connect).err().unwrap().kind, Kind::Busy);
        assert!(calls.start(&Op::Exec(shell("true", 0))).is_ok());
        connections.pop();
        assert!(calls.start(&connect).is_ok());
    }

    #[test]
    fn followed_output_streams_until_the_process_exits() {
        let (_guard, processes, _dir) = processes(64 << 20);
        let exec: Exec = shell("for i in 1 2 3; do echo $i; sleep 0.2; done", 0);
        let id = processes.spawn(&exec).unwrap();
        let request = Op::Output(proto::ReadOutput {
            id,
            offset: 0,
            limit: None,
            follow: true,
        })
        .to_line();
        let frames = frames(&exchange(&processes, &request));
        assert_eq!(frames.first().unwrap().kind, FrameKind::Reply);
        assert_eq!(frames.last().unwrap().kind, FrameKind::End);
        let data: Vec<u8> = frames
            .iter()
            .filter(|f| f.kind == FrameKind::Data)
            .flat_map(|f| f.payload.clone())
            .collect();
        assert_eq!(data, b"1\n2\n3\n");
    }

    #[test]
    fn output_reads_from_the_end_with_a_negative_offset() {
        let (_guard, processes, _dir) = processes(64 << 20);
        let id = processes.spawn(&shell("printf 'abcdef'", 0)).unwrap();
        processes.wait(id, Duration::from_secs(5)).unwrap();
        let request = Op::Output(proto::ReadOutput {
            id,
            offset: -2,
            limit: None,
            follow: false,
        })
        .to_line();
        let frames = frames(&exchange(&processes, &request));
        let start: proto::OutputStart = serde_json::from_slice(&frames[0].payload).unwrap();
        assert_eq!((start.from, start.size, start.running), (4, 6, false));
        assert_eq!(frames[1].payload, b"ef");
        assert_eq!(frames[2].kind, FrameKind::End);
    }
}
