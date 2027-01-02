use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use strum_macros::{Display, EnumString};
use utoipa::ToSchema;
use uuid::Uuid;
use validator::Validate;

#[derive(Serialize, Deserialize, Clone, ToSchema)]
pub struct Host {
    pub id: Uuid,
    pub name: String,
    pub address: String,
    pub port: i32,
    pub status: HostStatus,
    pub host_user: String,

    #[serde(skip)]
    #[schema(ignore)]
    pub credential_ref: Option<String>,

    pub cloud_hypervisor_version: Option<String>,
    pub firecracker_version: Option<String>,
    pub kernel_version: Option<String>,
    /// Version of the qarax-node agent running on this host.
    pub node_version: Option<String>,
    /// Whether the host's node boots OCI images (from EROFS): it has
    /// mkfs.erofs from erofs-utils 1.9.4 or later, and qarax-init. Only such
    /// hosts get VMs made from an OCI image.
    pub erofs_image_boot: bool,
    /// Last bootc image deployed to this host via the `/deploy` endpoint.
    pub last_deployed_image: Option<String>,
    /// True when `node_version` differs from the control-plane version.
    pub update_available: bool,
    /// Optional reservation class used by policy-based placement.
    pub reservation_class: Option<String>,
    /// Arbitrary placement labels used by policy-based placement.
    #[serde(default)]
    pub placement_labels: BTreeMap<String, String>,
    pub architecture: Option<String>,

    // Resource metrics
    pub total_cpus: Option<i32>,
    pub total_memory_bytes: Option<i64>,
    pub available_memory_bytes: Option<i64>,
    pub load_average: Option<f64>,
    pub disk_total_bytes: Option<i64>,
    pub disk_available_bytes: Option<i64>,
    pub resources_updated_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Why the last deploy or upgrade failed. Set only while the status is
    /// `installation_failed`.
    pub installation_error: Option<String>,
}

impl std::fmt::Debug for Host {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Host")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("address", &self.address)
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize, Serialize, Debug, Clone, Eq, PartialEq, EnumString, Display, ToSchema)]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type))]
#[cfg_attr(feature = "sqlx", sqlx(rename_all = "SCREAMING_SNAKE_CASE"))]
#[cfg_attr(feature = "sqlx", sqlx(type_name = "host_status"))]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum HostStatus {
    /// Its node doesn't answer, or can't attach the host's storage pools and
    /// networks. Once it does both, qarax moves the host to `Up`.
    Down,
    /// qarax powered the host off (see `NewHostPower`), or an operator
    /// confirmed that it is off or cut off from its shared storage, so none of
    /// its VMs runs: its HA VMs fail over without waiting, and stopping one of
    /// its VMs asks no node. Set from `Down` only, and stays until an operator
    /// initializes the host.
    Fenced,
    /// A deploy or upgrade is running. Only that deploy moves the host on,
    /// to `Up` or `InstallationFailed`.
    Installing,
    /// The last deploy or upgrade failed; `installation_error` says why.
    InstallationFailed,
    Maintenance,
    Up,
}

impl HostStatus {
    /// Every status but `Installing`: what any writer other than the running
    /// deploy may move a host from.
    pub const NOT_INSTALLING: &[HostStatus] = &[
        HostStatus::Down,
        HostStatus::Fenced,
        HostStatus::InstallationFailed,
        HostStatus::Maintenance,
        HostStatus::Up,
    ];

    /// The statuses from which an operator may set this one with
    /// `PATCH /hosts/{id}`, or `None` for those that record what qarax itself
    /// did to the host, or found it to be.
    pub fn operator_sets_from(&self) -> Option<&'static [HostStatus]> {
        match self {
            HostStatus::Up | HostStatus::Maintenance => Some(Self::NOT_INSTALLING),
            // A host that still answers can't be off.
            HostStatus::Fenced => Some(&[HostStatus::Down]),
            HostStatus::Down | HostStatus::Installing | HostStatus::InstallationFailed => None,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct UpdateHostRequest {
    pub status: HostStatus,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, ToSchema)]
pub struct UpdateHostPlacementRequest {
    /// Optional reservation class this host belongs to.
    pub reservation_class: Option<String>,
    /// Arbitrary placement labels for scheduler filters and preferences.
    #[serde(default)]
    pub placement_labels: BTreeMap<String, String>,
}

/// How qarax powers a host off without its help: through the Redfish API of
/// its management controller (BMC).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NewHostPower {
    /// The host's system in the controller's Redfish API, such as
    /// `https://10.0.0.5/redfish/v1/Systems/1`. The controller lists its
    /// systems at `/redfish/v1/Systems`.
    pub redfish_url: String,
    /// A user of the controller that may read the system and reset it.
    pub username: String,
    /// Where the control plane reads the user's password: `env://VARIABLE` or
    /// `file:///path`, of its own environment and files. It is read at each
    /// use and never stored. Never returned by the API.
    pub credential_ref: String,
    /// Take any TLS certificate from the controller, such as the self-signed
    /// one it came with. Whoever can pose as the controller then gets the
    /// password.
    #[serde(default)]
    pub skip_tls_verify: bool,
}

/// How qarax powers a host off, without where the password comes from.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, ToSchema)]
pub struct HostPower {
    pub redfish_url: String,
    pub username: String,
    pub skip_tls_verify: bool,
}

impl From<NewHostPower> for HostPower {
    fn from(power: NewHostPower) -> Self {
        Self {
            redfish_url: power.redfish_url,
            username: power.username,
            skip_tls_verify: power.skip_tls_verify,
        }
    }
}

/// The system a host's management controller answered for, to tell whether it
/// is the host.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, ToSchema)]
pub struct HostSystem {
    pub off: bool,
    /// The name its operating system gave the controller, if it did.
    pub host_name: Option<String>,
    pub model: Option<String>,
    pub serial_number: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, ToSchema)]
pub struct DeployHostRequest {
    /// Fully-qualified bootc image reference to deploy on the host.
    pub image: String,
    /// SSH port used to reach the host. Defaults to 22.
    pub ssh_port: Option<u16>,
    /// SSH user override. Defaults to the host's registered `host_user`.
    pub ssh_user: Option<String>,
    /// Optional SSH password override for this deployment request.
    pub ssh_password: Option<String>,
    /// Optional SSH private key path on the qarax control-plane host.
    pub ssh_private_key_path: Option<String>,
    /// Install bootc before switching image. Defaults to true.
    pub install_bootc: Option<bool>,
    /// Reboot after `bootc switch`. Defaults to true.
    pub reboot: Option<bool>,
}

impl std::fmt::Debug for DeployHostRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DeployHostRequest")
            .field("image", &self.image)
            .field("ssh_port", &self.ssh_port)
            .field("install_bootc", &self.install_bootc)
            .field("reboot", &self.reboot)
            .finish_non_exhaustive()
    }
}

impl DeployHostRequest {
    pub fn ssh_port(&self) -> u16 {
        self.ssh_port.unwrap_or(22)
    }

    pub fn install_bootc(&self) -> bool {
        self.install_bootc.unwrap_or(true)
    }

    pub fn reboot(&self) -> bool {
        self.reboot.unwrap_or(true)
    }
}

#[derive(Serialize, Deserialize, Clone, Validate, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NewHost {
    #[validate(length(min = 1, max = 255))]
    pub name: String,
    pub address: String,

    #[validate(range(min = 1, max = 65535))]
    pub port: i32,

    pub host_user: String,
    /// External SSH password reference (`env://NAME` or `file:///absolute/path`).
    /// Accepted on input but never returned by host APIs.
    pub credential_ref: Option<String>,
    /// Optional reservation class this host belongs to.
    pub reservation_class: Option<String>,
    /// Arbitrary placement labels for scheduler filters and preferences.
    #[serde(default)]
    pub placement_labels: BTreeMap<String, String>,
}

impl std::fmt::Debug for NewHost {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NewHost")
            .field("name", &self.name)
            .field("address", &self.address)
            .field("port", &self.port)
            .field("host_user", &self.host_user)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct HostResourceCapacity {
    pub host_id: Uuid,
    pub architecture: Option<String>,
    pub total_cpus: Option<i32>,
    /// The vCPUs of the host's VMs that aren't shut down, but for those
    /// charged by use (forks that share their source's memory and VMs with an
    /// idle timeout), which count none.
    pub allocated_vcpus: i64,
    pub total_memory_bytes: Option<i64>,
    /// The memory of the host's VMs that aren't shut down: each one's memory
    /// size, or for a VM charged by use the memory its node last measured it
    /// to hold (`scheduling.unmeasured_memory_ratio` of its size before it
    /// has).
    pub allocated_memory_bytes: i64,
    pub available_memory_bytes: Option<i64>,
    pub disk_total_bytes: Option<i64>,
    pub disk_available_bytes: Option<i64>,
}

#[derive(Deserialize, Serialize, ToSchema)]
pub struct HostEvacuateResponse {
    pub job_id: Uuid,
}
