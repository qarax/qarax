use serde::{Deserialize, Serialize};
use strum_macros::{Display, EnumString};
use utoipa::ToSchema;
use uuid::Uuid;

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct Network {
    pub id: Uuid,
    pub name: String,
    pub subnet: String,
    pub gateway: Option<String>,
    pub dns: Option<String>,
    pub vpc_name: Option<String>,
    #[serde(rename = "type")]
    pub network_type: Option<String>,
    pub status: NetworkStatus,
}

#[derive(Deserialize, Serialize, Debug, Clone, Eq, PartialEq, EnumString, Display, ToSchema)]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type))]
#[cfg_attr(feature = "sqlx", sqlx(rename_all = "SCREAMING_SNAKE_CASE"))]
#[cfg_attr(feature = "sqlx", sqlx(type_name = "network_status"))]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum NetworkStatus {
    Active,
    Inactive,
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct NewNetwork {
    pub name: String,
    pub subnet: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gateway: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dns: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vpc_name: Option<String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub network_type: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct IpAllocation {
    pub id: Uuid,
    pub network_id: Uuid,
    pub ip_address: String,
    pub vm_id: Option<Uuid>,
    pub allocated_at: chrono::DateTime<chrono::Utc>,
}

/// A host a network is attached to, and the bridge carrying it there.
#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct NetworkHost {
    pub host_id: Uuid,
    pub host_name: String,
    pub bridge_name: String,
}

#[derive(Serialize, Debug, Deserialize, ToSchema)]
pub struct AttachHostRequest {
    pub host_id: Uuid,
    pub bridge_name: String,
    #[serde(default)]
    pub parent_interface: Option<String>,
}
