use tokio::process::Command;
use tracing::warn;

use super::StorageBackend;

/// Block (iSCSI) storage backend.
///
/// Pool config JSON: `{"portal": "host:port", "iqn": "iqn.2024-01.qarax:target0"}`.
///
/// `attach` runs `iscsiadm` discovery + login so that the kernel creates
/// `/dev/disk/by-path/ip-<portal>-iscsi-<iqn>-lun-<lun>` for every LUN
/// exported by the target; the control plane names a VM's disk by that path.
pub struct BlockBackend;

#[derive(serde::Deserialize, Debug)]
struct BlockPoolConfig {
    portal: String,
    iqn: String,
}

fn validate_portal(portal: &str) -> anyhow::Result<()> {
    if portal.is_empty() {
        anyhow::bail!("portal is empty");
    }
    // Whitelist: alphanumeric plus the chars needed for host:port and IPv6 brackets.
    if portal
        .chars()
        .any(|c| !c.is_alphanumeric() && !matches!(c, '.' | ':' | '-' | '[' | ']'))
    {
        anyhow::bail!("portal contains illegal characters: {portal:?}");
    }
    Ok(())
}

fn validate_iqn(iqn: &str) -> anyhow::Result<()> {
    if !iqn.starts_with("iqn.") {
        anyhow::bail!("iqn must start with 'iqn.': {iqn:?}");
    }
    // Whitelist: IQN format is iqn.yyyy-mm.authority:unique-name
    if iqn
        .chars()
        .any(|c| !c.is_alphanumeric() && !matches!(c, '.' | ':' | '-'))
    {
        anyhow::bail!("iqn contains illegal characters: {iqn:?}");
    }
    Ok(())
}

async fn run_iscsiadm(args: &[&str]) -> anyhow::Result<String> {
    let output = Command::new("iscsiadm").args(args).output().await?;
    if output.status.success() {
        Ok(String::from_utf8_lossy_owned(output.stdout))
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("iscsiadm {args:?} failed: {}", stderr.trim());
    }
}

#[tonic::async_trait]
impl StorageBackend for BlockBackend {
    async fn attach(&self, _pool_id: &str, config_json: &str) -> anyhow::Result<String> {
        let cfg: BlockPoolConfig = serde_json::from_str(config_json)
            .map_err(|e| anyhow::anyhow!("Invalid BLOCK pool config JSON: {e}"))?;

        validate_portal(&cfg.portal)?;
        validate_iqn(&cfg.iqn)?;

        // Discover targets on the portal. This is idempotent.
        if let Err(e) =
            run_iscsiadm(&["-m", "discovery", "-t", "sendtargets", "-p", &cfg.portal]).await
        {
            warn!(error = %e, portal = %cfg.portal, "iscsiadm discovery failed");
            return Err(e);
        }

        // Log in to the target. Already-logged-in returns non-zero on some
        // versions, so check for an existing session first.
        let sessions = run_iscsiadm(&["-m", "session"]).await.unwrap_or_default();
        let already_logged_in = sessions
            .lines()
            .any(|line| line.split_whitespace().any(|token| token == cfg.iqn));

        if !already_logged_in {
            run_iscsiadm(&["-m", "node", "-T", &cfg.iqn, "-p", &cfg.portal, "--login"]).await?;
        }

        Ok(format!(
            "iSCSI target {} @ {} attached",
            cfg.iqn, cfg.portal
        ))
    }

    async fn detach(&self, _pool_id: &str, config_json: &str) -> anyhow::Result<()> {
        let cfg: BlockPoolConfig = serde_json::from_str(config_json)
            .map_err(|e| anyhow::anyhow!("Invalid BLOCK pool config JSON: {e}"))?;

        validate_portal(&cfg.portal)?;
        validate_iqn(&cfg.iqn)?;

        let sessions = run_iscsiadm(&["-m", "session"]).await.unwrap_or_default();
        let logged_in = sessions
            .lines()
            .any(|line| line.split_whitespace().any(|token| token == cfg.iqn));

        if logged_in {
            run_iscsiadm(&["-m", "node", "-T", &cfg.iqn, "-p", &cfg.portal, "--logout"]).await?;
        }

        Ok(())
    }
}
