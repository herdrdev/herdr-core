#![cfg(unix)]
//! `hc attach` while its core goes away and comes back.
mod common;

use common::framed::Viewer;
use common::*;
use serde_json::json;
use std::time::{Duration, Instant};

/// `hc attach` in another core's terminal, which the first core leaves alone.
fn client(s: &Session, person: &Session, terminal: &str) -> (String, Viewer) {
    let cmd = s.cmd();
    let env = cmd.get_envs().map(|(k, v)| format!("{}={}", k.display(), v.unwrap().display()));
    let argv: Vec<String> = ["env".into(), "-i".into()]
        .into_iter()
        .chain(env)
        .chain([s.bin.display().to_string(), "attach".into(), terminal.into()])
        .collect();
    let outer = run(person, &argv.iter().map(String::as_str).collect::<Vec<_>>());
    let viewer = Viewer::attach(person, &outer, 90, 25, json!({}));
    (outer, viewer)
}

fn kill_core(s: &Session, and_holder: bool) {
    let status = s.json(&["server", "status"]);
    let holder = and_holder.then(|| status["holder"]["pid"].as_i64().unwrap());
    // The core first: one that sees its holder go ends the clients itself.
    for pid in status["pid"].as_i64().into_iter().chain(holder) {
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    }
    wait_until("no core", || !s.connect_ok());
}

#[test]
fn it_rides_out_a_restart_and_a_crash_with_what_was_typed_meanwhile() {
    let (s, person) = (Session::new(), Session::new());
    let inner = run(&s, &["sh", "-c", "echo inner-ready; while read l; do echo inner-got-$l; done"]);
    let (_, mut v) = client(&s, &person, &inner);
    v.shows("inner-ready");

    s.json(&["server", "restart"]);
    v.typed(b"planned\r");
    v.shows("inner-got-planned");

    // A crashed core stays away for 3 s: time to type while there is none.
    kill_core(&s, false);
    v.typed(b"crashed\r");
    v.shows("inner-got-crashed");
    assert_eq!(v.text().matches("inner-ready").count(), 1, "painted over, not below: {}", v.text());

    // Stopping the core ends its programs, and so the client.
    s.json(&["server", "stop"]);
    v.until("client exit", |v| v.closed.is_some());
}

#[test]
fn it_ends_when_a_kept_terminal_comes_back_with_a_new_program() {
    let (s, person) = (Session::new(), Session::new());
    let inner = run(&s, &["--keep", "sh", "-c", "echo inner-ready; exec cat"]);
    let (_, mut v) = client(&s, &person, &inner);
    v.shows("inner-ready");

    kill_core(&s, true);
    v.typed(format!("touch {}\r", s.root.join("typed").display()).as_bytes());
    s.json(&["server", "start"]);
    v.shows("has a new program");
    v.until("client exit", |v| v.closed.is_some());
    assert!(!s.json(&["read", &inner]).to_string().contains("touch"), "typed for the program before it");
}

#[test]
fn a_core_that_does_not_answer_holds_neither_the_detach_key_nor_the_client() {
    let (s, person) = (Session::new(), Session::new());
    let inner = run(&s, &["sh", "-c", "echo inner-ready; exec cat"]);
    let (leaves, mut v) = client(&s, &person, &inner);
    let (stays, mut w) = client(&s, &person, &inner);
    v.shows("inner-ready");
    w.shows("inner-ready");

    let lost = Instant::now();
    kill_core(&s, true);
    let _ = std::fs::remove_file(s.socket());
    let silent = std::os::unix::net::UnixListener::bind(s.socket()).unwrap();
    silent.set_nonblocking(true).unwrap();
    let mut connections = Vec::new();
    wait_until("both clients knock", || {
        connections.extend(silent.accept().ok());
        connections.len() == 2
    });
    v.typed(b"\x1c");
    wait_until_for("the detach key", Duration::from_secs(5), || get(&person, &leaves)["state"] == "finished");
    wait_until_for("giving up", Duration::from_secs(20), || get(&person, &stays)["state"] == "finished");
    assert!(lost.elapsed() > Duration::from_secs(8), "it waits for a core to come back");
    w.shows("lost the core");
    drop(silent);
    let _ = std::fs::remove_file(s.socket());
}
