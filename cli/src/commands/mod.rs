//! The subcommands, and what several share: sizes, key=value labels, changes
//! to a field, and the GPU and placement flags of VMs and instance types.

pub mod audit_log;
pub mod backup;
pub mod boot_source;
pub mod configure;
pub mod files;
pub mod hook;
pub mod host;
pub mod instance_type;
pub mod job;
pub mod journal;
pub mod network;
pub mod process;
pub mod security_group;
pub mod storage;
pub mod transfer;
pub mod vm;
pub mod vm_template;

use anyhow::Context;
use clap::Args;
use qarax_api::{vm_secrets::NewVmSecret, vms::PlacementPolicy};
use serde::Serialize;

/// A size in bytes, plain or with a unit: 10GiB, 20GB, 512MiB, 1073741824.
pub fn parse_size(s: &str) -> anyhow::Result<i64> {
    const UNITS: [(&str, u64); 6] = [
        ("GiB", 1 << 30),
        ("GB", 1_000_000_000),
        ("MiB", 1 << 20),
        ("MB", 1_000_000),
        ("KiB", 1 << 10),
        ("KB", 1000),
    ];
    let s = s.trim();
    let (number, unit) = UNITS
        .iter()
        .find_map(|&(suffix, unit)| Some((s.strip_suffix(suffix)?, unit)))
        .unwrap_or((s, 1));
    let number: u64 = number
        .trim()
        .parse()
        .with_context(|| format!("invalid size: {s}"))?;
    number
        .checked_mul(unit)
        .and_then(|bytes| i64::try_from(bytes).ok())
        .with_context(|| format!("size too large: {s}"))
}

/// A key=value label.
pub fn parse_label(s: &str) -> anyhow::Result<(String, String)> {
    let (key, value) = s
        .split_once('=')
        .with_context(|| format!("expected key=value, got '{s}'"))?;
    let (key, value) = (key.trim(), value.trim());
    anyhow::ensure!(!key.is_empty(), "label key cannot be empty");
    anyhow::ensure!(!value.is_empty(), "label value cannot be empty");
    Ok((key.to_string(), value.to_string()))
}

/// Parse a secret given as `NAME=REFERENCE@HOST[,HOST]`.
pub fn parse_secret(s: &str) -> anyhow::Result<NewVmSecret> {
    let (name, rest) = s
        .split_once('=')
        .with_context(|| format!("expected NAME=REFERENCE@HOST[,HOST], got '{s}'"))?;
    // A file's path can have an @ in it, and a hostname can't.
    let (credential_ref, hosts) = rest
        .rsplit_once('@')
        .with_context(|| format!("secret {name} names no hosts: end it with @HOST[,HOST]"))?;
    Ok(NewVmSecret {
        name: name.to_string(),
        credential_ref: credential_ref.to_string(),
        hosts: hosts.split(',').map(str::to_string).collect(),
    })
}

/// A change to a field: keep it, clear it, or set it.
pub enum Change<T> {
    Keep,
    Clear,
    Set(T),
}

impl<T> Change<T> {
    /// From the flag that sets the field and the one that clears it, which
    /// clap keeps from being given together.
    pub fn from_flags(set: Option<T>, clear: bool) -> Self {
        match (set, clear) {
            (Some(value), _) => Change::Set(value),
            (None, true) => Change::Clear,
            (None, false) => Change::Keep,
        }
    }

    /// The field after the change, from what it is now and what clearing it
    /// leaves.
    pub fn apply(self, current: T, cleared: T) -> T {
        match self {
            Change::Keep => current,
            Change::Clear => cleared,
            Change::Set(value) => value,
        }
    }

    /// The change as a field of a merge patch: absent, null, or the value.
    pub fn patch(self) -> Option<Option<T>> {
        match self {
            Change::Keep => None,
            Change::Clear => Some(None),
            Change::Set(value) => Some(Some(value)),
        }
    }
}

/// The GPUs a VM asks for, which schedules it on a host that has them: an
/// `accelerator_config` as the API takes it. Flattened as an `Option`, it is
/// none without any of its flags; with any, `--gpu-count` is required.
#[derive(Args, Serialize)]
pub struct Gpus {
    /// Number of GPUs to request (enables GPU-aware scheduling)
    #[arg(long = "gpu-count", required = false)]
    gpu_count: i32,
    /// Filter GPUs by vendor (e.g. "nvidia")
    #[arg(long, requires = "gpu_count")]
    gpu_vendor: Option<String>,
    /// Filter GPUs by model (e.g. "NVIDIA A100")
    #[arg(long, requires = "gpu_count")]
    gpu_model: Option<String>,
    /// Minimum GPU VRAM (e.g. 16GiB, or bytes)
    #[arg(long = "min-vram", value_parser = parse_size, requires = "gpu_count")]
    min_vram_bytes: Option<i64>,
    /// Pin the VM to the NUMA node local to its GPUs (default: true)
    #[arg(long, requires = "gpu_count")]
    #[serde(skip_serializing_if = "Option::is_none")]
    prefer_local_numa: Option<bool>,
}

/// Where the scheduler may place a VM.
#[derive(Args)]
pub struct Placement {
    /// Require a host from this reservation class
    #[arg(long)]
    reservation_class: Option<String>,
    /// Require a host label in key=value form. Repeat to require multiple labels.
    #[arg(long = "require-host-label", value_parser = parse_label)]
    required_host_labels: Vec<(String, String)>,
    /// Prefer hosts with this label set in key=value form. Repeat for multiple labels.
    #[arg(long = "prefer-host-label", value_parser = parse_label)]
    preferred_host_labels: Vec<(String, String)>,
    /// Prefer hosts already running VMs with this tag. Repeat to match a tag set.
    #[arg(long = "affinity-tag")]
    affinity_tags: Vec<String>,
    /// Exclude hosts already running VMs with this tag. Repeat to add more tags.
    #[arg(long = "anti-affinity-tag")]
    anti_affinity_tags: Vec<String>,
    /// Prefer hosts with fewer VMs carrying this tag. Repeat to match a tag set.
    #[arg(long = "spread-tag")]
    spread_tags: Vec<String>,
}

impl From<Placement> for PlacementPolicy {
    fn from(placement: Placement) -> Self {
        PlacementPolicy {
            reservation_class: placement.reservation_class,
            required_host_labels: placement.required_host_labels.into_iter().collect(),
            preferred_host_labels: placement.preferred_host_labels.into_iter().collect(),
            affinity_tags: placement.affinity_tags,
            anti_affinity_tags: placement.anti_affinity_tags,
            spread_tags: placement.spread_tags,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_secret, parse_size};

    #[test]
    fn sizes_are_bytes_or_have_a_unit() {
        for (size, bytes) in [
            ("1073741824", 1 << 30),
            ("2GiB", 2 << 30),
            ("2GB", 2_000_000_000),
            ("512MiB", 512 << 20),
            ("5MB", 5_000_000),
            ("4KiB", 4096),
            ("3KB", 3000),
        ] {
            assert_eq!(parse_size(size).unwrap(), bytes, "{size}");
        }
        for size in ["", "GiB", "1.5GiB", "-1", "10TiB", "99999999999GiB"] {
            assert!(parse_size(size).is_err(), "{size}");
        }
    }

    #[test]
    fn a_secret_ends_with_its_hosts() {
        let secret =
            parse_secret("KEY=file:///run/me@home/a=b@api.example.com,*.example.org").unwrap();
        assert_eq!(secret.name, "KEY");
        assert_eq!(secret.credential_ref, "file:///run/me@home/a=b");
        assert_eq!(secret.hosts, ["api.example.com", "*.example.org"]);
        for secret in ["KEY", "KEY=env://KEY"] {
            assert!(parse_secret(secret).is_err(), "{secret}");
        }
    }
}
