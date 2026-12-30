#![cfg(unix)]

mod common;

use common::Session;
use std::io::Write;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

fn tcp_session() -> Session {
    let mut s = Session::new();
    s.env.push(("HC_TRANSPORT".into(), "tcp".into()));
    s
}

fn parse_tcp_endpoint(path: &std::path::Path) -> u16 {
    let meta = std::fs::symlink_metadata(path).expect("endpoint exists");
    assert!(meta.is_file(), "expected regular loopback endpoint file at {}", path.display());
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    let text = std::fs::read_to_string(path).expect("endpoint readable");
    let rest = text.trim().strip_prefix("hc-tcp1 ").expect("hc-tcp1 prefix");
    let (port, hex) = rest.split_once(' ').expect("port and secret");
    assert_eq!(hex.len(), 64);
    port.parse().expect("valid port")
}

#[test]
fn loopback_tcp_transport_runs_terminals_survives_restart_and_ignores_stalled_peers() {
    let s = tcp_session();

    // Start core implicitly via `hc run`, spawning a live PTY terminal over loopback TCP.
    let run = s.json(&["run", "--bg", "--name", "tcp-box", "--", "sh", "-c", "echo tcp-ready; sleep 60"]);
    let id = run["address"].as_str().expect("terminal address").to_string();

    let run_dir = s.root.join("run/herdr-core");
    let core_sock = run_dir.join("test.sock");
    let core_port = parse_tcp_endpoint(&core_sock);

    // Holder endpoint must also be a 0600 hc-tcp1 file.
    let holder_socks: Vec<PathBuf> = std::fs::read_dir(&run_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().contains(".holder.")))
        .collect();
    assert!(!holder_socks.is_empty(), "expected at least one holder endpoint file");
    let holder_port = parse_tcp_endpoint(&holder_socks[0]);

    // Stall unauthenticated raw TCP clients on both core and holder ports.
    let _stalled_core = TcpStream::connect(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, core_port))).unwrap();
    let _stalled_holder =
        TcpStream::connect(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, holder_port))).unwrap();
    let mut bad_core = TcpStream::connect(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, core_port))).unwrap();
    let _ = bad_core.write_all(b"NOT_HERDR_HANDSHAKE!");

    // Terminal output is readable while unauthenticated peers sit connected.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let out = s.json(&["read", &id]);
        if out["text"].as_str().unwrap_or("").contains("tcp-ready") {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "timed out waiting for tcp-ready: {out}");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    // Plain-mode `hc connect` (half-close path) returns its reply and exits cleanly.
    let conn_out = s.hc_input(&["connect"], b"{\"id\":1,\"method\":\"server.status\",\"params\":{}}\n");
    assert!(conn_out.status.success(), "hc connect failed: {}", String::from_utf8_lossy(&conn_out.stderr));
    let conn_line = String::from_utf8(conn_out.stdout).unwrap();
    assert!(conn_line.contains("\"id\":1"), "unexpected connect reply: {conn_line}");

    // Core restart adopts the live holder over loopback TCP without losing the terminal.
    let _ = s.json(&["server", "restart"]);
    let new_core_port = parse_tcp_endpoint(&core_sock);
    assert_ne!(new_core_port, 0);

    let after = s.json(&["read", &id]);
    assert!(after["text"].as_str().unwrap_or("").contains("tcp-ready"));

    // Clean stop removes endpoint file.
    let _ = s.json(&["kill", &id]);
    let _ = s.json(&["server", "stop"]);
    assert!(!core_sock.exists());
}
