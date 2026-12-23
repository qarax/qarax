//! BLOCK storage pools: targets on the network, whose disks are VMs' disks.

use std::net::{IpAddr, SocketAddr};

use serde::de::{Deserialize, Deserializer, Error};

/// A BLOCK pool's config, which names its target. Its portal is an address,
/// not a hostname: udev names an iSCSI LUN's device after the address its node
/// logged in to, and the kernel's NVMe/TCP host takes no other.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case")]
pub enum BlockPoolConfig {
    /// An iSCSI target, whose disks are its LUNs.
    Iscsi {
        #[serde(deserialize_with = "iscsi_portal")]
        portal: SocketAddr,
        #[serde(deserialize_with = "iqn")]
        iqn: String,
    },
    /// An NVMe/TCP subsystem, whose disks are its namespaces.
    NvmeTcp {
        #[serde(deserialize_with = "nvme_portal")]
        portal: SocketAddr,
        #[serde(deserialize_with = "nqn")]
        nqn: String,
    },
}

impl BlockPoolConfig {
    /// Whether `lun` can number one of the target's disks. A namespace's
    /// number, its NSID, starts from 1, and the highest one means all of them.
    pub fn can_have_lun(&self, lun: u32) -> bool {
        match self {
            Self::Iscsi { .. } => true,
            Self::NvmeTcp { .. } => (1..u32::MAX).contains(&lun),
        }
    }

    /// The device of the target's disk `lun` on a node attached to it: a
    /// link that names the same disk on every node, as a VM that migrates needs.
    /// A LUN's is udev's own, with an IPv6 address unbracketed and a LUN from
    /// 256 up in its 64-bit hex form. A namespace's is made by
    /// deployments/nvme-namespaces.rules.
    pub fn device(&self, lun: u32) -> String {
        match self {
            Self::Iscsi { portal, iqn } => {
                let lun = if lun < 256 {
                    lun.to_string()
                } else {
                    format!("0x{:04x}{:04x}00000000", lun & 0xffff, lun >> 16)
                };
                let (ip, port) = (portal.ip(), portal.port());
                format!("/dev/disk/by-path/ip-{ip}:{port}-iscsi-{iqn}-lun-{lun}")
            }
            Self::NvmeTcp { nqn, .. } => format!("/dev/disk/by-nqn/{nqn}-ns-{lun}"),
        }
    }
}

fn iscsi_portal<'de, D: Deserializer<'de>>(portal: D) -> Result<SocketAddr, D::Error> {
    parse_portal(portal, 3260)
}

fn nvme_portal<'de, D: Deserializer<'de>>(portal: D) -> Result<SocketAddr, D::Error> {
    parse_portal(portal, 4420)
}

fn parse_portal<'de, D: Deserializer<'de>>(portal: D, port: u16) -> Result<SocketAddr, D::Error> {
    let portal = String::deserialize(portal)?;
    let unbracketed = portal
        .strip_prefix('[')
        .and_then(|portal| portal.strip_suffix(']'))
        .unwrap_or(&portal);
    portal
        .parse()
        .or_else(|_| Ok(SocketAddr::new(unbracketed.parse::<IpAddr>()?, port)))
        .map_err(|_: std::net::AddrParseError| {
            D::Error::custom(format!(
                "portal {portal:?} must be an IP address, optionally with a port (e.g. 10.0.0.5:{port})"
            ))
        })
}

fn iqn<'de, D: Deserializer<'de>>(name: D) -> Result<String, D::Error> {
    parse_name(name, "iqn")
}

fn nqn<'de, D: Deserializer<'de>>(name: D) -> Result<String, D::Error> {
    parse_name(name, "nqn")
}

/// A target's name. It is part of its disks' device names, so it has only
/// characters that udev leaves as they are, and is an argument of the node's
/// commands.
fn parse_name<'de, D: Deserializer<'de>>(name: D, kind: &str) -> Result<String, D::Error> {
    let name = String::deserialize(name)?;
    let is_plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | ':' | '-' | '_');
    let is_kind = name
        .strip_prefix(kind)
        .is_some_and(|rest| rest.starts_with('.'));
    // Both standards allow 223 bytes.
    if !is_kind || name.len() > 223 || !name.chars().all(is_plain) {
        return Err(D::Error::custom(format!(
            "{kind} {name:?} must start with \"{kind}.\" and be at most 223 letters, digits, '.', ':', '-' and '_'"
        )));
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn iscsi(portal: &str, iqn: &str) -> serde_json::Result<BlockPoolConfig> {
        serde_json::from_value(json!({"transport": "iscsi", "portal": portal, "iqn": iqn}))
    }

    fn nvme(portal: &str, nqn: &str) -> serde_json::Result<BlockPoolConfig> {
        serde_json::from_value(json!({"transport": "nvme_tcp", "portal": portal, "nqn": nqn}))
    }

    const IQN: &str = "iqn.2024-01.io.qarax:t";
    const NQN: &str = "nqn.2024-01.io.qarax:t_1";

    #[test]
    fn a_portal_is_an_address_with_its_transports_port_unless_it_has_one() {
        for (portal, of_iscsi, of_nvme) in [
            ("10.0.0.5", "10.0.0.5:3260", "10.0.0.5:4420"),
            ("10.0.0.5:99", "10.0.0.5:99", "10.0.0.5:99"),
            ("fd00::5", "[fd00::5]:3260", "[fd00::5]:4420"),
            ("[fd00::5]", "[fd00::5]:3260", "[fd00::5]:4420"),
            ("[fd00::5]:99", "[fd00::5]:99", "[fd00::5]:99"),
        ] {
            assert_eq!(
                json!(iscsi(portal, IQN).unwrap()),
                json!({"transport": "iscsi", "portal": of_iscsi, "iqn": IQN})
            );
            assert_eq!(
                json!(nvme(portal, NQN).unwrap()),
                json!({"transport": "nvme_tcp", "portal": of_nvme, "nqn": NQN})
            );
        }
        for portal in ["", "target", "target:3260", "10.0.0.5:", "10.0.0.5:3260,1"] {
            assert!(iscsi(portal, IQN).is_err(), "{portal:?}");
            assert!(nvme(portal, NQN).is_err(), "{portal:?}");
        }
    }

    #[test]
    fn a_target_has_a_name_of_its_transport_that_is_safe_in_a_path() {
        let long = format!("nqn.{}", "a".repeat(220));
        for name in [
            "",
            "target0",
            "nqnx",
            "nqn.a/../b",
            "nqn.a b",
            "nqn.a,b",
            "nqn.é",
            &long,
        ] {
            assert!(nvme("10.0.0.5", name).is_err(), "{name:?}");
        }
        assert!(nvme("10.0.0.5", IQN).is_err());
        assert!(iscsi("10.0.0.5", NQN).is_err());
        assert!(iscsi("10.0.0.5", "iqn.a/../b").is_err());
    }

    #[test]
    fn a_disks_device_is_the_link_udev_makes_for_it() {
        for (portal, lun, device) in [
            (
                "10.0.0.5",
                0,
                "10.0.0.5:3260-iscsi-iqn.2024-01.io.qarax:t-lun-0",
            ),
            (
                "fd00::5",
                7,
                "fd00::5:3260-iscsi-iqn.2024-01.io.qarax:t-lun-7",
            ),
            (
                "10.0.0.5",
                255,
                "10.0.0.5:3260-iscsi-iqn.2024-01.io.qarax:t-lun-255",
            ),
            (
                "10.0.0.5",
                256,
                "10.0.0.5:3260-iscsi-iqn.2024-01.io.qarax:t-lun-0x0100000000000000",
            ),
            (
                "10.0.0.5",
                65537,
                "10.0.0.5:3260-iscsi-iqn.2024-01.io.qarax:t-lun-0x0001000100000000",
            ),
        ] {
            assert_eq!(
                iscsi(portal, IQN).unwrap().device(lun),
                format!("/dev/disk/by-path/ip-{device}")
            );
        }
        assert_eq!(
            nvme("10.0.0.5", NQN).unwrap().device(1),
            "/dev/disk/by-nqn/nqn.2024-01.io.qarax:t_1-ns-1"
        );
    }
}
