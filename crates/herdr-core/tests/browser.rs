#![cfg(unix)] // Windows: tests/windows.rs

mod common;

use common::framed::Framed;
use common::*;
use herdr_core::wire;
use serde_json::{Value, json};
use std::time::Duration;

fn with_fake_browser(s: &mut Session) {
    let fake = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake_browser.py");
    s.env.push(("HC_BROWSER".into(), fake.display().to_string()));
}

fn cdp(f: &mut Framed, channel: u32, message: Value) {
    let mut bytes = message.to_string().into_bytes();
    bytes.push(0);
    f.send(channel, wire::DATA, &bytes);
}

/// The next CDP message on `channel`, credit given back.
fn next_cdp(f: &mut Framed, channel: u32) -> Value {
    let mut bytes = Vec::new();
    loop {
        let (ch, kind, payload) = f.read(Duration::from_secs(10)).expect("a CDP message");
        if ch != channel || kind == wire::CREDIT {
            continue;
        }
        assert_eq!(kind, wire::DATA, "the stream ended: {}", String::from_utf8_lossy(&payload));
        f.send(channel, wire::CREDIT, &(payload.len() as u32).to_le_bytes());
        bytes.extend(payload);
        if bytes.last() == Some(&0) {
            bytes.pop();
            return serde_json::from_slice(&bytes).unwrap();
        }
    }
}

fn channel(reply: &Value) -> u32 {
    reply["result"]["channel"].as_u64().unwrap_or_else(|| panic!("a channel: {reply}")) as u32
}

/// The next browser event on an events channel.
fn browser_event(f: &mut Framed, events: u32, what: &str) -> Value {
    loop {
        let (ch, kind, payload) = f.read(Duration::from_secs(10)).expect("an event");
        if ch != events || kind != wire::DATA {
            f.stash.push_back((ch, kind, payload));
            continue;
        }
        f.send(events, wire::CREDIT, &(payload.len() as u32).to_le_bytes());
        for line in String::from_utf8_lossy(&payload).lines() {
            let v: Value = serde_json::from_str(line).unwrap_or_default();
            if v["params"]["type"] == "browser" && v["params"]["data"]["event"] == what {
                return v["params"]["data"].clone();
            }
        }
    }
}

#[test]
fn two_clients_share_one_browser_each_as_if_alone() {
    let mut s = Session::new();
    with_fake_browser(&mut s);
    let mut f = Framed::open(&s);
    let opened = f.call("browser.open", json!({"id": "local/tb1/p2"}));
    assert_eq!(opened["result"]["started"], true, "{opened}");
    assert_eq!(f.call("browser.open", json!({"id": "local/tb1/p2"}))["result"]["started"], false);

    let a = channel(&f.call("browser.connect", json!({"id": "local/tb1/p2"})));
    let b = channel(&f.call("browser.connect", json!({"id": "local/tb1/p2"})));
    cdp(&mut f, a, json!({"id": 1, "method": "Browser.getVersion"}));
    cdp(&mut f, b, json!({"id": 1, "method": "Target.getTargets"}));
    assert_eq!(next_cdp(&mut f, a), json!({"id": 1, "result": {"echo": "Browser.getVersion"}}));
    assert_eq!(next_cdp(&mut f, b), json!({"id": 1, "result": {"echo": "Target.getTargets"}}));
    let list = f.call("browser.list", json!({}));
    assert_eq!(list["result"]["browsers"][0]["clients"], 2, "{list}");
}

#[test]
fn navigation_and_focus_are_stamped_with_who_did_them() {
    let mut s = Session::new();
    with_fake_browser(&mut s);
    let mut f = Framed::open(&s);
    let events = channel(&f.call("events.subscribe", json!({})));
    f.call("browser.open", json!({"id": "pane"}));
    let refused = f.call("browser.connect", json!({"id": "pane", "caller": "t9"}));
    assert_eq!(refused["error"]["data"]["kind"], "not_shared", "an agent waits for the opener: {refused}");
    let not_mine = f.call("browser.share", json!({"id": "pane", "caller": "t9"}));
    assert_eq!(not_mine["error"]["data"]["kind"], "not_shared", "only the opener shares: {not_mine}");
    assert!(f.call("browser.share", json!({"id": "pane"})).get("error").is_none());
    let agent = channel(&f.call("browser.connect", json!({"id": "pane", "caller": "t9"})));
    let person = channel(&f.call("browser.connect", json!({"id": "pane"})));
    cdp(&mut f, agent, json!({"id": 4, "method": "Page.navigate", "params": {"url": "http://example.test/"}}));
    let navigated = browser_event(&mut f, events, "navigated");
    assert_eq!(navigated["actor"], json!({"kind": "agent", "terminal": "t9"}));
    assert_eq!(navigated["url"], "http://example.test/");
    f.send(person, wire::FOCUS, &[1]);
    let focus = browser_event(&mut f, events, "focus");
    assert_eq!((&focus["actor"], &focus["focused"]), (&json!({"kind": "client"}), &json!(true)));
    let late = f.call("browser.connect", json!({"id": "pane", "caller": "t10"}));
    assert_eq!(late["result"]["focused"], true, "an agent arriving learns a person is looking");
}

#[test]
fn closing_a_browser_ends_its_streams_and_forgets_its_profile() {
    use std::os::unix::fs::PermissionsExt;
    let mut s = Session::new();
    with_fake_browser(&mut s);
    let args = s.root.join("browser-args.json");
    s.env.push(("FAKE_BROWSER_ARGS".into(), args.display().to_string()));
    let mut f = Framed::open(&s);
    f.call("browser.open", json!({"id": "pane"}));
    wait_until("the browser starts", || std::fs::read(&args).is_ok_and(|a| !a.is_empty()));
    let argv: Vec<String> = serde_json::from_slice(&std::fs::read(&args).unwrap()).unwrap();
    assert!(argv.contains(&"--remote-debugging-pipe".to_string()), "{argv:?}");
    assert!(!argv.iter().any(|a| a.contains("remote-debugging-port")), "never a debugging port: {argv:?}");
    let profile = argv.iter().find_map(|a| a.strip_prefix("--user-data-dir=")).unwrap().to_string();
    assert_eq!(std::fs::metadata(&profile).unwrap().permissions().mode() & 0o777, 0o700);
    let a = channel(&f.call("browser.connect", json!({"id": "pane"})));
    assert!(f.call("browser.close", json!({"id": "pane"})).get("error").is_none());
    loop {
        let (ch, kind, _) = f.read(Duration::from_secs(10)).expect("the stream's end");
        if ch == a && kind == wire::CLOSE {
            break;
        }
    }
    wait_until("the browser is gone", || f.call("browser.list", json!({}))["result"]["browsers"] == json!([]));
    let profiles = s.root.join("state/herdr-core").read_dir().into_iter().flatten().flatten();
    assert!(
        profiles.flat_map(|d| d.path().join("browsers").read_dir().into_iter().flatten()).next().is_none(),
        "the profile went with it"
    );
    assert!(!std::path::Path::new(&profile).exists(), "the profile is gone");
    let missing = f.call("browser.connect", json!({"id": "pane"}));
    assert_eq!(missing["error"]["data"]["kind"], "not_found");
}

#[test]
fn a_browser_on_another_machine_is_reached_through_its_line() {
    let mut rohan = Session::new();
    with_fake_browser(&mut rohan);
    // Its core starts with its own environment (HC_BROWSER), not the one of the line that reaches it.
    rohan.json(&["server", "start"]);
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    s.json(&["machine", "add", "can@rohan"]);
    let mut f = Framed::open(&s);
    assert_eq!(f.call("browser.open", json!({"id": "rohan/tb1/p1", "on": "rohan"}))["result"]["started"], true);
    let a = channel(&f.call("browser.connect", json!({"id": "rohan/tb1/p1", "on": "rohan"})));
    cdp(&mut f, a, json!({"id": 9, "method": "Browser.getVersion"}));
    assert_eq!(next_cdp(&mut f, a), json!({"id": 9, "result": {"echo": "Browser.getVersion"}}));
}
