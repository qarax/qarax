//! The ingress: HTTP from outside to the servers in VMs' guests, on a listener
//! of its own. A request to `http://<port>-<VM>.<domain>/` goes to that port on
//! the guest's loopback, through the guest agent ([`crate::guest`]), so the VM
//! needs no NIC. It counts as a call to the guest: the ingress holds it while
//! a suspended VM wakes, and the VM isn't idle until its response has ended.
//!
//! Each server gets a hostname, and so an origin, of its own: a page from a
//! guest must not read what the browser keeps for another's, or for the UI,
//! which keeps an API token.

use std::net::SocketAddr;

use axum::{
    Router,
    body::Body,
    extract::{ConnectInfo, Request, State},
    middleware,
    response::{IntoResponse, Response},
};
use http::{
    HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, Version,
    header::{
        CONNECTION, HOST, PROXY_AUTHENTICATE, PROXY_AUTHORIZATION, TE, TRAILER, TRANSFER_ENCODING,
        UPGRADE,
    },
    uri::{Authority, PathAndQuery},
};
use http_body_util::BodyExt;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use tracing::{debug, instrument};
use uuid::Uuid;

use crate::{App, auth::admit_to_any_port, errors::Error, model::vms};

use super::{Result, guest::vm_guest, reject_maintenance_requests};

const X_FORWARDED_FOR: HeaderName = HeaderName::from_static("x-forwarded-for");

#[derive(Clone)]
struct Ingress {
    env: App,
    domain: String,
}

/// The ingress for the hostnames under `domain`.
pub fn router(env: App, domain: &str) -> Router {
    Router::new()
        .fallback(serve)
        .layer(middleware::from_fn_with_state(
            env.clone(),
            reject_maintenance_requests,
        ))
        .with_state(Ingress {
            env,
            domain: domain.to_ascii_lowercase(),
        })
}

#[instrument(name = "ingress", skip_all, fields(method = %request.method(), host, path = request.uri().path()))]
async fn serve(
    State(Ingress { env, domain }): State<Ingress>,
    ConnectInfo(client): ConnectInfo<SocketAddr>,
    mut request: Request,
) -> Response {
    let Some(host) = requested_host(&request) else {
        return (StatusCode::BAD_REQUEST, "the request names no host\n").into_response();
    };
    tracing::Span::current().record("host", host.as_str());
    let any_port = admit_to_any_port(&env, request.headers_mut());
    let name = host.host().to_ascii_lowercase();
    let Some((port, vm)) = target(&name, &domain) else {
        return (
            StatusCode::NOT_FOUND,
            format!("a VM's server is at <port>-<VM name or ID>.{domain}\n"),
        )
            .into_response();
    };
    let response = async {
        let vm_id = called_vm(&env, port, vm, any_port).await?;
        forward(&env, port, vm_id, &host, client, request).await
    };
    response
        .await
        .unwrap_or_else(|e| as_gateway(e).into_response())
}

/// The VM named `vm`, by its name or ID, if the request may go to `port` of
/// it: `any_port`, or it has the port open. One that may not doesn't wake it,
/// and is told the same of a VM that doesn't exist.
async fn called_vm(env: &App, port: u16, vm: &str, any_port: bool) -> Result<Uuid> {
    let called = vms::called(env.pool(), vm).await?;
    let open = called
        .as_ref()
        .is_some_and(|vm| vm.open_ports.contains(&port.into()));
    if !any_port && !open {
        return Err(Error::Unauthorized);
    }
    Ok(called.ok_or(Error::NotFound)?.id)
}

/// The host a request is for: in its URI over HTTP/2, in its Host header
/// otherwise.
fn requested_host(request: &Request) -> Option<Authority> {
    request.uri().authority().cloned().or_else(|| {
        let host = request.headers().get(HOST)?;
        Authority::try_from(host.as_bytes()).ok()
    })
}

/// The port and the VM, by its name or ID, that `host` names:
/// `<port>-<VM>.<domain>`.
fn target<'a>(host: &'a str, domain: &str) -> Option<(u16, &'a str)> {
    let label = host.strip_suffix(domain)?.strip_suffix('.')?;
    let (port, vm) = label.split_once('-')?;
    Some((port.parse().ok()?, vm))
}

/// A failure to reach a server in a guest, as a gateway reports one: what the
/// API calls a conflict or a bad request (a VM that is stopped or has no guest
/// agent) isn't one of the client's, who asked the server for something.
fn as_gateway(error: Error) -> Error {
    match error {
        Error::Conflict(why) | Error::UnprocessableEntity(why) | Error::TooManyRequests(why) => {
            Error::BadGateway(why)
        }
        other => other,
    }
}

/// Send `request` to `port` of the guest of a VM, woken first if it is
/// suspended, and return the server's response, which streams.
async fn forward(
    env: &App,
    port: u16,
    vm_id: Uuid,
    host: &Authority,
    client: SocketAddr,
    mut request: Request,
) -> Result<Response> {
    let (guest, activity) = vm_guest(env, vm_id).await?;
    let connection = guest.connect(port).await?;

    let upgraded_client = hyper::upgrade::on(&mut request);
    let server_error = |e: hyper::Error| {
        Error::BadGateway(format!(
            "the server on port {port} of VM {vm_id} did not answer: {e}"
        ))
    };
    // A connection to the guest carries one request, and closes once its
    // response has ended or been dropped.
    let (mut server, connection) = http1::handshake(TokioIo::new(connection))
        .await
        .map_err(server_error)?;
    tokio::spawn(async move {
        if let Err(e) = connection.with_upgrades().await {
            debug!(vm_id = %vm_id, port, error = %e, "Connection to a guest's server failed");
        }
    });
    let mut response = server
        .send_request(to_server(request, host, client))
        .await
        .map_err(server_error)?;

    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
        let upgraded_server = hyper::upgrade::on(&mut response);
        tokio::spawn(async move {
            // Until either side closes the connection.
            let _activity = activity;
            let ended = async {
                let (client, server) = tokio::try_join!(upgraded_client, upgraded_server)?;
                tokio::io::copy_bidirectional(&mut TokioIo::new(client), &mut TokioIo::new(server))
                    .await?;
                anyhow::Ok(())
            };
            if let Err(e) = ended.await {
                debug!(vm_id = %vm_id, port, error = %e, "Upgraded connection failed");
            }
        });
        return Ok(response.map(Body::new));
    }

    strip_hop_by_hop(response.headers_mut());
    *response.version_mut() = Version::HTTP_11;
    Ok(response.map(|body| {
        Body::new(body.map_frame(move |frame| {
            let _until_the_body_ends = &activity;
            frame
        }))
    }))
}

/// `request`, as the server in the guest gets it: for the `host` its client
/// asked for, with the client's address added to X-Forwarded-For.
fn to_server(request: Request, host: &Authority, client: SocketAddr) -> Request {
    let (mut parts, body) = request.into_parts();
    let path = parts.uri.path_and_query().cloned();
    parts.uri = Uri::from(path.unwrap_or_else(|| PathAndQuery::from_static("/")));
    parts.version = Version::HTTP_11;

    let headers = &mut parts.headers;
    let upgrade = headers.get(UPGRADE).cloned();
    strip_hop_by_hop(headers);
    if let Some(protocol) = upgrade {
        headers.insert(CONNECTION, HeaderValue::from_static("upgrade"));
        headers.insert(UPGRADE, protocol);
    }
    let as_value = |value: &str| HeaderValue::from_str(value).expect("visible ASCII");
    headers.insert(HOST, as_value(host.as_str()));
    headers.append(X_FORWARDED_FOR, as_value(&client.ip().to_string()));
    Request::from_parts(parts, body)
}

/// Remove the headers that are about the connection a message came on
/// (RFC 9110, 7.6.1), not the message.
fn strip_hop_by_hop(headers: &mut HeaderMap) {
    let named: Vec<HeaderName> = headers
        .get_all(CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| name.trim().parse().ok())
        .collect();
    let always = [
        CONNECTION,
        PROXY_AUTHENTICATE,
        PROXY_AUTHORIZATION,
        TE,
        TRAILER,
        TRANSFER_ENCODING,
        UPGRADE,
        HeaderName::from_static("keep-alive"),
        HeaderName::from_static("proxy-connection"),
    ];
    for name in named.into_iter().chain(always) {
        headers.remove(name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hostname_names_a_port_and_a_vm() {
        let id = "6f1c2a9e-0000-4000-8000-000000000001";
        for (host, expected) in [
            ("8080-agent.vms.lan", Some((8080, "agent"))),
            ("8080-my-agent.vms.lan", Some((8080, "my-agent"))),
            (&format!("80-{id}.vms.lan"), Some((80, id))),
            ("agent.vms.lan", None),
            ("http-agent.vms.lan", None),
            ("65536-agent.vms.lan", None),
            ("vms.lan", None),
            ("8080-agent.other.lan", None),
            // Another domain that ends the same.
            ("8080-agent.evilvms.lan", None),
        ] {
            assert_eq!(target(host, "vms.lan"), expected, "{host}");
        }
    }

    #[test]
    fn headers_about_the_clients_connection_stay_with_it() {
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("connection", "keep-alive, x-this-hop"),
            ("keep-alive", "timeout=5"),
            ("x-this-hop", "1"),
            ("transfer-encoding", "chunked"),
            ("authorization", "Bearer for-the-guest"),
        ] {
            headers.insert(name, HeaderValue::from_static(value));
        }
        strip_hop_by_hop(&mut headers);
        let left: Vec<_> = headers.keys().map(HeaderName::as_str).collect();
        assert_eq!(left, ["authorization"]);
    }
}
