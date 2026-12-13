use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, anyhow};

/// The versions `cargo xtask verify` pins, read from `versions/` (whose files
/// Renovate's custom managers keep up to date).
#[derive(Debug, Clone)]
pub struct ArtifactManifest {
    pub erofs_utils_version: String,
    pub sqlx_cli_version: String,
    pub postgres_image: String,
}

impl ArtifactManifest {
    pub fn load(repo_root: &Path) -> Result<Self> {
        let versions = repo_root.join("versions");
        let node_artifacts = parse_env_file(&versions.join("node-artifacts.env"))?;
        let verify_env = parse_env_file(&versions.join("verify.env"))?;
        let postgres_version = require_key(&verify_env, "POSTGRES_VERSION", "versions/verify.env")?;

        Ok(Self {
            erofs_utils_version: require_key(
                &node_artifacts,
                "EROFS_UTILS_VERSION",
                "versions/node-artifacts.env",
            )?,
            sqlx_cli_version: require_key(&verify_env, "SQLX_CLI_VERSION", "versions/verify.env")?,
            // Fully qualified: Podman may refuse a short name without a TTY to ask on.
            postgres_image: format!("docker.io/library/postgres:{postgres_version}"),
        })
    }
}

fn parse_env_file(path: &Path) -> Result<BTreeMap<String, String>> {
    let raw = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let mut map = BTreeMap::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, val)) = trimmed.split_once('=') else {
            return Err(anyhow!(
                "{}:{}: expected KEY=VALUE, got {:?}",
                path.display(),
                idx + 1,
                trimmed
            ));
        };
        map.insert(
            key.trim().to_string(),
            val.trim().trim_matches('"').to_string(),
        );
    }
    Ok(map)
}

fn require_key(map: &BTreeMap<String, String>, key: &str, file: &str) -> Result<String> {
    map.get(key)
        .filter(|v| !v.is_empty())
        .cloned()
        .ok_or_else(|| anyhow!("{file} is missing required key {key}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::repo_root;

    #[test]
    fn loads_repo_versions_manifest() {
        let manifest = ArtifactManifest::load(&repo_root()).unwrap();
        assert!(!manifest.erofs_utils_version.is_empty());
        assert!(!manifest.sqlx_cli_version.is_empty());
        assert!(
            manifest
                .postgres_image
                .starts_with("docker.io/library/postgres:")
        );
    }
}
