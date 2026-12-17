use super::*;

#[test]
fn mutual_peer_names_follow_live_children() {
    let b = named_core("linux");
    let a = named_core("mac");
    let add = |s: &Session, name: &str, other: &Session| {
        let r = other.root.display();
        let via = format!(
            "env -i HOME={r} PATH=/usr/bin:/bin HC_SESSION=test XDG_RUNTIME_DIR={r}/run XDG_STATE_HOME={r}/state XDG_CONFIG_HOME={r}/config sh -c 'exec {BIN} connect'"
        );
        s.json(&["machine", "add", "--via", &via, "--name", name]);
    };
    let parent = run(&a, &["sh", "-c", &script(&a, "r state=idle; cat")]);
    run(&b, &["sh", "-c", &script(&b, "r state=working; cat")]);
    wait_until("receiver ready", || get(&b, "t1")["reported"] == true);
    add(&b, "mac", &a);
    add(&a, "linux", &b);
    let call = |args: &[&str]| as_parent(&a, &parent, args);
    let child = call(&["run", "--bg", "--on", "linux", "sleep", "100"]);
    let before = get(&b, "t2")["parent"].clone();
    call(&["send", "linux/t1", "hello"]);
    wait_until("message", || text(&b, "t1").contains("hello"));
    let message = text(&b, "t1");
    let wait = call(&["wait", "--children", "all", "--timeout", "0.2"]);
    b.json(&["machine", "rename", "mac", "mbp"]);
    let delayed = as_parent(&b, "t1", &["wait", "--children", "any", "--timeout", "0.2"]);
    assert_eq!(delayed["from"], "mbp/t1");
    let renamed = get(&b, "t2")["parent"].clone();
    let local = get(&a, "linux/t2")["parent"].clone();
    b.hc(&["server", "restart"]);
    wait_until("reconnected", || a.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
    let after = get(&b, "t2")["parent"].clone();
    wait_until("localized mirror after restart", || {
        a.connect().call(1, "events.subscribe", json!({"terminal":"linux/t2"}))["result"]["terminals"][0]["parent"]
            == "t1"
    });
    let mut events = a.connect();
    events.call(1, "events.subscribe", json!({}));
    let again = call(&["run", "--bg", "--on", "linux", "sleep", "100"]);
    let event = next_params(&mut events, |e| e["type"] == "created" && e["terminal"] == again["address"]);
    assert_eq!(event["data"]["parent"], "t1");
    a.json(&["kill", &parent]);
    b.json(&["wait", "t2", "--timeout", "2"]);
    let state = get(&b, "t2")["state"].clone();
    b.json(&["machine", "rm", "mbp"]);
    assert_eq!(before, "mac/t1");
    assert!(message.contains("<hc from=\"mac/t1\">hello</hc>"));
    assert_eq!(wait["children"][0]["terminal"], "linux/t2");
    assert_eq!(wait["ended"], false);
    assert_eq!(renamed, "mbp/t1");
    assert_eq!(after, renamed);
    for p in [&child["parent"], &local, &again["parent"]] {
        assert_eq!(p, "t1");
    }
    assert_eq!(state, "finished");
}

#[test]
fn stale_peer_names_are_available_for_add_and_rename() {
    let a = named_core("new");
    let mut b = named_core("linux");
    b.env.push(fake_ssh(&b, &[("new", &a)]));
    std::fs::write(
        b.root.join("state/herdr-core/test/peers.json"),
        r#"{"old":{"name":"mac","calls_me":"linux"},"older":{"name":"desk","calls_me":"linux"}}"#,
    )
    .unwrap();
    assert_eq!(b.json(&["machine", "add", "new", "--name", "mac"])["name"], "mac");
    assert_eq!(b.json(&["machine", "rename", "mac", "desk"])["name"], "desk");
    b.json(&["machine", "rm", "desk"]);
}

#[test]
fn mutual_peer_names_reserve_inbound_parents() {
    let mut b = named_core("linux");
    let mut a = named_core("mac");
    let other = named_core("other");
    b.env.push(fake_ssh(&b, &[("other", &other), ("mac", &a)]));
    a.env.push(fake_ssh(&a, &[("linux", &b)]));
    run(&a, &["sleep", "100"]);
    b.json(&["server", "status"]);
    a.json(&["machine", "add", "linux"]);
    as_parent(&a, "t1", &["run", "--bg", "--on", "linux", "sleep", "100"]);
    let (_, conflict) = b.err(&["--json", "machine", "add", "other", "--name", "mac"]);
    assert_eq!(conflict["error"]["kind"], "name_taken");
    b.json(&["machine", "add", "mac", "--name", "mbp"]);
    let added = get(&b, "t1")["parent"].clone();
    b.json(&["machine", "rename", "mbp", "mac"]);
    assert_eq!(added, "mbp/t1");
    assert_eq!(get(&b, "t1")["parent"], "mac/t1");
    b.json(&["machine", "rm", "mac"]);
}
