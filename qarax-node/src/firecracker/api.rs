use std::{
    convert::Infallible,
    path::{Path, PathBuf},
};

use bytes::Bytes;
use firecracker_rust_sdk::{
    client::TokioIo,
    models::{InstanceInfo, Vsock},
};
use http_body_util::{BodyExt, Empty, Full, combinators::BoxBody};
use hyper::Request;

use super::*;
use crate::vmm::VMM_ANSWER_TIMEOUT;

impl FirecrackerManager {
    pub(super) async fn put_vsock_device(
        socket_path: &Path,
        vsock: &Vsock,
    ) -> Result<(), VmmError> {
        Self::api_request(socket_path, "PUT", "/vsock", vsock).await
    }

    /// One request to the Firecracker API at `socket_path`, for what the SDK
    /// has no call for.
    pub(super) async fn api_request(
        socket_path: &Path,
        method: &str,
        path: &str,
        body: &impl serde::Serialize,
    ) -> Result<(), VmmError> {
        let body = serde_json::to_vec(body)
            .map_err(|e| VmmError::InvalidConfig(format!("invalid body for {path}: {e}")))?;
        let request = Request::builder()
            .method(method)
            .uri(format!("http://localhost{path}"))
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .body(BoxBody::new(Full::<Bytes>::new(Bytes::from(body))))
            .map_err(|e| VmmError::ProcessError(format!("failed to build {method} {path}: {e}")))?;
        Self::send(socket_path, request).await?;
        Ok(())
    }

    /// What Firecracker reports of its instance, given up on if it doesn't
    /// answer within [`VMM_ANSWER_TIMEOUT`]. A request dropped unanswered
    /// closes the connection it went on, so this one has its own: the SDK
    /// handle's would fail every request after it.
    pub(super) async fn describe_instance(socket_path: &Path) -> Result<InstanceInfo, VmmError> {
        let request = Request::builder()
            .method("GET")
            .uri("http://localhost/")
            .header("Accept", "application/json")
            .body(BoxBody::new(Empty::<Bytes>::new()))
            .map_err(|e| VmmError::ProcessError(format!("failed to build GET /: {e}")))?;
        let Ok(body) =
            tokio::time::timeout(VMM_ANSWER_TIMEOUT, Self::send(socket_path, request)).await
        else {
            warn!(
                "Firecracker at {} did not answer GET / within {}s",
                socket_path.display(),
                VMM_ANSWER_TIMEOUT.as_secs()
            );
            return Err(VmmError::ProcessError(format!(
                "no answer to GET / within {}s",
                VMM_ANSWER_TIMEOUT.as_secs()
            )));
        };
        serde_json::from_slice(&body?)
            .map_err(|e| VmmError::ProcessError(format!("unexpected instance info: {e}")))
    }

    /// Send `request` to the Firecracker API at `socket_path` on a connection
    /// of its own, and read the body of its answer.
    async fn send(
        socket_path: &Path,
        request: Request<BoxBody<Bytes, Infallible>>,
    ) -> Result<Bytes, VmmError> {
        let (method, path) = (request.method().clone(), request.uri().path().to_string());
        let stream = tokio::net::UnixStream::connect(socket_path)
            .await
            .map_err(|e| {
                VmmError::ProcessError(format!(
                    "failed to connect to Firecracker API socket {}: {}",
                    socket_path.display(),
                    e
                ))
            })?;

        let io = TokioIo::new(stream);
        let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
            .await
            .map_err(|e| {
                VmmError::ProcessError(format!(
                    "failed to establish Firecracker API connection {}: {}",
                    socket_path.display(),
                    e
                ))
            })?;
        tokio::spawn(conn);
        sender.ready().await.map_err(|e| {
            VmmError::ProcessError(format!(
                "Firecracker API connection was not ready {}: {}",
                socket_path.display(),
                e
            ))
        })?;

        let response = sender
            .send_request(request)
            .await
            .map_err(|e| VmmError::ProcessError(format!("Firecracker {method} {path}: {e}")))?;
        let status = response.status();
        let body = response
            .into_body()
            .collect()
            .await
            .map_err(|e| {
                VmmError::ProcessError(format!(
                    "failed to read Firecracker's answer to {method} {path}: {e}"
                ))
            })?
            .to_bytes();
        if !status.is_success() {
            return Err(VmmError::ProcessError(format!(
                "Firecracker {method} {path} failed ({}): {}",
                status,
                String::from_utf8_lossy(&body)
            )));
        }

        Ok(body)
    }

    /// The host end of `vm_id`'s guest-agent vsock, while the VM runs.
    pub(super) async fn guest_agent_socket(&self, vm_id: &str) -> Result<PathBuf, VmmError> {
        let instance = self.lock_vm(vm_id).await?;
        if instance.status() != VmStatus::Running {
            return Err(VmmError::GuestAgentUnavailable(format!(
                "VM {} is not running",
                vm_id
            )));
        }
        Self::vsock_socket_path_from_config(&instance.proto_config.vsock).ok_or_else(|| {
            VmmError::GuestAgentUnavailable(format!(
                "exec guest agent is not configured for VM {}",
                vm_id
            ))
        })
    }
}
