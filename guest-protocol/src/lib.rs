//! The protocol between qarax and its guest agent, qarax-init, which
//! listens on vsock port [`PORT`] in every VM it boots.
//!
//! A connection carries one call. The caller writes a [`Request`]: one line
//! of JSON. The agent answers with frames: a kind byte, the payload's length
//! as a big-endian u32, and the payload. A call ends with a
//! [`FrameKind::Reply`] or [`FrameKind::Error`] frame, whose payload is JSON,
//! except [`Op::Output`] and [`Op::ReadFile`]: their reply comes first, then
//! the bytes in [`FrameKind::Data`] frames, then [`FrameKind::End`]. The
//! caller of [`Op::WriteFile`] sends the file the same way after its request:
//! data frames, then an end frame.
//!
//! qarax-node's own requests to the agent (ping, shutdown, fork notices)
//! predate this protocol and keep their one-line JSON answers, so that VMs
//! still running an older agent can be stopped. An older agent answers a
//! request of this protocol with such a line, whose first byte, `{`, is no
//! frame kind: [`FrameDecoder`] reports it as [`DecodeError::OldAgent`].

use std::collections::BTreeMap;
use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};

pub mod user;

/// This protocol's version. The agent reports it in its answer to the
/// node's ping; agents before it answer without one.
pub const VERSION: u32 = 2;

/// The vsock port the agent listens on.
pub const PORT: u32 = 7000;

/// The longest request line the agent reads, with its newline.
pub const MAX_REQUEST_BYTES: usize = 8 * 1024 * 1024;

/// The most stdin a command can be given.
pub const MAX_STDIN_BYTES: usize = 1024 * 1024;

/// The most data one [`FrameKind::Data`] frame carries.
pub const MAX_DATA_FRAME: usize = 64 * 1024;

/// The longest JSON payload of a reply or error frame.
pub const MAX_JSON_FRAME: usize = 4 * 1024 * 1024;

/// The longest a call waits for a process to exit.
pub const MAX_WAIT_SECS: u32 = 300;

/// The most output a reply quotes, and how much it quotes unless asked.
pub const MAX_OUTPUT_BYTES: u32 = 1024 * 1024;
pub const DEFAULT_OUTPUT_BYTES: u32 = 16 * 1024;

/// The most processes a page of a list holds. A caller may ask for one
/// more, which tells it whether another page follows.
pub const MAX_LIST: u32 = 1000;

/// A call: one line of JSON, `{"v": 2, "op": "exec", ...}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub v: u32,
    #[serde(flatten)]
    pub op: Op,
}

impl Request {
    pub fn new(op: Op) -> Self {
        Request { v: VERSION, op }
    }

    /// The request as the line the agent reads.
    pub fn to_line(&self) -> Vec<u8> {
        let mut line = serde_json::to_vec(self).expect("a request serializes");
        line.push(b'\n');
        line
    }
}

/// The names of the ops, as requests carry them, so that the agent can tell
/// an op it doesn't know from a malformed one.
pub const OPS: [&str; 8] = [
    "exec",
    "get",
    "list",
    "signal",
    "output",
    "stat",
    "read_file",
    "write_file",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    /// Start a process and wait for it, up to `wait_secs`. Replies [`Process`]
    /// with its output so far.
    Exec(Exec),
    /// A process, after waiting up to `wait_secs` for it to exit. Replies
    /// [`Process`] with its output from `since`.
    Get(Get),
    /// Processes, newest first. Replies [`ProcessList`].
    List(List),
    /// Send a signal to a process's group. Replies [`Process`].
    Signal(SignalProcess),
    /// A process's raw output. Replies [`OutputStart`], then the bytes.
    Output(ReadOutput),
    /// What is at a path, following symlinks. Replies [`FileInfo`].
    Stat(FilePath),
    /// A regular file's bytes, to its end as it is read. Replies
    /// [`FileInfo`], then the bytes.
    ReadFile(FilePath),
    /// Replace a file, or create it and its parents, with the bytes the
    /// caller sends after the request. The file takes their place at once
    /// and only once the end frame arrives. Replies [`FileInfo`].
    WriteFile(WriteFile),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Exec {
    pub command: Command,
    /// The working directory; the image's when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Who to run it as, as [`user::User::resolve`] reads it; the image's
    /// user when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// Set on top of the image's environment.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// The process's stdin; /dev/null when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdin: Option<String>,
    pub wait_secs: u32,
    /// Send the process's group SIGTERM this long after it starts, and
    /// SIGKILL a few seconds later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kill_after_secs: Option<u32>,
    pub max_output_bytes: u32,
}

impl Exec {
    /// Why the agent would refuse this request, if it would.
    pub fn check(&self) -> Result<(), String> {
        match &self.command {
            Command::Shell(script) if script.trim().is_empty() => {
                return Err("the command is empty".into());
            }
            Command::Argv(argv) if argv.is_empty() || argv[0].is_empty() => {
                return Err("argv must name a program".into());
            }
            _ => {}
        }
        if let Some(cwd) = &self.cwd
            && !cwd.starts_with('/')
        {
            return Err(format!("cwd {cwd:?} is not an absolute path"));
        }
        if let Some(key) = self
            .env
            .keys()
            .find(|key| key.is_empty() || key.contains('=') || key.contains('\0'))
        {
            return Err(format!("{key:?} is not an environment variable name"));
        }
        if self
            .stdin
            .as_ref()
            .is_some_and(|s| s.len() > MAX_STDIN_BYTES)
        {
            return Err(format!("stdin is over {MAX_STDIN_BYTES} bytes"));
        }
        check_wait(self.wait_secs)?;
        check_output_bytes(self.max_output_bytes)?;
        if self.kill_after_secs == Some(0) {
            return Err("kill_after_secs must be at least 1".into());
        }
        Ok(())
    }
}

pub fn check_wait(wait_secs: u32) -> Result<(), String> {
    if wait_secs > MAX_WAIT_SECS {
        return Err(format!("wait_secs is over {MAX_WAIT_SECS}"));
    }
    Ok(())
}

pub fn check_output_bytes(max_output_bytes: u32) -> Result<(), String> {
    if !(1024..=MAX_OUTPUT_BYTES).contains(&max_output_bytes) {
        return Err(format!(
            "max_output_bytes must be between 1024 and {MAX_OUTPUT_BYTES}"
        ));
    }
    Ok(())
}

/// What to run: a shell command line, run by `/bin/sh -c`, or a program
/// and its arguments.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Command {
    Shell(String),
    Argv(Vec<String>),
}

impl Command {
    pub fn argv(&self) -> Vec<String> {
        match self {
            Command::Shell(script) => vec!["/bin/sh".into(), "-c".into(), script.clone()],
            Command::Argv(argv) => argv.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Get {
    pub id: u64,
    pub wait_secs: u32,
    /// Quote the output from this offset: the `next_offset` of an earlier reply,
    /// for only what came after it.
    pub since: u64,
    pub max_output_bytes: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct List {
    pub running_only: bool,
    /// Only processes with a lower id: the last id of the previous page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<u64>,
    pub limit: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SignalProcess {
    pub id: u64,
    pub signal: Signal,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReadOutput {
    pub id: u64,
    /// Where to start; negative counts back from the end. An offset the log
    /// no longer holds starts at its oldest byte.
    pub offset: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    /// Keep sending output as the process writes it, until it exits.
    pub follow: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FilePath {
    /// Absolute.
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WriteFile {
    /// Absolute. A symlink is followed to the file it names.
    pub path: String,
    /// Its permission bits; the replaced file's, or 0644 for a new one, when
    /// unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
}

/// Why the agent would refuse `path` as a file's path.
pub fn check_path(path: &str) -> Result<(), String> {
    if !path.starts_with('/') {
        return Err(format!("{path:?} is not an absolute path"));
    }
    if path.contains('\0') {
        return Err("the path has a NUL byte".into());
    }
    Ok(())
}

/// Why the agent would refuse `mode` as a file's permission bits.
pub fn check_mode(mode: u32) -> Result<(), String> {
    if mode > 0o7777 {
        return Err(format!("mode {mode:o} has bits other than permission bits"));
    }
    Ok(())
}

/// The signals a caller can send.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Signal {
    Sighup,
    Sigint,
    Sigquit,
    Sigkill,
    Sigusr1,
    Sigusr2,
    Sigterm,
    Sigcont,
    Sigstop,
}

impl Signal {
    /// The signal's number on Linux.
    pub fn number(self) -> i32 {
        match self {
            Signal::Sighup => 1,
            Signal::Sigint => 2,
            Signal::Sigquit => 3,
            Signal::Sigkill => 9,
            Signal::Sigusr1 => 10,
            Signal::Sigusr2 => 12,
            Signal::Sigterm => 15,
            Signal::Sigcont => 18,
            Signal::Sigstop => 19,
        }
    }
}

/// The name of Linux signal `number`, as `kill -l` prints it with SIG in front.
pub fn signal_name(number: i32) -> String {
    const NAMES: [&str; 31] = [
        "HUP", "INT", "QUIT", "ILL", "TRAP", "ABRT", "BUS", "FPE", "KILL", "USR1", "SEGV", "USR2",
        "PIPE", "ALRM", "TERM", "STKFLT", "CHLD", "CONT", "STOP", "TSTP", "TTIN", "TTOU", "URG",
        "XCPU", "XFSZ", "VTALRM", "PROF", "WINCH", "IO", "PWR", "SYS",
    ];
    match usize::try_from(number).ok().and_then(|n| n.checked_sub(1)) {
        Some(index) if index < NAMES.len() => format!("SIG{}", NAMES[index]),
        _ => format!("SIG{number}"),
    }
}

/// A process the agent started.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Process {
    pub id: u64,
    pub argv: Vec<String>,
    pub cwd: String,
    #[serde(flatten)]
    pub state: State,
    /// When it started, in milliseconds since the Unix epoch, by the guest's
    /// clock.
    pub started_at_ms: u64,
    /// How long it has run, or ran.
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Output>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum State {
    Running,
    Exited {
        /// Its exit status, or 128 plus the signal that ended it, as a
        /// shell reports it.
        exit_code: i32,
        /// The signal that ended it, if one did.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signal: Option<i32>,
        /// Whether it ran past its `kill_after_secs`.
        timed_out: bool,
    },
}

/// What a reply quotes of a process's output: stdout and stderr together,
/// in the order they were written.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Output {
    /// The output from `from` to `next_offset`, with the middle left out
    /// when it is longer than the reply may quote.
    pub text: String,
    /// The offset `text` starts at. Past the offset asked for when the log no
    /// longer holds the bytes there.
    pub from: u64,
    /// The end of the output when it was read. Ask from here for only what
    /// comes after.
    pub next_offset: u64,
    /// How many bytes between `from` and `next_offset` `text` leaves out.
    pub omitted_bytes: u64,
    /// Where the whole output is, in the guest. None once it was deleted to
    /// make room for newer output.
    pub log_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProcessList {
    pub processes: Vec<Process>,
}

/// What is at a path.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileInfo {
    pub kind: FileKind,
    pub size: u64,
    /// Its permission bits.
    pub mode: u32,
    /// When it last changed, in milliseconds since the Unix epoch, by the
    /// guest's clock.
    pub modified_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    File,
    Directory,
    /// A device, socket or FIFO.
    Other,
}

/// The reply to [`Op::Output`], before the bytes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutputStart {
    /// The offset of the first byte that follows.
    pub from: u64,
    /// The output's length when the read started.
    pub size: u64,
    pub running: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorReply {
    pub kind: ErrorKind,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// The request is malformed or asks for something the agent won't do.
    Invalid,
    /// No such process or file.
    NotFound,
    /// The process's output was deleted to make room for newer output.
    Evicted,
    /// Too many processes or connections.
    Busy,
    /// The agent doesn't know this protocol version or op.
    Unsupported,
    /// The guest can't do it as things are: a directory where a file was
    /// asked for, a read-only filesystem, a full disk.
    Refused,
    /// Anything else, such as a failed write in the guest.
    Internal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameKind {
    Data = 1,
    End = 2,
    Reply = 3,
    Error = 4,
}

impl FrameKind {
    fn from_byte(byte: u8) -> Option<Self> {
        Some(match byte {
            1 => FrameKind::Data,
            2 => FrameKind::End,
            3 => FrameKind::Reply,
            4 => FrameKind::Error,
            _ => return None,
        })
    }

    fn max_len(self) -> usize {
        match self {
            FrameKind::Data => MAX_DATA_FRAME,
            FrameKind::End => 0,
            FrameKind::Reply | FrameKind::Error => MAX_JSON_FRAME,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub kind: FrameKind,
    pub payload: Vec<u8>,
}

const HEADER: usize = 5;

/// `payload` as a frame of `kind`.
///
/// # Panics
///
/// If the payload is longer than a frame of that kind may be.
pub fn encode_frame(kind: FrameKind, payload: &[u8]) -> Vec<u8> {
    assert!(
        payload.len() <= kind.max_len(),
        "a {kind:?} frame of {} bytes",
        payload.len()
    );
    let mut frame = Vec::with_capacity(HEADER + payload.len());
    frame.push(kind as u8);
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(payload);
    frame
}

pub fn write_reply<T: Serialize>(writer: &mut impl Write, reply: &T) -> io::Result<()> {
    let payload = serde_json::to_vec(reply).map_err(io::Error::other)?;
    if payload.len() > MAX_JSON_FRAME {
        return write_error(
            writer,
            ErrorKind::Internal,
            &format!(
                "the reply is {} bytes, over {MAX_JSON_FRAME}",
                payload.len()
            ),
        );
    }
    writer.write_all(&encode_frame(FrameKind::Reply, &payload))
}

pub fn write_error(writer: &mut impl Write, kind: ErrorKind, message: &str) -> io::Result<()> {
    let payload = serde_json::to_vec(&ErrorReply {
        kind,
        message: message.to_string(),
    })
    .map_err(io::Error::other)?;
    writer.write_all(&encode_frame(FrameKind::Error, &payload))
}

/// Write `data` as as many data frames as it takes.
pub fn write_data(writer: &mut impl Write, data: &[u8]) -> io::Result<()> {
    for chunk in data.chunks(MAX_DATA_FRAME) {
        writer.write_all(&encode_frame(FrameKind::Data, chunk))?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    /// The answer is an older agent's one-line JSON, not a frame.
    OldAgent,
    UnknownKind(u8),
    TooLong {
        kind: FrameKind,
        len: usize,
    },
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::OldAgent => write!(f, "the guest agent predates protocol {VERSION}"),
            DecodeError::UnknownKind(kind) => write!(f, "unknown frame kind {kind}"),
            DecodeError::TooLong { kind, len } => write!(f, "a {kind:?} frame of {len} bytes"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Frames from bytes as they arrive.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
}

impl FrameDecoder {
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// The next whole frame, if one has arrived.
    pub fn next_frame(&mut self) -> Result<Option<Frame>, DecodeError> {
        let Some(&first) = self.buf.first() else {
            return Ok(None);
        };
        // Known from the first byte, before the rest of the header arrives.
        frame_kind(first)?;
        let Some(header) = self.buf.first_chunk::<HEADER>() else {
            return Ok(None);
        };
        let (kind, len) = parse_header(header)?;
        if self.buf.len() < HEADER + len {
            return Ok(None);
        }
        let payload = self.buf[HEADER..HEADER + len].to_vec();
        self.buf.drain(..HEADER + len);
        Ok(Some(Frame { kind, payload }))
    }

    /// Whether bytes of an unfinished frame are waiting.
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }
}

fn frame_kind(byte: u8) -> Result<FrameKind, DecodeError> {
    if byte == b'{' {
        return Err(DecodeError::OldAgent);
    }
    FrameKind::from_byte(byte).ok_or(DecodeError::UnknownKind(byte))
}

/// A frame's kind and payload length, from its header.
fn parse_header(header: &[u8; HEADER]) -> Result<(FrameKind, usize), DecodeError> {
    let kind = frame_kind(header[0])?;
    let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if len > kind.max_len() {
        return Err(DecodeError::TooLong { kind, len });
    }
    Ok((kind, len))
}

/// Read one frame, or None at the end of the stream between frames.
pub fn read_frame(reader: &mut impl Read) -> io::Result<Option<Frame>> {
    let mut header = [0u8; HEADER];
    let mut filled = 0;
    while filled < HEADER {
        match reader.read(&mut header[filled..])? {
            0 if filled == 0 => return Ok(None),
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            n => filled += n,
        }
    }
    let (kind, len) =
        parse_header(&header).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut payload = vec![0; len];
    reader.read_exact(&mut payload)?;
    Ok(Some(Frame { kind, payload }))
}

/// The text of output too long to quote whole: `head` and `tail` are its first
/// and last bytes, and `len` its length. Cuts at line ends where it can, so
/// that no line is quoted in part, and at character boundaries otherwise,
/// and says between the two how much it leaves out and where the rest is.
/// Returns the text and how many bytes it leaves out.
pub fn excerpt(head: &[u8], tail: &[u8], len: u64, log_path: &str) -> (String, u64) {
    let head = match head.iter().rposition(|&b| b == b'\n') {
        Some(end) => &head[..=end],
        None => &head[..char_end(head)],
    };
    // The tail's first line is likely partial; its last newline, if it
    // ends the output, doesn't count.
    let body = tail.strip_suffix(b"\n").unwrap_or(tail);
    let tail = match body.iter().position(|&b| b == b'\n') {
        Some(newline) => &tail[newline + 1..],
        None => &tail[char_start(tail)..],
    };
    let omitted = len - head.len() as u64 - tail.len() as u64;
    let mut text = String::from_utf8_lossy(head).into_owned();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&format!(
        "[... {omitted} bytes left out; the whole output is in {log_path} ...]\n"
    ));
    text.push_str(&String::from_utf8_lossy(tail));
    (text, omitted)
}

/// The end of the last whole UTF-8 character in `bytes`.
fn char_end(bytes: &[u8]) -> usize {
    // A character is at most 4 bytes: look for its lead byte in the last 3.
    for back in 1..=3.min(bytes.len()) {
        let byte = bytes[bytes.len() - back];
        let width = match byte {
            0x00..=0x7f => return bytes.len(),
            0x80..=0xbf => continue,
            0xc0..=0xdf => 2,
            0xe0..=0xef => 3,
            _ => 4,
        };
        return if width > back {
            bytes.len() - back
        } else {
            bytes.len()
        };
    }
    bytes.len()
}

/// The start of the first whole UTF-8 character in `bytes`.
fn char_start(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .take(3)
        .position(|&b| !(0x80..=0xbf).contains(&b))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_is_one_line_of_json() {
        let request = Request::new(Op::Exec(Exec {
            command: Command::Shell("make test".into()),
            cwd: Some("/src".into()),
            user: Some("app".into()),
            env: BTreeMap::from([("CI".into(), "1".into())]),
            stdin: None,
            wait_secs: 30,
            kill_after_secs: Some(600),
            max_output_bytes: DEFAULT_OUTPUT_BYTES,
        }));
        let line = request.to_line();
        assert_eq!(line.last(), Some(&b'\n'));
        assert_eq!(line.iter().filter(|&&b| b == b'\n').count(), 1);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&line).unwrap(),
            serde_json::json!({
                "v": 2, "op": "exec", "command": {"shell": "make test"}, "cwd": "/src",
                "user": "app", "env": {"CI": "1"}, "wait_secs": 30, "kill_after_secs": 600,
                "max_output_bytes": 16384,
            })
        );
        assert_eq!(serde_json::from_slice::<Request>(&line).unwrap(), request);
    }

    #[test]
    fn file_ops_name_their_path_and_refuse_others() {
        let write = Request::new(Op::WriteFile(WriteFile {
            path: "/work/run.sh".into(),
            mode: Some(0o755),
        }));
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&write.to_line()).unwrap(),
            serde_json::json!({"v": 2, "op": "write_file", "path": "/work/run.sh", "mode": 493})
        );
        let read = Request::new(Op::ReadFile(FilePath {
            path: "/etc/hostname".into(),
        }));
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&read.to_line()).unwrap(),
            serde_json::json!({"v": 2, "op": "read_file", "path": "/etc/hostname"})
        );
        assert!(check_path("/a/b").is_ok());
        assert!(check_path("a/b").is_err());
        assert!(check_path("/a\0b").is_err());
        assert!(check_mode(0o7777).is_ok());
        assert!(check_mode(0o10000).is_err());
    }

    #[test]
    fn a_process_flattens_its_state() {
        let process = Process {
            id: 7,
            argv: vec!["false".into()],
            cwd: "/".into(),
            state: State::Exited {
                exit_code: 137,
                signal: Some(9),
                timed_out: true,
            },
            started_at_ms: 1,
            duration_ms: 2,
            output: None,
        };
        let json = serde_json::to_value(&process).unwrap();
        assert_eq!(json["state"], "exited");
        assert_eq!(json["exit_code"], 137);
        assert_eq!(json["signal"], 9);
        assert_eq!(serde_json::from_value::<Process>(json).unwrap(), process);
    }

    #[test]
    fn commands_are_refused_before_they_reach_a_guest() {
        let exec = |command, cwd: Option<&str>| Exec {
            command,
            cwd: cwd.map(str::to_string),
            user: None,
            env: BTreeMap::new(),
            stdin: None,
            wait_secs: 1,
            kill_after_secs: None,
            max_output_bytes: DEFAULT_OUTPUT_BYTES,
        };
        assert!(
            exec(Command::Shell("true".into()), Some("/"))
                .check()
                .is_ok()
        );
        assert!(exec(Command::Shell(" ".into()), None).check().is_err());
        assert!(exec(Command::Argv(vec![]), None).check().is_err());
        assert!(
            exec(Command::Shell("true".into()), Some("tmp"))
                .check()
                .is_err()
        );
        let mut long_wait = exec(Command::Shell("true".into()), None);
        long_wait.wait_secs = MAX_WAIT_SECS + 1;
        assert!(long_wait.check().is_err());
        let mut bad_env = exec(Command::Shell("true".into()), None);
        bad_env.env.insert("A=B".into(), "c".into());
        assert!(bad_env.check().is_err());
    }

    #[test]
    fn frames_decode_from_bytes_as_they_arrive() {
        let mut bytes = encode_frame(FrameKind::Data, b"hello");
        bytes.extend(encode_frame(FrameKind::End, b""));
        let mut decoder = FrameDecoder::default();
        let mut frames = Vec::new();
        for byte in bytes {
            decoder.push(&[byte]);
            while let Some(frame) = decoder.next_frame().unwrap() {
                frames.push(frame);
            }
        }
        assert_eq!(
            frames,
            vec![
                Frame {
                    kind: FrameKind::Data,
                    payload: b"hello".to_vec()
                },
                Frame {
                    kind: FrameKind::End,
                    payload: vec![]
                },
            ]
        );
        assert!(decoder.is_empty());
    }

    #[test]
    fn an_older_agents_json_answer_is_told_apart_from_frames() {
        let mut decoder = FrameDecoder::default();
        decoder.push(
            br#"{"exit_code":2,"stdout":"","stderr":"invalid exec request","timed_out":false}"#,
        );
        assert_eq!(decoder.next_frame(), Err(DecodeError::OldAgent));
    }

    #[test]
    fn oversized_and_unknown_frames_are_refused() {
        let mut decoder = FrameDecoder::default();
        decoder.push(&[FrameKind::Data as u8]);
        decoder.push(&((MAX_DATA_FRAME + 1) as u32).to_be_bytes());
        assert!(matches!(
            decoder.next_frame(),
            Err(DecodeError::TooLong { .. })
        ));
        let mut decoder = FrameDecoder::default();
        decoder.push(&[9, 0, 0, 0, 0]);
        assert_eq!(decoder.next_frame(), Err(DecodeError::UnknownKind(9)));
    }

    #[test]
    fn read_frame_ends_cleanly_between_frames() {
        let mut bytes = encode_frame(FrameKind::Reply, b"{}");
        bytes.extend(encode_frame(FrameKind::End, b""));
        let mut reader = &bytes[..];
        assert_eq!(read_frame(&mut reader).unwrap().unwrap().payload, b"{}");
        assert_eq!(
            read_frame(&mut reader).unwrap().unwrap().kind,
            FrameKind::End
        );
        assert_eq!(read_frame(&mut reader).unwrap(), None);
        let mut cut = &bytes[..3];
        assert!(read_frame(&mut cut).is_err());
    }

    #[test]
    fn an_excerpt_keeps_whole_lines_and_says_what_it_leaves_out() {
        let output: String = (0..1000).map(|i| format!("line {i}\n")).collect();
        let bytes = output.as_bytes();
        let (text, omitted) = excerpt(
            &bytes[..100],
            &bytes[bytes.len() - 300..],
            bytes.len() as u64,
            "/run/qarax/processes/3/output",
        );
        assert!(text.starts_with("line 0\n"));
        assert!(text.ends_with("line 999\n"));
        let lines: Vec<&str> = text.lines().collect();
        let marker = lines.iter().position(|l| l.starts_with("[... ")).unwrap();
        assert!(lines[marker].contains("/run/qarax/processes/3/output"));
        assert!(lines[marker].contains(&format!("{omitted} bytes left out")));
        for line in lines.iter().filter(|l| !l.starts_with("[... ")) {
            assert!(line.starts_with("line "), "partial line {line:?}");
        }
        let kept: usize = lines
            .iter()
            .filter(|l| !l.starts_with("[... "))
            .map(|l| l.len() + 1)
            .sum();
        assert_eq!(kept as u64 + omitted, bytes.len() as u64);
    }

    #[test]
    fn an_excerpt_of_one_long_line_cuts_at_characters() {
        let output = "é".repeat(10_000);
        let bytes = output.as_bytes();
        // Both cuts land in the middle of a two-byte character.
        let (text, omitted) = excerpt(
            &bytes[..101],
            &bytes[bytes.len() - 301..],
            bytes.len() as u64,
            "/log",
        );
        assert!(!text.contains('\u{fffd}'), "{text}");
        let kept = text
            .lines()
            .filter(|l| !l.starts_with("[... "))
            .map(str::len)
            .sum::<usize>();
        assert_eq!(kept as u64 + omitted, bytes.len() as u64);
    }

    #[test]
    fn signals_have_their_linux_names() {
        assert_eq!(signal_name(9), "SIGKILL");
        assert_eq!(signal_name(15), "SIGTERM");
        assert_eq!(signal_name(64), "SIG64");
        assert_eq!(serde_json::to_value(Signal::Sigterm).unwrap(), "SIGTERM");
        assert_eq!(Signal::Sigusr2.number(), 12);
    }
}
