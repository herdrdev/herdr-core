#![cfg(unix)]

mod common;

use common::framed::Viewer;
use common::holder::{raw_hello, raw_holder, raw_send, raw_spawn};
use common::{Session, get, pid_alive, text, wait_until};
use herdr_core::{holder_proto as proto, wire};
use serde_json::json;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

fn read(core: &mut UnixStream) -> (u8, u32, Vec<u8>) {
    proto::read(core).expect("holder frame within the deadline").expect("connected holder")
}

fn goodbye(core: &mut UnixStream, mode: proto::Goodbye) {
    raw_send(core, proto::json_frame(proto::GOODBYE, 0, &mode));
}

fn wait_text(s: &Session, terminal: &str, needle: &str) {
    wait_until(needle, || text(s, terminal).contains(needle));
}

fn run(s: &Session, argv: &[&str]) -> String {
    s.json(&[&["run", "--bg", "--"][..], argv].concat())["address"].as_str().unwrap().into()
}

#[test]
fn real_pty_output_exits_in_order_while_a_sibling_floods() {
    let s = Session::new();
    let (_holder, socket) = raw_holder(&s, "flood");
    let (mut core, _) = raw_hello(&socket);
    raw_spawn(&mut core, 1, &["yes"]);
    assert_eq!(read(&mut core).0, proto::SPAWNED);
    let bytes = 512 * 1024;
    raw_spawn(&mut core, 2, &["sh", "-c", &format!("head -c {bytes} /dev/zero | tr '\\0' B; printf sentinel")]);
    let mut received = Vec::new();
    let mut spawned = false;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(Instant::now() < deadline, "finite sibling did not finish");
        match read(&mut core) {
            (proto::SPAWNED, 2, _) => spawned = true,
            (proto::OUTPUT, 2, output) => {
                assert!(spawned);
                received.extend(output);
            }
            (proto::EXITED, 2, status) => {
                assert_eq!(proto::parse::<proto::Exit>(&status).unwrap().code, Some(0));
                break;
            }
            _ => {}
        }
    }
    assert_eq!(received.len(), bytes + b"sentinel".len());
    assert!(received[..bytes].iter().all(|b| *b == b'B'));
    assert_eq!(&received[bytes..], b"sentinel");
    goodbye(&mut core, proto::Goodbye::Shutdown);
    while read(&mut core).0 != proto::BYE {}
}

#[cfg(target_os = "linux")]
#[test]
fn a_descendant_with_the_pty_open_cannot_send_live_output_after_exit() {
    let s = Session::new();
    let (_holder, socket) = raw_holder(&s, "cutoff");
    let (mut core, _) = raw_hello(&socket);
    let trigger = s.root.join("trigger");
    let printed = s.root.join("printed");
    raw_spawn(
        &mut core,
        1,
        &[
            "sh",
            "-c",
            "trap '' HUP; (i=0; while [ ! -e \"$1\" ]; do i=$((i + 1)); [ \"$i\" -lt 250 ] || exit; sleep 0.02; done; printf AFTER; touch \"$2\") & printf BEFORE",
            "sh",
            trigger.to_str().unwrap(),
            printed.to_str().unwrap(),
        ],
    );
    let mut accepted = Vec::new();
    let started = Instant::now();
    loop {
        match read(&mut core) {
            (proto::OUTPUT, 1, bytes) => accepted.extend(bytes),
            (proto::EXITED, 1, _) => break,
            _ => {}
        }
    }
    assert!(started.elapsed() >= Duration::from_millis(200), "the descendant held the PTY open");
    assert_eq!(accepted, b"BEFORE");
    std::fs::write(trigger, "").unwrap();
    wait_until("descendant attempted output", || printed.exists());
    raw_send(&mut core, proto::frame(proto::FOREGROUND, 1, &[]));
    assert_eq!(read(&mut core).0, proto::FOREGROUND_IS);
    core.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
    assert!(proto::read(&mut core).is_err(), "live output after EXITED");

    let (mut next, welcome) = raw_hello(&socket);
    assert_eq!(welcome.previous, "crash");
    let (kind, id, tail) = read(&mut next);
    assert_eq!((kind, id), (proto::TAIL, 1));
    assert_eq!(tail, b"BEFOREAFTER");
    goodbye(&mut next, proto::Goodbye::Shutdown);
    assert_eq!(read(&mut next).0, proto::BYE);
}

#[test]
fn handover_drains_accepted_output_before_bye_and_resumes_at_the_saved_offset() {
    let s = Session::new();
    let (_holder, socket) = raw_holder(&s, "offset");
    let (mut core, _) = raw_hello(&socket);
    let trigger = s.root.join("next");
    let ready = s.root.join("ready");
    raw_spawn(&mut core, 1, &["yes"]);
    raw_spawn(
        &mut core,
        2,
        &[
            "sh",
            "-c",
            "stty -opost; awk 'BEGIN {for(i=0;i<12000;i++) printf \"%08d\\n\",i}'; while [ ! -e \"$1\" ]; do sleep 0.02; done; awk 'BEGIN {for(i=12000;i<24000;i++) printf \"%08d\\n\",i}'; touch \"$2\"; sleep 30",
            "sh",
            trigger.to_str().unwrap(),
            ready.to_str().unwrap(),
        ],
    );
    let mut before = Vec::new();
    while before.is_empty() {
        if let (proto::OUTPUT, 2, bytes) = read(&mut core) {
            before.extend(bytes);
        }
    }
    goodbye(&mut core, proto::Goodbye::Handover);
    loop {
        match read(&mut core) {
            (proto::OUTPUT, 2, bytes) => before.extend(bytes),
            (proto::BYE, 0, _) => break,
            _ => {}
        }
    }
    assert!(proto::read(&mut core).unwrap().is_none(), "BYE must be the final frame");

    std::fs::write(trigger, "").unwrap();
    wait_until("finite producer wrote both blocks", || ready.exists());
    let (mut next, welcome) = raw_hello(&socket);
    assert_eq!(welcome.previous, "handover");
    assert_eq!(welcome.terminals.len(), 2);
    let held = &welcome.terminals[1];
    assert_eq!(held.id, 2);
    assert_eq!(held.raw_offset, 0);
    assert_eq!(held.saved_offset, before.len() as u64);
    assert_eq!(read(&mut next).0, proto::TAIL);
    let (kind, id, tail) = read(&mut next);
    assert_eq!((kind, id), (proto::TAIL, 2));
    assert!(tail.starts_with(&before));
    before.extend_from_slice(&tail[held.saved_offset as usize..]);
    let expected: String = (0..24000).map(|i| format!("{i:08}\n")).collect();
    while before.len() < expected.len() {
        if let (proto::OUTPUT, 2, bytes) = read(&mut next) {
            before.extend(bytes);
        }
    }
    assert_eq!(before, expected.as_bytes());
    goodbye(&mut next, proto::Goodbye::Shutdown);
    while read(&mut next).0 != proto::BYE {}
}

#[test]
fn an_unread_handover_expires_and_the_next_core_gets_the_crash_tail() {
    let s = Session::new();
    let (_holder, socket) = raw_holder(&s, "deadline");
    let (mut stuck, _) = raw_hello(&socket);
    let ready = s.root.join("ready");
    raw_spawn(
        &mut stuck,
        1,
        &[
            "sh",
            "-c",
            "printf start; head -c 12582912 /dev/zero | tr '\\0' X; printf recovered; touch \"$1\"; sleep 30",
            "sh",
            ready.to_str().unwrap(),
        ],
    );
    assert_eq!(read(&mut stuck).0, proto::SPAWNED);
    // Keep the old socket unread while the producer fills it.
    std::thread::sleep(Duration::from_millis(250));
    goodbye(&mut stuck, proto::Goodbye::Handover);
    wait_until("producer resumed into the crash tail", || ready.exists());
    wait_until("writer closed after the handover deadline", || {
        let mut poll = libc::pollfd { fd: stuck.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        unsafe { libc::poll(&mut poll, 1, 0) == 1 && (poll.revents & libc::POLLHUP) != 0 }
    });

    let (mut next, welcome) = raw_hello(&socket);
    assert_eq!(welcome.previous, "crash");
    let (kind, id, tail) = read(&mut next);
    assert_eq!((kind, id), (proto::TAIL, 1));
    assert!(tail.ends_with(b"recovered"));
    goodbye(&mut next, proto::Goodbye::Shutdown);
    while read(&mut next).0 != proto::BYE {}
}

#[test]
fn an_echo_keeps_working_while_a_sibling_viewer_stalls_recovers_and_disconnects() {
    let s = Session::new();
    let echo = run(&s, &["sh", "-c", "stty raw -echo; printf ready; exec cat"]);
    let flood = run(
        &s,
        &[
            "sh",
            "-c",
            "printf ready; read line; head -c 12582912 /dev/zero | tr '\\0' X; printf '\\033[2J\\033[Hrecovered'; read line; exec yes yyyyyyyy",
        ],
    );
    let mut echo = Viewer::attach(&s, &echo, 80, 24, json!({}));
    let mut flood_view = Viewer::attach(&s, &flood, 80, 24, json!({}));
    echo.shows("ready");
    flood_view.shows("ready");
    flood_view.credit = false;
    let drained = flood_view.received;
    flood_view.typed(b"go\n");
    flood_view.until("a full receive window", |viewer| viewer.received - drained >= wire::WINDOW);
    wait_text(&s, &flood, "recovered");
    echo.typed(b"first");
    echo.shows("first");

    let owed = (flood_view.received - drained) as u32;
    flood_view.conn.send(flood_view.channel, wire::CREDIT, &owed.to_le_bytes());
    flood_view.credit = true;
    flood_view.shows("recovered");
    flood_view.typed(b"go\n");
    drop(flood_view);
    wait_text(&s, &flood, "yyyyyyyy");
    echo.typed(b"second");
    echo.shows("second");
}

#[test]
fn sigterm_preserves_flooding_programs_and_server_stop_ends_them() {
    let s = Session::new();
    let flood = run(&s, &["yes", "yyyyyyyy"]);
    let term = run(&s, &["sh", "-c", "printf ready; exec sleep 30"]);
    wait_text(&s, &flood, "yyyyyyyy");
    wait_text(&s, &term, "ready");
    let status = s.json(&["server", "status"]);
    let core = status["pid"].as_i64().unwrap();
    let holder = status["holder"]["pid"].as_i64().unwrap();
    let program = get(&s, &flood)["pid"].as_i64().unwrap();
    assert_eq!(unsafe { libc::kill(core as i32, libc::SIGTERM) }, 0);
    wait_until("old core exited", || !pid_alive(core));
    let adopted = s.json(&["server", "status"]);
    assert_eq!(adopted["holder"]["pid"], holder);
    assert_eq!(get(&s, &flood)["pid"], program);
    wait_text(&s, &term, "ready");

    s.json(&["server", "stop"]);
    let new_core = adopted["pid"].as_i64().unwrap();
    wait_until("core, holder and flood are gone", || ![new_core, holder, program].into_iter().any(pid_alive));
}
