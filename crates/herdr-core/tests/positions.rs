#![cfg(unix)]
mod common;

use common::framed::Viewer;
use common::*;
use serde_json::{Value, json};

/// Prints `ready`, then 3000 lines (far more than a screen) once `go` exists.
fn burst(s: &Session) -> String {
    run(s, &["sh", "-c", &script(s, "printf ready; w go; seq 1 3000; printf done; w end")])
}

fn observer(s: &Session, t: &str, since: Option<Value>) -> Viewer {
    let mut params = json!({"observe": true, "positions": true});
    if let Some(since) = since {
        params["since"] = since;
    }
    let mut v = Viewer::attach(s, t, 80, 24, params);
    v.until("a position", |v| !v.positions.is_empty());
    v
}

#[test]
fn a_reattach_from_its_position_gets_exactly_the_output_it_missed() {
    let s = Session::new();
    let t = burst(&s);
    let mut live = observer(&s, &t, None);
    let mut away = observer(&s, &t, None);
    assert_eq!(live.reply["result"]["positions"], true);
    assert!(live.reply["result"].get("resume").is_none(), "no since, no resume answer");
    live.shows("ready");
    away.shows("ready");
    let since = away.position().unwrap();
    assert_eq!(live.position(), Some(since.clone()));
    let screen = std::mem::replace(&mut away.screen, ghostty_vt::Terminal::new(80, 24, 1 << 20));
    drop(away);

    touch(&s, "go");
    live.shows("done");
    let mut back = Viewer::attach(&s, &t, 80, 24, json!({"observe": true, "positions": true, "since": since}));
    assert_eq!(back.reply["result"]["resume"], "exact", "{}", back.reply);
    back.screen = screen;
    back.until("its position", |v| !v.positions.is_empty());
    let (replayed, epoch, offset) = back.positions[0];
    let from = live.positions[0].0 + (since["offset"].as_u64().unwrap() - live.positions[0].2) as usize;
    assert!(back.raw[..replayed] == live.raw[from..], "the replay is the bytes the live viewer got");
    assert_eq!(Some(json!({"epoch": epoch, "offset": offset})), live.position());
    assert_eq!(back.text(), live.text(), "the old screen plus the replay is the live screen");

    // Nothing written since: exact, with nothing to replay.
    let again = observer(&s, &t, live.position());
    assert_eq!(again.reply["result"]["resume"], "exact");
    assert_eq!(again.positions[0].0, 0);
}

/// A sole typing viewer whose line drops keeps the terminal at its size, so
/// what was written while it was away replays exactly when it comes back; a
/// viewer that does not count positions still leaves the headless size behind.
#[test]
fn a_sole_viewer_back_after_output_resumes_exactly_at_its_own_size() {
    let s = Session::new();
    let t = burst(&s);
    let size = |s: &Session| {
        let rec = s.json(&["get", &t]);
        (rec["cols"].as_u64(), rec["rows"].as_u64())
    };
    let mut away = Viewer::attach(&s, &t, 90, 30, json!({"positions": true}));
    away.until("a position", |v| !v.positions.is_empty());
    away.shows("ready");
    let since = away.position().unwrap();
    drop(away);
    touch(&s, "go");
    wait_until("the burst", || text(&s, &t).contains("done"));
    assert_eq!(size(&s), (Some(90), Some(30)), "the size stays the leaving viewer's");
    let mut back = Viewer::attach(&s, &t, 90, 30, json!({"positions": true, "resumed": true, "since": since}));
    assert_eq!(back.reply["result"]["resume"], "exact", "{}", back.reply);
    back.shows("done");
    drop(back);

    let plain = Viewer::attach(&s, &t, 70, 20, json!({}));
    drop(plain);
    wait_until("headless again", || size(&s) == (Some(200), Some(120)));
}

#[test]
fn output_past_the_resume_window_is_a_gap() {
    let s = Session::new();
    let config = s.root.join("config/herdr-core");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("config.toml"), "resume_kb = 1\n").unwrap();
    let t = burst(&s);
    let mut away = observer(&s, &t, None);
    away.shows("ready");
    let since = away.position().unwrap();
    drop(away);
    touch(&s, "go");
    wait_until("the burst", || text(&s, &t).contains("done"));
    let mut back = observer(&s, &t, Some(since));
    assert_eq!(back.reply["result"]["resume"], "gap", "{}", back.reply);
    assert_eq!(back.raw.first(), Some(&0x18), "a paint, not bytes");
    back.shows("done");
}

#[test]
fn a_position_from_before_a_core_restart_is_a_gap() {
    let s = Session::new();
    let t = burst(&s);
    let mut away = observer(&s, &t, None);
    away.shows("ready");
    let since = away.position().unwrap();
    drop(away);
    s.json(&["server", "restart"]);
    let mut back = observer(&s, &t, Some(since.clone()));
    assert_eq!(back.reply["result"]["resume"], "gap", "{}", back.reply);
    assert_ne!(back.position().unwrap()["epoch"], since["epoch"]);
    back.shows("ready");
}
