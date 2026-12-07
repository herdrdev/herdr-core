#![cfg(unix)]

mod common;
use common::*;

fn template(s: &Session, args: &str) {
    // Explicit startup uses the isolated environment rather than the host login profile.
    s.json(&["server", "start"]);
    let dir = s.root.join("config/herdr-core/templates");
    std::fs::create_dir_all(&dir).unwrap();
    let agent = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake_acp.py");
    std::fs::write(dir.join("agent.md"), format!("---\ncommand: exec python3 '{agent}' {args}\nmode: acp\n---\n"))
        .unwrap();
}

#[test]
fn template_starts_a_piped_session_and_survives_a_cancelled_turn() {
    let s = Session::new();
    template(&s, "");
    let id = s.json(&["run", "--bg", "agent", "first\nmessage"])["address"].as_str().unwrap().to_owned();
    wait_until("first prompt completed", || text(&s, &id).contains("end_turn"));
    let screen = text(&s, &id);
    for expected in ["received: first", "message", "Example", "Verify output", "denied: Write file"] {
        assert!(screen.contains(expected), "{screen}");
    }
    s.json(&["send", &id, "wait"]);
    wait_until("second prompt streamed", || text(&s, &id).contains("received: wait"));
    s.json(&["interrupt", &id]);
    wait_until("turn cancelled", || text(&s, &id).contains("cancelled"));
    s.json(&["send", &id, "crash"]);
    wait_until("agent exited", || !get(&s, &id)["exit_code"].is_null());
    assert_eq!(get(&s, &id)["exit_code"], 19);
}

#[test]
fn stopping_the_lane_ends_the_agent_during_a_turn() {
    let s = Session::new();
    let path = s.root.join("agent-lock");
    template(&s, &format!("'{}'", path.display()));
    let id = s.json(&["run", "--bg", "agent", "wait"])["address"].as_str().unwrap().to_owned();
    wait_until("active turn", || text(&s, &id).contains("received: wait"));
    let lock = std::fs::File::open(path).unwrap();
    assert!(matches!(lock.try_lock(), Err(std::fs::TryLockError::WouldBlock)));
    s.json(&["kill", &id]);
    wait_until("agent released its resources", || lock.try_lock().is_ok());
}
