use super::*;
use crate::{
    App,
    errors::Error,
    handlers::audit::{AuditEvent, AuditEventExt},
    model::{
        audit_log::{AuditAction, AuditResourceType},
        networks::Ipv4Subnet,
        security_groups::{
            self, NewSecurityGroup, NewSecurityGroupRule, SecurityGroup, SecurityGroupDirection,
            SecurityGroupPeer, SecurityGroupProtocol, SecurityGroupRule,
        },
    },
    network_policy,
    pagination::{PageQuery, PageRequest},
};
use axum::{Extension, Json, extract::Path};
use common::hostname::HostnamePattern;
use http::StatusCode;
use tracing::instrument;
use uuid::Uuid;

#[utoipa::path(
    get,
    path = "/v1/security-groups",
    params(crate::handlers::NameQuery, PageQuery),
    responses(
        (status = 200, description = "Security groups, by name", body = crate::pagination::SecurityGroupPage),
        (status = 422, description = "Invalid limit or cursor"),
        (status = 500, description = "Internal server error")
    ),
    tag = "security-groups"
)]
#[instrument(skip(env))]
pub async fn list(
    Extension(env): Extension<App>,
    axum::extract::Query(query): axum::extract::Query<crate::handlers::NameQuery>,
    axum::extract::Query(page): axum::extract::Query<PageQuery>,
) -> Result<ApiResponse<crate::pagination::SecurityGroupPage>> {
    let page = PageRequest::try_from(page)?;
    let groups = security_groups::list(env.pool(), query.name.as_deref(), &page).await?;
    Ok(ApiResponse {
        data: crate::pagination::SecurityGroupPage::new(groups, &page, |group| {
            (group.name.clone(), group.id)
        }),
        code: StatusCode::OK,
    })
}

#[utoipa::path(
    get,
    path = "/v1/security-groups/{security_group_id}",
    params(
        ("security_group_id" = uuid::Uuid, Path, description = "Security group unique identifier")
    ),
    responses(
        (status = 200, description = "Security group found", body = SecurityGroup),
        (status = 404, description = "Security group not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "security-groups"
)]
#[instrument(skip(env))]
pub async fn get(
    Extension(env): Extension<App>,
    Path(security_group_id): Path<Uuid>,
) -> Result<ApiResponse<SecurityGroup>> {
    let group = security_groups::get(env.pool(), security_group_id).await?;
    Ok(ApiResponse {
        data: group,
        code: StatusCode::OK,
    })
}

#[utoipa::path(
    post,
    path = "/v1/security-groups",
    request_body = NewSecurityGroup,
    responses(
        (status = 201, description = "Security group created successfully", body = String),
        (status = 422, description = "Invalid input"),
        (status = 500, description = "Internal server error")
    ),
    tag = "security-groups"
)]
#[instrument(skip(env))]
pub async fn create(
    Extension(env): Extension<App>,
    Json(new_group): Json<NewSecurityGroup>,
) -> Result<axum::response::Response> {
    let group_name = new_group.name.clone();
    let id = security_groups::create(env.pool(), new_group).await?;
    Ok(
        (StatusCode::CREATED, id.to_string()).with_audit_event(AuditEvent {
            action: AuditAction::Create,
            resource_type: AuditResourceType::SecurityGroup,
            resource_id: id,
            resource_name: Some(group_name),
            metadata: None,
        }),
    )
}

#[utoipa::path(
    delete,
    path = "/v1/security-groups/{security_group_id}",
    params(
        ("security_group_id" = uuid::Uuid, Path, description = "Security group unique identifier")
    ),
    responses(
        (status = 204, description = "Security group deleted successfully"),
        (status = 404, description = "Security group not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "security-groups"
)]
#[instrument(skip(env))]
pub async fn delete(
    Extension(env): Extension<App>,
    Path(security_group_id): Path<Uuid>,
) -> Result<axum::response::Response> {
    let group = security_groups::get(env.pool(), security_group_id).await?;
    let vm_ids = security_groups::list_vm_ids(env.pool(), security_group_id).await?;
    security_groups::delete(env.pool(), security_group_id).await?;
    for vm_id in vm_ids {
        network_policy::sync_vm_policy(&env, vm_id).await?;
    }
    Ok(StatusCode::NO_CONTENT.with_audit_event(AuditEvent {
        action: AuditAction::Delete,
        resource_type: AuditResourceType::SecurityGroup,
        resource_id: security_group_id,
        resource_name: Some(group.name),
        metadata: None,
    }))
}

#[utoipa::path(
    get,
    path = "/v1/security-groups/{security_group_id}/rules",
    params(
        ("security_group_id" = uuid::Uuid, Path, description = "Security group unique identifier")
    ),
    responses(
        (status = 200, description = "List security-group rules", body = Vec<SecurityGroupRule>),
        (status = 404, description = "Security group not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "security-groups"
)]
#[instrument(skip(env))]
pub async fn list_rules(
    Extension(env): Extension<App>,
    Path(security_group_id): Path<Uuid>,
) -> Result<ApiResponse<Vec<SecurityGroupRule>>> {
    security_groups::get(env.pool(), security_group_id).await?;
    let rules = security_groups::list_rules(env.pool(), security_group_id).await?;
    Ok(ApiResponse {
        data: rules,
        code: StatusCode::OK,
    })
}

#[utoipa::path(
    post,
    path = "/v1/security-groups/{security_group_id}/rules",
    params(
        ("security_group_id" = uuid::Uuid, Path, description = "Security group unique identifier")
    ),
    request_body = NewSecurityGroupRule,
    responses(
        (status = 201, description = "Security-group rule created successfully", body = String),
        (status = 404, description = "Security group not found"),
        (status = 422, description = "Invalid input"),
        (status = 500, description = "Internal server error")
    ),
    tag = "security-groups"
)]
#[instrument(skip(env))]
pub async fn create_rule(
    Extension(env): Extension<App>,
    Path(security_group_id): Path<Uuid>,
    Json(rule): Json<NewSecurityGroupRule>,
) -> Result<(StatusCode, String)> {
    security_groups::get(env.pool(), security_group_id).await?;
    let peer = peer_to_store(&rule)?;
    let members = security_groups::list_vm_ids(env.pool(), security_group_id).await?;

    let mut tx = env.pool().begin().await?;
    let rule = NewSecurityGroupRule { peer, ..rule };
    let id = security_groups::create_rule(&mut tx, security_group_id, rule).await?;
    for vm_id in members {
        network_policy::check_nics_use_the_gateway(tx.as_mut(), vm_id, None).await?;
    }
    tx.commit().await?;

    network_policy::sync_security_group_members(&env, security_group_id).await?;
    Ok((StatusCode::CREATED, id.to_string()))
}

/// The peer of `rule`, with a hostname in the form names are compared in.
fn peer_to_store(rule: &NewSecurityGroupRule) -> Result<SecurityGroupPeer> {
    match &rule.peer {
        SecurityGroupPeer::Any => Ok(SecurityGroupPeer::Any),
        // Not one with host bits set: 10.0.0.5/24 may have been meant as one
        // address, and would allow 256.
        SecurityGroupPeer::Cidr(cidr) => {
            if Ipv4Subnet::parse(cidr).is_none_or(|subnet| subnet.to_string() != *cidr) {
                return Err(Error::UnprocessableEntity(format!(
                    "{cidr:?} isn't an IPv4 network such as 10.0.0.0/24, or 10.0.0.5/32 for \
                     one address"
                )));
            }
            Ok(SecurityGroupPeer::Cidr(cidr.clone()))
        }
        SecurityGroupPeer::Hostname(hostname) => {
            let pattern: HostnamePattern = hostname
                .parse()
                .map_err(|e| Error::UnprocessableEntity(format!("{e}")))?;
            let to = (rule.direction, rule.protocol);
            if to != (SecurityGroupDirection::Egress, SecurityGroupProtocol::Tcp) {
                return Err(Error::UnprocessableEntity(
                    "a rule on a hostname must be for TCP egress".into(),
                ));
            }
            Ok(SecurityGroupPeer::Hostname(pattern.to_string()))
        }
    }
}

#[utoipa::path(
    delete,
    path = "/v1/security-groups/{security_group_id}/rules/{rule_id}",
    params(
        ("security_group_id" = uuid::Uuid, Path, description = "Security group unique identifier"),
        ("rule_id" = uuid::Uuid, Path, description = "Security-group rule unique identifier")
    ),
    responses(
        (status = 204, description = "Security-group rule deleted successfully"),
        (status = 404, description = "Security group or rule not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "security-groups"
)]
#[instrument(skip(env))]
pub async fn delete_rule(
    Extension(env): Extension<App>,
    Path((security_group_id, rule_id)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode> {
    security_groups::get(env.pool(), security_group_id).await?;
    security_groups::delete_rule(env.pool(), security_group_id, rule_id).await?;
    network_policy::sync_security_group_members(&env, security_group_id).await?;
    Ok(StatusCode::NO_CONTENT)
}
