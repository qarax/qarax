//! `qarax vm attach` against an https:// server goes through rustls. When the
//! CLI is built with the rest of the workspace (as the release build does),
//! rustls has both crypto backends, aws-lc-rs and ring, and cannot pick one
//! on its own: the CLI has to.

use std::{net::TcpListener, process::Command};

#[test]
fn attach_over_tls_fails_with_an_error_not_a_panic() {
    // Accept the TCP connection and drop it, so the TLS handshake fails.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || drop(listener.accept()));

    let out = Command::new(env!("CARGO_BIN_EXE_qarax"))
        .args(["--server", &format!("https://{addr}")])
        .args(["vm", "attach", "00000000-0000-0000-0000-000000000001"])
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("Failed to connect to WebSocket"),
        "{stderr}"
    );
}
