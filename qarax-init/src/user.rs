//! Who the workload and the agent's processes run as.

use std::fs;
use std::io;
use std::os::unix::process::CommandExt;
use std::process::Command;

use guest_protocol::user::User;
use nix::unistd::{Gid, Uid, getegid, geteuid, setgid, setgroups, setuid};

/// The user `spec` names, by the guest's files as they are now.
pub(crate) fn find(spec: &str) -> Result<User, String> {
    User::resolve(spec, &read("/etc/passwd")?, &read("/etc/group")?)
}

/// The file at `path`, empty if there is none: an image need have neither of
/// those files.
fn read(path: &str) -> Result<String, String> {
    match fs::read_to_string(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        read => read.map_err(|e| format!("reading {path}: {e}")),
    }
}

/// Have `command` run as `user`, with HOME their home directory unless the
/// image sets it.
pub(crate) fn run_as(command: &mut Command, user: &User) {
    if std::env::var_os("HOME").is_none() {
        command.env("HOME", &user.home);
    }
    let (uid, gid) = (Uid::from_raw(user.uid), Gid::from_raw(user.gid));
    // The agent's own user, root, to whom supplementary groups add nothing.
    if (uid, gid) == (geteuid(), getegid()) {
        return;
    }
    let groups: Vec<Gid> = user.groups.iter().copied().map(Gid::from_raw).collect();
    // Command::uid would come before this, and only root can set groups.
    // SAFETY: the closure makes three system calls and allocates nothing.
    unsafe {
        command.pre_exec(move || {
            setgroups(&groups)?;
            setgid(gid)?;
            setuid(uid)?;
            Ok(())
        });
    }
}
