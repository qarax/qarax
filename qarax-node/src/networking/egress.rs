//! Egress by hostname.
//!
//! A security-group rule may allow a VM TCP connections to a host by name.
//! The packets of a connection don't carry the name, but what a client says
//! first does: a TLS ClientHello's server name, or an HTTP request's `Host`.
//! So the firewall sends the connections of a NIC with such rules, unless a
//! rule on addresses allows them, to a proxy on its network's gateway. That
//! reads the name, checks it against the NIC's rules, resolves it itself and
//! connects: never to the address the guest dialed, which could be anyone's.
//! It decrypts nothing. The gateway's DNS forwarder, for its part, answers the
//! NIC's lookups for the names its rules allow only, as a lookup can carry data
//! out too.
//!
//! A VM can have secrets for some hosts ([`super::secrets`]). It may connect to
//! those over TLS whatever its rules say, and its connections to them must come
//! here, even if nothing else does: the forwarder gives [`SECRETS_ADDR`] as their
//! address, and the firewall sends what goes there to the proxy.
//!
//! The rules in the kernel outlive this process and the VMs do too, so
//! [`Policies`] keeps the names in a file.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr};
use std::ops::RangeInclusive;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use common::hostname::{Hostname, HostnamePattern};
use rustls::server::{Accepted, Acceptor};
use serde::{Deserialize, Serialize};
use socket2::{SockRef, TcpKeepalive};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, copy_bidirectional};
use tokio::net::{TcpListener, TcpSocket, TcpStream, lookup_host};
use tokio::sync::{Semaphore, watch};
use tokio::time::timeout;
use tracing::{debug, warn};

use super::secrets::{self, HOST_CAS, Secrets};

/// The proxy's port on the gateway.
pub const PROXY_PORT: u16 = 15443;
/// Marks what may only go through the proxy: the packets a VM sends to it, as
/// the firewall redirects them, and those the proxy sends for a VM, which the
/// firewall keeps from the host itself and from other VMs.
pub const MARK: u32 = 0x7178;
/// Where a guest finds the hosts it has secrets for: at an address set aside for
/// documentation, which nothing else uses.
pub const SECRETS_ADDR: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

/// How long a client may take to name its host.
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
/// How much it may send before it does. A ClientHello with post-quantum key
/// shares is ~2 KiB, a request's headers rarely over 8.
const MAX_HELLO: usize = 64 * 1024;
/// How long to look a host up, and to connect to one of its addresses.
pub(super) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Proxied connections a NIC may have open, each two of the node's files.
const MAX_CONNECTIONS: usize = 1024;
/// Lookups at a time for all NICs. Each holds one of the threads the node's
/// file operations run on too, 512, for as long as the resolver takes.
static LOOKUPS: Semaphore = Semaphore::const_new(64);

/// The first byte of a TLS handshake record.
const TLS_HANDSHAKE: u8 = 0x16;
/// A fatal access_denied alert, for a client to report rather than a reset.
const TLS_ACCESS_DENIED: &[u8] = &[0x15, 3, 3, 0, 2, 2, 49];
const HTTP_FORBIDDEN: &[u8] = b"HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\n\
    Connection: close\r\nContent-Length: 48\r\n\r\n\
    This VM's security groups don't allow this host\n";

/// A NIC on this node, as its network's gateway sees it: the firewall holds it
/// to its address.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NicAddr {
    pub bridge: String,
    pub ip: Ipv4Addr,
}

/// TCP connections allowed to the hosts a pattern matches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostnameRule {
    pub hosts: HostnamePattern,
    pub ports: RangeInclusive<u16>,
}

/// What a NIC may reach by name. The default is for one that has nothing to do
/// with this proxy.
#[derive(Clone, Default)]
pub struct Policy {
    /// The names it may look up and connect to, whatever address they have.
    pub rules: Vec<HostnameRule>,
    /// Whether it may look up any other name too.
    pub any_lookup: bool,
    /// What the proxy adds to its requests to some hosts.
    pub secrets: Option<Arc<Secrets>>,
}

impl Policy {
    fn is_default(&self) -> bool {
        self.rules.is_empty() && self.secrets.is_none()
    }

    /// The secrets, if there are any for `host`.
    pub(super) fn secrets_for(&self, host: &Hostname) -> Option<Arc<Secrets>> {
        let secrets = self.secrets.as_ref()?;
        secrets.are_for(host).then(|| secrets.clone())
    }
}

/// What a NIC gets for a name it looks up.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Lookup {
    /// What the host's resolvers have.
    Open,
    /// The same, for a name the proxy is to read in what the guest sends.
    ByName,
    /// [`SECRETS_ADDR`].
    Secret,
    /// That there is no such name.
    Refused,
}

/// The policy of a NIC that has one.
#[derive(Clone)]
pub struct NicEgress {
    policy: watch::Receiver<Policy>,
    connections: Arc<Semaphore>,
}

impl NicEgress {
    pub fn lookup(&self, name: &str) -> Lookup {
        let policy = self.policy.borrow();
        // One that no host has: a service's, "_ldap._tcp.example.com", say.
        let host: Option<Hostname> = name.parse().ok();
        if host
            .as_ref()
            .is_some_and(|h| policy.secrets_for(h).is_some())
        {
            Lookup::Secret
        } else if host.is_some_and(|h| policy.rules.iter().any(|rule| rule.hosts.matches(&h))) {
            Lookup::ByName
        } else if policy.any_lookup {
            Lookup::Open
        } else {
            Lookup::Refused
        }
    }
}

fn allow(rules: &[HostnameRule], host: &Hostname, port: u16) -> bool {
    rules
        .iter()
        .any(|rule| rule.ports.contains(&port) && rule.hosts.matches(host))
}

struct Nic {
    policy: watch::Sender<Policy>,
    connections: Arc<Semaphore>,
}

/// What this node's NICs may reach by name.
pub struct Policies {
    file: PathBuf,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The NICs with a policy.
    nics: HashMap<NicAddr, Nic>,
    /// Whether their rules aren't what the file says.
    unsaved: bool,
}

impl State {
    /// Make `policy` that of `nic`. Its open connections to hosts it doesn't
    /// allow end.
    fn put(&mut self, nic: NicAddr, policy: Policy) {
        if policy.is_default() {
            self.unsaved |= self.nics.remove(&nic).is_some();
            return;
        }
        let nic = self.nics.entry(nic).or_insert_with(|| Nic {
            policy: watch::Sender::default(),
            connections: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
        });
        self.unsaved |= nic.policy.borrow().rules != policy.rules;
        nic.policy.send_replace(policy);
    }
}

/// A rule in the file.
#[derive(Serialize, Deserialize)]
struct SavedRule {
    nic: NicAddr,
    hosts: String,
    ports: (u16, u16),
}

impl Policies {
    /// The rules in `file`, as the node's last run left them. The
    /// control plane sends the secrets again.
    pub fn load(file: PathBuf) -> Result<Self> {
        let saved: Vec<SavedRule> = match std::fs::read(&file) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("Failed to parse {}", file.display()))?,
            Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e).with_context(|| format!("Failed to read {}", file.display())),
        };
        let mut by_nic: HashMap<NicAddr, Vec<HostnameRule>> = HashMap::new();
        for rule in saved {
            by_nic.entry(rule.nic).or_default().push(HostnameRule {
                hosts: rule.hosts.parse()?,
                ports: rule.ports.0..=rule.ports.1,
            });
        }
        let mut state = State::default();
        for (nic, rules) in by_nic {
            let policy = Policy {
                rules,
                any_lookup: false,
                secrets: None,
            };
            state.put(nic, policy);
        }
        state.unsaved = false;
        Ok(Self {
            file,
            state: Mutex::new(state),
        })
    }

    /// Give each of `nics` its policy. Once this returns it holds, and its rules
    /// do after a restart too. The firewall calls it, one call at a time.
    pub(super) async fn set(&self, nics: Vec<(NicAddr, Policy)>) -> Result<()> {
        {
            let mut state = self.state.lock().unwrap();
            for (nic, policy) in nics {
                state.put(nic, policy);
            }
        }
        self.save().await
    }

    /// Forget the NICs that aren't among `nics`, those on this node.
    pub(super) async fn retain(&self, nics: &[NicAddr]) -> Result<()> {
        {
            let mut state = self.state.lock().unwrap();
            let before = state.nics.len();
            state.nics.retain(|nic, _| nics.contains(nic));
            state.unsaved |= state.nics.len() != before;
        }
        self.save().await
    }

    /// Bring the file up to date. Most calls change nothing: few NICs have
    /// hostname rules, and every VM that starts, forks or stops comes by here.
    async fn save(&self) -> Result<()> {
        let saved: Vec<SavedRule> = {
            let state = self.state.lock().unwrap();
            if !state.unsaved {
                return Ok(());
            }
            let rules = state.nics.iter().flat_map(|(addr, nic)| {
                let rules = nic.policy.borrow().rules.clone();
                rules.into_iter().map(|rule| SavedRule {
                    nic: addr.clone(),
                    hosts: rule.hosts.to_string(),
                    ports: rule.ports.into_inner(),
                })
            });
            rules.collect()
        };
        let staging = self.file.with_extension("new");
        let written = async {
            let mut file = tokio::fs::File::create(&staging).await?;
            file.write_all(&serde_json::to_vec(&saved)?).await?;
            // Before it takes the name: the node doesn't start with half a file.
            file.sync_all().await?;
            tokio::fs::rename(&staging, &self.file).await?;
            anyhow::Ok(())
        };
        written
            .await
            .with_context(|| format!("Failed to write {}", self.file.display()))?;
        self.state.lock().unwrap().unsaved = false;
        Ok(())
    }

    /// The policy of the NIC with `ip` on `bridge`, if it has one.
    pub fn of(&self, bridge: &str, ip: Ipv4Addr) -> Option<NicEgress> {
        let nic = NicAddr {
            bridge: bridge.to_string(),
            ip,
        };
        let state = self.state.lock().unwrap();
        state.nics.get(&nic).map(|nic| NicEgress {
            policy: nic.policy.subscribe(),
            connections: nic.connections.clone(),
        })
    }
}

/// Proxy the connections the firewall redirects to `listener`, on `bridge`.
pub(super) async fn serve(listener: TcpListener, bridge: String, policies: Arc<Policies>) {
    loop {
        let (client, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                // Out of files, say: that passes.
                warn!("The egress proxy on {bridge} failed to accept: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let SocketAddr::V4(peer) = peer else { continue };
        // Only a NIC with a policy is sent here.
        let Some(nic) = policies.of(&bridge, *peer.ip()) else {
            continue;
        };
        let Ok(permit) = nic.connections.try_acquire_owned() else {
            debug!("{peer} has {MAX_CONNECTIONS} proxied connections open");
            continue;
        };
        tokio::spawn(async move {
            if let Err(e) = proxy(client, nic.policy).await {
                debug!("Egress from {peer}: {e:#}");
            }
            drop(permit);
        });
    }
}

async fn proxy(mut client: TcpStream, policy: watch::Receiver<Policy>) -> Result<()> {
    // The port the guest dialed, from before the redirect.
    let port = SockRef::from(&client)
        .original_dst_v4()?
        .as_socket_ipv4()
        .context("not an IPv4 connection")?
        .port();
    let hello = timeout(HELLO_TIMEOUT, Hello::read(&mut client))
        .await
        .context("named no host in time")??;
    let Hello {
        greeting,
        host,
        bytes,
    } = hello;
    // They go out encrypted only.
    let is_secret =
        matches!(greeting, Greeting::Tls(_)) && policy.borrow().secrets_for(&host).is_some();
    if !is_secret && !allow(&policy.borrow().rules, &host, port) {
        client.write_all(greeting.refusal()).await?;
        bail!("{host} port {port} is not allowed");
    }
    let mut server = connect(&host, port).await?;
    // A VM that is gone, or a server that is, doesn't close its connection.
    let keepalive = TcpKeepalive::new()
        .with_time(Duration::from_secs(60))
        .with_interval(Duration::from_secs(10));
    for socket in [&client, &server] {
        SockRef::from(socket).set_tcp_keepalive(&keepalive)?;
    }
    match greeting {
        Greeting::Tls(hello) if is_secret => {
            secrets::relay(client, *hello, host, server, HOST_CAS.clone(), policy).await
        }
        Greeting::Tls(_) | Greeting::Http => {
            server.write_all(&bytes).await?;
            tunnel(client, server, policy, |rules| allow(rules, &host, port)).await
        }
    }
}

/// Copy between `client` and `server` until both are done, or the client's
/// rules stop allowing it.
async fn tunnel(
    mut client: TcpStream,
    mut server: TcpStream,
    mut policy: watch::Receiver<Policy>,
    allowed: impl Fn(&[HostnameRule]) -> bool,
) -> Result<()> {
    let revoked = async {
        // An error: the NIC has no policy any more, or is gone.
        let mut is_revoked = |policy: &Policy| !allowed(&policy.rules);
        if policy.wait_for(&mut is_revoked).await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        copied = copy_bidirectional(&mut client, &mut server) => {
            copied?;
            Ok(())
        }
        () = revoked => bail!("closed: its rule is gone"),
    }
}

/// Connect to `host`, as the host's resolver has it.
async fn connect(host: &Hostname, port: u16) -> Result<TcpStream> {
    let addrs: Vec<SocketAddr> = timeout(CONNECT_TIMEOUT, async {
        let _lookup = LOOKUPS.acquire().await?;
        // The root's dot: this name, not one in the host's search domains.
        let addrs = lookup_host((format!("{host}."), port)).await?;
        anyhow::Ok(addrs.filter(SocketAddr::is_ipv4).collect())
    })
    .await
    .with_context(|| format!("no answer looking up {host}"))?
    .with_context(|| format!("failed to look up {host}"))?;

    let mut failure = anyhow!("{host} has no IPv4 address");
    for addr in addrs {
        let socket = TcpSocket::new_v4()?;
        SockRef::from(&socket).set_mark(MARK)?;
        match timeout(CONNECT_TIMEOUT, socket.connect(addr)).await {
            Ok(Ok(server)) => return Ok(server),
            Ok(Err(e)) => failure = anyhow!("failed to connect to {host} at {addr}: {e}"),
            Err(_) => failure = anyhow!("{host} at {addr} didn't answer"),
        }
    }
    Err(failure)
}

/// What a client starts with.
enum Greeting {
    Tls(Box<Accepted>),
    Http,
}

/// What a client said up to naming its host.
struct Hello {
    greeting: Greeting,
    host: Hostname,
    bytes: Vec<u8>,
}

impl Hello {
    async fn read(client: &mut (impl AsyncRead + Unpin)) -> Result<Self> {
        let mut bytes = Vec::new();
        let mut acceptor = Acceptor::default();
        while bytes.len() < MAX_HELLO {
            let read = bytes.len();
            bytes.reserve(4096);
            if client.read_buf(&mut bytes).await? == 0 {
                bail!("closed before it named a host");
            }
            let named = if bytes[0] == TLS_HANDSHAKE {
                tls_host(&mut acceptor, &bytes[read..])?
                    .map(|(hello, host)| (Greeting::Tls(Box::new(hello)), host))
            } else {
                http_host(&bytes)?.map(|host| (Greeting::Http, host))
            };
            if let Some((greeting, host)) = named {
                return Ok(Self {
                    greeting,
                    host,
                    bytes,
                });
            }
        }
        bail!("named no host in its first {MAX_HELLO} bytes")
    }
}

impl Greeting {
    /// What tells the client that its host isn't allowed.
    fn refusal(&self) -> &'static [u8] {
        match self {
            Self::Tls(_) => TLS_ACCESS_DENIED,
            Self::Http => HTTP_FORBIDDEN,
        }
    }
}

/// The ClientHello that `acceptor` has the start of and `more` goes on with, and
/// the server name in it, once it is whole.
fn tls_host(acceptor: &mut Acceptor, mut more: &[u8]) -> Result<Option<(Accepted, Hostname)>> {
    while !more.is_empty() {
        acceptor.read_tls(&mut more)?;
        match acceptor.accept() {
            Ok(None) => {}
            Ok(Some(accepted)) => {
                let hello = accepted.client_hello();
                let name = hello.server_name().context("TLS without a server name")?;
                let host = name.parse()?;
                return Ok(Some((accepted, host)));
            }
            Err((e, _)) => return Err(e).context("not a ClientHello"),
        }
    }
    Ok(None)
}

/// The `Host` of the HTTP/1 request `bytes` starts with, once its headers are
/// whole.
fn http_host(bytes: &[u8]) -> Result<Option<Hostname>> {
    let mut headers = [httparse::EMPTY_HEADER; 100];
    let mut request = httparse::Request::new(&mut headers);
    if request
        .parse(bytes)
        .context("neither TLS nor HTTP/1")?
        .is_partial()
    {
        return Ok(None);
    }
    let mut hosts = request
        .headers
        .iter()
        .filter(|header| header.name.eq_ignore_ascii_case("host"));
    let (Some(host), None) = (hosts.next(), hosts.next()) else {
        bail!("an HTTP request without one Host");
    };
    host_of_authority(host.value).map(Some)
}

/// The host in `host[:port]`, as in a `Host` header.
pub(super) fn host_of_authority(authority: &[u8]) -> Result<Hostname> {
    let authority = std::str::from_utf8(authority)?;
    let host = authority
        .rsplit_once(':')
        .map_or(authority, |(host, _port)| host);
    Ok(host.parse()?)
}

#[cfg(test)]
mod tests {
    use rustls::pki_types::ServerName;
    use rustls::{ClientConfig, ClientConnection, RootCertStore};

    use super::*;

    fn rule(hosts: &str, ports: RangeInclusive<u16>) -> HostnameRule {
        HostnameRule {
            hosts: hosts.parse().unwrap(),
            ports,
        }
    }

    fn policy(rules: Vec<HostnameRule>) -> Policy {
        Policy {
            rules,
            any_lookup: false,
            secrets: None,
        }
    }

    fn nic(last: u8) -> NicAddr {
        NicAddr {
            bridge: "br0".to_string(),
            ip: Ipv4Addr::new(10, 0, 0, last),
        }
    }

    fn client_hello(server: &'static str) -> Vec<u8> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(RootCertStore::empty())
            .with_no_client_auth();
        let server = ServerName::try_from(server).unwrap();
        let mut hello = Vec::new();
        ClientConnection::new(Arc::new(config), server)
            .unwrap()
            .write_tls(&mut hello)
            .unwrap();
        hello
    }

    /// Reads `bytes` as they'd come in packets of `size`.
    async fn read_hello(bytes: &[u8], size: usize) -> Result<Hello> {
        let (mut client, mut server) = tokio::io::duplex(size);
        let bytes = bytes.to_vec();
        tokio::spawn(async move { client.write_all(&bytes).await });
        Hello::read(&mut server).await
    }

    #[tokio::test]
    async fn a_client_hello_names_its_server_however_it_is_split() {
        let bytes = client_hello("API.example.com");
        for size in [1, 7, 4096] {
            let hello = read_hello(&bytes, size).await.unwrap();
            assert!(matches!(hello.greeting, Greeting::Tls(_)));
            assert_eq!(hello.host.to_string(), "api.example.com");
            // The server gets all of it.
            assert_eq!(hello.bytes, bytes);
        }
    }

    #[tokio::test]
    async fn a_request_names_its_host_with_or_without_a_port() {
        for host in ["example.com", "Example.com:8080"] {
            let request = format!("GET / HTTP/1.1\r\nUser-Agent: x\r\nHost: {host}\r\n\r\nbody");
            let hello = read_hello(request.as_bytes(), 5).await.unwrap();
            assert!(matches!(hello.greeting, Greeting::Http));
            assert_eq!(hello.host.to_string(), "example.com");
            assert!(request.as_bytes().starts_with(&hello.bytes));
        }
    }

    #[tokio::test]
    async fn a_client_that_names_no_one_host_is_refused() {
        let endless = format!("GET / HTTP/1.1\r\nX: {}", "x".repeat(2 * MAX_HELLO));
        for bytes in [
            // An address has no server name.
            &client_hello("10.0.0.1")[..],
            b"GET / HTTP/1.1\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost: a.example\r\nHost: b.example\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost: 10.0.0.1\r\n\r\n",
            b"SSH-2.0-OpenSSH_10.0\r\n",
            b"\x16\x03\x01\x00\x05hello",
            b"GET / HT",
            endless.as_bytes(),
        ] {
            assert!(read_hello(bytes, 4096).await.is_err(), "{bytes:?}");
        }
    }

    #[test]
    fn a_rule_allows_its_hosts_on_its_ports() {
        let rules = [
            rule("*.example.com", 443..=443),
            rule("a.test", 1..=u16::MAX),
        ];
        let allowed = |host: &str, port| allow(&rules, &host.parse().unwrap(), port);
        assert!(allowed("www.example.com", 443));
        assert!(!allowed("www.example.com", 80));
        assert!(allowed("a.test", 80));
        assert!(!allowed("b.test", 443));
    }

    #[tokio::test]
    async fn rules_outlive_the_node_and_go_with_their_nic() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("rules");
        let rules = Policies::load(file.clone()).unwrap();
        rules
            .set(vec![
                (nic(2), policy(vec![rule("*.example.com", 443..=443)])),
                (nic(3), policy(vec![rule("a.test", 80..=90)])),
                (nic(4), policy(Vec::new())),
            ])
            .await
            .unwrap();

        let rules = Policies::load(file.clone()).unwrap();
        let of = |rules: &Policies, last| {
            rules
                .of("br0", nic(last).ip)
                .map(|nic| nic.policy.borrow().rules.clone())
        };
        assert_eq!(of(&rules, 2), Some(vec![rule("*.example.com", 443..=443)]));
        assert_eq!(of(&rules, 3), Some(vec![rule("a.test", 80..=90)]));
        assert_eq!(of(&rules, 4), None);
        assert!(rules.of("br1", nic(2).ip).is_none());

        rules.retain(&[nic(3)]).await.unwrap();
        let rules = Policies::load(file).unwrap();
        assert_eq!(of(&rules, 2), None);
        assert!(of(&rules, 3).is_some());
    }

    async fn connected() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let near = TcpStream::connect(listener.local_addr().unwrap());
        let (near, far) = tokio::join!(near, listener.accept());
        (near.unwrap(), far.unwrap().0)
    }

    #[tokio::test]
    async fn an_open_connection_ends_once_its_rule_is_gone() {
        let (mut guest, client) = connected().await;
        let (server, mut site) = connected().await;
        let policy = watch::Sender::new(policy(vec![rule("a.test", 443..=443)]));
        let host: Hostname = "a.test".parse().unwrap();
        let tunnel = tokio::spawn(tunnel(client, server, policy.subscribe(), move |rules| {
            allow(rules, &host, 443)
        }));

        let mut buf = [0; 5];
        guest.write_all(b"hello").await.unwrap();
        site.read_exact(&mut buf).await.unwrap();
        // Another rule: this connection's is still there.
        policy.send_modify(|policy| policy.rules.push(rule("b.test", 443..=443)));
        site.write_all(b"world").await.unwrap();
        guest.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"world");

        policy.send_modify(|policy| {
            policy.rules.remove(0);
        });
        assert!(tunnel.await.unwrap().is_err());
        assert_eq!(guest.read(&mut buf).await.unwrap(), 0);
    }
}
