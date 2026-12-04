//! file.watch: core looks at a folder every second and tells subscribers which
//! paths under it were added, changed or removed, until file.unwatch.

#![cfg(unix)]

mod common;

use common::*;
use serde_json::{Value, json};

fn file_event(conn: &mut Conn) -> Value {
    next_event(conn, |m| m["params"]["type"] == "file")["params"]["data"].clone()
}

fn paths(data: &Value) -> Vec<&str> {
    data["paths"].as_array().unwrap().iter().map(|p| p.as_str().unwrap()).collect()
}

#[test]
fn a_watch_reports_what_changed_under_its_folder_until_unwatched() {
    let s = Session::new();
    s.json(&["server", "status"]);
    let (one, two) = (s.root.join("one"), s.root.join("two"));
    std::fs::create_dir_all(&one).unwrap();
    std::fs::create_dir_all(&two).unwrap();
    let mut all = s.connect();
    all.call(1, "events.subscribe", json!({}));
    let mut c = s.connect();
    let w1 = c.call(2, "file.watch", json!({"path": one.display().to_string()}))["result"]["watch"].clone();
    assert!(w1.is_string(), "{w1}");
    let again = c.call(3, "file.watch", json!({"path": one.display().to_string()}))["result"]["watch"].clone();
    assert_eq!(again, w1, "one watch per folder, held twice");

    std::fs::write(one.join("a.txt"), "1").unwrap();
    let data = file_event(&mut all);
    assert_eq!((&data["watch"], paths(&data)), (&w1, vec!["a.txt"]));
    assert!(data["at"].as_u64().is_some(), "{data}");
    std::fs::create_dir(one.join("sub")).unwrap();
    std::fs::write(one.join("sub/b.txt"), "2").unwrap();
    std::fs::remove_file(one.join("a.txt")).unwrap();
    let mut seen = Vec::new();
    while seen.len() < 3 {
        seen.extend(paths(&file_event(&mut all)).into_iter().map(String::from));
    }
    seen.sort();
    assert_eq!(seen, ["a.txt", "sub", "sub/b.txt"]);

    let w2 = c.call(4, "file.watch", json!({"path": two.display().to_string()}))["result"]["watch"].clone();
    let mut only_two = s.connect();
    only_two.call(5, "events.subscribe", json!({"watches": [w2]}));
    assert_eq!(c.call(6, "file.unwatch", json!({"watch": w1}))["result"]["removed"], false, "still held once");
    assert_eq!(c.call(7, "file.unwatch", json!({"watch": w1}))["result"]["removed"], true);
    std::fs::write(one.join("gone.txt"), "x").unwrap();
    std::fs::write(two.join("c.txt"), "3").unwrap();
    let next = file_event(&mut all);
    assert_eq!((&next["watch"], paths(&next)), (&w2, vec!["c.txt"]), "nothing more from the unwatched folder");
    assert_eq!(file_event(&mut only_two)["watch"], w2, "a subscriber naming a watch hears it");
    assert_eq!(c.call(8, "file.unwatch", json!({"watch": w1}))["error"]["data"]["kind"], "not_found");
    let missing = c.call(9, "file.watch", json!({"path": s.root.join("nope").display().to_string()}));
    assert_eq!(missing["error"]["data"]["kind"], "not_found");
}

#[test]
fn a_watch_on_a_machine_reports_through_this_core() {
    let rohan = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    s.json(&["machine", "add", "rohan"]);
    std::fs::create_dir_all(rohan.root.join("there")).unwrap();
    let mut events = s.connect();
    events.call(1, "events.subscribe", json!({}));
    let mut c = s.connect();
    let w = c.call(2, "file.watch", json!({"path": "there", "on": "rohan"}));
    assert!(w["error"].is_null(), "{w}");
    std::fs::write(rohan.root.join("there/x.txt"), "x").unwrap();
    let event = next_event(&mut events, |m| m["params"]["type"] == "file");
    assert_eq!(
        (&event["params"]["machine"], &event["params"]["data"]["watch"]),
        (&json!("rohan"), &w["result"]["watch"])
    );
    assert_eq!(
        c.call(3, "file.unwatch", json!({"watch": w["result"]["watch"], "on": "rohan"}))["result"]["removed"],
        true
    );
}
