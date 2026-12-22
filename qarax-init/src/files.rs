//! The guest's files, as the guest agent reads and writes them for its
//! callers.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, chown, fchown};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use guest_protocol::{
    self as proto, ErrorKind as Kind, ErrorReply, FileInfo, FileKind, Frame, FrameKind, user::User,
};

use crate::user;

/// The mode of a new file written without one.
const NEW_FILE_MODE: u32 = 0o644;

/// Numbers the temporary files of writes in progress.
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

pub(crate) fn stat(path: &str) -> Result<FileInfo, ErrorReply> {
    proto::check_path(path).map_err(invalid)?;
    let metadata = fs::metadata(path).map_err(|e| io_error(path, e))?;
    Ok(info(&metadata))
}

/// Send the regular file at `path` to `out`: what it is, then its bytes, to
/// its end as it is read rather than its size, since files such as those in
/// /proc have none.
pub(crate) fn read(path: &str, out: &mut impl Write) -> Result<(), ErrorReply> {
    proto::check_path(path).map_err(invalid)?;
    let metadata = fs::metadata(path).map_err(|e| io_error(path, e))?;
    if !metadata.is_file() {
        return Err(refused(format!("{path} is not a regular file")));
    }
    let mut file = File::open(path).map_err(|e| io_error(path, e))?;
    // Once the reply is out, an error frame ends the bytes early; a failed
    // write means the caller went away.
    if proto::write_reply(out, &info(&metadata)).is_err() {
        return Ok(());
    }
    let mut buf = vec![0; proto::MAX_DATA_FRAME];
    loop {
        let len = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(len) => len,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                let _ = proto::write_error(out, Kind::Internal, &format!("reading {path}: {e}"));
                return Ok(());
            }
        };
        if proto::write_data(out, &buf[..len]).is_err() {
            return Ok(());
        }
    }
    let _ = out.write_all(&proto::encode_frame(FrameKind::End, b""));
    Ok(())
}

/// Write the file the caller sends after `write`, reading its frames from
/// `input`, and answer on `out`. The file takes the place of what is at the
/// path only once its end frame arrives, so a caller that goes away midway
/// leaves the path as it was. A new file, and the directories made for it, are
/// `owner`'s, the image's user.
pub(crate) fn write(
    write: &proto::WriteFile,
    owner: &str,
    input: &mut impl Read,
    out: &mut impl Write,
) {
    let received = match receive(write, owner, input) {
        Ok(received) => received,
        Err(e) => {
            let _ = proto::write_error(out, e.kind, &e.message);
            // The caller stops sending once it reads the error; until then,
            // what it sent is read and dropped.
            skip_rest(input);
            return;
        }
    };
    let _ = match place(received, write.mode) {
        Ok(info) => proto::write_reply(out, &info),
        Err(e) => proto::write_error(out, e.kind, &e.message),
    };
}

/// A file's bytes, all of them, in a temporary file beside where they go.
struct Received {
    temp: Temp,
    target: PathBuf,
    /// What was at the target before, if anything.
    replaced: Option<fs::Metadata>,
    /// Whose it is if nothing was.
    owner: User,
}

fn receive(
    write: &proto::WriteFile,
    owner: &str,
    input: &mut impl Read,
) -> Result<Received, ErrorReply> {
    proto::check_path(&write.path).map_err(invalid)?;
    if let Some(mode) = write.mode {
        proto::check_mode(mode).map_err(invalid)?;
    }
    let target = target_of(&write.path)?;
    let replaced = match fs::metadata(&target) {
        Ok(metadata) if metadata.is_dir() => {
            return Err(refused(format!("{} is a directory", target.display())));
        }
        Ok(metadata) => Some(metadata),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(io_error(&write.path, e)),
    };
    let (Some(dir), Some(name)) = (target.parent(), target.file_name()) else {
        return Err(invalid(format!("{} names no file", write.path)));
    };
    let owner = user::find(owner).map_err(refused)?;
    make_dirs(dir, &owner).map_err(|e| io_error(&dir.display().to_string(), e))?;
    let temp_path = dir.join(format!(
        ".{}.qarax-{}",
        name.to_string_lossy(),
        NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp_path)
        .map_err(|e| io_error(&temp_path.display().to_string(), e))?;
    let mut temp = Temp {
        path: temp_path,
        file,
        placed: false,
    };
    loop {
        match proto::read_frame(input) {
            Ok(Some(Frame {
                kind: FrameKind::Data,
                payload,
            })) => temp
                .file
                .write_all(&payload)
                .map_err(|e| io_error(&write.path, e))?,
            Ok(Some(Frame {
                kind: FrameKind::End,
                ..
            })) => {
                return Ok(Received {
                    temp,
                    target,
                    replaced,
                    owner,
                });
            }
            Ok(Some(frame)) => {
                return Err(invalid(format!(
                    "a {:?} frame among a file's bytes",
                    frame.kind
                )));
            }
            Ok(None) => return Err(invalid("the file's bytes end without an end frame")),
            Err(e) => return Err(invalid(format!("reading the file's bytes: {e}"))),
        }
    }
}

/// Make `dir` and those above it that are missing, all `owner`'s.
fn make_dirs(dir: &Path, owner: &User) -> io::Result<()> {
    let missing: Vec<&Path> = dir.ancestors().take_while(|dir| !dir.exists()).collect();
    fs::create_dir_all(dir)?;
    for dir in missing {
        chown(dir, Some(owner.uid), Some(owner.gid))?;
    }
    Ok(())
}

/// Put a received file in its place, with the owner of the file it replaces,
/// if it does, and with `mode`, or else that file's.
fn place(received: Received, mode: Option<u32>) -> Result<FileInfo, ErrorReply> {
    let Received {
        mut temp,
        target,
        replaced,
        owner,
    } = received;
    let fail = |e: io::Error| io_error(&target.display().to_string(), e);
    // Owner first: changing it clears the setuid and setgid bits.
    let (uid, gid) = match &replaced {
        Some(replaced) => (replaced.uid(), replaced.gid()),
        None => (owner.uid, owner.gid),
    };
    fchown(&temp.file, Some(uid), Some(gid)).map_err(fail)?;
    let mode = mode
        .or(replaced.as_ref().map(|metadata| metadata.mode() & 0o7777))
        .unwrap_or(NEW_FILE_MODE);
    temp.file
        .set_permissions(fs::Permissions::from_mode(mode))
        .map_err(fail)?;
    temp.file.sync_all().map_err(fail)?;
    fs::rename(&temp.path, &target).map_err(fail)?;
    temp.placed = true;
    // The rename, on disk too.
    let dir = target.parent().unwrap_or(Path::new("/"));
    File::open(dir)
        .and_then(|dir| dir.sync_all())
        .map_err(fail)?;
    temp.file
        .metadata()
        .map(|metadata| info(&metadata))
        .map_err(fail)
}

/// Where a file written to `path` goes: the file a symlink there names, or
/// `path` when nothing is there yet.
fn target_of(path: &str) -> Result<PathBuf, ErrorReply> {
    match fs::canonicalize(path) {
        Ok(target) => Ok(target),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(PathBuf::from(path)),
        Err(e) => Err(io_error(path, e)),
    }
}

/// Read and drop the rest of a file's bytes, to its end frame or the end of
/// the call.
fn skip_rest(input: &mut impl Read) {
    while let Ok(Some(frame)) = proto::read_frame(input) {
        if frame.kind == FrameKind::End {
            break;
        }
    }
}

/// A file being written, removed unless it was put in place.
struct Temp {
    path: PathBuf,
    file: File,
    placed: bool,
}

impl Drop for Temp {
    fn drop(&mut self) {
        if !self.placed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn info(metadata: &fs::Metadata) -> FileInfo {
    let kind = if metadata.is_file() {
        FileKind::File
    } else if metadata.is_dir() {
        FileKind::Directory
    } else {
        FileKind::Other
    };
    FileInfo {
        kind,
        size: metadata.len(),
        mode: metadata.mode() & 0o7777,
        modified_ms: metadata
            .modified()
            .ok()
            .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |since| since.as_millis() as u64),
    }
}

fn invalid(message: impl Into<String>) -> ErrorReply {
    ErrorReply {
        kind: Kind::Invalid,
        message: message.into(),
    }
}

fn refused(message: String) -> ErrorReply {
    ErrorReply {
        kind: Kind::Refused,
        message,
    }
}

/// What a failed file operation on `path` tells the caller.
fn io_error(path: &str, e: io::Error) -> ErrorReply {
    let kind = match e.raw_os_error() {
        Some(libc::ENOENT) => Kind::NotFound,
        Some(libc::ENAMETOOLONG | libc::ELOOP) => Kind::Invalid,
        Some(
            libc::EACCES
            | libc::EPERM
            | libc::EROFS
            | libc::ENOSPC
            | libc::EDQUOT
            | libc::EFBIG
            | libc::EISDIR
            | libc::ENOTDIR
            | libc::EEXIST
            | libc::ETXTBSY,
        ) => Kind::Refused,
        _ => Kind::Internal,
    };
    ErrorReply {
        kind,
        message: format!("{path}: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::os::unix::fs::symlink;

    use guest_protocol::{WriteFile, encode_frame};

    use super::*;
    use crate::processes::tests::{own_user, tempdir};

    /// A file's bytes as a caller sends them: data frames, then, if `end`,
    /// the end frame.
    fn upload(bytes: &[u8], end: bool) -> Vec<u8> {
        let mut frames = Vec::new();
        proto::write_data(&mut frames, bytes).unwrap();
        if end {
            frames.extend(encode_frame(FrameKind::End, b""));
        }
        frames
    }

    fn answer(mut out: &[u8]) -> Frame {
        let frame = proto::read_frame(&mut out).unwrap().unwrap();
        assert!(out.is_empty(), "more than one frame");
        frame
    }

    fn write_to(path: &Path, mode: Option<u32>, input: &[u8]) -> Frame {
        let mut out = Vec::new();
        write(
            &WriteFile {
                path: path.display().to_string(),
                mode,
            },
            &own_user(),
            &mut Cursor::new(input),
            &mut out,
        );
        answer(&out)
    }

    fn error_kind(frame: &Frame) -> Kind {
        assert_eq!(frame.kind, FrameKind::Error);
        serde_json::from_slice::<ErrorReply>(&frame.payload)
            .unwrap()
            .kind
    }

    #[test]
    fn a_file_whose_bytes_stop_short_leaves_the_path_as_it_was() {
        let dir = tempdir::Dir::new();
        let path = dir.path().join("notes.txt");
        fs::write(&path, "before").unwrap();

        let frame = write_to(&path, None, &upload(b"half of the new", false));
        assert_eq!(error_kind(&frame), Kind::Invalid);
        assert_eq!(fs::read_to_string(&path).unwrap(), "before");
        // No temporary file is left beside it.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_replaced_file_keeps_its_mode_unless_given_one() {
        let dir = tempdir::Dir::new();
        let path = dir.path().join("run.sh");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();

        let frame = write_to(&path, None, &upload(b"#!/bin/sh\n", true));
        let info: FileInfo = serde_json::from_slice(&frame.payload).unwrap();
        assert_eq!(
            (info.kind, info.size, info.mode),
            (FileKind::File, 10, 0o700)
        );
        assert_eq!(fs::read(&path).unwrap(), b"#!/bin/sh\n");

        write_to(&path, Some(0o640), &upload(b"", true));
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o640);
        let new = dir.path().join("new");
        write_to(&new, None, &upload(b"x", true));
        assert_eq!(fs::metadata(&new).unwrap().mode() & 0o7777, NEW_FILE_MODE);
    }

    #[test]
    fn a_file_written_through_a_symlink_replaces_what_it_names() {
        let dir = tempdir::Dir::new();
        let target = dir.path().join("real.conf");
        let link = dir.path().join("link.conf");
        fs::write(&target, "old").unwrap();
        symlink(&target, &link).unwrap();

        write_to(&link, None, &upload(b"new", true));
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn a_directory_is_refused_and_the_bytes_sent_for_it_are_skipped() {
        let dir = tempdir::Dir::new();
        let input = upload(&[7; 3 * proto::MAX_DATA_FRAME], true);
        let mut cursor = Cursor::new(&input[..]);
        let mut out = Vec::new();
        write(
            &WriteFile {
                path: dir.path().display().to_string(),
                mode: None,
            },
            &own_user(),
            &mut cursor,
            &mut out,
        );
        assert_eq!(error_kind(&answer(&out)), Kind::Refused);
        assert_eq!(cursor.position(), input.len() as u64);
    }

    #[test]
    fn files_are_read_to_their_end_and_only_regular_ones() {
        // /proc's files say they are empty.
        assert_eq!(fs::metadata("/proc/self/status").unwrap().len(), 0);
        let mut out = Vec::new();
        read("/proc/self/status", &mut out).unwrap();
        let mut frames = &out[..];
        let mut bytes = Vec::new();
        while let Some(frame) = proto::read_frame(&mut frames).unwrap() {
            if frame.kind == FrameKind::Data {
                bytes.extend(frame.payload);
            }
        }
        assert!(String::from_utf8(bytes).unwrap().contains("Pid:"));

        let refused = read("/proc", &mut Vec::new()).unwrap_err();
        assert_eq!(refused.kind, Kind::Refused);
        let missing = read("/proc/no-such-file", &mut Vec::new()).unwrap_err();
        assert_eq!(missing.kind, Kind::NotFound);
        assert_eq!(stat("/proc").unwrap().kind, FileKind::Directory);
        assert_eq!(stat("proc").unwrap_err().kind, Kind::Invalid);
    }
}
