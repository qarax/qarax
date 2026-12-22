//! A fork's identity. A fork resumes as its source: its hostname, machine ID
//! and SSH host keys are its source's. [`take`] gives it its own, of each the
//! source has: a host key a client trusted for the source must not vouch for
//! the fork, nor its machine ID name it, to whatever keys state by one.

use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Read};
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use guest_protocol::{self as proto, Command, Exec, State};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde::Deserialize;

use crate::log;
use crate::processes::Processes;

const MACHINE_ID: &str = "/etc/machine-id";
/// D-Bus's copy of the machine ID, often a link to [`MACHINE_ID`].
const DBUS_MACHINE_ID: &str = "/var/lib/dbus/machine-id";
const SSH_DIR: &str = "/etc/ssh";
/// How long `ssh-keygen` gets for one key: RSA keys take a while, more so
/// nested.
const KEYGEN_SECS: u32 = 30;

/// Which VM a fork is, as its node tells it.
#[derive(Debug, Deserialize)]
pub(crate) struct ForkIdentity {
    pub(crate) vm_id: String,
    pub(crate) hostname: String,
    /// Its place among the forks its node made at once, from 0.
    pub(crate) fork_index: u32,
    /// How many forks its node made at once.
    pub(crate) fork_count: u32,
}

impl ForkIdentity {
    /// The environment the workload waiting at the fork point goes on with
    /// ([`crate::fork_point`]).
    pub(crate) fn env(&self) -> BTreeMap<String, String> {
        BTreeMap::from([
            ("QARAX_VM_ID".to_string(), self.vm_id.clone()),
            ("QARAX_FORK_INDEX".to_string(), self.fork_index.to_string()),
            ("QARAX_FORK_COUNT".to_string(), self.fork_count.to_string()),
        ])
    }
}

/// Give this guest, a fork, `identity`'s hostname, and machine IDs and SSH
/// host keys of its own in place of those its source has. `processes` runs
/// `ssh-keygen`: the main loop reaps every child but those.
pub(crate) fn take(identity: &ForkIdentity, processes: &Processes) -> Result<(), String> {
    set_hostname(&identity.hostname)?;
    remint_machine_ids()?;
    remint_ssh_host_keys(&identity.hostname, processes)
}

fn set_hostname(hostname: &str) -> Result<(), String> {
    // SAFETY: the pointer and length are hostname's bytes.
    let set = unsafe { libc::sethostname(hostname.as_ptr().cast(), hostname.len()) };
    if set < 0 {
        return Err(format!(
            "setting the hostname {hostname:?}: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

/// A new machine ID in place of each of the source's ([`MACHINE_ID`],
/// [`DBUS_MACHINE_ID`]), the same one in both. A file that holds no ID, as
/// an image's empty one, is left as it is, and so is a link.
fn remint_machine_ids() -> Result<(), String> {
    let mut random = [0u8; 16];
    // The fork's: the fork notice reseeded the generator.
    fs::File::open("/dev/urandom")
        .and_then(|mut urandom| urandom.read_exact(&mut random))
        .map_err(|e| format!("reading /dev/urandom: {e}"))?;
    let id = machine_id(random);
    for path in [MACHINE_ID, DBUS_MACHINE_ID] {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => continue,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{path}: {e}")),
        };
        let current = fs::read_to_string(path).map_err(|e| format!("reading {path}: {e}"))?;
        if !is_machine_id(current.trim_end()) {
            continue;
        }
        replace(path, &format!("{id}\n"), metadata.permissions().mode())?;
    }
    Ok(())
}

/// A machine ID from 16 random bytes: 32 lowercase hex digits, a version 4
/// UUID's bits set as systemd sets them.
fn machine_id(mut random: [u8; 16]) -> String {
    random[6] = (random[6] & 0x0f) | 0x40;
    random[8] = (random[8] & 0x3f) | 0x80;
    random.iter().map(|b| format!("{b:02x}")).collect()
}

fn is_machine_id(text: &str) -> bool {
    text.len() == 32
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Replace `path` with a file of `contents` and `mode`, renamed into place.
fn replace(path: &str, contents: &str, mode: u32) -> Result<(), String> {
    let staged = format!("{path}.qarax-init");
    fs::write(&staged, contents)
        .and_then(|()| fs::set_permissions(&staged, fs::Permissions::from_mode(mode)))
        .and_then(|()| fs::rename(&staged, path))
        .map_err(|e| format!("replacing {path}: {e}"))
}

/// New SSH host keys in place of the source's, of the same types, and the
/// SSH servers running told to load them. Fails when there is no
/// `ssh-keygen` to make them: a fork that served its source's keys could
/// pass for it.
fn remint_ssh_host_keys(hostname: &str, processes: &Processes) -> Result<(), String> {
    let entries = match fs::read_dir(SSH_DIR) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("listing {SSH_DIR}: {e}")),
    };
    let names = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|entry| entry.file_name().to_string_lossy().into_owned());
    let types = host_key_types(names);
    if types.is_empty() {
        return Ok(());
    }
    for key_type in &types {
        let key = format!("{SSH_DIR}/ssh_host_{key_type}_key");
        // Made beside it, then renamed over it: the server never finds the
        // key missing.
        let new = format!("{SSH_DIR}/.qarax-ssh_host_{key_type}_key");
        for stale in [new.clone(), format!("{new}.pub")] {
            match fs::remove_file(&stale) {
                Err(e) if e.kind() != ErrorKind::NotFound => {
                    return Err(format!("removing {stale}: {e}"));
                }
                _ => {}
            }
        }
        run(
            processes,
            [
                "ssh-keygen",
                "-q",
                "-t",
                key_type,
                "-N",
                "",
                "-C",
                &format!("root@{hostname}"),
                "-f",
                &new,
            ],
        )
        .map_err(|e| format!("making the fork's {key_type} SSH host key: {e}"))?;
        for (from, to) in [
            (new.clone(), key.clone()),
            (format!("{new}.pub"), format!("{key}.pub")),
        ] {
            fs::rename(&from, &to).map_err(|e| format!("renaming {from} to {to}: {e}"))?;
        }
    }
    log(format!(
        "forked: made SSH host keys of its own ({})",
        types.join(", ")
    ));
    reload_ssh_servers();
    Ok(())
}

/// The types of the SSH host keys among `names`, of files in [`SSH_DIR`]:
/// `ssh_host_<type>_key`.
fn host_key_types(names: impl Iterator<Item = String>) -> Vec<String> {
    let mut types: Vec<String> = names
        .filter_map(|name| {
            let key_type = name.strip_prefix("ssh_host_")?.strip_suffix("_key")?;
            (!key_type.is_empty() && key_type.bytes().all(|b| b.is_ascii_alphanumeric()))
                .then(|| key_type.to_string())
        })
        .collect();
    types.sort();
    types
}

/// Run `argv` as one of the agent's processes, and fail unless it exits 0.
fn run<const N: usize>(processes: &Processes, argv: [&str; N]) -> Result<(), String> {
    let exec = Exec {
        command: Command::Argv(argv.iter().map(|arg| arg.to_string()).collect()),
        cwd: None,
        // Not the image's user: the host keys are root's.
        user: Some("0".to_string()),
        env: BTreeMap::new(),
        stdin: None,
        wait_secs: 0,
        kill_after_secs: Some(KEYGEN_SECS),
        max_output_bytes: proto::DEFAULT_OUTPUT_BYTES,
    };
    let id = processes.spawn(&exec).map_err(|e| e.message)?;
    // Past its kill_after_secs, it is killed within a few seconds.
    processes
        .wait(id, Duration::from_secs(u64::from(KEYGEN_SECS) + 10))
        .map_err(|e| e.message)?;
    let process = processes
        .describe(id, 0, Some(exec.max_output_bytes))
        .map_err(|e| e.message)?;
    let output = process.output.map(|output| output.text).unwrap_or_default();
    match process.state {
        State::Exited { exit_code: 0, .. } => Ok(()),
        State::Exited { exit_code, .. } => Err(format!(
            "{} exited {exit_code}: {}",
            argv[0],
            output.trim_end()
        )),
        State::Running => Err(format!("{} is still running", argv[0])),
    }
}

/// Have each SSH server load the host keys: SIGHUP makes sshd start itself
/// again, keeping the sessions it serves.
fn reload_ssh_servers() {
    let processes = fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let stat = fs::read_to_string(entry.path().join("stat")).ok()?;
            parse_stat(&stat)
        })
        .collect::<Vec<_>>();
    for pid in ssh_servers(&processes) {
        match kill(Pid::from_raw(pid), Signal::SIGHUP) {
            Ok(()) => log(format!(
                "forked: told sshd ({pid}) to load its new host keys"
            )),
            Err(e) => log(format!(
                "telling sshd ({pid}) to load its new host keys: {e}"
            )),
        }
    }
}

/// A process's ID, parent's ID and command name, from its /proc/<pid>/stat:
/// `pid (comm) state ppid ...`, where the name may hold spaces and
/// parentheses.
fn parse_stat(stat: &str) -> Option<(i32, i32, String)> {
    let (pid, rest) = stat.split_once(" (")?;
    let (comm, rest) = rest.rsplit_once(") ")?;
    let ppid = rest.split_whitespace().nth(1)?;
    Some((pid.parse().ok()?, ppid.parse().ok()?, comm.to_string()))
}

/// The SSH servers among `processes` (ID, parent's ID, command name): each
/// sshd but those another sshd started, its sessions.
fn ssh_servers(processes: &[(i32, i32, String)]) -> Vec<i32> {
    let is_sshd = |pid: i32| {
        processes
            .iter()
            .any(|(other, _, comm)| *other == pid && comm == "sshd")
    };
    processes
        .iter()
        .filter(|(_, ppid, comm)| comm == "sshd" && !is_sshd(*ppid))
        .map(|(pid, _, _)| *pid)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_machine_id_is_32_hex_digits_of_a_version_4_uuid() {
        let id = machine_id([0xff; 16]);
        assert!(is_machine_id(&id), "{id}");
        assert_eq!(&id[12..13], "4");
        assert_eq!(&id[16..17], "b");
        assert_eq!(machine_id([0; 16]), "00000000000040008000000000000000");
    }

    #[test]
    fn only_an_id_is_a_machine_id_to_replace() {
        assert!(is_machine_id("0123456789abcdef0123456789abcdef"));
        // An image's empty one, systemd's first-boot marker, and others.
        for text in [
            "",
            "uninitialized",
            "0123456789ABCDEF0123456789ABCDEF",
            "0123456789abcdef0123456789abcde",
        ] {
            assert!(!is_machine_id(text), "{text:?}");
        }
    }

    #[test]
    fn host_keys_are_found_by_type_and_their_public_halves_left_out() {
        let names = [
            "ssh_host_rsa_key",
            "ssh_host_rsa_key.pub",
            "ssh_host_ed25519_key",
            "ssh_host_ed25519_key.pub",
            "sshd_config",
            "moduli",
            "ssh_host__key",
        ];
        assert_eq!(
            host_key_types(names.iter().map(|name| name.to_string())),
            ["ed25519", "rsa"]
        );
    }

    #[test]
    fn the_ssh_servers_are_the_sshd_processes_no_sshd_started() {
        let stat = |line: &str| parse_stat(line).unwrap();
        let processes = [
            stat("1 (qarax-init) S 0 1 1 0 -1"),
            stat("40 (sshd) S 1 40 40 0 -1"),
            // Its session (OpenSSH before 9.8 names it sshd too).
            stat("41 (sshd) S 40 41 41 0 -1"),
            stat("42 (sshd-session) S 40 42 42 0 -1"),
            // One a shell started.
            stat("50 (sh) S 1 50 50 0 -1"),
            stat("51 (sshd) S 50 51 51 0 -1"),
            stat("60 (my (odd) name) S 1 60 60 0 -1"),
        ];
        assert_eq!(processes[6], (60, 1, "my (odd) name".to_string()));
        assert_eq!(ssh_servers(&processes), [40, 51]);
    }
}
