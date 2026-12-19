//! The workload's fork point: where a VM's forks continue from, when its
//! workload marks one.
//!
//! A workload marks it once its setup is done (packages installed, caches
//! warm, a model loaded) by running the helper qarax-init puts at [`HELPER`],
//! with the program each fork is to run after `--`:
//!
//! ```sh
//! exec /run/qarax/bin/qarax-fork-point -- python3 episode.py
//! ```
//!
//! The helper waits there. In the VM it ran in it waits for good: that VM is
//! what its forks are made from. In each fork qarax-init releases it, once
//! the fork has its NICs' addresses and its own identity
//! ([`crate::identity`]), with the fork's identity as environment variables
//! ([`crate::identity::ForkIdentity::env`]): the helper runs the program with
//! them, or, given none, prints them as `export` lines for a shell's `eval`
//! and exits.
//!
//! The helper is qarax-init, bound at [`HELPER`] and run under that name. It
//! connects to [`SOCKET`], where qarax-init keeps the connection until it
//! releases it with one line of JSON ([`Answer`]).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;

use nix::errno::Errno;
use nix::mount::{MsFlags, mount};
use nix::sys::socket::{MsgFlags, recv};
use serde::{Deserialize, Serialize};

use crate::log;

/// Where the helper is: qarax-init's own executable, bound there.
pub(crate) const HELPER: &str = "/run/qarax/bin/qarax-fork-point";
/// Where qarax-init waits for the helper.
pub(crate) const SOCKET: &str = "/run/qarax/fork-point.sock";

/// qarax-init's answer to a helper, on one line.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Answer {
    /// This VM is a fork: go on, with `env`.
    Released { env: BTreeMap<String, String> },
    /// Another process waits at the fork point already.
    Refused { reason: String },
}

/// Whether qarax-init was run as the helper, by the name [`HELPER`] has.
pub(crate) fn run_as_helper() -> bool {
    let name = Path::new(HELPER).file_name();
    std::env::args_os()
        .next()
        .is_some_and(|argv0| Path::new(&argv0).file_name() == name)
}

/// Put the helper at [`HELPER`]: bind qarax-init's executable there, which
/// costs the guest no copy of it.
pub(crate) fn install_helper() -> Result<(), String> {
    let dir = Path::new(HELPER)
        .parent()
        .expect("HELPER is in a directory");
    std::fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    // The mount point, an empty file.
    std::fs::File::create(HELPER).map_err(|e| format!("creating {HELPER}: {e}"))?;
    mount(
        Some("/proc/self/exe"),
        HELPER,
        None::<&str>,
        MsFlags::MS_BIND,
        None::<&str>,
    )
    .map_err(|e| format!("binding qarax-init at {HELPER}: {e}"))
}

/// The fork point: the helper waiting there, if one is.
#[derive(Default)]
pub(crate) struct ForkPoint {
    waiting: Mutex<Option<UnixStream>>,
}

/// Listen for the helper at `socket`, which any user in the guest may
/// connect to. Before the workload starts, so that it finds the socket; it is
/// served once [`serve`] runs.
pub(crate) fn bind(socket: &Path) -> Result<UnixListener, String> {
    if let Some(dir) = socket.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    }
    // One a VM with a persistent root left from its last boot.
    match std::fs::remove_file(socket) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(format!("removing {}: {e}", socket.display()));
        }
        _ => {}
    }
    let listener =
        UnixListener::bind(socket).map_err(|e| format!("binding {}: {e}", socket.display()))?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o666))
        .map_err(|e| format!("chmod {}: {e}", socket.display()))?;
    Ok(listener)
}

/// Take the helpers that connect to `listener` to `fork_point`.
pub(crate) fn serve(fork_point: Arc<ForkPoint>, listener: UnixListener) {
    thread::spawn(move || {
        for stream in listener.incoming() {
            match stream {
                Ok(stream) => fork_point.arrive(stream),
                Err(e) => log(format!("fork point: accept failed: {e}")),
            }
        }
    });
}

impl ForkPoint {
    fn waiting(&self) -> MutexGuard<'_, Option<UnixStream>> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A helper reached the fork point: it waits there, unless one does
    /// already.
    fn arrive(&self, stream: UnixStream) {
        let mut waiting = self.waiting();
        if waiting.as_ref().is_some_and(is_open) {
            let refused = Answer::Refused {
                reason: "another process waits at the fork point already".into(),
            };
            let _ = answer(&stream, &refused);
            return;
        }
        log("the workload reached its fork point");
        *waiting = Some(stream);
    }

    /// Whether a helper waits at the fork point.
    pub(crate) fn reached(&self) -> bool {
        let mut waiting = self.waiting();
        if waiting.as_ref().is_some_and(|stream| !is_open(stream)) {
            log("the process that waited at the fork point went away");
            *waiting = None;
        }
        waiting.is_some()
    }

    /// Let the helper waiting at the fork point, if one is, go on with `env`.
    /// Once it has, this VM has no fork point until its workload marks
    /// another.
    pub(crate) fn release(&self, env: BTreeMap<String, String>) {
        let Some(stream) = self.waiting().take() else {
            return;
        };
        match answer(&stream, &Answer::Released { env }) {
            Ok(()) => log("released the workload from its fork point"),
            // It went away while it waited: no one is left to release.
            Err(e) => log(format!("releasing the workload from its fork point: {e}")),
        }
    }
}

/// Whether the helper at the other end of `stream` is still there. It sends
/// nothing once it has connected, so anything to read is the stream's end.
fn is_open(stream: &UnixStream) -> bool {
    let mut byte = [0u8];
    recv(
        stream.as_raw_fd(),
        &mut byte,
        MsgFlags::MSG_PEEK | MsgFlags::MSG_DONTWAIT,
    ) == Err(Errno::EAGAIN)
}

fn answer(mut stream: &UnixStream, answer: &Answer) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(answer).map_err(std::io::Error::other)?;
    line.push(b'\n');
    stream.write_all(&line)
}

/// The helper (see the module's docs), run with `args` (those after its
/// name): `-- PROGRAM [ARG]...`, or none.
pub(crate) fn helper(args: Vec<OsString>) -> ! {
    let program = match args.split_first() {
        None => None,
        Some((dashes, program)) if dashes == "--" && !program.is_empty() => Some(program),
        _ => {
            eprintln!("usage: qarax-fork-point [-- PROGRAM [ARG]...]");
            std::process::exit(2);
        }
    };
    let env = match wait_at(Path::new(SOCKET)) {
        Ok(Answer::Released { env }) => env,
        Ok(Answer::Refused { reason }) => fail(&reason),
        Err(e) => fail(&e),
    };
    let Some(program) = program else {
        print!("{}", exports(&env));
        std::process::exit(0);
    };
    let e = Command::new(&program[0])
        .args(&program[1..])
        .envs(&env)
        .exec();
    fail(&format!("can't run {}: {e}", program[0].to_string_lossy()))
}

fn fail(why: &str) -> ! {
    eprintln!("qarax-fork-point: {why}");
    std::process::exit(1);
}

/// Wait at the fork point behind `socket` until qarax-init answers.
fn wait_at(socket: &Path) -> Result<Answer, String> {
    let stream = UnixStream::connect(socket)
        .map_err(|e| format!("connecting to qarax-init at {}: {e}", socket.display()))?;
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .map_err(|e| format!("waiting at the fork point: {e}"))?;
    serde_json::from_str(&line).map_err(|e| format!("qarax-init's answer {line:?}: {e}"))
}

/// `env` as lines a shell's `eval` sets it with.
fn exports(env: &BTreeMap<String, String>) -> String {
    env.iter()
        .map(|(key, value)| format!("export {key}='{}'\n", value.replace('\'', r"'\''")))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::processes::tests::tempdir::Dir;

    /// A fork point served at a socket in `dir`.
    fn fork_point(dir: &Dir) -> (Arc<ForkPoint>, std::path::PathBuf) {
        let socket = dir.path().join("fork-point.sock");
        let fork_point = Arc::new(ForkPoint::default());
        serve(Arc::clone(&fork_point), bind(&socket).unwrap());
        (fork_point, socket)
    }

    /// Wait until `fork_point` is reached or not, as `reached` says.
    fn until(fork_point: &ForkPoint, reached: bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while fork_point.reached() != reached {
            assert!(
                std::time::Instant::now() < deadline,
                "reached stays {}",
                !reached
            );
            thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn a_helper_waits_at_the_fork_point_until_released_with_the_forks_environment() {
        let dir = Dir::new();
        let (fork_point, socket) = fork_point(&dir);
        assert!(!fork_point.reached());

        let helper = {
            let socket = socket.clone();
            thread::spawn(move || wait_at(&socket))
        };
        until(&fork_point, true);
        // A second one, while the first waits.
        assert_eq!(
            wait_at(&socket).unwrap(),
            Answer::Refused {
                reason: "another process waits at the fork point already".into()
            }
        );
        assert!(!helper.is_finished());

        let env = BTreeMap::from([("QARAX_FORK_INDEX".to_string(), "1".to_string())]);
        fork_point.release(env.clone());
        assert_eq!(helper.join().unwrap().unwrap(), Answer::Released { env });
        assert!(!fork_point.reached());
    }

    #[test]
    fn a_helper_that_went_away_is_no_fork_point() {
        let dir = Dir::new();
        let (fork_point, socket) = fork_point(&dir);
        let helper = UnixStream::connect(&socket).unwrap();
        until(&fork_point, true);
        drop(helper);
        until(&fork_point, false);
        // Another may wait there now.
        let _second = UnixStream::connect(&socket).unwrap();
        until(&fork_point, true);
    }

    #[test]
    fn exports_quote_what_a_shell_would_expand() {
        let env = BTreeMap::from([
            ("A".to_string(), "1".to_string()),
            ("B".to_string(), "it's $HOME".to_string()),
        ]);
        assert_eq!(exports(&env), "export A='1'\nexport B='it'\\''s $HOME'\n");
    }
}
