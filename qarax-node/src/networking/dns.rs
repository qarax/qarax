//! A DNS forwarder on each isolated network's gateway address.
//!
//! Guests are told to use their gateway as DNS server (DHCP and the kernel
//! `ip=` line do, unless the network names its own), and on an isolated
//! network the gateway is this host's bridge. The forwarder relays their
//! queries, over UDP and TCP, to the resolvers in the host's
//! /etc/resolv.conf, so guest names resolve the way the host's do. A NIC with
//! hostname rules ([`super::egress`]) gets their answers for the names its
//! rules allow only.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::time::timeout;
use tracing::{debug, warn};

use super::egress::{HostnameRules, Restriction};

pub(super) const PORT: u16 = 53;
const RESOLV_CONF: &str = "/etc/resolv.conf";
/// How long to wait for one upstream resolver before trying the next.
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a TCP connection (for an answer truncated over UDP) may last.
const TCP_SESSION_TIMEOUT: Duration = Duration::from_secs(10);

/// The nameservers in a resolv.conf, in order.
fn nameservers(resolv_conf: &str) -> Vec<IpAddr> {
    resolv_conf
        .lines()
        .filter_map(|line| line.trim().strip_prefix("nameserver"))
        .filter_map(|rest| rest.split_whitespace().next()?.parse().ok())
        .collect()
}

/// The host's resolvers, read per query so changes to resolv.conf apply.
async fn upstreams() -> Vec<SocketAddr> {
    match tokio::fs::read_to_string(RESOLV_CONF).await {
        Ok(contents) => nameservers(&contents)
            .into_iter()
            .map(|ip| SocketAddr::new(ip, PORT))
            .collect(),
        Err(e) => {
            warn!("Failed to read {RESOLV_CONF}: {e}");
            Vec::new()
        }
    }
}

/// What a query asks about.
struct Question {
    name: String,
    /// Where it ends in the query.
    end: usize,
}

impl Question {
    /// The question of `query`. None for a message that isn't a query for one
    /// name, which is all that resolvers send.
    fn of(query: &[u8]) -> Option<Self> {
        let is_response = query.get(2)? & 0x80 != 0;
        if is_response || query.get(4..6)? != [0, 1] {
            return None;
        }
        let mut labels = Vec::new();
        let mut at = 12;
        loop {
            let len = usize::from(*query.get(at)?);
            at += 1;
            match len {
                0 => break,
                1..=63 => {
                    let label = String::from_utf8_lossy(query.get(at..at + len)?);
                    // A dot inside a label isn't one between two.
                    labels.push(label.replace('.', "\\."));
                    at += len;
                }
                // A pointer: there is nothing before it to point to.
                _ => return None,
            }
        }
        // Its type and class.
        let end = at + 4;
        (end <= query.len()).then(|| Self {
            name: labels.join("."),
            end,
        })
    }

    /// The answer to `query`, whose question this is, that the name doesn't
    /// exist. Resolvers pass that on at once; musl's waits out its timeout on
    /// a refusal.
    fn no_such_name(&self, query: &[u8]) -> Vec<u8> {
        let mut answer = query[..self.end].to_vec();
        // A response, with the query's opcode and "recursion desired".
        answer[2] = 0x80 | (query[2] & 0x79);
        // Recursion available, NXDOMAIN.
        answer[3] = 0x83;
        // One question and no records.
        answer[4..12].copy_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]);
        answer
    }
}

#[derive(Clone, Copy)]
enum Transport {
    Udp,
    Tcp,
}

/// The answer to a guest's `query`, or None when there is none to give.
async fn answer(
    query: &[u8],
    restriction: Option<&Restriction>,
    transport: Transport,
) -> Option<Vec<u8>> {
    if let Some(restriction) = restriction {
        let question = Question::of(query)?;
        if !restriction.allows_lookup(&question.name) {
            return Some(question.no_such_name(query));
        }
    }
    for upstream in upstreams().await {
        let asked = async {
            match transport {
                Transport::Udp => ask_udp(upstream, query).await,
                Transport::Tcp => ask_tcp(upstream, query).await,
            }
        };
        if let Ok(Ok(answer)) = timeout(UPSTREAM_TIMEOUT, asked).await {
            return Some(answer);
        }
    }
    None
}

async fn ask_udp(upstream: SocketAddr, query: &[u8]) -> io::Result<Vec<u8>> {
    let local: SocketAddr = if upstream.is_ipv4() {
        (Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let socket = UdpSocket::bind(local).await?;
    socket.connect(upstream).await?;
    socket.send(query).await?;
    let mut buf = vec![0u8; 65535];
    let len = socket.recv(&mut buf).await?;
    buf.truncate(len);
    Ok(buf)
}

async fn ask_tcp(upstream: SocketAddr, query: &[u8]) -> io::Result<Vec<u8>> {
    let mut server = TcpStream::connect(upstream).await?;
    write_message(&mut server, query).await?;
    read_message(&mut server).await
}

/// Over TCP, a message comes after its length.
async fn read_message(stream: &mut TcpStream) -> io::Result<Vec<u8>> {
    let mut message = vec![0; usize::from(stream.read_u16().await?)];
    stream.read_exact(&mut message).await?;
    Ok(message)
}

async fn write_message(stream: &mut TcpStream, message: &[u8]) -> io::Result<()> {
    let len = u16::try_from(message.len()).map_err(io::Error::other)?;
    stream
        .write_all(&[&len.to_be_bytes(), message].concat())
        .await
}

/// What holds the guest at `client` to hostnames, if anything.
fn restriction(rules: &HostnameRules, bridge: &str, client: SocketAddr) -> Option<Restriction> {
    match client {
        SocketAddr::V4(client) => rules.restriction(bridge, *client.ip()),
        // The sockets are IPv4.
        SocketAddr::V6(_) => None,
    }
}

pub(super) async fn serve_udp(socket: Arc<UdpSocket>, bridge: String, rules: Arc<HostnameRules>) {
    let mut buf = [0u8; 4096];
    loop {
        let (len, client) = match socket.recv_from(&mut buf).await {
            Ok(received) => received,
            Err(e) => {
                warn!("DNS forwarder on {bridge} stopped receiving: {e}");
                return;
            }
        };
        let query = buf[..len].to_vec();
        let restriction = restriction(&rules, &bridge, client);
        let socket = socket.clone();
        tokio::spawn(async move {
            match answer(&query, restriction.as_ref(), Transport::Udp).await {
                Some(answer) => {
                    if let Err(e) = socket.send_to(&answer, client).await {
                        debug!("Failed to return a DNS answer to {client}: {e}");
                    }
                }
                None => debug!("No answer to a query from {client}"),
            }
        });
    }
}

pub(super) async fn serve_tcp(listener: TcpListener, bridge: String, rules: Arc<HostnameRules>) {
    loop {
        let (mut stream, client) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                warn!("DNS forwarder on {bridge} stopped accepting: {e}");
                return;
            }
        };
        let restriction = restriction(&rules, &bridge, client);
        tokio::spawn(async move {
            let session = async {
                // Until the client closes it.
                while let Ok(query) = read_message(&mut stream).await {
                    let answer = answer(&query, restriction.as_ref(), Transport::Tcp).await;
                    let Some(answer) = answer else {
                        debug!("No answer to a TCP query from {client}");
                        return;
                    };
                    if let Err(e) = write_message(&mut stream, &answer).await {
                        debug!("Failed to return a DNS answer to {client}: {e}");
                        return;
                    }
                }
            };
            let _ = timeout(TCP_SESSION_TIMEOUT, session).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::networking::egress::{HostnameRule, NicAddr};

    #[test]
    fn nameservers_are_read_in_order_and_junk_is_skipped() {
        let conf = "# generated\nsearch example.com\nnameserver 127.0.0.11\n\
                    nameserver  ::1  # local\nnameserver not-an-ip\noptions ndots:0\n";
        assert_eq!(
            nameservers(conf),
            [
                IpAddr::V4(Ipv4Addr::new(127, 0, 0, 11)),
                "::1".parse::<IpAddr>().unwrap()
            ]
        );
    }

    /// A query for the A records of `labels`, with an EDNS record after it.
    fn query(labels: &[&str]) -> Vec<u8> {
        let mut query = vec![0xab, 0xcd, 0x01, 0x20, 0, 1, 0, 0, 0, 0, 0, 1];
        for label in labels {
            query.push(label.len() as u8);
            query.extend(label.as_bytes());
        }
        query.extend([0, 0, 1, 0, 1]);
        query.extend([0, 0, 41, 0x10, 0, 0, 0, 0, 0, 0, 0]);
        query
    }

    /// Whether a NIC with a rule for *.example.com may look a name up.
    async fn asks_the_resolvers(query: &[u8]) -> bool {
        let dir = tempfile::tempdir().unwrap();
        let rules = HostnameRules::load(dir.path().join("rules")).unwrap();
        let nic = NicAddr {
            bridge: "br0".to_string(),
            ip: Ipv4Addr::LOCALHOST,
        };
        let rule = HostnameRule {
            hosts: "*.example.com".parse().unwrap(),
            ports: 443..=443,
        };
        rules.set(vec![(nic, vec![rule])]).await.unwrap();
        let restriction = rules.restriction("br0", Ipv4Addr::LOCALHOST).unwrap();
        restriction.allows_lookup(&Question::of(query).unwrap().name)
    }

    #[tokio::test]
    async fn only_names_under_an_allowed_one_are_looked_up() {
        assert!(asks_the_resolvers(&query(&["API", "example", "com"])).await);
        assert!(!asks_the_resolvers(&query(&["secret", "evil", "com"])).await);
        // This is under "com", whatever its text looks like.
        assert!(!asks_the_resolvers(&query(&["a.example", "com"])).await);
    }

    #[test]
    fn a_name_that_is_not_allowed_does_not_exist() {
        let query = query(&["evil", "com"]);
        let answer = Question::of(&query).unwrap().no_such_name(&query);
        // Its ID, a response with recursion, NXDOMAIN, the question, no records.
        assert_eq!(
            answer,
            b"\xab\xcd\x81\x83\0\x01\0\0\0\0\0\0\x04evil\x03com\0\0\x01\0\x01"
        );
    }

    #[test]
    fn what_is_not_a_query_for_one_name_has_no_question() {
        let whole = query(&["evil", "com"]);
        let end = Question::of(&whole).unwrap().end;
        for len in 0..end {
            assert!(Question::of(&whole[..len]).is_none(), "{len} bytes");
        }
        let mut response = whole.clone();
        response[2] |= 0x80;
        assert!(Question::of(&response).is_none());
        let mut two = whole.clone();
        two[5] = 2;
        assert!(Question::of(&two).is_none());
        let mut pointer = whole;
        pointer[12] = 0xc0;
        assert!(Question::of(&pointer).is_none());
    }
}
