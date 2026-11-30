#![cfg(unix)]

mod common;

use common::*;
use serde_json::json;

#[test]
fn a_subscription_can_ask_for_documents_by_name() {
    let s = Session::new();
    let live = run(&s, &["sleep", "100"]);
    let mut c = s.connect();
    // One subscriber names a document, the other asks for everything.
    let mut named = s.connect();
    let snapshot = named.call(1, "events.subscribe", json!({"docs": ["app"]}));
    assert_eq!(snapshot["result"]["terminals"], json!([]));
    let mut all = s.connect();
    let snapshot = all.call(1, "events.subscribe", json!({}));
    assert_eq!(snapshot["result"]["terminals"][0]["address"], live);
    c.call(2, "doc.set", json!({"name": "other", "value": 1, "version": 0}));
    c.call(3, "doc.set", json!({"name": "app", "value": 2, "version": 0}));
    // The named subscriber skipped `other`: its first document event is `app`.
    let named_event = next_event(&mut named, |m| m["params"]["type"] == "doc");
    assert_eq!(named_event["params"]["data"]["name"], "app");
    // The unfiltered one hears both, in order.
    let first = next_event(&mut all, |m| m["params"]["type"] == "doc");
    let second = next_event(&mut all, |m| m["params"]["type"] == "doc");
    assert_eq!(first["params"]["data"]["name"], "other");
    assert_eq!(second["params"]["data"]["name"], "app");
}

#[test]
fn documents_are_versioned_persisted_and_evented() {
    let s = Session::new();
    s.json(&["server", "status"]);
    let mut c = s.connect();
    assert_eq!(c.call(1, "doc.get", json!({"name": "app"}))["result"], json!({"value": null, "version": 0}));
    let mut events = s.connect();
    events.call(1, "events.subscribe", json!({}));
    let value = json!({"terminal": "t1", "nested": [1, true, null]});
    assert_eq!(
        c.call(2, "doc.set", json!({"name": "app", "value": value, "version": 0}))["result"],
        json!({"version": 1})
    );
    let event = next_event(&mut events, |m| m["params"]["type"] == "doc");
    let data = &event["params"]["data"];
    assert_eq!(
        (&data["name"], &data["version"], &data["actor"]),
        (&json!("app"), &json!(1), &json!({"kind": "client"}))
    );
    assert!(event["params"].get("terminal").is_none());
    let stale = c.call(3, "doc.set", json!({"name": "app", "value": "stale", "version": 0}));
    assert_eq!(stale["error"]["data"]["kind"], "conflict");
    assert!(stale["error"]["message"].as_str().unwrap().contains('1'));
    s.hc(&["server", "restart"]);
    s.json(&["server", "status"]);
    let mut c = s.connect();
    let stored = c.call(4, "doc.get", json!({"name": "app"}))["result"].clone();
    assert_eq!((&stored["value"], &stored["version"]), (&value, &json!(1)));
    assert_eq!(
        c.call(5, "doc.set", json!({"name": "app", "value": null, "version": 1}))["result"],
        json!({"version": 2})
    );
    let deleted = c.call(6, "doc.get", json!({"name": "app"}))["result"].clone();
    assert_eq!((&deleted["value"], &deleted["version"]), (&json!(null), &json!(2)));
    s.hc(&["server", "stop"]);
    s.json(&["server", "status"]);
    assert_eq!(s.connect().call(7, "doc.get", json!({"name": "app"}))["result"]["version"], 2);
}

#[test]
fn corrupt_documents_are_quarantined_without_stopping_the_core() {
    let s = Session::new();
    let state = s.root.join("state/herdr-core/test");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("docs.json"), b"{broken").unwrap();
    s.json(&["server", "status"]);
    assert_eq!(std::fs::read(state.join("docs.json.bad")).unwrap(), b"{broken");
    let mut c = s.connect();
    assert_eq!(c.call(1, "doc.get", json!({"name": "app"}))["result"], json!({"value": null, "version": 0}));
    assert_eq!(c.call(2, "doc.set", json!({"name": "app", "value": true, "version": 0}))["result"]["version"], 1);
}

#[test]
fn exactly_one_client_can_write_a_version() {
    let s = Session::new();
    s.json(&["server", "status"]);
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let writers: Vec<_> = (0..2)
        .map(|value| {
            let mut c = s.connect();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                c.call(1, "doc.set", json!({"name": "app", "value": value, "version": 0}))
            })
        })
        .collect();
    let replies: Vec<_> = writers.into_iter().map(|t| t.join().unwrap()).collect();
    assert_eq!(replies.iter().filter(|r| r["result"]["version"] == 1).count(), 1);
    assert_eq!(replies.iter().filter(|r| r["error"]["data"]["kind"] == "conflict").count(), 1);
}

#[test]
fn terminal_filtered_subscribers_do_not_hear_document_changes() {
    let s = Session::new();
    let terminal = s.json(&["run", "--bg", "sleep", "30"])["address"].as_str().unwrap().to_string();
    let mut events = s.connect();
    events.call(1, "events.subscribe", json!({"terminal": terminal}));
    let mut c = s.connect();
    c.call(1, "doc.set", json!({"name": "app", "value": true, "version": 0}));
    c.call(2, "terminal.label", json!({"terminal": terminal, "labels": {"test": "yes"}}));
    let event = next_event(&mut events, |m| m["method"] == "event");
    assert_eq!(event["params"]["type"], "labels");
}

#[test]
fn documents_reject_invalid_names_and_oversized_values() {
    let s = Session::new();
    s.json(&["server", "status"]);
    let mut c = s.connect();
    for name in ["", "bad/name", "t1"] {
        assert_eq!(c.call(1, "doc.get", json!({"name": name}))["error"]["data"]["kind"], "invalid_params");
    }
    let result = c.call(2, "doc.set", json!({"name": "app", "value": "x".repeat(1024 * 1024), "version": 0}));
    assert_eq!(result["error"]["data"]["kind"], "invalid_params");
    assert_eq!(c.call(3, "doc.get", json!({"name": "app"}))["result"]["version"], 0);
}

#[test]
fn reconnecting_a_machine_tells_document_readers_to_refetch() {
    let remote = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &remote)]));
    s.env.push(("HC_RECONNECT_MS".into(), "200".into()));
    s.json(&["machine", "add", "rohan"]);
    run(&s, &["sleep", "100"]);
    let mut events = s.connect();
    events.call(1, "events.subscribe", json!({"docs": ["app"]}));
    let mut c = s.connect();
    c.call(1, "doc.set", json!({"on": "rohan", "name": "app", "value": "before", "version": 0}));
    next_event(&mut events, |m| m["params"]["type"] == "doc");

    std::fs::write(s.root.join("down"), "").unwrap();
    remote.hc(&["server", "restart"]);
    wait_until("remote unreachable", || s.json(&["machine", "ls"])["machines"][0]["state"] == "unreachable");
    remote.json(&["server", "status"]);
    assert_eq!(
        remote.connect().call(2, "doc.set", json!({"name": "app", "value": "during gap", "version": 1}))["result"]["version"],
        2
    );
    std::fs::remove_file(s.root.join("down")).unwrap();
    let missed = next_event(&mut events, |m| m["method"] == "missed");
    assert!(missed["params"]["seq"].is_u64());
    assert_eq!(missed["params"]["terminals"], json!([]));
    let got = c.call(3, "doc.get", json!({"on": "rohan", "name": "app"}))["result"].clone();
    assert_eq!((&got["value"], &got["version"]), (&json!("during gap"), &json!(2)));
}

#[test]
fn documents_work_through_another_core_without_rewriting_json() {
    let remote = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &remote)]));
    s.json(&["machine", "add", "rohan"]);
    wait_until("connected", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
    s.json(&["machine", "rename", "rohan", "desktop"]);
    let mut events = s.connect();
    events.call(1, "events.subscribe", json!({}));
    let mut c = s.connect();
    let value = json!({"terminal": "t1", "parent": "t2", "nested": {"address": "t3"}});
    assert_eq!(
        c.call(1, "doc.set", json!({"on": "desktop", "name": "app", "value": value, "version": 0}))["result"]["version"],
        1
    );
    let got = c.call(2, "doc.get", json!({"on": "desktop", "name": "app"}))["result"].clone();
    assert_eq!(
        (&got["value"], &got["version"], &got["actor"]),
        (&value, &json!(1), &json!({"kind": "client"})),
        "the value is not rewritten; who wrote it is core's"
    );
    let event = next_event(&mut events, |m| m["params"]["type"] == "doc");
    let data = &event["params"]["data"];
    assert_eq!(
        (&data["name"], &data["version"], &data["actor"]),
        (&json!("app"), &json!(1), &json!({"kind": "client"}))
    );
    assert_eq!(event["params"]["machine"], "desktop");
    assert_eq!(c.call(3, "doc.get", json!({"name": "app"}))["result"]["version"], 0);
}

#[test]
fn every_version_names_who_wrote_it_and_when() {
    let s = Session::new();
    s.json(&["server", "status"]);
    let mut c = s.connect();
    let mut events = s.connect();
    events.call(1, "events.subscribe", json!({"docs": ["app"]}));
    let before = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    c.call(2, "doc.set", json!({"name": "app", "value": 1, "version": 0, "caller": "t1"}));
    let got = c.call(3, "doc.get", json!({"name": "app"}))["result"].clone();
    assert_eq!(got["actor"], json!({"kind": "agent", "terminal": "t1"}), "a terminal is an agent");
    assert!(got["at"].as_u64().is_some_and(|at| at >= before), "{got}");
    let event = next_event(&mut events, |m| m["params"]["type"] == "doc");
    assert_eq!((&event["params"]["data"]["actor"], &event["params"]["data"]["at"]), (&got["actor"], &got["at"]));

    c.call(4, "doc.set", json!({"name": "app", "value": 2, "version": 1, "caller": "desktop-7f3"}));
    assert_eq!(
        c.call(5, "doc.get", json!({"name": "app"}))["result"]["actor"],
        json!({"kind": "client", "id": "desktop-7f3"})
    );
    assert_eq!(
        c.call(6, "doc.get", json!({"name": "never"}))["result"],
        json!({"value": null, "version": 0}),
        "no actor yet"
    );
    s.hc(&["server", "restart"]);
    let mut c = s.connect();
    assert_eq!(c.call(7, "doc.get", json!({"name": "app"}))["result"]["actor"]["id"], "desktop-7f3", "kept");
}

#[test]
fn a_terminal_writing_a_document_on_a_machine_is_named_as_it_is_seen_from_each_side() {
    let rohan = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    s.json(&["machine", "add", "rohan"]);
    let mut events = s.connect();
    events.call(1, "events.subscribe", json!({"docs": ["app"]}));
    let mut c = s.connect();
    let set = c.call(2, "doc.set", json!({"name": "app", "value": 1, "version": 0, "on": "rohan", "caller": "t1"}));
    assert!(set["error"].is_null(), "{set}");
    let here = c.call(3, "doc.get", json!({"name": "app", "on": "rohan"}))["result"].clone();
    assert_eq!(here["actor"], json!({"kind": "agent", "terminal": "t1"}), "our t1, seen from here");
    let event = next_event(&mut events, |m| m["params"]["type"] == "doc" && m["params"]["machine"] == "rohan");
    assert_eq!(event["params"]["data"]["actor"]["terminal"], "t1");
    rohan.json(&["server", "status"]);
    let there = rohan.connect().call(4, "doc.get", json!({"name": "app"}))["result"].clone();
    let terminal = there["actor"]["terminal"].as_str().unwrap().to_string();
    assert!(terminal.ends_with("/t1") && terminal != "t1", "rohan's own t1 did not write it: {there}");
}

#[test]
fn a_claimed_actor_decides_nothing() {
    let s = Session::new();
    s.json(&["server", "status"]);
    let mut c = s.connect();
    c.call(1, "doc.set", json!({"name": "app", "value": 1, "version": 0}));
    // Claiming to be an agent, with an actor of its own choosing, wins no write the version refuses.
    let forged = json!({"kind": "agent", "terminal": "t1"});
    let stale = c.call(2, "doc.set", json!({"name": "app", "value": 2, "version": 0, "caller": "t1", "actor": forged}));
    assert_eq!(stale["error"]["data"]["kind"], "conflict", "{stale}");
    let kept = c.call(3, "doc.get", json!({"name": "app"}))["result"].clone();
    assert_eq!((&kept["value"], &kept["actor"]), (&json!(1), &json!({"kind": "client"})));
    // The stamp is made from `caller` alone; an `actor` param is not taken as given.
    c.call(4, "doc.set", json!({"name": "app", "value": 3, "version": 1, "caller": "app-1", "actor": forged}));
    assert_eq!(
        c.call(5, "doc.get", json!({"name": "app"}))["result"]["actor"],
        json!({"kind": "client", "id": "app-1"})
    );
}
