//! BLOCK pools: iSCSI targets and NVMe/TCP subsystems, whose disks the host's
//! kernel opens. The control plane names a VM's disk by the device's link
//! ([`BlockPoolConfig::device`]).

use std::io;
use std::net::SocketAddr;
use std::path::Path;

use anyhow::Context;
use common::block_pool::BlockPoolConfig;
use sha2::{Digest, Sha256};
use tokio::process::Command;
use tokio::task::spawn_blocking;
use tracing::warn;

use super::StorageBackend;

pub struct BlockBackend;

#[tonic::async_trait]
impl StorageBackend for BlockBackend {
    async fn attach(&self, _pool_id: &str, config_json: &str) -> anyhow::Result<String> {
        match parse(config_json)? {
            BlockPoolConfig::Iscsi { portal, iqn } => {
                iscsi_login(&portal.to_string(), &iqn).await?;
                Ok(format!("iSCSI target {iqn} @ {portal} attached"))
            }
            BlockPoolConfig::NvmeTcp { portal, nqn } => {
                let subsystem = nqn.clone();
                let host = spawn_blocking(move || nvme_connect(portal, &subsystem)).await??;
                Ok(format!(
                    "NVMe subsystem {nqn} @ {portal} attached, as {host}"
                ))
            }
        }
    }

    async fn detach(&self, _pool_id: &str, config_json: &str) -> anyhow::Result<()> {
        match parse(config_json)? {
            BlockPoolConfig::Iscsi { portal, iqn } => iscsi_logout(&portal.to_string(), &iqn).await,
            BlockPoolConfig::NvmeTcp { portal, nqn } => {
                let controllers = Path::new("/sys/class/nvme");
                spawn_blocking(move || nvme_disconnect(controllers, portal, &nqn)).await??;
                Ok(())
            }
        }
    }
}

fn parse(config_json: &str) -> anyhow::Result<BlockPoolConfig> {
    serde_json::from_str(config_json).context("invalid BLOCK pool config")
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

async fn iscsi_logged_in(iqn: &str) -> bool {
    let sessions = run_iscsiadm(&["-m", "session"]).await.unwrap_or_default();
    sessions
        .lines()
        .any(|line| line.split_whitespace().any(|token| token == iqn))
}

async fn iscsi_login(portal: &str, iqn: &str) -> anyhow::Result<()> {
    // Discover targets on the portal. This is idempotent.
    if let Err(e) = run_iscsiadm(&["-m", "discovery", "-t", "sendtargets", "-p", portal]).await {
        warn!(error = %e, portal, "iscsiadm discovery failed");
        return Err(e);
    }
    // Already-logged-in returns non-zero on some versions, so check for an
    // existing session first.
    if !iscsi_logged_in(iqn).await {
        run_iscsiadm(&["-m", "node", "-T", iqn, "-p", portal, "--login"]).await?;
    }
    Ok(())
}

async fn iscsi_logout(portal: &str, iqn: &str) -> anyhow::Result<()> {
    if iscsi_logged_in(iqn).await {
        run_iscsiadm(&["-m", "node", "-T", iqn, "-p", portal, "--logout"]).await?;
    }
    Ok(())
}

/// Connect to the subsystem `nqn` at `portal`, as `nvme connect` does. Returns
/// the NQN this host has to it.
fn nvme_connect(portal: SocketAddr, nqn: &str) -> anyhow::Result<String> {
    const FABRICS: &str = "/dev/nvme-fabrics";
    let machine_id = std::fs::read_to_string("/etc/machine-id").context("/etc/machine-id")?;
    let host = nvme_host_id(machine_id.trim());
    let host_nqn = format!("nqn.2014-08.org.nvmexpress:uuid:{host}");
    let options = nvme_options(portal, nqn, &host_nqn, host);
    let mut fabrics = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(FABRICS)
        .with_context(|| format!("{FABRICS} (is nvme_tcp loaded?)"))?;
    match io::Write::write_all(&mut fabrics, options.as_bytes()) {
        // This host is connected to it at that portal.
        Err(e) if e.raw_os_error() == Some(libc::EALREADY) => Ok(host_nqn),
        Err(e) => Err(e).with_context(|| {
            format!("connecting to NVMe subsystem {nqn} at {portal} as {host_nqn} (the kernel log may say more)")
        }),
        Ok(()) => Ok(host_nqn),
    }
}

/// This host's ID to NVMe targets, which can list the hosts they let in: the
/// same after a reboot, where the kernel would make up another. It doesn't give
/// the machine ID away, which machine-id(5) asks for.
fn nvme_host_id(machine_id: &str) -> uuid::Uuid {
    let digest = Sha256::digest(format!("qarax nvme host {machine_id}"));
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    uuid::Builder::from_random_bytes(bytes).into_uuid()
}

/// What to write to /dev/nvme-fabrics to connect. A target that goes away is
/// tried again for as long as it takes, the guests' I/O waiting: by default the
/// kernel gives up after 10 minutes and removes the disks, for good.
fn nvme_options(portal: SocketAddr, nqn: &str, host_nqn: &str, host: uuid::Uuid) -> String {
    let (ip, port) = (portal.ip(), portal.port());
    format!(
        "transport=tcp,traddr={ip},trsvcid={port},nqn={nqn},hostnqn={host_nqn},hostid={host},ctrl_loss_tmo=-1"
    )
}

/// Disconnect from the subsystem `nqn` at `portal`, if this host is connected to
/// it. `controllers` is /sys/class/nvme, which has the host's own disks too.
fn nvme_disconnect(controllers: &Path, portal: SocketAddr, nqn: &str) -> io::Result<()> {
    let at = [
        format!("traddr={}", portal.ip()),
        format!("trsvcid={}", portal.port()),
    ];
    let entries = match std::fs::read_dir(controllers) {
        // No NVMe driver is loaded.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let controller = entry?.path();
        // One that went away since it was listed has no attributes.
        let read =
            |attribute| std::fs::read_to_string(controller.join(attribute)).unwrap_or_default();
        let address = read("address");
        let is_at = |part: &String| address.trim().split(',').any(|has| has == part);
        if read("transport").trim() == "tcp"
            && read("subsysnqn").trim() == nqn
            && at.iter().all(is_at)
        {
            std::fs::write(controller.join("delete_controller"), "1")?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_connects_under_an_id_of_its_own() {
        let host = nvme_host_id("0123456789abcdef0123456789abcdef");
        assert_eq!(host, nvme_host_id("0123456789abcdef0123456789abcdef"));
        assert_ne!(host, nvme_host_id("1123456789abcdef0123456789abcdef"));
        assert_eq!(
            nvme_options("[fd00::5]:4420".parse().unwrap(), "nqn.x", "nqn.host", host),
            format!(
                "transport=tcp,traddr=fd00::5,trsvcid=4420,nqn=nqn.x,hostnqn=nqn.host,hostid={host},ctrl_loss_tmo=-1"
            )
        );
    }

    #[test]
    fn disconnecting_leaves_other_controllers_alone() {
        let sys = tempfile::tempdir().unwrap();
        let controllers = [
            ("nvme0", "pcie", "nqn.x", "0000:06:00.0", false),
            (
                "nvme1",
                "tcp",
                "nqn.x",
                "traddr=10.0.0.5,trsvcid=4420,src_addr=10.0.0.9",
                true,
            ),
            (
                "nvme2",
                "tcp",
                "nqn.other",
                "traddr=10.0.0.5,trsvcid=4420",
                false,
            ),
            (
                "nvme3",
                "tcp",
                "nqn.x",
                "traddr=10.0.0.55,trsvcid=4420",
                false,
            ),
            (
                "nvme4",
                "tcp",
                "nqn.x",
                "traddr=10.0.0.5,trsvcid=44201",
                false,
            ),
        ];
        for (name, transport, nqn, address, _) in controllers {
            let controller = sys.path().join(name);
            std::fs::create_dir(&controller).unwrap();
            for (attribute, value) in [
                ("transport", transport),
                ("subsysnqn", nqn),
                ("address", address),
            ] {
                std::fs::write(controller.join(attribute), format!("{value}\n")).unwrap();
            }
        }

        nvme_disconnect(sys.path(), "10.0.0.5:4420".parse().unwrap(), "nqn.x").unwrap();

        for (name, .., deleted) in controllers {
            let delete = sys.path().join(name).join("delete_controller");
            assert_eq!(delete.exists(), deleted, "{name}");
        }
    }
}
