use super::StorageBackend;

pub struct NfsBackend;

/// Validate an NFS URL of the form `host:/path`.
///
/// Rejects blank values, missing colon-slash separator, and shell-injectable
/// characters that have no place in a hostname or export path.
fn validate_nfs_url(url: &str) -> anyhow::Result<()> {
    let (host, path) = url
        .split_once(':')
        .ok_or_else(|| anyhow::anyhow!("Invalid NFS URL {url:?}: expected 'host:/path'"))?;

    if host.is_empty() {
        anyhow::bail!("Invalid NFS URL {url:?}: host is empty");
    }
    if !path.starts_with('/') {
        anyhow::bail!("Invalid NFS URL {url:?}: path must start with '/'");
    }

    let bad = |c: char| matches!(c, '\0' | '\n' | '\r' | ';' | '&' | '|' | '`' | '$' | '\\');
    if host.chars().any(bad) || path.chars().any(bad) {
        anyhow::bail!("Invalid NFS URL {url:?}: contains illegal characters");
    }

    Ok(())
}

#[tonic::async_trait]
impl StorageBackend for NfsBackend {
    async fn attach(&self, pool_id: &str, config_json: &str) -> anyhow::Result<String> {
        let cfg: serde_json::Value = serde_json::from_str(config_json)
            .map_err(|e| anyhow::anyhow!("Invalid NFS pool config JSON: {}", e))?;

        let url = cfg
            .get("url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("NFS pool config missing 'url' field"))?;

        validate_nfs_url(url)?;

        let mount_point = format!("/var/lib/qarax/pools/{}", pool_id);
        tokio::fs::create_dir_all(&mount_point).await?;

        // NFSv4, whose server holds the locks Cloud Hypervisor takes on disk
        // images for as long as the host renews its lease: they keep a VM
        // from starting on two hosts at once (see `super::lease`). NFSv3's
        // locks need a lock daemon on both ends and outlive a dead host.
        let output = tokio::process::Command::new("mount")
            .args(["-t", "nfs", "-o", "vers=4", url, &mount_point])
            .output()
            .await?;

        if output.status.success() {
            Ok(format!("NFS {} mounted at {}", url, mount_point))
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(anyhow::anyhow!("mount failed: {}", stderr.trim()))
        }
    }

    async fn detach(&self, pool_id: &str, _config_json: &str) -> anyhow::Result<()> {
        let mount_point = format!("/var/lib/qarax/pools/{}", pool_id);

        let output = tokio::process::Command::new("umount")
            .arg(&mount_point)
            .output()
            .await?;

        if output.status.success() {
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(anyhow::anyhow!("umount failed: {}", stderr.trim()))
        }
    }
}
