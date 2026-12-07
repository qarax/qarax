use serde::{Deserialize, Serialize};
use strum_macros::{Display, EnumString};
use utoipa::ToSchema;
use uuid::Uuid;
use validator::Validate;

/// I/O limits for a disk or NIC, each a token bucket. On a NIC both apply to
/// received and sent traffic separately.
#[derive(Serialize, Deserialize, Debug, Clone, ToSchema, Validate)]
pub struct RateLimiterConfig {
    /// Bytes per refill period.
    #[validate(nested)]
    pub bandwidth: Option<TokenBucket>,
    /// Operations per refill period: disk requests, or NIC packets.
    #[validate(nested)]
    pub ops: Option<TokenBucket>,
}

/// A token bucket holding up to `size` tokens, refilled from empty in
/// `refill_time` milliseconds, so it allows `size` per `refill_time` on
/// average. It starts full.
#[derive(Serialize, Deserialize, Debug, Clone, ToSchema, Validate)]
pub struct TokenBucket {
    /// Bucket capacity, in bytes or operations.
    #[validate(range(min = 1))]
    #[schema(minimum = 1)]
    pub size: i64,
    /// Milliseconds the bucket takes to refill from empty.
    #[validate(range(min = 1))]
    #[schema(minimum = 1)]
    pub refill_time: i64,
    /// Tokens available once, on top of the bucket, before the limit applies.
    #[validate(range(min = 0))]
    #[schema(minimum = 0)]
    pub one_time_burst: Option<i64>,
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct NetworkInterface {
    pub id: Uuid,
    pub vm_id: Uuid,
    pub network_id: Option<Uuid>,
    pub device_id: String,

    // Basic network config
    pub tap_name: Option<String>,
    pub mac_address: Option<String>,
    pub host_mac: Option<String>,
    pub ip_address: Option<String>,
    pub mtu: i32,

    // Interface type and mode
    pub interface_type: InterfaceType,
    pub vhost_user: bool,
    pub vhost_socket: Option<String>,
    pub vhost_mode: Option<String>,

    // Performance
    pub num_queues: i32,
    pub queue_size: i32,
    pub rate_limiter: Option<RateLimiterConfig>,

    // Offload features
    pub offload_tso: bool,
    pub offload_ufo: bool,
    pub offload_csum: bool,

    // PCI configuration
    pub pci_segment: i32,
    pub iommu: bool,
}

#[derive(Deserialize, Serialize, Debug, Clone, Eq, PartialEq, EnumString, Display, ToSchema)]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type))]
#[cfg_attr(feature = "sqlx", sqlx(rename_all = "snake_case"))]
#[cfg_attr(feature = "sqlx", sqlx(type_name = "interface_type"))]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum InterfaceType {
    Macvtap,
    Tap,
    VhostUser,
}

#[derive(Deserialize, Serialize, Debug, Clone, Eq, PartialEq, EnumString, Display, ToSchema)]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type))]
#[cfg_attr(feature = "sqlx", sqlx(rename_all = "lowercase"))]
#[cfg_attr(feature = "sqlx", sqlx(type_name = "varchar"))]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum VhostMode {
    Client,
    Server,
}
