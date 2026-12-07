//! The commands for the files in a guest, which `qarax vm` and
//! `qarax sandbox` share.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use clap::Subcommand;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

use qarax_api::files::FileInfo;

use crate::{
    client::{Call, Client},
    output::{OutputFormat, emit},
};

/// How much of a local file one chunk of an upload carries.
const CHUNK: usize = 256 * 1024;

#[derive(Subcommand)]
pub enum FileCommand {
    /// Copy a file into or out of its guest
    ///
    /// One of SRC and DST is NAME:PATH, the file at the absolute PATH in the
    /// guest of NAME (its name or ID); the other is a local path, or - for
    /// standard input or output (start a local path that has a colon with ./).
    /// A guest PATH that ends with / is a directory, into which a file goes
    /// under its own name, as it does into a local DST that is a directory.
    /// The copy replaces what is at DST only once all of it has arrived, and
    /// keeps the file's mode.
    Cp {
        /// NAME:PATH, a local file, or -
        src: String,
        /// NAME:PATH, a local path, or -
        dst: String,
    },
}

impl FileCommand {
    /// The copy its arguments ask for.
    pub fn copy(&self) -> anyhow::Result<Copy> {
        match self {
            FileCommand::Cp { src, dst } => Copy::parse(src, dst),
        }
    }
}

/// A copy into or out of a guest.
#[derive(Debug, PartialEq)]
pub struct Copy {
    /// The VM or sandbox, by its name or ID.
    pub target: String,
    direction: Direction,
}

#[derive(Debug, PartialEq)]
enum Direction {
    In { from: Local, to: String },
    Out { from: String, to: Local },
}

#[derive(Debug, PartialEq)]
enum Local {
    /// Standard input or output.
    Stdio,
    Path(PathBuf),
}

impl Copy {
    fn parse(src: &str, dst: &str) -> anyhow::Result<Copy> {
        let local = |arg: &str| {
            if arg == "-" {
                Local::Stdio
            } else {
                Local::Path(PathBuf::from(arg))
            }
        };
        let (target, direction) = match (guest_file(src)?, guest_file(dst)?) {
            (None, Some((target, to))) => (
                target,
                Direction::In {
                    from: local(src),
                    to,
                },
            ),
            (Some((target, from)), None) => (
                target,
                Direction::Out {
                    from,
                    to: local(dst),
                },
            ),
            (Some(_), Some(_)) => bail!("SRC and DST are both in a guest: copy one way at a time"),
            (None, None) => bail!("neither SRC nor DST is in a guest: give one as NAME:PATH"),
        };
        Ok(Copy { target, direction })
    }
}

/// The guest and path of `arg`, if it is NAME:PATH rather than a local path.
fn guest_file(arg: &str) -> anyhow::Result<Option<(String, String)>> {
    if arg.starts_with(['/', '.']) {
        return Ok(None);
    }
    let Some((name, path)) = arg.split_once(':') else {
        return Ok(None);
    };
    if name.is_empty() {
        bail!("{arg:?} names no VM or sandbox before its colon");
    }
    if !path.starts_with('/') {
        bail!("{arg:?}: the path in the guest must be absolute");
    }
    Ok(Some((name.to_string(), path.to_string())))
}

/// Make `copy` with the guest whose API path is `base`.
pub async fn run(
    client: &Client,
    base: &str,
    copy: Copy,
    output: OutputFormat,
) -> anyhow::Result<()> {
    match copy.direction {
        Direction::In { from, to } => copy_in(client, base, from, to, output).await,
        Direction::Out { from, to } => copy_out(client, base, &from, to, output).await,
    }
}

async fn copy_in(
    client: &Client,
    base: &str,
    from: Local,
    to: String,
    output: OutputFormat,
) -> anyhow::Result<()> {
    let (body, mode, name) = match &from {
        Local::Stdio => (body_of(tokio::io::stdin()), None, None),
        Local::Path(path) => {
            let file = tokio::fs::File::open(path)
                .await
                .with_context(|| format!("opening {}", path.display()))?;
            let metadata = file.metadata().await?;
            if !metadata.is_file() {
                bail!("{} is not a file", path.display());
            }
            (
                body_of(file),
                Some(metadata.permissions().mode() & 0o7777),
                path.file_name(),
            )
        }
    };
    let to = if to.ends_with('/') {
        let name =
            name.with_context(|| format!("name the file in {to} to write standard input to"))?;
        format!("{to}{}", name.to_string_lossy())
    } else {
        to
    };
    let info: FileInfo = client
        .put(&format!("{base}/files"))
        .query(&[
            ("path", Some(to.clone())),
            ("mode", mode.map(|mode| format!("{mode:o}"))),
        ])
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .body(body)
        .fetch()
        .await?;
    match output {
        OutputFormat::Table => {
            println!("Wrote {to} ({} bytes, mode {})", info.size, info.mode);
            Ok(())
        }
        OutputFormat::Json | OutputFormat::Yaml => emit(&info, output),
    }
}

/// A request body that streams `reader`.
fn body_of(reader: impl AsyncRead + Send + Unpin + 'static) -> reqwest::Body {
    let chunks = futures_util::stream::unfold(Some(reader), |reader| async move {
        let mut reader = reader?;
        let mut buf = vec![0; CHUNK];
        match reader.read(&mut buf).await {
            Ok(0) => None,
            Ok(len) => {
                buf.truncate(len);
                Some((Ok(buf), Some(reader)))
            }
            Err(e) => Some((Err(e), None)),
        }
    });
    reqwest::Body::wrap_stream(chunks)
}

async fn copy_out(
    client: &Client,
    base: &str,
    from: &str,
    to: Local,
    output: OutputFormat,
) -> anyhow::Result<()> {
    let mut response = client
        .get(&format!("{base}/files"))
        .query(&[("path", from)])
        .call()
        .await?;
    let path = match to {
        Local::Stdio => {
            let mut stdout = tokio::io::stdout();
            while let Some(chunk) = response
                .chunk()
                .await
                .with_context(|| format!("reading {from}"))?
            {
                stdout.write_all(&chunk).await?;
            }
            stdout.flush().await?;
            return Ok(());
        }
        Local::Path(path) if path.is_dir() => {
            let name = Path::new(from)
                .file_name()
                .with_context(|| format!("{from} names no file"))?;
            path.join(name)
        }
        Local::Path(path) => path,
    };
    let mode = response
        .headers()
        .get("x-qarax-file-mode")
        .and_then(|mode| mode.to_str().ok())
        .and_then(|mode| u32::from_str_radix(mode, 8).ok())
        .context("the response does not say the file's mode")?;
    let name = path
        .file_name()
        .with_context(|| format!("{} names no file", path.display()))?;
    // Beside the file, then in its place once all of it has arrived.
    let part = path.with_file_name(format!(".{}.qarax-part", name.to_string_lossy()));
    let size = match save(&mut response, &part, mode).await {
        Ok(size) => size,
        Err(e) => {
            let _ = tokio::fs::remove_file(&part).await;
            return Err(e.context(format!("copying {from} to {}", path.display())));
        }
    };
    tokio::fs::rename(&part, &path)
        .await
        .with_context(|| format!("moving the copy to {}", path.display()))?;
    match output {
        OutputFormat::Table => {
            println!("Wrote {} ({size} bytes, mode {mode:04o})", path.display());
            Ok(())
        }
        OutputFormat::Json | OutputFormat::Yaml => emit(
            &serde_json::json!({ "path": path, "size": size, "mode": format!("{mode:04o}") }),
            output,
        ),
    }
}

/// Write the response's body to `path`, with `mode`, and return its size.
async fn save(response: &mut reqwest::Response, path: &Path, mode: u32) -> anyhow::Result<u64> {
    let mut file = tokio::fs::File::create(path).await?;
    let mut size = 0;
    while let Some(chunk) = response.chunk().await? {
        file.write_all(&chunk).await?;
        size += chunk.len() as u64;
    }
    file.flush().await?;
    file.set_permissions(std::fs::Permissions::from_mode(mode))
        .await?;
    Ok(size)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn into(target: &str, from: Local, to: &str) -> Copy {
        Copy {
            target: target.into(),
            direction: Direction::In {
                from,
                to: to.into(),
            },
        }
    }

    #[test]
    fn one_side_of_a_copy_is_in_a_guest() {
        assert_eq!(
            Copy::parse("main.py", "box:/work/main.py").unwrap(),
            into("box", Local::Path("main.py".into()), "/work/main.py")
        );
        assert_eq!(
            Copy::parse("-", "box:/work/").unwrap(),
            into("box", Local::Stdio, "/work/")
        );
        assert_eq!(
            Copy::parse("box:/var/log/app.log", ".").unwrap(),
            Copy {
                target: "box".into(),
                direction: Direction::Out {
                    from: "/var/log/app.log".into(),
                    to: Local::Path(".".into()),
                },
            }
        );
        // A local path with a colon starts with ./ or /.
        assert_eq!(
            Copy::parse("./a:b", "box:/a").unwrap(),
            into("box", Local::Path("./a:b".into()), "/a")
        );

        for (src, dst) in [
            ("a:/x", "b:/y"),
            ("a.txt", "b.txt"),
            ("a.txt", "box:relative"),
            ("a.txt", ":/x"),
        ] {
            assert!(Copy::parse(src, dst).is_err(), "{src} {dst}");
        }
    }
}
