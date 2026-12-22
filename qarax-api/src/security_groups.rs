use serde::{Deserialize, Serialize};
use strum_macros::{Display, EnumString};
use utoipa::ToSchema;
use uuid::Uuid;

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct SecurityGroup {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
}

#[derive(
    Serialize, Deserialize, Debug, Clone, Copy, Eq, PartialEq, EnumString, Display, ToSchema,
)]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type))]
#[cfg_attr(feature = "sqlx", sqlx(rename_all = "SCREAMING_SNAKE_CASE"))]
#[cfg_attr(feature = "sqlx", sqlx(type_name = "security_group_direction"))]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
#[cfg_attr(
    feature = "clap",
    derive(clap::ValueEnum),
    value(rename_all = "snake_case")
)]
pub enum SecurityGroupDirection {
    Ingress,
    Egress,
}

#[derive(
    Serialize, Deserialize, Debug, Clone, Copy, Eq, PartialEq, EnumString, Display, ToSchema,
)]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type))]
#[cfg_attr(feature = "sqlx", sqlx(rename_all = "SCREAMING_SNAKE_CASE"))]
#[cfg_attr(feature = "sqlx", sqlx(type_name = "security_group_protocol"))]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
#[cfg_attr(
    feature = "clap",
    derive(clap::ValueEnum),
    value(rename_all = "snake_case")
)]
pub enum SecurityGroupProtocol {
    Any,
    Tcp,
    Udp,
    Icmp,
}

/// Whom a rule lets a VM exchange traffic with.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SecurityGroupPeer {
    #[default]
    Any,
    /// The addresses in an IPv4 CIDR.
    Cidr(String),
    /// A host by its name, `api.example.com`, or every one under a name,
    /// `*.example.com`. For TCP egress: the host's proxy lets the VM connect
    /// to them over TLS or HTTP, going by the name it gives. A VM with such a
    /// rule can look up the names its rules allow and no others.
    Hostname(String),
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct SecurityGroupRule {
    pub id: Uuid,
    pub security_group_id: Uuid,
    pub direction: SecurityGroupDirection,
    pub protocol: SecurityGroupProtocol,
    pub peer: SecurityGroupPeer,
    pub port_start: Option<i32>,
    pub port_end: Option<i32>,
    pub description: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct NewSecurityGroup {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct NewSecurityGroupRule {
    pub direction: SecurityGroupDirection,
    pub protocol: SecurityGroupProtocol,
    /// Anyone, when it isn't given.
    #[serde(default)]
    pub peer: SecurityGroupPeer,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port_start: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port_end: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}
