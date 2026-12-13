use std::env;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, anyhow, bail};

pub fn repo_root() -> PathBuf {
    if let Ok(cwd) = env::current_dir() {
        for ancestor in cwd.ancestors() {
            if ancestor.join("Cargo.toml").is_file()
                && ancestor.join("versions/verify.env").is_file()
            {
                return ancestor.to_path_buf();
            }
        }
    }
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask crate lives directly under repo root")
        .to_path_buf()
}

/// Returns a `--target` override when the workspace default (`x86_64-unknown-linux-musl`)
/// cannot link on the host (macOS), or when `QARAX_CARGO_TARGET` is explicitly set.
pub fn cargo_target_override() -> Result<Option<String>> {
    if let Ok(explicit) = env::var("QARAX_CARGO_TARGET") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return Ok(Some(trimmed.to_string()));
        }
    }
    if cfg!(target_os = "macos") {
        let out = capture(Command::new("rustc").arg("-vV"))?;
        for line in out.lines() {
            if let Some(host) = line.strip_prefix("host:") {
                return Ok(Some(host.trim().to_string()));
            }
        }
        bail!("could not determine host target from `rustc -vV`");
    }
    Ok(None)
}

pub fn apply_cargo_target(cmd: &mut Command, target: Option<&str>) {
    if let Some(t) = target {
        cmd.args(["--target", t]);
    }
}

pub fn format_command(cmd: &Command) -> String {
    let mut parts = vec![cmd.get_program().to_string_lossy().into_owned()];
    for arg in cmd.get_args() {
        let s = arg.to_string_lossy();
        if s.contains(' ') || s.is_empty() {
            parts.push(format!("{s:?}"));
        } else {
            parts.push(s.into_owned());
        }
    }
    parts.join(" ")
}

pub fn run(cmd: &mut Command) -> Result<()> {
    eprintln!("$ {}", format_command(cmd));
    let status = cmd
        .status()
        .with_context(|| format!("failed to spawn `{}`", cmd.get_program().to_string_lossy()))?;
    if !status.success() {
        bail!("command failed with {}: {}", status, format_command(cmd));
    }
    Ok(())
}

pub fn capture(cmd: &mut Command) -> Result<String> {
    let out = cmd
        .output()
        .with_context(|| format!("failed to spawn `{}`", cmd.get_program().to_string_lossy()))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!(
            "command failed with {}: {}\n{}",
            out.status,
            format_command(cmd),
            stderr.trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn command_exists(program: &str) -> bool {
    let path_var = match env::var_os("PATH") {
        Some(v) => v,
        None => return false,
    };
    env::split_paths(&path_var).any(|dir| {
        let candidate = dir.join(program);
        candidate.is_file()
    })
}

pub fn require_tool(program: &str, install_hint: &str) -> Result<()> {
    if !command_exists(program) {
        bail!("required tool `{program}` not found on PATH ({install_hint})");
    }
    Ok(())
}

/// Detects a working container engine (`docker` or `podman`), honoring `CONTAINER_ENGINE`.
pub fn detect_container_engine() -> Result<String> {
    if let Ok(engine) = env::var("CONTAINER_ENGINE") {
        let trimmed = engine.trim();
        if !trimmed.is_empty() {
            require_tool(trimmed, "set CONTAINER_ENGINE to docker or podman")?;
            return Ok(trimmed.to_string());
        }
    }
    for candidate in ["docker", "podman"] {
        if !command_exists(candidate) {
            continue;
        }
        let ok = Command::new(candidate)
            .arg("info")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            return Ok(candidate.to_string());
        }
    }
    Err(anyhow!(
        "no usable container engine found (tried `docker` and `podman`); start Docker/Podman, set CONTAINER_ENGINE, or pass --use-existing-db"
    ))
}

/// The first `MAJOR.MINOR[.PATCH]` in `text`. A part's own suffix (`4-12-gabcd`,
/// `4-dirty`) is ignored, so versions built from a git checkout parse too.
pub fn parse_version_tuple(text: &str) -> Option<(u32, u32, u32)> {
    text.split_whitespace().find_map(|token| {
        let mut parts = token.trim_start_matches('v').split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = leading_number(parts.next()?)?;
        let patch = parts.next().map_or(Some(0), leading_number)?;
        Some((major, minor, patch))
    })
}

fn leading_number(part: &str) -> Option<u32> {
    let digits = part
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(part.len());
    part[..digits].parse().ok()
}

pub fn check_mkfs_erofs(min_version: &str) -> Result<()> {
    let required = parse_version_tuple(min_version)
        .ok_or_else(|| anyhow!("invalid EROFS_UTILS_VERSION {min_version:?}"))?;
    if !command_exists("mkfs.erofs") {
        bail!(
            "mkfs.erofs >= {min_version} is required by qarax-node's EROFS tests (see versions/node-artifacts.env)"
        );
    }
    let out = Command::new("mkfs.erofs")
        .arg("--version")
        .output()
        .context("running `mkfs.erofs --version`")?;
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let found = parse_version_tuple(&combined).ok_or_else(|| {
        anyhow!(
            "could not parse mkfs.erofs version from: {}",
            combined.trim()
        )
    })?;
    if found < required {
        bail!(
            "mkfs.erofs {}.{}.{} is too old: qarax-node's EROFS tests need >= {min_version} (see versions/node-artifacts.env)",
            found.0,
            found.1,
            found.2
        );
    }
    Ok(())
}

pub fn git_ls_shell_scripts(repo_root: &Path) -> Result<Vec<PathBuf>> {
    let out = capture(Command::new("git").current_dir(repo_root).args([
        "ls-files",
        "-z",
        "-co",
        "--exclude-standard",
        "*.sh",
    ]))?;
    let mut scripts = Vec::new();
    for entry in out.split('\0').filter(|s| !s.is_empty()) {
        let full = repo_root.join(entry);
        if full.is_file() {
            scripts.push(PathBuf::from(entry));
        }
    }
    scripts.sort();
    Ok(scripts)
}

pub fn command_in(program: impl AsRef<OsStr>, dir: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.current_dir(dir);
    cmd
}

#[cfg(test)]
mod tests {
    use super::parse_version_tuple;

    #[test]
    fn parses_erofs_and_semver_versions() {
        assert_eq!(
            parse_version_tuple("mkfs.erofs (erofs-utils) 1.9.4\n"),
            Some((1, 9, 4))
        );
        assert_eq!(parse_version_tuple("1.10"), Some((1, 10, 0)));
        assert_eq!(parse_version_tuple("v55.0"), Some((55, 0, 0)));
        assert!(parse_version_tuple("1.10.0") > parse_version_tuple("1.9.4"));
        // Built from a git checkout: erofs-utils' version script appends the commit.
        assert_eq!(
            parse_version_tuple("mkfs.erofs (erofs-utils) 1.9.4-12-gabcd123\n"),
            Some((1, 9, 4))
        );
        assert_eq!(parse_version_tuple("1.9.4-dirty"), Some((1, 9, 4)));
    }
}
