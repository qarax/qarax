//! The CLI's settings, which `qarax configure` saves in
//! `~/.config/qarax/config.toml` (under `$XDG_CONFIG_HOME` if it's set), on
//! macOS too.

use std::path::{Path, PathBuf};

use anyhow::Context;
use etcetera::{BaseStrategy, choose_base_strategy};
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct Config {
    pub server: Option<String>,
    pub token: Option<String>,
}

/// Where the settings are kept: nowhere without a home directory.
pub fn path() -> Option<PathBuf> {
    let base = choose_base_strategy().ok()?;
    Some(base.config_dir().join("qarax").join("config.toml"))
}

pub fn load() -> anyhow::Result<Config> {
    match path() {
        Some(path) => load_from(&path),
        None => Ok(Config::default()),
    }
}

/// The settings saved in `path`: none when there is no file there, and an
/// error when the file can't be read.
pub fn load_from(path: &Path) -> anyhow::Result<Config> {
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    toml::from_str(&contents).with_context(|| format!("reading {}", path.display()))
}

pub fn save_to(path: &Path, config: &Config) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    std::fs::write(path, toml::to_string_pretty(config)?)
        .with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn reads_and_writes_the_on_disk_format() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");

        // Files written by `qarax configure` use these keys.
        fs::write(
            &path,
            "server = \"http://example.com:8000\"\ntoken = \"secret-token\"\n",
        )
        .unwrap();
        let loaded = load_from(&path).unwrap();
        assert_eq!(loaded.server.as_deref(), Some("http://example.com:8000"));
        assert_eq!(loaded.token.as_deref(), Some("secret-token"));

        save_to(&path, &loaded).unwrap();
        let written: toml::Table = toml::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written["server"].as_str(), Some("http://example.com:8000"));
        assert_eq!(written["token"].as_str(), Some("secret-token"));
    }

    #[test]
    fn nothing_saved_without_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = load_from(&dir.path().join("nonexistent.toml")).unwrap();
        assert!(cfg.server.is_none());
    }

    #[test]
    fn an_invalid_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "not [ valid toml !!!").unwrap();

        let error = load_from(&path).unwrap_err();
        assert!(format!("{error:#}").contains("config.toml"), "{error:#}");
    }

    #[test]
    fn creates_parent_directories() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a").join("b").join("config.toml");

        let cfg = Config {
            server: Some("http://example.com".to_string()),
            token: None,
        };
        save_to(&path, &cfg).unwrap();
        assert!(path.exists());
    }
}
