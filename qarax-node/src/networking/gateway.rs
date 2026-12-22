//! What an isolated network's gateway, this host's bridge, serves its guests:
//! names ([`dns`]) and connections to hosts by name ([`egress`]). The sockets
//! are bound to the bridge, so only that network's guests can use them.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::{Context, Result};
use tokio::net::{TcpListener, UdpSocket};
use tokio::task::JoinHandle;
use tracing::info;

use super::dns;
use super::egress::{self, Policies};

static GATEWAYS: LazyLock<Mutex<HashMap<String, Vec<JoinHandle<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Start (or restart) the services on `bridge`, at `gateway`, its address.
pub async fn start(bridge: &str, gateway: Ipv4Addr, policies: Arc<Policies>) -> Result<()> {
    info!("Serving DNS and egress by hostname on {bridge} ({gateway})");
    // A re-attach restarts them: the old listeners must be closed before their
    // ports can be bound again.
    stop(bridge).await;
    let udp = bind(bridge, gateway, dns::PORT, socket2::Type::DGRAM)?;
    let udp = Arc::new(UdpSocket::from_std(udp.into()).context("Failed to wrap UDP socket")?);
    let tcp = listen(bridge, gateway, dns::PORT)?;
    let proxy = listen(bridge, gateway, egress::PROXY_PORT)?;

    let name = bridge.to_string();
    let services = vec![
        tokio::spawn(dns::serve_udp(udp, name.clone(), policies.clone())),
        tokio::spawn(dns::serve_tcp(tcp, name.clone(), policies.clone())),
        tokio::spawn(egress::serve(proxy, name, policies)),
    ];
    GATEWAYS
        .lock()
        .unwrap()
        .insert(bridge.to_string(), services);
    Ok(())
}

/// Stop the services on `bridge`, returning once their sockets are closed.
pub async fn stop(bridge: &str) {
    let Some(services) = GATEWAYS.lock().unwrap().remove(bridge) else {
        return;
    };
    info!("Stopping the gateway services on {bridge}");
    for service in services {
        service.abort();
        // Cancelled, as asked: the task and its socket are gone.
        let _ = service.await;
    }
}

fn listen(bridge: &str, gateway: Ipv4Addr, port: u16) -> Result<TcpListener> {
    let socket = bind(bridge, gateway, port, socket2::Type::STREAM)?;
    socket
        .listen(128)
        .with_context(|| format!("Failed to listen on {gateway}:{port}"))?;
    TcpListener::from_std(socket.into()).context("Failed to wrap TCP listener")
}

fn bind(
    bridge: &str,
    gateway: Ipv4Addr,
    port: u16,
    kind: socket2::Type,
) -> Result<socket2::Socket> {
    let socket = socket2::Socket::new(socket2::Domain::IPV4, kind, None)
        .context("Failed to create a gateway socket")?;
    // A restart rebinds while the old task's socket may still be open.
    socket
        .set_reuse_address(true)
        .context("Failed to set SO_REUSEADDR")?;
    socket
        .bind_device(Some(bridge.as_bytes()))
        .context("Failed to bind a gateway socket to the bridge")?;
    let addr = SocketAddr::from((gateway, port));
    socket
        .bind(&addr.into())
        .with_context(|| format!("Failed to bind to {addr}"))?;
    socket
        .set_nonblocking(true)
        .context("Failed to set a gateway socket non-blocking")?;
    Ok(socket)
}
