//! How a host is powered off when it stops answering: for its HA VMs to start
//! elsewhere at once ([`crate::ha_monitor`]).

use axum::{Extension, Json, extract::Path, response::Response};
use http::StatusCode;
use tracing::instrument;
use uuid::Uuid;

use super::{ApiResponse, Result};
use crate::{
    App,
    errors::Error,
    handlers::audit::{AuditEvent, AuditEventExt},
    model::{
        audit_log::{AuditAction, AuditResourceType},
        host_power::{self, HostPower, HostSystem, NewHostPower},
        hosts::{self, Host, HostStatus},
    },
    redfish::Controller,
};

/// Set how a host is powered off
///
/// Through the Redfish API of its management controller (BMC), which the
/// control plane must reach. Once the host has been down for
/// `ha.failover_grace_seconds` and an HA VM on it has a host to go to, qarax
/// powers it off, whatever else runs on it, and marks it `fenced`: its HA VMs
/// then start on other hosts. The controller is asked for the system first,
/// and nothing is stored if it doesn't answer. Check that the system returned
/// is the host: with another machine's, that machine goes off, and the host's
/// VMs may run twice.
#[utoipa::path(
    put,
    path = "/v1/hosts/{host_id}/power",
    params(
        ("host_id" = uuid::Uuid, Path, description = "Host unique identifier")
    ),
    request_body = NewHostPower,
    responses(
        (status = 200, description = "Stored; the system the controller answered for", body = HostSystem),
        (status = 404, description = "Host not found"),
        (status = 422, description = "Invalid settings, a password that can't be read, or a system that is off while the host is up"),
        (status = 502, description = "The controller didn't answer for a system that can be powered off")
    ),
    tag = "hosts"
)]
#[instrument(skip(env))]
pub async fn set(
    Extension(env): Extension<App>,
    Path(host_id): Path<Uuid>,
    Json(power): Json<NewHostPower>,
) -> Result<Response> {
    host_power::validate(&power)?;
    let host = hosts::require_by_id(env.pool(), host_id).await?;
    let password = env
        .secret_provider()
        .resolve(&power.credential_ref)
        .map_err(|e| Error::UnprocessableEntity(e.to_string()))?;
    let asked = async { Controller::new(&power, password)?.system().await };
    let system = asked.await.map_err(|e| {
        Error::BadGateway(format!("the management controller of {}: {e:#}", host.name))
    })?;
    if system.off && host.status == HostStatus::Up {
        return Err(Error::UnprocessableEntity(format!(
            "{} is another machine: it is off, and host {} is up",
            power.redfish_url, host.name
        )));
    }
    host_power::set(env.pool(), host_id, &power).await?;
    Ok(ApiResponse {
        data: system,
        code: StatusCode::OK,
    }
    .with_audit_event(updated(host, Some(power.redfish_url))))
}

/// How a host is powered off
#[utoipa::path(
    get,
    path = "/v1/hosts/{host_id}/power",
    params(
        ("host_id" = uuid::Uuid, Path, description = "Host unique identifier")
    ),
    responses(
        (status = 200, description = "How the host is powered off", body = HostPower),
        (status = 404, description = "Host not found, or qarax can't power it off")
    ),
    tag = "hosts"
)]
#[instrument(skip(env))]
pub async fn get(
    Extension(env): Extension<App>,
    Path(host_id): Path<Uuid>,
) -> Result<ApiResponse<HostPower>> {
    let power = host_power::get(env.pool(), host_id).await?;
    Ok(ApiResponse {
        data: power.ok_or(Error::NotFound)?.into(),
        code: StatusCode::OK,
    })
}

/// Forget how a host is powered off
#[utoipa::path(
    delete,
    path = "/v1/hosts/{host_id}/power",
    params(
        ("host_id" = uuid::Uuid, Path, description = "Host unique identifier")
    ),
    responses(
        (status = 204, description = "qarax no longer powers the host off"),
        (status = 404, description = "Host not found, or qarax can't power it off")
    ),
    tag = "hosts"
)]
#[instrument(skip(env))]
pub async fn remove(Extension(env): Extension<App>, Path(host_id): Path<Uuid>) -> Result<Response> {
    let host = hosts::require_by_id(env.pool(), host_id).await?;
    if !host_power::delete(env.pool(), host_id).await? {
        return Err(Error::NotFound);
    }
    Ok(StatusCode::NO_CONTENT.with_audit_event(updated(host, None)))
}

/// For the audit log: `host` is powered off at `redfish_url` from now on.
fn updated(host: Host, redfish_url: Option<String>) -> AuditEvent {
    AuditEvent {
        action: AuditAction::Update,
        resource_type: AuditResourceType::Host,
        resource_id: host.id,
        resource_name: Some(host.name),
        metadata: Some(serde_json::json!({ "power": redfish_url })),
    }
}
