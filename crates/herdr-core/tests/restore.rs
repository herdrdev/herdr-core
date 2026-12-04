//! terminal.snapshots and terminal.restore: terminals that ended because
//! their core or holder stopped, brought back in place on request.

#![cfg(unix)]

mod common;

use common::*;
use serde_json::{Value, json};

fn snapshots(s: &Session) -> Vec<Value> {
    let reply = s.connect().call(1, "terminal.snapshots", json!({}));
    assert!(reply["error"].is_null(), "{reply}");
    reply["result"]["items"].as_array().unwrap().clone()
}

#[test]
fn a_stopped_terminal_comes_back_in_place_as_a_shell_in_its_folder() {
    let s = Session::new();
    let dir = s.root.join("work");
    std::fs::create_dir_all(&dir).unwrap();
    let dir = std::fs::canonicalize(dir).unwrap().display().to_string();
    let t = run(&s, &["--cwd", &dir, "--", "sleep", "1000"]);
    let done = run(&s, &["true"]);
    wait_until("true finished", || get(&s, &done)["state"] == "finished");
    s.json(&["server", "stop"]);
    s.json(&["server", "start"]);

    let items = snapshots(&s);
    assert_eq!(items.len(), 1, "an ordinary exit is no snapshot: {items:?}");
    let row = &items[0];
    assert_eq!((&row["address"], &row["folder"], &row["command"]), (&json!(t), &json!(dir), &json!(["sleep", "1000"])));
    assert_eq!((&row["reason"], &row["resumable"]), (&json!("server_stop"), &json!(false)));
    assert!(row["ended_ms"].as_u64().is_some(), "{row}");

    let mut c = s.connect();
    let refused = c.call(2, "terminal.restore", json!({"terminals": [done], "run": "none"}));
    assert_eq!(refused["error"]["data"]["kind"], "not_restorable", "{refused}");
    let restored = c.call(3, "terminal.restore", json!({"terminals": [t], "run": "none"}));
    assert_eq!(restored["result"]["items"][0]["address"], json!(t), "{restored}");
    wait_until("a new shell runs", || get(&s, &t)["pid"].as_i64().is_some());
    s.json(&["send", &t, "pwd > \"$HOME/where\""]);
    wait_until("the shell answered", || std::fs::read_to_string(s.root.join("where")).is_ok_and(|w| !w.is_empty()));
    assert_eq!(std::fs::read_to_string(s.root.join("where")).unwrap().trim(), dir);
    assert!(snapshots(&s).is_empty(), "restored: no longer a snapshot");
    let again = c.call(4, "terminal.restore", json!({"terminals": [t], "run": "resumable"}));
    assert_eq!(again["error"]["data"]["kind"], "not_restorable", "a live terminal: {again}");

    s.json(&["server", "stop"]);
    s.json(&["server", "start"]);
    assert_eq!(get(&s, &t)["state"], "finished", "a restored terminal is not kept: it waits to be asked again");
}
