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

fn assert_reports_refusal(s: &Session, out: std::process::Output, reason: &str) {
    let err: serde_json::Value = serde_json::from_slice(&out.stderr).expect("a json error");
    let err = &err["error"];
    assert_eq!((out.status.code(), err["kind"].as_str()), (Some(5), Some("unavailable")), "{err}");
    let message = err["message"].as_str().unwrap();
    assert!(message.contains(&s.socket().display().to_string()) && message.contains(reason), "{err}");
    assert!(err["hint"].as_str().unwrap().contains("sandbox"), "{err}");
}

#[test]
fn a_running_core_whose_socket_refuses_this_process_is_reported() {
    if unsafe { libc::geteuid() } == 0 {
        return; // Root can use any socket.
    }
    let s = Session::new();
    s.json(&["ls"]);
    let mode = |mode| std::fs::set_permissions(s.socket(), std::fs::Permissions::from_mode(mode)).unwrap();
    mode(0o000);
    let out = s.hc(&["ls"]);
    mode(0o700);
    assert_reports_refusal(&s, out, "Permission denied");
}

/// Makes `socket(AF_UNIX)` fail with `errno` in `cmd` and everything it starts, like a sandbox does.
#[cfg(target_os = "linux")]
fn block_unix_sockets(cmd: &mut std::process::Command, errno: i32) {
    use std::os::unix::process::CommandExt;
    let op = |code: u32, jt, jf, k| libc::sock_filter { code: code as u16, jt, jf, k };
    let load = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    let equal = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    let ret = libc::BPF_RET | libc::BPF_K;
    // The low half of the first argument, on either byte order.
    let family = std::mem::offset_of!(libc::seccomp_data, args) + if cfg!(target_endian = "big") { 4 } else { 0 };
    let mut filter = [
        op(load, 0, 0, std::mem::offset_of!(libc::seccomp_data, nr) as u32),
        op(equal, 0, 3, libc::SYS_socket as u32),
        op(load, 0, 0, family as u32),
        op(equal, 0, 1, libc::AF_UNIX as u32),
        op(ret, 0, 0, libc::SECCOMP_RET_ERRNO | errno as u32),
        op(ret, 0, 0, libc::SECCOMP_RET_ALLOW),
    ];
    unsafe {
        cmd.pre_exec(move || {
            let program = libc::sock_fprog { len: filter.len() as u16, filter: filter.as_mut_ptr() };
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                || libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &program) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(target_os = "linux")]
#[test]
fn blocked_unix_sockets_start_a_core_over_loopback_unless_one_is_running() {
    use std::os::fd::AsRawFd;
    let s = Session::new();
    let blocked_ls = |errno| {
        let mut cmd = s.cmd();
        block_unix_sockets(cmd.args(["--json", "ls"]), errno);
        cmd.output().unwrap()
    };
    let starts_over_loopback = || {
        let out = blocked_ls(libc::EPERM);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        parse_tcp_endpoint(&s.socket());
        s.json(&["server", "stop"]);
    };

    // A core that is still starting holds its lock before it has an endpoint: wait, don't report.
    let state = s.root.join("state/herdr-core/test");
    std::fs::create_dir_all(&state).unwrap();
    let lock = std::fs::File::create(state.join("core.lock")).unwrap();
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    let waiting = state.join("start.lock");
    let starting = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !waiting.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        drop(lock);
    });
    starts_over_loopback();
    starting.join().unwrap();

    // A core outside the sandbox listens on a Unix socket.
    s.json(&["ls"]);
    assert_reports_refusal(&s, blocked_ls(libc::EPERM), "Operation not permitted");
    assert_reports_refusal(&s, blocked_ls(libc::EAFNOSUPPORT), "Address family not supported");
    s.json(&["server", "stop"]);

    // The files a core that is gone leaves behind must not stop the start.
    let lock = std::fs::File::open(state.join("core.lock")).unwrap();
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0); // The stopped core may still hold it.
    drop(lock);
    drop(std::os::unix::net::UnixListener::bind(s.socket()).unwrap());
    starts_over_loopback();
}
