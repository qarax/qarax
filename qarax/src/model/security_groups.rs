use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::pagination::PageRequest;
pub use qarax_api::security_groups::{
    NewSecurityGroup, NewSecurityGroupRule, SecurityGroup, SecurityGroupDirection,
    SecurityGroupPeer, SecurityGroupProtocol, SecurityGroupRule,
};

pub type PgTransaction<'a> = Transaction<'a, Postgres>;

struct SecurityGroupRow {
    id: Uuid,
    name: String,
    description: Option<String>,
}

impl From<SecurityGroupRow> for SecurityGroup {
    fn from(row: SecurityGroupRow) -> Self {
        Self {
            id: row.id,
            name: row.name,
            description: row.description,
        }
    }
}

struct SecurityGroupRuleRow {
    id: Uuid,
    security_group_id: Uuid,
    direction: SecurityGroupDirection,
    protocol: SecurityGroupProtocol,
    cidr: Option<String>,
    hostname: Option<String>,
    port_start: Option<i32>,
    port_end: Option<i32>,
    description: Option<String>,
}

impl From<SecurityGroupRuleRow> for SecurityGroupRule {
    fn from(row: SecurityGroupRuleRow) -> Self {
        Self {
            id: row.id,
            security_group_id: row.security_group_id,
            direction: row.direction,
            protocol: row.protocol,
            // At most one: check_security_group_rule_one_peer.
            peer: match (row.cidr, row.hostname) {
                (Some(cidr), _) => SecurityGroupPeer::Cidr(cidr),
                (None, Some(hostname)) => SecurityGroupPeer::Hostname(hostname),
                (None, None) => SecurityGroupPeer::Any,
            },
            port_start: row.port_start,
            port_end: row.port_end,
            description: row.description,
        }
    }
}

/// Ordered by name.
pub async fn list(
    pool: &PgPool,
    name_filter: Option<&str>,
    page: &PageRequest,
) -> Result<Vec<SecurityGroup>, sqlx::Error> {
    let rows: Vec<SecurityGroupRow> = sqlx::query_as!(
        SecurityGroupRow,
        r#"
SELECT id, name, description
FROM security_groups
WHERE ($1::text IS NULL OR name = $1)
  AND ($2::text IS NULL OR (name, id) > ($2, $3::uuid))
ORDER BY name, id
LIMIT $4
        "#,
        name_filter,
        page.after_key(),
        page.after_id(),
        page.fetch_limit()
    )
    .fetch_all(pool)
    .await?;

    Ok(rows.into_iter().map(Into::into).collect())
}

pub async fn get(pool: &PgPool, security_group_id: Uuid) -> Result<SecurityGroup, sqlx::Error> {
    let row: SecurityGroupRow = sqlx::query_as!(
        SecurityGroupRow,
        r#"
SELECT id, name, description
FROM security_groups
WHERE id = $1
        "#,
        security_group_id
    )
    .fetch_one(pool)
    .await?;

    Ok(row.into())
}

pub async fn create(pool: &PgPool, new_group: NewSecurityGroup) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::new_v4();

    sqlx::query!(
        r#"
INSERT INTO security_groups (id, name, description)
VALUES ($1, $2, $3)
        "#,
        id,
        new_group.name,
        new_group.description
    )
    .execute(pool)
    .await?;

    Ok(id)
}

pub async fn delete(pool: &PgPool, security_group_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "DELETE FROM security_groups WHERE id = $1",
        security_group_id
    )
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn list_rules(
    pool: &PgPool,
    security_group_id: Uuid,
) -> Result<Vec<SecurityGroupRule>, sqlx::Error> {
    let rows: Vec<SecurityGroupRuleRow> = sqlx::query_as!(
        SecurityGroupRuleRow,
        r#"
SELECT id,
       security_group_id,
       direction AS "direction: _",
       protocol AS "protocol: _",
       cidr::text,
       hostname,
       port_start,
       port_end,
       description
FROM security_group_rules
WHERE security_group_id = $1
ORDER BY direction, protocol, cidr NULLS FIRST, hostname NULLS FIRST, port_start NULLS FIRST, id
        "#,
        security_group_id
    )
    .fetch_all(pool)
    .await?;

    Ok(rows.into_iter().map(Into::into).collect())
}

pub async fn create_rule(
    tx: &mut PgTransaction<'_>,
    security_group_id: Uuid,
    rule: NewSecurityGroupRule,
) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::new_v4();
    let (cidr, hostname) = match rule.peer {
        SecurityGroupPeer::Any => (None, None),
        SecurityGroupPeer::Cidr(cidr) => (Some(cidr), None),
        SecurityGroupPeer::Hostname(hostname) => (None, Some(hostname)),
    };

    sqlx::query!(
        r#"
INSERT INTO security_group_rules (
    id, security_group_id, direction, protocol, cidr, hostname, port_start, port_end, description
)
VALUES ($1, $2, $3, $4, $5::text::cidr, $6, $7, $8, $9)
        "#,
        id,
        security_group_id,
        rule.direction as SecurityGroupDirection,
        rule.protocol as SecurityGroupProtocol,
        cidr,
        hostname,
        rule.port_start,
        rule.port_end,
        rule.description
    )
    .execute(tx.as_mut())
    .await?;

    Ok(id)
}

pub async fn delete_rule(
    pool: &PgPool,
    security_group_id: Uuid,
    rule_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "DELETE FROM security_group_rules WHERE security_group_id = $1 AND id = $2",
        security_group_id,
        rule_id
    )
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn list_by_vm(pool: &PgPool, vm_id: Uuid) -> Result<Vec<SecurityGroup>, sqlx::Error> {
    let rows: Vec<SecurityGroupRow> = sqlx::query_as!(
        SecurityGroupRow,
        r#"
SELECT sg.id, sg.name, sg.description
FROM security_groups sg
JOIN vm_security_groups vsg ON vsg.security_group_id = sg.id
WHERE vsg.vm_id = $1
ORDER BY sg.name
        "#,
        vm_id
    )
    .fetch_all(pool)
    .await?;

    Ok(rows.into_iter().map(Into::into).collect())
}

pub async fn rule_set_for_vm(
    pool: &PgPool,
    vm_id: Uuid,
) -> Result<Vec<SecurityGroupRule>, sqlx::Error> {
    let rows: Vec<SecurityGroupRuleRow> = sqlx::query_as!(
        SecurityGroupRuleRow,
        r#"
SELECT sgr.id,
       sgr.security_group_id,
       sgr.direction AS "direction: _",
       sgr.protocol AS "protocol: _",
       sgr.cidr::text,
       sgr.hostname,
       sgr.port_start,
       sgr.port_end,
       sgr.description
FROM security_group_rules sgr
JOIN vm_security_groups vsg ON vsg.security_group_id = sgr.security_group_id
WHERE vsg.vm_id = $1
ORDER BY sgr.direction, sgr.protocol, sgr.cidr NULLS FIRST, sgr.hostname NULLS FIRST,
         sgr.port_start NULLS FIRST, sgr.id
        "#,
        vm_id
    )
    .fetch_all(pool)
    .await?;

    Ok(rows.into_iter().map(Into::into).collect())
}

/// Give `fork_vm_id` the security groups of `source_vm_id`.
pub async fn copy_for_fork_tx(
    tx: &mut PgTransaction<'_>,
    source_vm_id: Uuid,
    fork_vm_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query!(
        r#"
INSERT INTO vm_security_groups (vm_id, security_group_id)
SELECT $2, security_group_id FROM vm_security_groups WHERE vm_id = $1
        "#,
        source_vm_id,
        fork_vm_id
    )
    .execute(tx.as_mut())
    .await?;
    Ok(())
}

pub async fn add_to_vm(
    tx: &mut PgTransaction<'_>,
    vm_id: Uuid,
    security_group_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query!(
        r#"
INSERT INTO vm_security_groups (vm_id, security_group_id)
VALUES ($1, $2)
ON CONFLICT DO NOTHING
        "#,
        vm_id,
        security_group_id
    )
    .execute(tx.as_mut())
    .await?;

    Ok(())
}

pub async fn remove_from_vm(
    tx: &mut PgTransaction<'_>,
    vm_id: Uuid,
    security_group_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query!(
        "DELETE FROM vm_security_groups WHERE vm_id = $1 AND security_group_id = $2",
        vm_id,
        security_group_id
    )
    .execute(tx.as_mut())
    .await?;

    Ok(())
}

pub async fn list_vm_ids(pool: &PgPool, security_group_id: Uuid) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar!(
        "SELECT vm_id FROM vm_security_groups WHERE security_group_id = $1 ORDER BY vm_id",
        security_group_id
    )
    .fetch_all(pool)
    .await
}

/// A NIC of a VM with hostname rules or secrets, by device ID, whose traffic
/// doesn't go through its host's gateway, which sees to them: one that isn't on a
/// managed network with an address of its own, or is on a passt network or one
/// bridged to the LAN. On `host_id`, or the VM's host.
pub async fn nic_past_the_gateway(
    executor: impl sqlx::PgExecutor<'_>,
    vm_id: Uuid,
    host_id: Option<Uuid>,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar!(
        r#"
SELECT nic.device_id
FROM network_interfaces nic
JOIN vms vm ON vm.id = nic.vm_id
LEFT JOIN networks network ON network.id = nic.network_id
LEFT JOIN host_networks attachment
       ON attachment.network_id = nic.network_id
      AND attachment.host_id = COALESCE($2, vm.host_id)
WHERE nic.vm_id = $1
  AND (nic.network_id IS NULL
       OR nic.ip_address IS NULL
       OR network.type = 'passt'
       OR attachment.parent_interface IS NOT NULL)
  AND (EXISTS (SELECT FROM vm_secrets WHERE vm_secrets.vm_id = $1)
       OR EXISTS (
           SELECT FROM security_group_rules rule
           JOIN vm_security_groups bound ON bound.security_group_id = rule.security_group_id
           WHERE bound.vm_id = $1 AND rule.hostname IS NOT NULL))
ORDER BY nic.device_id
LIMIT 1
        "#,
        vm_id,
        host_id
    )
    .fetch_optional(executor)
    .await
}
