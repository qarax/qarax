//! Secrets a VM uses without having them.
//!
//! The guest holds a placeholder for each. Its TLS connections to a secret's
//! hosts end here, at the gateway's proxy ([`super::egress`]), with a certificate
//! from the VM's own CA, which its guest trusts. The proxy puts the secret in
//! the place of the placeholder in the headers of each request, and sends it to
//! the host over a TLS connection of its own, which it verifies.
//!
//! A request on such a connection must be for the host the connection is to.
//! Sites that share an address take requests for one another, and a guest that
//! connects to a secret's host and names another in `Host` would have it sent
//! there. Requests are parsed and written anew, so that what is checked is what
//! is sent.
//!
//! The secrets are in this process's memory only. After a restart the control
//! plane sends them again, before the gateway's services start.

use std::pin::pin;
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use bytes::Bytes;
use common::hostname::{Hostname, HostnamePattern};
use http_body_util::{Either, Full};
use hyper::body::Incoming;
use hyper::client::conn::{http1, http2};
use hyper::header::{HOST, HeaderMap, HeaderValue};
use hyper::service::service_fn;
use hyper::upgrade::OnUpgrade;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto;
use rcgen::{
    CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, Issuer, KeyPair,
};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::server::Accepted;
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use tokio::io::copy_bidirectional;
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::timeout;
use tokio_rustls::server::StartHandshake;
use tokio_rustls::{TlsConnector, client, server};
use tracing::warn;

use super::egress::{CONNECT_TIMEOUT, Policy, host_of_authority};
use crate::rpc::node::VmSecrets;

const HTTP2: &[u8] = b"h2";
const HTTP1: &[u8] = b"http/1.1";

static CRYPTO: LazyLock<Arc<CryptoProvider>> =
    LazyLock::new(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()));

/// The CAs this host trusts, which vouch for a secret's hosts.
pub(super) static HOST_CAS: LazyLock<Arc<RootCertStore>> = LazyLock::new(|| {
    let found = rustls_native_certs::load_native_certs();
    for e in &found.errors {
        warn!("Failed to load some of the host's CA certificates: {e}");
    }
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(found.certs);
    Arc::new(roots)
});

/// The secrets of a VM, and the CA its guest trusts. No Debug: a value isn't
/// for logs.
pub struct Secrets {
    ca: Issuer<'static, KeyPair>,
    secrets: Vec<Secret>,
}

struct Secret {
    placeholder: String,
    value: String,
    hosts: Vec<HostnamePattern>,
}

impl Secret {
    fn is_for(&self, host: &Hostname) -> bool {
        self.hosts.iter().any(|hosts| hosts.matches(host))
    }
}

impl TryFrom<&VmSecrets> for Secrets {
    type Error = anyhow::Error;

    fn try_from(sent: &VmSecrets) -> Result<Self> {
        let key = KeyPair::from_pem(&sent.ca_key).context("Invalid CA key")?;
        let ca = Issuer::from_ca_cert_pem(&sent.ca_certificate, key)
            .context("Invalid CA certificate")?;
        let secrets = sent.secrets.iter().map(|secret| {
            if HeaderValue::from_str(&secret.value).is_err() {
                bail!("A secret's value can't be in a header");
            }
            Ok(Secret {
                placeholder: secret.placeholder.clone(),
                value: secret.value.clone(),
                hosts: secret
                    .hosts
                    .iter()
                    .map(|hosts| hosts.parse())
                    .collect::<Result<_, _>>()?,
            })
        });
        Ok(Self {
            ca,
            secrets: secrets.collect::<Result<_>>()?,
        })
    }
}

impl Secrets {
    /// Whether `host` gets any of them.
    pub(super) fn are_for(&self, host: &Hostname) -> bool {
        self.secrets.iter().any(|secret| secret.is_for(host))
    }

    /// `text` with the values of the secrets for `host` in it. None when it has
    /// no placeholder of theirs.
    fn put_in(&self, text: &str, host: &Hostname) -> Option<String> {
        let mut with = text.to_string();
        for secret in self.secrets.iter().filter(|secret| secret.is_for(host)) {
            with = with.replace(&secret.placeholder, &secret.value);
        }
        (with != text).then_some(with)
    }

    /// Put the values of the secrets for `host` in `headers`, in Basic
    /// credentials too, which are encoded.
    fn put_in_headers(&self, headers: &mut HeaderMap, host: &Hostname) {
        for header in headers.values_mut() {
            let Ok(text) = header.to_str() else { continue };
            let basic = text
                .split_once(' ')
                .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("basic"))
                .and_then(|(_, encoded)| BASE64_STANDARD.decode(encoded).ok())
                .and_then(|decoded| String::from_utf8(decoded).ok());
            let with = match basic {
                Some(credentials) => self
                    .put_in(&credentials, host)
                    .map(|with| format!("Basic {}", BASE64_STANDARD.encode(with))),
                None => self.put_in(text, host),
            };
            if let Some(with) = with {
                *header = HeaderValue::from_str(&with).expect("the values were checked");
                // HTTP/2 mustn't keep it in its compression tables.
                header.set_sensitive(true);
            }
        }
    }

    /// TLS for a guest that connects to `host`, speaking `protocol`.
    fn server_config(&self, host: &Hostname, protocol: Option<&[u8]>) -> Result<ServerConfig> {
        let key = KeyPair::generate()?;
        let mut params = CertificateParams::new([host.to_string()])?;
        // Its real name is an alternative one. This one can't be over 64 bytes.
        params.distinguished_name = DistinguishedName::new();
        params
            .distinguished_name
            .push(DnType::CommonName, "qarax egress proxy");
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        // Python's default checks want it.
        params.use_authority_key_identifier_extension = true;
        // A guest's clock can be far behind: a suspended VM's, say.
        params.not_before = rcgen::date_time_ymd(2000, 1, 1);
        params.not_after = rcgen::date_time_ymd(2049, 12, 31);
        let certificate = params.signed_by(&key, &self.ca)?;
        let key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(key.serialize_der()));
        let mut config = ServerConfig::builder_with_provider(CRYPTO.clone())
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(vec![certificate.der().clone()], key)?;
        config.alpn_protocols = protocol.map(<[u8]>::to_vec).into_iter().collect();
        Ok(config)
    }
}

/// Relay the requests a guest makes to `host`, on `guest`, which it opened with
/// `hello`, to `site`, a connection to that host, with the secrets in `policy`.
pub(super) async fn relay(
    guest: TcpStream,
    hello: Accepted,
    host: Hostname,
    site: TcpStream,
    roots: Arc<RootCertStore>,
    policy: watch::Receiver<Policy>,
) -> Result<()> {
    let handshakes = handshakes(guest, hello, &host, site, roots, &policy);
    let (guest, site) = timeout(CONNECT_TIMEOUT, handshakes)
        .await
        .context("a TLS handshake took too long")??;

    // The guest's connection speaks what the site's does.
    let is_http2 = site.get_ref().1.alpn_protocol() == Some(HTTP2);
    let (site, closed) = Site::new(site, is_http2).await?;
    let relay = Arc::new(Relay {
        host,
        site,
        policy,
        upgraded: Mutex::new(None),
    });
    let server = auto::Builder::new(TokioExecutor::new());
    let server = if is_http2 {
        server.http2_only()
    } else {
        server.http1_only()
    };
    let requests = service_fn(|request| relay.clone().forward(request));
    let mut guest = pin!(server.serve_connection_with_upgrades(TokioIo::new(guest), requests));
    let served = tokio::select! {
        served = guest.as_mut() => served,
        // The guest's connection is to end with the site's, once it has the
        // answers that came.
        _ = closed => {
            guest.as_mut().graceful_shutdown();
            guest.await
        }
    };
    served.map_err(|e| anyhow::anyhow!(e))?;

    let upgraded = relay.upgraded.lock().unwrap().take();
    if let Some((guest, site)) = upgraded {
        let (guest, site) = tokio::try_join!(guest, site)?;
        copy_bidirectional(&mut TokioIo::new(guest), &mut TokioIo::new(site)).await?;
    }
    Ok(())
}

/// Connect TLS to the site, then the guest, with the protocol the two agree on
/// for HTTP.
async fn handshakes(
    guest: TcpStream,
    hello: Accepted,
    host: &Hostname,
    site: TcpStream,
    roots: Arc<RootCertStore>,
    policy: &watch::Receiver<Policy>,
) -> Result<(server::TlsStream<TcpStream>, client::TlsStream<TcpStream>)> {
    let mut config = ClientConfig::builder_with_provider(CRYPTO.clone())
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = hello
        .client_hello()
        .alpn()
        .into_iter()
        .flatten()
        .filter(|protocol| [HTTP2, HTTP1].contains(protocol))
        .map(<[u8]>::to_vec)
        .collect();
    let site = TlsConnector::from(Arc::new(config))
        .connect(ServerName::try_from(host.to_string())?, site)
        .await
        .with_context(|| format!("no TLS with {host}"))?;

    let secrets = policy.borrow().secrets_for(host).context("no secrets")?;
    let config = secrets.server_config(host, site.get_ref().1.alpn_protocol())?;
    let guest = StartHandshake::from_parts(hello, guest)
        .into_stream(Arc::new(config))
        .await
        .context("the guest refused the certificate")?;
    Ok((guest, site))
}

/// The proxy's end of its connection to a site.
enum Site {
    /// Takes a request at a time.
    Http1(tokio::sync::Mutex<http1::SendRequest<Incoming>>),
    Http2(http2::SendRequest<Incoming>),
}

impl Site {
    /// And what ends when the connection does.
    async fn new(
        tls: client::TlsStream<TcpStream>,
        is_http2: bool,
    ) -> Result<(Self, tokio::task::JoinHandle<()>)> {
        let io = TokioIo::new(tls);
        // Each connection's error is its requests' too.
        Ok(if is_http2 {
            let (requests, connection) = http2::handshake(TokioExecutor::new(), io).await?;
            let closed = tokio::spawn(async move { drop(connection.await) });
            (Self::Http2(requests), closed)
        } else {
            let (requests, connection) = http1::handshake(io).await?;
            let closed = tokio::spawn(async move { drop(connection.with_upgrades().await) });
            (Self::Http1(requests.into()), closed)
        })
    }

    async fn send(&self, request: Request<Incoming>) -> hyper::Result<Response<Incoming>> {
        match self {
            Self::Http1(requests) => {
                let mut requests = requests.lock().await;
                requests.ready().await?;
                requests.send_request(request).await
            }
            Self::Http2(requests) => {
                let mut requests = requests.clone();
                requests.ready().await?;
                requests.send_request(request).await
            }
        }
    }
}

/// A guest's connection to a secret's host.
struct Relay {
    host: Hostname,
    site: Site,
    policy: watch::Receiver<Policy>,
    /// Both ends, once they go on with another protocol: a WebSocket's.
    upgraded: Mutex<Option<(OnUpgrade, OnUpgrade)>>,
}

impl Relay {
    async fn forward(
        self: Arc<Self>,
        mut request: Request<Incoming>,
    ) -> hyper::Result<Response<Either<Incoming, Full<Bytes>>>> {
        if !is_for(&request, &self.host) {
            return Ok(refusal(
                StatusCode::MISDIRECTED_REQUEST,
                "This connection takes requests for the host it was opened to only\n",
            ));
        }
        // Those of now: they may have changed since the connection opened.
        let Some(secrets) = self.policy.borrow().secrets_for(&self.host) else {
            return Ok(refusal(
                StatusCode::FORBIDDEN,
                "This VM has no secrets for this host any more\n",
            ));
        };
        secrets.put_in_headers(request.headers_mut(), &self.host);
        let guest = hyper::upgrade::on(&mut request);
        let mut response = self.site.send(request).await?;
        if response.status() == StatusCode::SWITCHING_PROTOCOLS {
            let site = hyper::upgrade::on(&mut response);
            *self.upgraded.lock().unwrap() = Some((guest, site));
        }
        Ok(response.map(Either::Left))
    }
}

/// Whether all that `request` says of its host is that it is `host`.
fn is_for<T>(request: &Request<T>, host: &Hostname) -> bool {
    // HTTP/2's :authority, or a whole URL in place of the path.
    let authority = request.uri().authority().map(|a| a.as_str().as_bytes());
    let headers = request.headers().get_all(HOST);
    let mut named = authority
        .into_iter()
        .chain(headers.iter().map(HeaderValue::as_bytes))
        .peekable();
    named.peek().is_some() && named.all(|named| host_of_authority(named).is_ok_and(|h| h == *host))
}

fn refusal(status: StatusCode, why: &'static str) -> Response<Either<Incoming, Full<Bytes>>> {
    let mut response = Response::new(Either::Right(Full::from(why)));
    *response.status_mut() = status;
    response
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use http_body_util::{BodyExt, Empty};
    use hyper::header::{AUTHORIZATION, CONNECTION, UPGRADE};
    use rcgen::{BasicConstraints, Certificate, IsCa, KeyUsagePurpose};
    use rustls::pki_types::CertificateDer;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_rustls::{LazyConfigAcceptor, TlsAcceptor};

    use super::*;
    use crate::networking::egress::{self, Lookup};
    use crate::rpc::node::VmSecret;

    fn ca() -> (Certificate, KeyPair) {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        (params.self_signed(&key).unwrap(), key)
    }

    fn trusting(ca: &CertificateDer<'static>) -> Arc<RootCertStore> {
        let mut roots = RootCertStore::empty();
        roots.add(ca.clone()).unwrap();
        Arc::new(roots)
    }

    fn secrets(ca: &Certificate, key: &KeyPair) -> Secrets {
        let secret = |placeholder: &str, value: &str, hosts: &str| VmSecret {
            placeholder: placeholder.into(),
            value: value.into(),
            hosts: vec![hosts.into()],
        };
        Secrets::try_from(&VmSecrets {
            ca_certificate: ca.pem(),
            ca_key: key.serialize_pem(),
            secrets: vec![
                secret("placeholder-1", "the key", "api.test"),
                secret("placeholder-2", "another's key", "*.other.test"),
            ],
        })
        .unwrap()
    }

    async fn connected() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let near = TcpStream::connect(listener.local_addr().unwrap());
        let (near, far) = tokio::join!(near, listener.accept());
        (near.unwrap(), far.unwrap().0)
    }

    /// A site at the far end of `stream` that speaks `protocols`. It answers a
    /// request with the credentials in it, and counts it in `requests`; asked to
    /// upgrade, it sends back what it gets.
    async fn serve_site(
        stream: TcpStream,
        protocols: Vec<Vec<u8>>,
        (certificate, key): (CertificateDer<'static>, KeyPair),
        requests: Arc<AtomicUsize>,
    ) {
        let key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(key.serialize_der()));
        let mut config = ServerConfig::builder_with_provider(CRYPTO.clone())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![certificate], key)
            .unwrap();
        config.alpn_protocols = protocols;
        let Ok(tls) = TlsAcceptor::from(Arc::new(config)).accept(stream).await else {
            return;
        };
        let service = service_fn(move |mut request: Request<Incoming>| {
            requests.fetch_add(1, Ordering::Relaxed);
            async move {
                let credentials = request.headers().get(AUTHORIZATION).cloned();
                let body =
                    credentials.map_or(Bytes::new(), |c| Bytes::copy_from_slice(c.as_bytes()));
                let mut response = Response::new(Full::<Bytes>::from(body));
                if let Some(protocol) = request.headers().get(UPGRADE).cloned() {
                    *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
                    response.headers_mut().insert(UPGRADE, protocol);
                    let upgraded = hyper::upgrade::on(&mut request);
                    tokio::spawn(async move {
                        let io = TokioIo::new(upgraded.await.unwrap());
                        let (mut read, mut write) = tokio::io::split(io);
                        tokio::io::copy(&mut read, &mut write).await
                    });
                }
                Ok::<_, std::convert::Infallible>(response)
            }
        });
        let _ = auto::Builder::new(TokioExecutor::new())
            .serve_connection_with_upgrades(TokioIo::new(tls), service)
            .await;
    }

    /// A guest's connection to api.test through a relay.
    struct Connection {
        requests: Site,
        received: Arc<AtomicUsize>,
    }

    impl Connection {
        /// Offering `protocols`, to a site that has them too. The host trusts the
        /// site if `trusted`.
        async fn open(protocols: &[&[u8]], trusted: bool) -> Result<Self> {
            let protocols: Vec<Vec<u8>> = protocols.iter().map(|p| p.to_vec()).collect();
            let (guest_ca, guest_ca_key) = ca();
            let (site_ca, site_ca_key) = ca();
            let site_key = KeyPair::generate().unwrap();
            let site_certificate = CertificateParams::new(["api.test".to_string()])
                .unwrap()
                .signed_by(
                    &site_key,
                    &Issuer::from_ca_cert_pem(&site_ca.pem(), site_ca_key).unwrap(),
                )
                .unwrap();
            let host_trusts = trusting(if trusted {
                site_ca.der()
            } else {
                guest_ca.der()
            });

            let received = Arc::new(AtomicUsize::new(0));
            let (near_site, site) = connected().await;
            tokio::spawn(serve_site(
                site,
                protocols.clone(),
                (site_certificate.der().clone(), site_key),
                received.clone(),
            ));

            let policy = watch::Sender::new(Policy {
                rules: Vec::new(),
                any_lookup: true,
                secrets: Some(Arc::new(secrets(&guest_ca, &guest_ca_key))),
            });
            let (guest, near_guest) = connected().await;
            tokio::spawn(async move {
                let hello =
                    LazyConfigAcceptor::new(rustls::server::Acceptor::default(), near_guest)
                        .await
                        .unwrap();
                let host = "api.test".parse().unwrap();
                let policy = policy.subscribe();
                relay(
                    hello.io,
                    hello.accepted,
                    host,
                    near_site,
                    host_trusts,
                    policy,
                )
                .await
            });

            let mut config = ClientConfig::builder_with_provider(CRYPTO.clone())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(trusting(guest_ca.der()))
                .with_no_client_auth();
            config.alpn_protocols = protocols;
            let tls = TlsConnector::from(Arc::new(config))
                .connect("api.test".try_into().unwrap(), guest)
                .await?;
            let is_http2 = tls.get_ref().1.alpn_protocol() == Some(HTTP2);
            let (requests, _) = Site::new(tls, is_http2).await?;
            Ok(Self { requests, received })
        }

        fn received(&self) -> usize {
            self.received.load(Ordering::Relaxed)
        }

        /// Send a request for `host` with `credentials`.
        async fn get(&self, host: &str, credentials: &str) -> Response<Incoming> {
            let request = Request::builder().header(AUTHORIZATION, credentials);
            let request = match self.requests {
                Site::Http1(_) => request.uri("/").header(HOST, host),
                Site::Http2(_) => request.uri(format!("https://{host}/")),
            };
            self.send(request).await
        }

        async fn send(&self, request: hyper::http::request::Builder) -> Response<Incoming> {
            // An empty body of the type the proxy's requests have.
            let request = request.body(empty().await).unwrap();
            self.requests.send(request).await.unwrap()
        }
    }

    /// An empty `Incoming`, which only a connection makes.
    async fn empty() -> Incoming {
        let (near, far) = tokio::io::duplex(1024);
        let answer = service_fn(async |_| hyper::Result::Ok(Response::new(Empty::<Bytes>::new())));
        tokio::spawn(
            hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(far), answer),
        );
        let (mut requests, connection) = http1::handshake(TokioIo::new(near)).await.unwrap();
        tokio::spawn(connection);
        let request = Request::new(Empty::<Bytes>::new());
        requests.send_request(request).await.unwrap().into_body()
    }

    async fn text(response: Response<Incoming>) -> String {
        let body = response.into_body().collect().await.unwrap().to_bytes();
        String::from_utf8(body.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn a_sites_requests_get_its_secrets_in_place_of_their_placeholders() {
        let basic = |credentials: &str| format!("Basic {}", BASE64_STANDARD.encode(credentials));
        for protocols in [&[HTTP1][..], &[HTTP2], &[HTTP2, HTTP1], &[]] {
            let guest = Connection::open(protocols, true).await.unwrap();
            for (sent, received) in [
                ("Bearer placeholder-1", "Bearer the key"),
                // Another site's.
                ("Bearer placeholder-2", "Bearer placeholder-2"),
                (&basic("user:placeholder-1"), &basic("user:the key")),
                ("Basic placeholder-1", "Basic the key"),
            ] {
                let response = guest.get("api.test", sent).await;
                assert_eq!(text(response).await, received, "{protocols:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_request_for_another_host_never_reaches_the_site() {
        for protocol in [HTTP1, HTTP2] {
            let guest = Connection::open(&[protocol], true).await.unwrap();
            let credentials = "Bearer placeholder-1";
            assert_eq!(guest.get("API.test:443", credentials).await.status(), 200);
            for host in ["evil.test", "api.test.evil.test"] {
                let response = guest.get(host, credentials).await;
                assert_eq!(response.status(), StatusCode::MISDIRECTED_REQUEST);
            }
            assert_eq!(guest.received(), 1);
        }

        let guest = Connection::open(&[HTTP1], true).await.unwrap();
        for request in [
            // Of the two, which one a server goes by isn't sure.
            Request::builder()
                .header(HOST, "api.test")
                .header(HOST, "evil.test"),
            Request::builder()
                .uri("https://evil.test/")
                .header(HOST, "api.test"),
            Request::builder(),
        ] {
            let response = guest.send(request).await;
            assert_eq!(response.status(), StatusCode::MISDIRECTED_REQUEST);
        }
        assert_eq!(guest.received(), 0);
    }

    #[tokio::test]
    async fn a_websocket_goes_on_through_the_relay() {
        let guest = Connection::open(&[HTTP1], true).await.unwrap();
        let mut response = guest
            .send(
                Request::builder()
                    .header(HOST, "api.test")
                    .header(CONNECTION, "upgrade")
                    .header(UPGRADE, "websocket"),
            )
            .await;
        assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
        let mut socket = TokioIo::new(hyper::upgrade::on(&mut response).await.unwrap());
        socket.write_all(b"hello").await.unwrap();
        let mut echoed = [0; 5];
        socket.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"hello");
    }

    #[tokio::test]
    async fn a_site_the_host_does_not_trust_gets_nothing() {
        assert!(Connection::open(&[HTTP1], false).await.is_err());
    }

    #[tokio::test]
    async fn a_secrets_host_is_looked_up_at_the_proxys_address() {
        let (ca, key) = ca();
        let dir = tempfile::tempdir().unwrap();
        let policies = egress::Policies::load(dir.path().join("rules")).unwrap();
        let secrets = Some(Arc::new(secrets(&ca, &key)));
        let rules = vec![egress::HostnameRule {
            hosts: "*.example.com".parse().unwrap(),
            ports: 443..=443,
        }];
        let nic = |last| egress::NicAddr {
            bridge: "br0".into(),
            ip: std::net::Ipv4Addr::new(10, 0, 0, last),
        };
        let policy = |rules, any_lookup| Policy {
            rules,
            any_lookup,
            secrets: secrets.clone(),
        };
        policies
            .set(vec![
                (nic(2), policy(Vec::new(), true)),
                (nic(3), policy(rules, false)),
            ])
            .await
            .unwrap();
        let lookup = |last, name| policies.of("br0", nic(last).ip).unwrap().lookup(name);
        assert_eq!(lookup(2, "API.test"), Lookup::Secret);
        assert_eq!(lookup(2, "www.example.com"), Lookup::Open);
        assert_eq!(lookup(3, "api.test"), Lookup::Secret);
        assert_eq!(lookup(3, "www.example.com"), Lookup::ByName);
        assert_eq!(lookup(3, "www.example.org"), Lookup::Refused);
    }
}
