use super::*;

impl VmManager {
    /// Send a request that Cloud Hypervisor answers at once, and give it up
    /// if no answer comes within [`VMM_ANSWER_TIMEOUT`]. A VMM that takes
    /// that long has stopped answering (a device thread stuck on its storage,
    /// say), and waiting on would hold up the caller, often with its VM's
    /// lock, for good. Cloud Hypervisor carries on with a request given up
    /// on, so it may still take effect. Each request goes on a connection of
    /// its own, so one given up on leaves nothing broken for the next.
    pub(super) async fn send_api_request(
        socket_path: &PathBuf,
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> Result<String, VmManagerError> {
        let request = Self::send_api_request_without_deadline(socket_path, method, path, body);
        let Ok(answer) = tokio::time::timeout(VMM_ANSWER_TIMEOUT, request).await else {
            warn!(
                "Cloud Hypervisor at {} did not answer {method} {path} within {}s",
                socket_path.display(),
                VMM_ANSWER_TIMEOUT.as_secs()
            );
            return Err(VmManagerError::NoAnswer(format!("{method} {path}")));
        };
        answer
    }

    /// Send a request whose work grows with the guest, and wait for its
    /// answer however long that takes: a boot or a memory resize allocates
    /// guest memory (and touches all of it with `prefault`), a snapshot
    /// writes it out and a restore reads it back, and an incoming migration
    /// lasts as long as the transfer.
    pub(super) async fn send_api_request_without_deadline(
        socket_path: &PathBuf,
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> Result<String, VmManagerError> {
        let stream = UnixStream::connect(socket_path)
            .await
            .map_err(VmManagerError::SpawnError)?;

        let io = TokioIo::new(stream);
        let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
            .await
            .map_err(|e| VmManagerError::ProcessError(e.to_string()))?;

        tokio::spawn(conn);

        let request = if let Some(body_str) = body {
            let body_bytes = Bytes::from(body_str.to_string());
            Request::builder()
                .method(method)
                .uri(format!("http://localhost{}", path))
                .header("Accept", "application/json")
                .header("Content-Type", "application/json")
                .body(BoxBody::new(Full::new(body_bytes)))
                .map_err(|e| VmManagerError::ProcessError(e.to_string()))?
        } else {
            Request::builder()
                .method(method)
                .uri(format!("http://localhost{}", path))
                .header("Accept", "application/json")
                .body(BoxBody::new(Empty::new()))
                .map_err(|e| VmManagerError::ProcessError(e.to_string()))?
        };

        let response = sender
            .send_request(request)
            .await
            .map_err(|e| VmManagerError::ProcessError(e.to_string()))?;

        let status = response.status();

        let mut body_bytes = http_body_util::BodyStream::new(response.into_body());
        let mut bytes = bytes::BytesMut::new();
        while let Some(chunk) = body_bytes.next().await {
            if let Ok(chunk) = chunk
                && let Ok(data) = chunk.into_data()
            {
                bytes.extend_from_slice(&data);
            }
        }

        let body = String::from_utf8_lossy(&bytes).to_string();

        if !status.is_success() {
            return Err(VmManagerError::ProcessError(format!(
                "API request {} {} failed: HTTP {} — {}",
                method, path, status, body
            )));
        }

        Ok(body)
    }
}
