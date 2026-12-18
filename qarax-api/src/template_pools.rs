use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use strum_macros::{Display, EnumString};
use utoipa::ToSchema;
use uuid::Uuid;

#[derive(Deserialize, Serialize, Debug, Clone, Eq, PartialEq, EnumString, Display, ToSchema)]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type))]
#[cfg_attr(feature = "sqlx", sqlx(rename_all = "SCREAMING_SNAKE_CASE"))]
#[cfg_attr(feature = "sqlx", sqlx(type_name = "template_pool_member_status"))]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum TemplatePoolMemberStatus {
    Provisioning,
    Ready,
    Error,
    Destroying,
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct TemplatePool {
    pub id: Uuid,
    pub vm_template_id: Uuid,
    pub vm_template_name: String,
    pub min_ready: i32,
    /// The pool makes its members by forking its seeds, VMs of the template
    /// it keeps booted, rather than booting each one, and forks a VM asked
    /// for from a seed when it has no member ready.
    pub fork: bool,
    /// How many hosts the pool keeps a seed on, when it forks.
    pub seed_hosts: i32,
    /// The pool's seeds, oldest first: at most one on a host.
    pub seeds: Vec<TemplatePoolSeed>,
    /// Counts of the pool's members, not counting its seeds.
    pub current_ready: i64,
    pub current_provisioning: i64,
    pub current_error: i64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// A VM of the template a forking pool keeps booted and forks from.
#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct TemplatePoolSeed {
    pub vm_id: Uuid,
    /// The host it runs on.
    pub host_id: Option<Uuid>,
    pub status: TemplatePoolMemberStatus,
}

#[derive(Serialize, Deserialize, Debug, Clone, ToSchema)]
pub struct ConfigureTemplatePoolRequest {
    /// How many VMs of the template the pool keeps ready to hand out.
    pub min_ready: i32,
    /// Make the pool's members by forking a VM of the template it keeps
    /// booted, a seed, rather than booting each one: a member is ready in
    /// milliseconds and shares the seed's memory until it writes it. A VM
    /// asked for when the pool has no member ready is forked from a seed on
    /// the request, so with `min_ready` 0 the pool keeps only seeds.
    #[serde(default)]
    pub fork: bool,
    /// For a pool that forks: how many hosts to keep a seed on, one each. A
    /// member, or a VM asked for, is forked from the seed whose host holds the fewest
    /// of the pool's members, or the next when that host has no room. 1 if
    /// unset.
    #[serde(default = "one_seed_host")]
    #[schema(default = 1, minimum = 1)]
    pub seed_hosts: i32,
}

fn one_seed_host() -> i32 {
    1
}
