#![cfg(unix)]

mod common;

use common::*;
use std::os::unix::fs::OpenOptionsExt;
use std::time::{Duration, Instant};

#[test]
fn restart_releases_the_old_core_before_a_stalled_registry_write_returns() {
    let s = Session::new();
    let id = run(&s, &["sleep", "120"]);
    let pid = get(&s, &id)["pid"].clone();
    let old = s.json(&["server", "status"])["pid"].clone();
    let state = s.root.join("state/herdr-core/test");
    let tmp = state.join("terminals.tmp");
    assert!(std::process::Command::new("mkfifo").arg(&tmp).status().unwrap().success());

    let start = Instant::now();
    let result = s.cmd().args(["server", "restart", "--json"]).output().unwrap();
    let elapsed = start.elapsed();
    // Unblock a writer in the replacement Core, if its first save already started.
    let reader = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&tmp).ok();
    let _ = std::fs::remove_file(&tmp);
    drop(reader);

    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    assert!(elapsed < Duration::from_secs(25), "restart took {elapsed:?}");
    let status: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_ne!(status["pid"], old);
    assert_eq!(get(&s, &id)["pid"], pid, "the holder kept the existing program");
}
