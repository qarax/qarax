//! Connections from outside the guest to the servers on its loopback.

use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpStream};
use std::thread;

use guest_protocol::{self as proto, ErrorReply, FrameKind};

use crate::agent::KEEPALIVE;

/// Connect to `port` and pass on what the caller sends in `input` and what the
/// server there answers, until the caller hangs up.
pub(crate) fn connect(
    port: u16,
    input: &mut (impl Read + Send),
    out: &mut impl Write,
) -> Result<(), ErrorReply> {
    // A server told to listen on "localhost" may have taken either.
    let loopback = [
        SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
    ];
    let server = TcpStream::connect(&loopback[..])
        .and_then(|server| {
            server.set_nodelay(true)?;
            server.set_read_timeout(Some(KEEPALIVE))?;
            Ok(server)
        })
        .map_err(|_| ErrorReply {
            kind: proto::ErrorKind::Refused,
            message: format!("nothing in the guest takes connections on port {port}"),
        })?;
    if proto::write_reply(out, &()).is_err() {
        return Ok(());
    }
    thread::scope(|scope| {
        scope.spawn(|| to_server(input, &server));
        from_server(&server, out);
    });
    Ok(())
}

/// Pass on what the caller sends. Once it hangs up, so does the connection to
/// the server.
fn to_server(input: &mut impl Read, mut server: &TcpStream) {
    while let Ok(Some(frame)) = proto::read_frame(input) {
        let passed = match frame.kind {
            FrameKind::Data => server.write_all(&frame.payload),
            FrameKind::End => server.shutdown(Shutdown::Write),
            FrameKind::Reply | FrameKind::Error => break,
        };
        // The server reads no more, but may have answered already.
        if passed.is_err() {
            return;
        }
    }
    let _ = server.shutdown(Shutdown::Both);
}

/// Pass on what the server sends, to its end or until the caller hangs up.
fn from_server(mut server: &TcpStream, out: &mut impl Write) {
    let mut buf = vec![0; proto::MAX_DATA_FRAME];
    loop {
        let wrote = match server.read(&mut buf) {
            Ok(0) => {
                let _ = out.write_all(&proto::encode_frame(FrameKind::End, b""));
                return;
            }
            Ok(len) => proto::write_data(out, &buf[..len]),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                proto::write_keepalive(out)
            }
            Err(e) => {
                let _ = proto::write_error(
                    out,
                    proto::ErrorKind::Internal,
                    &format!("the server in the guest broke the connection off: {e}"),
                );
                return;
            }
        };
        if wrote.is_err() {
            return;
        }
    }
}
