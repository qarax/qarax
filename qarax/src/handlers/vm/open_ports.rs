//! The ports of a VM's guest that the ingress ([`crate::handlers::ingress`])
//! takes requests to without an API token.

use std::num::NonZeroU16;

use axum::{Extension, extract::Path, response::Response};
use http::StatusCode;
use tracing::instrument;
use uuid::Uuid;

use crate::{
    App,
    handlers::{
        Result,
        audit::{AuditEvent, AuditEventExt},
    },
    model::{
        audit_log::{AuditAction, AuditResourceType},
        vms,
    },
};

/// Open a port of a VM
///
/// The ingress then takes requests to the port without an API token, from
/// whoever reaches it, and wakes the VM for them if it is suspended. A new VM
/// has no open ports, and neither has a fork, whatever its source has. With
/// API tokens off, the ingress takes requests to every port as it is.
#[utoipa::path(
    put,
    path = "/v1/vms/{vm_id}/open-ports/{port}",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier"),
        ("port" = u16, Path, minimum = 1, description = "The port, on the guest's loopback")
    ),
    responses(
        (status = 204, description = "The port is open"),
        (status = 400, description = "Not a port"),
        (status = 404, description = "VM not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn open_port(
    Extension(env): Extension<App>,
    Path((vm_id, port)): Path<(Uuid, NonZeroU16)>,
) -> Result<Response> {
    let name = vms::open_port(env.pool(), vm_id, port).await?;
    Ok(changed(
        vm_id,
        name,
        serde_json::json!({ "opened_port": port }),
    ))
}

/// Close a port of a VM
///
/// The ingress takes requests to the port only with an API token again.
/// Connections that are open stay so.
#[utoipa::path(
    delete,
    path = "/v1/vms/{vm_id}/open-ports/{port}",
    params(
        ("vm_id" = uuid::Uuid, Path, description = "VM unique identifier"),
        ("port" = u16, Path, minimum = 1, description = "The port, on the guest's loopback")
    ),
    responses(
        (status = 204, description = "The port isn't open"),
        (status = 400, description = "Not a port"),
        (status = 404, description = "VM not found"),
        (status = 500, description = "Internal server error")
    ),
    tag = "vms"
)]
#[instrument(skip(env))]
pub async fn close_port(
    Extension(env): Extension<App>,
    Path((vm_id, port)): Path<(Uuid, NonZeroU16)>,
) -> Result<Response> {
    let name = vms::close_port(env.pool(), vm_id, port).await?;
    Ok(changed(
        vm_id,
        name,
        serde_json::json!({ "closed_port": port }),
    ))
}

fn changed(vm_id: Uuid, name: String, change: serde_json::Value) -> Response {
    StatusCode::NO_CONTENT.with_audit_event(AuditEvent {
        action: AuditAction::Update,
        resource_type: AuditResourceType::Vm,
        resource_id: vm_id,
        resource_name: Some(name),
        metadata: Some(change),
    })
}
