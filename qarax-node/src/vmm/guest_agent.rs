//! The node's end of the guest agent: qarax-init, listening on vsock port
//! 7000 in the guest. Both VMMs expose a guest's vsock as a Unix socket on the
//! host, where a client writes `CONNECT <port>` and the VMM answers
//! `OK <port>` once a guest process accepts; while nothing listens on the
//! port, it closes the connection instead. A connection carries one call:
//! one of the node's own requests (ping, shutdown, fork notices), answered
//! with a line of JSON, or one of qarax's, which the node passes through
//! ([`guest_protocol`]).

use std::path::Path;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;
use tracing::debug;

use super::{VmmError, VmmManager};

const MAX_HANDSHAKE_BYTES: usize = 4096;
const MAX_RESPONSE_BYTES: u64 = 1024 * 1024;

/// Asks the agent whether it is up.
const PING: &[u8] = b"{\"ping\":{}}\n";

/// The agent's answer to one of the node's requests.
#[derive(serde::Deserialize)]
pub(crate) struct Ack {
    /// Why it wasn't done; None when it was.
    pub(crate) error: Option<String>,
    /// Whether the guest's workload waits at its fork point; only in the
    /// answer to a ping.
    #[serde(default)]
    pub(crate) fork_point: bool,
}

/// A connection to the guest agent behind `vsock_socket_path`, within
/// `timeout`.
pub(crate) async fn connect(
    vsock_socket_path: &Path,
    timeout: Duration,
) -> Result<tokio::net::UnixStream, VmmError> {
    tokio::time::timeout(timeout, async {
        let mut stream = tokio::net::UnixStream::connect(&vsock_socket_path)
            .await
            .map_err(|e| {
                VmmError::GuestAgentError(format!(
                    "failed to connect to guest-agent socket {}: {}",
                    vsock_socket_path.display(),
                    e
                ))
            })?;

        stream
            .write_all(format!("CONNECT {}\n", guest_protocol::PORT).as_bytes())
            .await
            .map_err(|e| {
                VmmError::GuestAgentError(format!(
                    "failed to open vsock stream to guest agent: {}",
                    e
                ))
            })?;

        // Byte by byte: what follows the handshake is the agent's.
        let mut handshake = Vec::new();
        while !handshake.ends_with(b"\n") {
            if handshake.len() >= MAX_HANDSHAKE_BYTES {
                return Err(VmmError::GuestAgentError(format!(
                    "guest-agent handshake exceeds {MAX_HANDSHAKE_BYTES} bytes"
                )));
            }
            let byte = stream.read_u8().await.map_err(|e| {
                VmmError::GuestAgentError(format!("failed to read guest-agent handshake: {}", e))
            })?;
            handshake.push(byte);
        }
        if !handshake.starts_with(b"OK") {
            return Err(VmmError::GuestAgentError(format!(
                "guest-agent connect failed: {}",
                String::from_utf8_lossy(&handshake).trim_end()
            )));
        }
        Ok(stream)
    })
    .await
    .map_err(|_| VmmError::GuestAgentTimeout(timeout.as_secs()))?
}

/// A connection to the guest agent of `vm_id`, which `manager` owns. The VM's
/// hypervisor is asked how it is only when there is none to be had: the guest
/// may run though the node last knew that it didn't (one that migrated here),
/// or have powered itself off though the node last knew that it ran.
pub(crate) async fn connect_to(
    manager: &dyn VmmManager,
    vm_id: &str,
) -> Result<tokio::net::UnixStream, VmmError> {
    /// How long the agent has to take the connection.
    const TIMEOUT: Duration = Duration::from_secs(5);

    let socket_now = async || {
        manager.get_vm_info(vm_id).await?;
        manager.guest_agent_socket(vm_id).await
    };
    let socket = match manager.guest_agent_socket(vm_id).await {
        Ok(socket) => socket,
        Err(_) => socket_now().await?,
    };
    match connect(&socket, TIMEOUT).await {
        Ok(agent) => Ok(agent),
        Err(e) => {
            socket_now().await?;
            Err(e)
        }
    }
}

/// Send one of the node's own request lines to the guest agent behind
/// `vsock_socket_path` and read its whole answer, within `timeout`.
pub(crate) async fn request(
    vsock_socket_path: &Path,
    request_json: &[u8],
    timeout: Duration,
) -> Result<Vec<u8>, VmmError> {
    let started = Instant::now();
    let mut stream = connect(vsock_socket_path, timeout).await?;
    tokio::time::timeout(timeout.saturating_sub(started.elapsed()), async {
        stream.write_all(request_json).await.map_err(|e| {
            VmmError::GuestAgentError(format!(
                "failed to send a request to the guest agent: {}",
                e
            ))
        })?;

        let mut response = Vec::new();
        stream
            .take(MAX_RESPONSE_BYTES + 1)
            .read_to_end(&mut response)
            .await
            .map_err(|e| {
                VmmError::GuestAgentError(format!("failed to read guest-agent response: {}", e))
            })?;
        if response.len() > MAX_RESPONSE_BYTES as usize {
            return Err(VmmError::GuestAgentError(format!(
                "guest-agent response exceeds {} bytes",
                MAX_RESPONSE_BYTES
            )));
        }
        Ok::<_, VmmError>(response)
    })
    .await
    .map_err(|_| VmmError::GuestAgentTimeout(timeout.as_secs()))?
}

/// Wait until `vm_id`'s guest agent answers, and with `at_fork_point` until
/// its workload waits at its fork point too, at most `timeout`. Fails as soon
/// as the VM stops running.
pub(crate) async fn wait_until_up(
    manager: &dyn VmmManager,
    vm_id: &str,
    timeout: Duration,
    at_fork_point: bool,
) -> Result<(), VmmError> {
    // Until the agent listens, the VMM refuses a connection at once.
    const RETRY_INTERVAL: Duration = Duration::from_millis(50);

    let deadline = Instant::now() + timeout;
    loop {
        let socket = manager.guest_agent_socket(vm_id).await?;
        match ping(&socket).await {
            Ok(ack) if ack.fork_point || !at_fork_point => return Ok(()),
            Ok(_) if Instant::now() < deadline => {
                debug!("The workload of VM {vm_id} is not at its fork point yet");
                tokio::time::sleep(RETRY_INTERVAL).await;
            }
            Ok(_) => {
                return Err(VmmError::GuestAgentError(format!(
                    "the workload of VM {vm_id} did not reach its fork point in {} s",
                    timeout.as_secs()
                )));
            }
            Err(e) if Instant::now() < deadline => {
                debug!("Guest agent of VM {vm_id} does not answer yet: {e}");
                tokio::time::sleep(RETRY_INTERVAL).await;
            }
            Err(e) => {
                debug!("Guest agent of VM {vm_id} did not answer: {e}");
                return Err(VmmError::GuestAgentTimeout(timeout.as_secs()));
            }
        }
    }
}

/// Whether the agent behind `socket` answers, and whether its workload waits
/// at its fork point.
async fn ping(socket: &Path) -> Result<Ack, VmmError> {
    const TIMEOUT: Duration = Duration::from_secs(2);

    let response = request(socket, PING, TIMEOUT).await?;
    serde_json::from_slice(&response)
        .map_err(|e| VmmError::GuestAgentError(format!("invalid guest-agent response: {e}")))
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::net::UnixListener;

    use super::*;

    /// A VMM's vsock socket with the agent listening behind it: it answers
    /// one connection's request with `answer`, and returns the request.
    fn agent(socket: &Path, answer: &'static str) -> tokio::task::JoinHandle<String> {
        let listener = UnixListener::bind(socket).unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut connect = String::new();
            stream.read_line(&mut connect).await.unwrap();
            assert_eq!(connect, "CONNECT 7000\n");
            stream.get_mut().write_all(b"OK 7000\n").await.unwrap();
            let mut request = String::new();
            stream.read_line(&mut request).await.unwrap();
            stream.get_mut().write_all(answer.as_bytes()).await.unwrap();
            request
        })
    }

    #[tokio::test]
    async fn an_agent_answers_a_ping_with_whether_its_workload_is_at_its_fork_point() {
        for (answer, fork_point) in [
            (r#"{"error":null,"fork_point":true}"#, true),
            (r#"{"error":null,"fork_point":false}"#, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("vsock");
            let served = agent(&socket, answer);
            let ack = ping(&socket).await.unwrap();
            assert_eq!(ack.fork_point, fork_point);
            assert_eq!(served.await.unwrap().as_bytes(), PING);
        }
    }

    #[tokio::test]
    async fn a_closed_connection_is_no_answer() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("vsock");
        let listener = UnixListener::bind(&socket).unwrap();
        // What the VMM does while nothing in the guest listens on the port.
        let vmm = tokio::spawn(async move { drop(listener.accept().await.unwrap()) });
        assert!(ping(&socket).await.is_err());
        vmm.await.unwrap();
    }
}
