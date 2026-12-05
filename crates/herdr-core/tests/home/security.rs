use crate::*;

pub(super) fn admin_calls() -> [(&'static str, Value); 10] {
    [
        ("home.init", json!({})),
        ("home.stop", json!({})),
        ("home.invite", json!({})),
        ("home.add", json!({"target": "nohc", "install": true})),
        ("home.list", json!({})),
        ("home.rm", json!({"member": "missing"})),
        ("home.access", json!({"member": "missing"})),
        ("home.join", json!({"target": "herdr-home/0:invalid"})),
        ("machine.update", json!({"machine": "missing"})),
        ("machine.add", json!({"via": "false", "name": "missing", "install": true})),
    ]
}

#[test]
fn home_admin_methods_deny_a_remote_peer_before_any_work() {
    let home = Home::new();
    let mut peer = common::framed::Framed::open_with(
        &home.0,
        json!({"framed": true, "core": {"id": "1".repeat(32), "name": "remote"}}),
    );
    for (method, params) in admin_calls() {
        let reply = peer.call(method, params);
        assert_eq!(reply["error"]["data"]["kind"], "denied", "{method}: {reply}");
    }
}

#[test]
fn home_admin_rpc_validates_local_and_remote_params() {
    let home = Home::new();
    let bin = home.0.root.join(".local/bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(&home.0.bin, bin.join("herdr-core")).unwrap();
    let member = Session::new();
    join(&member, &home.invite(), &["--name", "member"]);
    let owner = home.0.json(&["server", "status"])["core"]["id"].as_str().unwrap().to_owned();
    eventually(Duration::from_secs(8), || {
        rpc(&member, "machine.list", json!({}))["result"]["machines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == owner && m["state"] == "connected")
    });
    assert_eq!(rpc(&member, "home.list", json!({}))["result"]["members"].as_array().unwrap().len(), 2);
    let pending = rpc(&home.0, "home.invite", json!({}))["result"]["id"].as_str().unwrap()[..8].to_owned();
    for session in [&home.0, &member] {
        for params in [
            json!({"ttl": 60}),
            json!({"temp": true, "ttl": 0}),
            json!({"list": true, "cancel": ""}),
            json!({"cancel": "", "temp": true, "ttl": 60}),
        ] {
            let reply = rpc(session, "home.invite", params.clone());
            assert_eq!(reply["error"]["data"]["kind"], "home", "{params}: {reply}");
        }
    }
    let after = rpc(&home.0, "home.invite", json!({"list": true}));
    let invites = after["result"]["invites"].as_array().unwrap();
    assert_eq!(invites.len(), 1, "{after}");
    assert_eq!(invites[0]["id"], pending);

    for (method, params, message) in [
        ("home.init", json!({"ip": "127.0.0.1", "host": "localhost"}), "give either ip or host"),
        ("home.join", json!({"target": null}), "give an invite code or an SSH host"),
        ("home.add", json!({}), "give either target or via"),
        ("home.add", json!({"target": "box", "via": "false"}), "give either target or via"),
    ] {
        let reply = rpc(&home.0, method, params);
        assert_eq!(reply["error"]["message"], message, "{method}: {reply}");
    }
}

#[test]
fn outbound_off_sandbox_can_send_only_to_parent_and_everything_else_is_refused() {
    let home = Home::new();
    let owner = Session::new();
    let sandbox = Session::new();
    join(&owner, &home.invite(), &["--name", "owner"]);
    join(&sandbox, &home.invite_with(&["--temp", "--ttl", "5m", "--inbound", "owner"]), &["--name", "sandbox"]);
    eventually(Duration::from_secs(10), || machine(&owner, "sandbox")["state"] == "connected");

    // Parent agent on owner + an unrelated sibling terminal on owner.
    let agent = owner.json(&[
        "run",
        "--bg",
        "--",
        "sh",
        "-c",
        "printf '\\033]7501;state=idle\\007'; while IFS= read -r line; do printf 'GOT:%s\\n' \"$line\"; done",
    ]);
    let parent_addr = agent["address"].as_str().unwrap();
    eventually(Duration::from_secs(5), || owner.json(&["get", parent_addr])["status"]["state"] == "idle");
    let other = owner.json(&["run", "--bg", "--", "sh", "-c", "sleep 30"]);
    let other_addr = other["address"].as_str().unwrap();
    let owner_id = owner.json(&["server", "status"])["core"]["id"].as_str().unwrap().to_owned();

    let run = owner
        .cmd()
        .env("HC_TERMINAL_ID", parent_addr)
        .args(["--json", "run", "--bg", "--on", "sandbox", "--", "sh", "-c", "sleep 30"])
        .output()
        .unwrap();
    assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
    let child_addr = serde_json::from_slice::<Value>(&run.stdout).unwrap()["address"].as_str().unwrap().to_owned();
    let local_child = child_addr.rsplit('/').next().unwrap();
    let parent_target = format!("{owner_id}/{parent_addr}");
    let other_target = format!("{owner_id}/{other_addr}");
    eventually(Duration::from_secs(5), || sandbox.json(&["get", local_child])["parent"].is_string());

    // Normal `hc send <parent>` works and lands tagged `<hc from="sandbox/tN">`.
    let sent = sandbox
        .cmd()
        .env("HC_TERMINAL_ID", local_child)
        .args(["--json", "send", &parent_target, "done"])
        .output()
        .unwrap();
    assert!(sent.status.success(), "{}", String::from_utf8_lossy(&sent.stderr));
    eventually(Duration::from_secs(5), || {
        common::text(&owner, parent_addr).contains(&format!("GOT:<hc from=\"sandbox/{local_child}\">done</hc>"))
    });

    // `hc send --wait` to the parent terminal is allowed (returns once delivered/processed).
    let sent_wait = sandbox
        .cmd()
        .env("HC_TERMINAL_ID", local_child)
        .args(["--json", "send", "--wait", "--timeout", "1", &parent_target, "waiting-report"])
        .output()
        .unwrap();
    assert!(sent_wait.status.success(), "{}", String::from_utf8_lossy(&sent_wait.stderr));
    eventually(Duration::from_secs(5), || {
        common::text(&owner, parent_addr)
            .contains(&format!("GOT:<hc from=\"sandbox/{local_child}\">waiting-report</hc>"))
    });

    // Sending to any other terminal id, using --force, or calling read/get/wait/keys/interrupt are refused.
    for args in [
        vec!["--json", "send", &other_target, "nope"],
        vec!["--json", "send", "--force", &parent_target, "hi"],
        vec!["--json", "read", &parent_target],
        vec!["--json", "get", &parent_target],
        vec!["--json", "wait", &parent_target, "--timeout", "1"],
        vec!["--json", "keys", &parent_target, "enter"],
        vec!["--json", "interrupt", &parent_target],
    ] {
        let out = sandbox.cmd().env("HC_TERMINAL_ID", local_child).args(&args).output().unwrap();
        assert!(
            !out.status.success(),
            "sandbox callback {args:?} unexpectedly succeeded: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let err: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(err["error"]["kind"], "denied", "{args:?}: {err}");
    }

    // Starting new terminals or running commands on owner is also refused (sandbox has no outbound machines).
    for args in [
        vec!["--json", "run", "--bg", "--on", &owner_id, "--", "true"],
        vec!["--json", "exec", "--on", &owner_id, "true"],
    ] {
        let out = sandbox.cmd().env("HC_TERMINAL_ID", local_child).args(&args).output().unwrap();
        assert!(!out.status.success(), "sandbox outbound {args:?} unexpectedly succeeded");
    }
}

#[test]
fn toggling_outbound_off_applies_immediately_without_restarting_cores() {
    let home = Home::new();
    let a = Session::new();
    let b = Session::new();
    join(&a, &home.invite(), &["--name", "a"]);
    join(&b, &home.invite(), &["--name", "b"]);
    eventually(Duration::from_secs(10), || machine(&a, "b")["state"] == "connected");

    // Parent shell on A starts work on B while B has outbound: on.
    let shell = a.json(&["run", "--bg", "--", "sh"]);
    let parent_addr = shell["address"].as_str().unwrap();
    let a_id = a.json(&["server", "status"])["core"]["id"].as_str().unwrap().to_owned();
    let run = a
        .cmd()
        .env("HC_TERMINAL_ID", parent_addr)
        .args(["--json", "run", "--bg", "--on", "b", "--", "sh", "-c", "sleep 30"])
        .output()
        .unwrap();
    assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
    let child_addr = serde_json::from_slice::<Value>(&run.stdout).unwrap()["address"].as_str().unwrap().to_owned();
    let local_child = child_addr.rsplit('/').next().unwrap();
    let target = format!("{a_id}/{parent_addr}");

    // Before toggle: B can read A's parent terminal.
    let ok_read = b.cmd().env("HC_TERMINAL_ID", local_child).args(["--json", "read", &target]).output().unwrap();
    assert!(ok_read.status.success(), "{}", String::from_utf8_lossy(&ok_read.stderr));

    // Toggle B to outbound off without restarting A or B.
    home.0.json(&["home", "access", "b", "--outbound", "off"]);
    eventually(Duration::from_secs(8), || {
        let out = b.cmd().env("HC_TERMINAL_ID", local_child).args(["--json", "read", &target]).output().unwrap();
        !out.status.success()
            && serde_json::from_slice::<Value>(&out.stderr).ok().is_some_and(|e| e["error"]["kind"] == "denied")
    });
    let forced =
        b.cmd().env("HC_TERMINAL_ID", local_child).args(["--json", "send", "--force", &target, "hi"]).output().unwrap();
    assert!(!forced.status.success());
    let err: Value = serde_json::from_slice(&forced.stderr).unwrap();
    assert_eq!(err["error"]["kind"], "denied", "{err}");

    // Widening B back to outbound on (even when A has inbound nobody) refreshes the line so read works again.
    home.0.json(&["home", "access", "a", "--inbound", "nobody"]);
    home.0.json(&["home", "access", "b", "--outbound", "on"]);
    eventually(Duration::from_secs(8), || {
        b.cmd().env("HC_TERMINAL_ID", local_child).args(["--json", "read", &target]).output().unwrap().status.success()
    });
}

#[test]
fn restored_backup_cannot_resurrect_removed_device() {
    let home = Home::new();
    let desk = Session::new();
    let thief = Session::new();
    join(&desk, &home.invite(), &["--name", "desk"]);
    join(&thief, &home.invite(), &["--name", "thief"]);
    eventually(Duration::from_secs(8), || {
        machine(&desk, "thief")["state"] == "connected" && machine(&thief, "desk")["state"] == "connected"
    });
    assert!(thief.hc(&["exec", "--on", "desk", "true"]).status.success());

    // Snapshot home.json while thief is still a member, then remove thief.
    let home_json = home.0.root.join("state/herdr-home/test/home.json");
    let backup = std::fs::read(&home_json).unwrap();
    home.0.json(&["home", "rm", "thief"]);
    let revision = home.state()["book"]["revision"].as_u64().unwrap();
    eventually(Duration::from_secs(8), || {
        let cached = load(&home.0, "state/herdr-core/test/home-member.json");
        let book: Value = serde_json::from_str(cached["snapshot"]["book"]["payload"].as_str().unwrap()).unwrap();
        machine(&desk, "thief").is_null()
            && thief.json(&["home", "status"])["control"] == "removed"
            && book["revision"].as_u64().unwrap() >= revision
    });

    // Stop Home and restore the older home.json backup.
    home.0.json(&["home", "stop"]);
    std::fs::write(&home_json, &backup).unwrap();

    // Part 1: `hc home serve` on the Home host refuses to start with an older book than the designated core's cache.
    let mut serve_cmd = home.0.cmd();
    serve_cmd.args(["home", "serve"]);
    let mut probe_serve = serve_cmd.spawn().unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    let exited = loop {
        if let Some(status) = probe_serve.try_wait().unwrap() {
            break Some(status);
        }
        if std::time::Instant::now() >= deadline {
            let _ = home.0.hc(&["home", "stop"]);
            let _ = probe_serve.kill();
            let _ = probe_serve.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(
        exited.is_some_and(|s| !s.success()),
        "hc home serve must exit with an error for an older restored home.json backup, got {exited:?}"
    );

    // Part 2: Even if a rolled-back backup runs without the designated core's local cache and advances
    // its revision past desk's cached revision, desk permanently remembers thief as removed.
    let _ = std::fs::remove_file(home.0.root.join("state/herdr-core/test/home-member.json"));
    let mut serve = home.0.cmd();
    serve.args(["home", "serve"]);
    let mut child = serve.spawn().unwrap();
    eventually(Duration::from_secs(8), || home.0.hc(&["--json", "home", "ls"]).status.success());

    // Thief strips its own revoked receipt and restarts its core.
    let thief_member_path = thief.root.join("state/herdr-core/test/home-member.json");
    let mut thief_local: Value = serde_json::from_slice(&std::fs::read(&thief_member_path).unwrap()).unwrap();
    thief_local.as_object_mut().unwrap().remove("revoked");
    std::fs::write(&thief_member_path, serde_json::to_vec(&thief_local).unwrap()).unwrap();
    thief.json(&["server", "restart"]);

    // Advance the rolled-back Home's revision past desk's cached revision via ordinary access edits.
    home.0.json(&["home", "access", "thief", "--inbound", "nobody"]);
    home.0.json(&["home", "access", "thief", "--inbound", "everyone"]);
    home.0.json(&["home", "access", "thief", "--inbound", "nobody"]);
    home.0.json(&["home", "access", "thief", "--inbound", "everyone"]);

    // Wait for desk to receive the newer revision and verify thief is still never trusted.
    eventually(Duration::from_secs(8), || desk.json(&["home", "status"])["control"] == "connected");
    std::thread::sleep(Duration::from_millis(800));
    assert!(machine(&desk, "thief").is_null(), "desk must never resurrect removed member thief");
    assert!(
        !thief.hc(&["exec", "--on", "desk", "true"]).status.success(),
        "resurrected thief must not be able to run commands on desk"
    );

    let _ = home.0.hc(&["home", "stop"]);
    let _ = child.wait();
}

#[test]
fn parent_wait_children_wakes_immediately_on_remote_sandbox_report() {
    let home = Home::new();
    let owner = Session::new();
    let sandbox = Session::new();
    join(&owner, &home.invite(), &["--name", "owner"]);
    join(&sandbox, &home.invite_with(&["--temp", "--ttl", "5m", "--inbound", "owner"]), &["--name", "sandbox"]);
    eventually(Duration::from_secs(10), || machine(&owner, "sandbox")["state"] == "connected");

    // Parent agent goes `working` as soon as it receives a line on stdin (just like a real agent).
    let parent = owner.json(&[
        "run",
        "--bg",
        "--",
        "sh",
        "-c",
        "printf '\\033]7501;state=working\\007'; while IFS= read -r line; do printf '\\033]7501;state=working\\007GOT:%s\\n' \"$line\"; done",
    ]);
    let parent_addr = parent["address"].as_str().unwrap().to_owned();
    eventually(Duration::from_secs(5), || owner.json(&["get", &parent_addr])["status"]["state"] == "working");
    let owner_id = owner.json(&["server", "status"])["core"]["id"].as_str().unwrap().to_owned();

    // Parent starts ONE child on sandbox (zero local children!).
    let run = owner
        .cmd()
        .env("HC_TERMINAL_ID", &parent_addr)
        .args(["--json", "run", "--bg", "--on", "sandbox", "--", "sh", "-c", "sleep 30"])
        .output()
        .unwrap();
    assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
    let child_addr = serde_json::from_slice::<Value>(&run.stdout).unwrap()["address"].as_str().unwrap().to_owned();
    let local_child = child_addr.rsplit('/').next().unwrap().to_owned();
    let target = format!("{owner_id}/{parent_addr}");
    eventually(Duration::from_secs(5), || sandbox.json(&["get", &local_child])["parent"].is_string());

    let mut wait_cmd = owner.cmd();
    wait_cmd
        .env("HC_TERMINAL_ID", &parent_addr)
        .args(["--json", "wait", "--children", "all", "--timeout", "4"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let wait_child = wait_cmd.spawn().unwrap();
    std::thread::sleep(Duration::from_millis(300));

    // Sandbox sends a report while parent is actively waiting.
    let sent = sandbox
        .cmd()
        .env("HC_TERMINAL_ID", &local_child)
        .args(["--json", "send", &target, "report from sandbox"])
        .output()
        .unwrap();
    assert!(sent.status.success(), "{}", String::from_utf8_lossy(&sent.stderr));

    let wait_out = wait_child.wait_with_output().unwrap();
    assert!(wait_out.status.success(), "{}", String::from_utf8_lossy(&wait_out.stderr));
    let res: Value = serde_json::from_slice(&wait_out.stdout).unwrap();
    assert_eq!(res["reason"], "message", "active wait missed delivered report: {res}");
    assert_eq!(res["from"], format!("sandbox/{local_child}"), "unexpected sender: {res}");
}

#[test]
fn policy_narrowing_cancels_inflight_wait_and_drops_pre_narrowing_notes() {
    let home = Home::new();
    let a = Session::new();
    let b = Session::new();
    join(&a, &home.invite(), &["--name", "a"]);
    join(&b, &home.invite(), &["--name", "b"]);
    eventually(Duration::from_secs(10), || machine(&a, "b")["state"] == "connected");

    // Parent agent on A stays `blocked` until a gate file appears (holding remote notes in `afar_notes`),
    // then switches to `idle` and echoes stdin lines.
    let gate = a.root.join("release-parent");
    let script = format!(
        "printf '\\033]7501;state=blocked\\007'; while [ ! -f '{}' ]; do sleep 0.05; done; printf '\\033]7501;state=idle\\007'; while IFS= read -r line; do printf 'GOT:%s\\n' \"$line\"; done",
        gate.display()
    );
    let parent = a.json(&["run", "--bg", "--", "sh", "-c", &script]);
    let parent_addr = parent["address"].as_str().unwrap().to_owned();
    eventually(Duration::from_secs(5), || a.json(&["get", &parent_addr])["status"]["state"] == "blocked");

    let a_id = a.json(&["server", "status"])["core"]["id"].as_str().unwrap().to_owned();
    let target = format!("{a_id}/{parent_addr}");

    // 1. Start a live child on B (for in-flight `hc wait`) and a short child on B (to queue a pre-narrowing note).
    let live_run = a
        .cmd()
        .env("HC_TERMINAL_ID", &parent_addr)
        .args(["--json", "run", "--bg", "--on", "b", "--", "sh", "-c", "sleep 30"])
        .output()
        .unwrap();
    assert!(live_run.status.success(), "{}", String::from_utf8_lossy(&live_run.stderr));
    let live_child_addr =
        serde_json::from_slice::<Value>(&live_run.stdout).unwrap()["address"].as_str().unwrap().to_owned();
    let local_live_child = live_child_addr.rsplit('/').next().unwrap().to_owned();
    eventually(Duration::from_secs(5), || b.json(&["get", &local_live_child])["parent"].is_string());

    let short_run = a
        .cmd()
        .env("HC_TERMINAL_ID", &parent_addr)
        .args(["--json", "run", "--bg", "--on", "b", "--", "sh", "-c", "echo PRE_NARROWING_NOTE; exit 0"])
        .output()
        .unwrap();
    assert!(short_run.status.success(), "{}", String::from_utf8_lossy(&short_run.stderr));
    let short_addr =
        serde_json::from_slice::<Value>(&short_run.stdout).unwrap()["address"].as_str().unwrap().to_owned();
    eventually(Duration::from_secs(5), || a.json(&["get", &short_addr])["state"] == "finished");
    std::thread::sleep(Duration::from_millis(250));

    let watch_parent = a.json(&["run", "--bg", "--", "sh", "-c", "sleep 30"]);
    let watch_parent_addr = watch_parent["address"].as_str().unwrap().to_owned();
    let watch_child = a
        .cmd()
        .env("HC_TERMINAL_ID", &watch_parent_addr)
        .args(["--json", "run", "--bg", "--on", "b", "--", "sh", "-c", "sleep 30"])
        .output()
        .unwrap();
    assert!(watch_child.status.success(), "{}", String::from_utf8_lossy(&watch_child.stderr));
    let watch_child_addr =
        serde_json::from_slice::<Value>(&watch_child.stdout).unwrap()["address"].as_str().unwrap().to_owned();
    let local_watch_child = watch_child_addr.rsplit('/').next().unwrap().to_owned();
    eventually(Duration::from_secs(5), || b.json(&["get", &local_watch_child])["parent"].is_string());
    let watch_target = format!("{a_id}/{watch_parent_addr}");

    let wait_started = std::time::Instant::now();
    let mut inflight_wait = b.cmd();
    inflight_wait
        .env("HC_TERMINAL_ID", &local_watch_child)
        .args(["--json", "wait", &watch_target, "--output", "NEVER_APPEARS", "--timeout", "10"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let wait_handle = inflight_wait.spawn().unwrap();
    std::thread::sleep(Duration::from_millis(250));

    // Narrow B to outbound off: closes the shared connection immediately, cancelling the in-flight
    // wait and invalidating the pre-narrowing queued note.
    home.0.json(&["home", "access", "b", "--outbound", "off"]);
    let wait_out = wait_handle.wait_with_output().unwrap();
    assert!(
        !wait_out.status.success(),
        "in-flight wait must be cancelled on policy narrowing: stdout={}",
        String::from_utf8_lossy(&wait_out.stdout)
    );
    assert!(
        wait_started.elapsed() < Duration::from_secs(6),
        "in-flight wait must cancel promptly instead of waiting out its 10s timeout ({:?})",
        wait_started.elapsed()
    );

    // Wait for A's allowed outgoing direction to reconnect to B under the new restricted policy.
    eventually(Duration::from_secs(8), || {
        let out = b.cmd().env("HC_TERMINAL_ID", &local_live_child).args(["--json", "read", &target]).output().unwrap();
        !out.status.success()
            && serde_json::from_slice::<Value>(&out.stderr).ok().is_some_and(|e| e["error"]["kind"] == "denied")
    });

    // Release the parent agent to `idle`: the pre-narrowing unrestricted note must NOT be delivered,
    // while a fresh report on the reconnected restricted line arrives framed as `<hc from="b/...">`.
    std::fs::write(&gate, b"go").unwrap();
    eventually(Duration::from_secs(5), || a.json(&["get", &parent_addr])["status"]["state"] == "idle");
    std::thread::sleep(Duration::from_millis(400));
    assert!(
        !common::text(&a, &parent_addr).contains("PRE_NARROWING_NOTE"),
        "pre-narrowing unrestricted note must be dropped, got:\n{}",
        common::text(&a, &parent_addr)
    );
    let post_send = b
        .cmd()
        .env("HC_TERMINAL_ID", &local_live_child)
        .args(["--json", "send", &target, "after-narrow"])
        .output()
        .unwrap();
    assert!(post_send.status.success(), "{}", String::from_utf8_lossy(&post_send.stderr));
    eventually(Duration::from_secs(5), || {
        common::text(&a, &parent_addr).contains(&format!("GOT:<hc from=\"b/{local_live_child}\">after-narrow</hc>"))
    });
}

#[test]
fn disconnecting_sandbox_mid_paste_gap_does_not_wedge_parent_viewer() {
    let home = Home::new();
    let owner = Session::new();
    let sandbox = Session::new();
    join(&owner, &home.invite(), &["--name", "owner"]);
    join(&sandbox, &home.invite_with(&["--temp", "--ttl", "5m", "--inbound", "owner"]), &["--name", "sandbox"]);
    eventually(Duration::from_secs(10), || machine(&owner, "sandbox")["state"] == "connected");

    let parent = owner.json(&[
        "run",
        "--bg",
        "--",
        "sh",
        "-c",
        "printf '\\033]7501;state=idle\\007'; while IFS= read -r line; do printf 'GOT:%s\\n' \"$line\"; done",
    ]);
    let parent_addr = parent["address"].as_str().unwrap().to_owned();
    eventually(Duration::from_secs(5), || owner.json(&["get", &parent_addr])["status"]["state"] == "idle");
    let owner_id = owner.json(&["server", "status"])["core"]["id"].as_str().unwrap().to_owned();

    let run = owner
        .cmd()
        .env("HC_TERMINAL_ID", &parent_addr)
        .args(["--json", "run", "--bg", "--on", "sandbox", "--", "sh", "-c", "sleep 30"])
        .output()
        .unwrap();
    assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
    let child_addr = serde_json::from_slice::<Value>(&run.stdout).unwrap()["address"].as_str().unwrap().to_owned();
    let local_child = child_addr.rsplit('/').next().unwrap().to_owned();
    let target = format!("{owner_id}/{parent_addr}");
    eventually(Duration::from_secs(5), || sandbox.json(&["get", &local_child])["parent"].is_string());

    // Attach a live viewer and verify human input works before the aborted sandbox report.
    let mut viewer = Viewer::attach(&owner, &parent_addr, 80, 24, json!({}));
    viewer.typed(b"human-before\r");
    viewer.shows("GOT:human-before");

    // Start a sandbox report and immediately remove the sandbox while the report is inside PASTE_GAP.
    let mut send_cmd = sandbox.cmd();
    send_cmd
        .env("HC_TERMINAL_ID", &local_child)
        .args(["--json", "send", &target, "from-sb-drop"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let send_handle = send_cmd.spawn().unwrap();
    std::thread::sleep(Duration::from_millis(50));
    home.0.json(&["home", "rm", "sandbox"]);
    let _ = send_handle.wait_with_output().unwrap();
    eventually(Duration::from_secs(6), || machine(&owner, "sandbox").is_null());

    // Human viewer input MUST NOT be wedged behind a leaked `gate.busy = true`.
    viewer.typed(b"\x15human-after\r");
    viewer.shows("GOT:human-after");
}
