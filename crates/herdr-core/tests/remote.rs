#![cfg(unix)] // Windows: tests/windows.rs

mod common;

use common::framed::Viewer;
use common::*;
use herdr_core::wire;
use serde_json::{Value, json};

/// A local core with `rohan` added (reconnects within 200 ms in tests).
fn with_rohan() -> (Session, Session) {
    with_rohan_env(&[])
}

fn with_rohan_env(env: &[(&str, &str)]) -> (Session, Session) {
    let rohan = Session::new();
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    s.env.push(("HC_RECONNECT_MS".into(), "200".into()));
    s.env.extend(env.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    s.json(&["machine", "add", "rohan"]);
    (rohan, s)
}

/// A direct connection process whose PID lets a test cut the transport itself.
fn recording_ssh(local: &Session, remote: &Session) -> (String, std::path::PathBuf) {
    let ssh = local.root.join("record-ssh");
    let line_pid = local.root.join("line-pid");
    let r = remote.root.display();
    std::fs::write(
        &ssh,
        format!(
            "#!/bin/sh\necho $$ > {}\nexec env -i HOME={r} PATH=/usr/bin:/bin HC_SESSION=test \\
         XDG_RUNTIME_DIR={r}/run XDG_STATE_HOME={r}/state XDG_CONFIG_HOME={r}/config {BIN} connect\n",
            line_pid.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&ssh, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    (ssh.display().to_string(), line_pid)
}

#[test]
fn remote_sends_outlive_a_draft_but_not_a_lost_or_frozen_line() {
    use std::time::{Duration, Instant};
    let mut rohan = Session::new();
    rohan.env.extend(
        [("HC_QUIET_MS", "0"), ("HC_DRAFT_MS", "1600"), ("HC_HEARTBEAT_MS", "100")].map(|(k, v)| (k.into(), v.into())),
    );
    let pid = rohan.json(&["server", "status"])["pid"].as_i64().unwrap() as i32;
    let mut s = Session::new();
    let (ssh, line_pid) = recording_ssh(&s, &rohan);
    s.env.push(("HC_SSH".into(), ssh));
    s.env.extend([("HC_RECONNECT_MS", "200"), ("HC_HEARTBEAT_MS", "100")].map(|(k, v)| (k.into(), v.into())));
    let config = s.root.join("config/herdr-core/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(config, "machine_timeout = 0.5\n").unwrap();
    s.json(&["machine", "add", "rohan"]);
    let t = run(&rohan, &["sh", "-c", BYTES]);
    let mut person = Viewer::attach(&rohan, &t, 80, 24, json!({}));
    let remote = format!("rohan/{t}");
    person.typed(b"draft");
    let start = Instant::now();
    s.json(&["send", &remote, "x"]);
    assert!(start.elapsed() >= Duration::from_millis(1500), "did not wait for the draft");
    person.typed(b"draft");
    let mut caller = s.cmd().args(["send", &remote, "^cancelled"]).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert!(caller.try_wait().unwrap().is_none());
    caller.kill().unwrap();
    caller.wait().unwrap();
    std::thread::sleep(Duration::from_millis(100));
    person.typed(b"\r");
    std::thread::sleep(Duration::from_millis(400));
    assert!(!text(&rohan, &t).contains("5e"), "killed forward caller still typed");

    for failure in ["removed", "killed", "frozen", "wait"] {
        person.typed(b"draft");
        let sender = {
            let mut cmd = s.cmd();
            cmd.args(["send", &remote, "y"]);
            if failure == "wait" {
                cmd.args(["--wait", "--timeout", "2"]);
            }
            std::thread::spawn(move || cmd.output().unwrap())
        };
        std::thread::sleep(Duration::from_millis(200));
        assert!(!sender.is_finished());
        let start = Instant::now();
        match failure {
            "frozen" => {
                unsafe { libc::kill(pid, libc::SIGSTOP) };
            }
            "killed" | "wait" => {
                let line: i32 = std::fs::read_to_string(&line_pid).unwrap().trim().parse().unwrap();
                assert_eq!(unsafe { libc::kill(line, libc::SIGKILL) }, 0);
            }
            _ => {
                s.json(&["machine", "rm", "rohan"]);
            }
        }
        let result = sender.join().unwrap();
        if failure == "frozen" {
            unsafe { libc::kill(pid, libc::SIGCONT) };
        }
        assert!(!result.status.success());
        let err = String::from_utf8_lossy(&result.stderr);
        assert!(err.contains("lost the line"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(3), "hung on a dead line: {:?}", start.elapsed());
        eprintln!("{failure}: caller failed after {:?}: {err}", start.elapsed());
        if failure == "removed" {
            s.json(&["machine", "add", "rohan"]);
        }
        wait_until("reconnected", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
        std::thread::sleep(Duration::from_millis(100));
        person.typed(b"\r");
        std::thread::sleep(Duration::from_millis(300));
        assert!(!text(&rohan, &t).contains("79"), "{failure}: abandoned send typed y");
    }
}

#[test]
fn a_reverse_send_waits_for_a_draft_but_bounds_a_stuck_peer() {
    use std::time::{Duration, Instant};
    let mut rohan = Session::new();
    rohan.env.extend(
        [("HC_DRAFT_MS", "4000"), ("HC_QUIET_MS", "0"), ("HC_STARTED_MS", "0"), ("HC_HEARTBEAT_MS", "100")]
            .map(|(k, v)| (k.into(), v.into())),
    );
    let mut s = Session::new();
    let (ssh, line_pid) = recording_ssh(&s, &rohan);
    s.env.push(("HC_SSH".into(), ssh));
    s.env.extend(
        [("HC_DRAFT_MS", "2500"), ("HC_QUIET_MS", "0"), ("HC_STARTED_MS", "0")].map(|(k, v)| (k.into(), v.into())),
    );
    let config = rohan.root.join("config/herdr-core/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(config, "machine_timeout = 0.5\ndraft_wait = 0\n").unwrap();
    let config = s.root.join("config/herdr-core/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(config, "draft_wait = 3\n").unwrap();
    rohan.json(&["server", "start"]);
    s.json(&["machine", "add", "rohan"]);
    let (parent, _) = parent_with_child_on_rohan(&s, &script(&rohan, "r state=working; sleep 100"));
    let parent_there = get(&rohan, "t1")["parent"].as_str().unwrap().to_string();
    let mut person = Viewer::attach(&s, &parent, 80, 24, json!({}));
    person.typed(b"draft");
    let start = Instant::now();
    let sender = {
        let mut cmd = rohan.cmd();
        cmd.env("HC_TERMINAL_ID", "t1").args(["send", &parent_there, "reverse"]);
        std::thread::spawn(move || cmd.output().unwrap())
    };
    std::thread::sleep(Duration::from_millis(1100));
    assert!(!sender.is_finished());
    let out = sender.join().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(start.elapsed() >= Duration::from_millis(2900));
    eprintln!("reverse with parent draft_wait=3 and child=0: {:?}", start.elapsed());
    person.typed(b"draft before disconnect");
    let sender = {
        let mut cmd = rohan.cmd();
        cmd.env("HC_TERMINAL_ID", "t1").args(["send", &parent_there, "disconnected"]);
        std::thread::spawn(move || cmd.output().unwrap())
    };
    std::thread::sleep(Duration::from_millis(200));
    let start = Instant::now();
    let line: i32 = std::fs::read_to_string(line_pid).unwrap().trim().parse().unwrap();
    assert_eq!(unsafe { libc::kill(line, libc::SIGKILL) }, 0);
    let out = sender.join().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("lost the line"));
    assert!(start.elapsed() < Duration::from_secs(2));
    eprintln!("reverse disconnected: caller failed after {:?}", start.elapsed());
    wait_until("reconnected", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
    let pid = s.json(&["server", "status"])["pid"].as_i64().unwrap() as i32;
    std::fs::write(s.root.join("config/herdr-core/config.toml"), "draft_wait = 10\n").unwrap();
    person.typed(b"another draft");
    let sender = {
        let mut cmd = rohan.cmd();
        cmd.env("HC_TERMINAL_ID", "t1").args(["send", &parent_there, "held"]);
        std::thread::spawn(move || cmd.output().unwrap())
    };
    std::thread::sleep(Duration::from_millis(200));
    unsafe { libc::kill(pid, libc::SIGSTOP) };
    let start = Instant::now();
    let out = sender.join().unwrap();
    unsafe { libc::kill(pid, libc::SIGCONT) };
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("didn't answer within"), "{err}");
    assert!(start.elapsed() < Duration::from_secs(5), "stuck peer held the send: {:?}", start.elapsed());
    eprintln!("reverse frozen: caller failed after {:?}: {err}", start.elapsed());
    std::thread::sleep(Duration::from_millis(100));
    person.typed(b"\r");
    std::thread::sleep(Duration::from_millis(500));
    assert!(!text(&s, &parent).contains("held"), "timed-out reverse send was typed");
}

#[test]
fn a_frozen_machine_never_freezes_hc() {
    // rohan answers heartbeats every 200 ms; here, 2 s is all a machine gets.
    let mut rohan = Session::new();
    rohan.env.push(("HC_HEARTBEAT_MS".into(), "200".into()));
    let pid = rohan.json(&["server", "status"])["pid"].as_i64().unwrap() as i32;
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    s.env.extend([("HC_RECONNECT_MS", "200"), ("HC_HEARTBEAT_MS", "200")].map(|(k, v)| (k.into(), v.into())));
    let config = s.root.join("config/herdr-core/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(config, "machine_timeout = 2\n").unwrap();
    s.json(&["machine", "add", "rohan"]);
    let state = |s: &Session| s.json(&["machine", "ls"])["machines"][0]["state"].clone();
    wait_until("connected", || state(&s) == "connected");

    unsafe { libc::kill(pid, libc::SIGSTOP) }; // alive, connected, answering nothing
    let started = std::time::Instant::now();
    // Not a wait: that one rides out the lost line until its own timeout.
    let (_, err) = s.err(&["run", "--bg", "--on", "rohan", "true"]);
    let took = started.elapsed();
    let thawed = || unsafe { libc::kill(pid, libc::SIGCONT) };
    if took > std::time::Duration::from_secs(6) {
        thawed();
        panic!("a call to a frozen machine took {took:?}: {err}");
    }
    assert_eq!(err["error"]["kind"], "unavailable", "{err}");
    let quiet = std::time::Instant::now();
    while state(&s) == "connected" && quiet.elapsed() < std::time::Duration::from_secs(8) {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let after = state(&s);
    // Redialing a frozen machine doesn't hold calls past their deadline either.
    let started = std::time::Instant::now();
    let (_, err) = s.err(&["run", "--bg", "--on", "rohan", "true"]);
    let took = started.elapsed();
    thawed();
    assert_ne!(after, "connected", "a silent line is given up");
    assert!(took < std::time::Duration::from_secs(6), "a call while it redials took {took:?}: {err}");
    wait_until("back once it answers again", || state(&s) == "connected");
}

#[test]
fn a_big_answer_on_a_slow_link_is_not_mistaken_for_a_frozen_machine() {
    let mut rohan = Session::new();
    rohan.env.push(("HC_HEARTBEAT_MS".into(), "200".into()));
    let mut s = Session::new();
    let (var, fake) = fake_ssh(&s, &[("rohan", &rohan)]);
    // Everything rohan sends comes at ~320 KB/s; 2.2 s of silence is all a machine gets.
    let slow = s.root.join("slow-ssh");
    let throttle = "import sys, time\nwhile b := sys.stdin.buffer.read1(32768):\n    sys.stdout.buffer.write(b); sys.stdout.buffer.flush(); time.sleep(0.1)";
    std::fs::write(&slow, format!("#!/bin/sh\n{fake} \"$@\" | python3 -c '{throttle}'\n")).unwrap();
    std::fs::set_permissions(&slow, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    s.env.push((var, slow.display().to_string()));
    let config = s.root.join("config/herdr-core/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(config, "machine_timeout = 2\n").unwrap();
    s.env.push(("HC_HEARTBEAT_MS".into(), "200".into()));
    rohan.json(&["server", "start"]);
    s.json(&["machine", "add", "rohan"]);

    std::thread::sleep(std::time::Duration::from_secs(1)); // idle, heartbeats keep it up
    let r = s.json(&["exec", "--on", "rohan", "head", "-c", "750000", "/dev/zero"]);
    assert_eq!(r["stdout"].as_str().unwrap().len(), 1_000_000, "took ~3 s to arrive, still flowing");
}

fn addresses(list: &Value) -> Vec<String> {
    list["terminals"].as_array().unwrap().iter().map(|t| t["address"].as_str().unwrap().to_string()).collect()
}

#[test]
fn lists_only_the_requested_machine() {
    let (rohan, s) = with_rohan();
    run(&s, &["--name", "local", "sleep", "100"]);
    let live = run(&rohan, &["--name", "remote", "sleep", "100"]);
    let finished = run(&rohan, &["--label", "kind=job", "true"]);
    rohan.json(&["wait", &finished]);
    let live = format!("rohan/{live}");
    let finished = format!("rohan/{finished}");

    let list = s.json(&["ls", "--on", "rohan"]);
    assert_eq!(addresses(&list), [live.as_str()]);
    assert_eq!(list["hidden_finished"], 1);
    assert_eq!(get(&s, &live)["name"], "remote");

    let list = s.json(&["ls", "--on", "rohan", "--all", "--label", "kind=job"]);
    assert_eq!(addresses(&list), [finished.as_str()]);

    let table = s.hc(&["ls", "--all", "--on", "rohan", "--table"]);
    assert!(table.status.success(), "{}", String::from_utf8_lossy(&table.stderr));
    let table = String::from_utf8(table.stdout).unwrap();
    assert!(table.contains(&live) && table.contains(&finished) && !table.contains("local"), "{table}");
}

#[test]
fn listing_an_unknown_machine_reports_the_routing_error() {
    let s = Session::new();
    let (_, error) = s.err(&["ls", "--on", "missing"]);
    assert_eq!(error["error"]["kind"], "machine_unknown");
}

#[path = "remote/peers.rs"]
mod peers;

#[test]
fn two_machines_that_added_each_other_list_at_once() {
    let (mut rohan, mut s) = (Session::new(), Session::new()); // s stops first: it would dial rohan back up
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    rohan.env.push(fake_ssh(&rohan, &[("desk", &s)]));
    // Each core started with its own way to the other.
    let (here, there) = (run(&s, &["sleep", "100"]), run(&rohan, &["sleep", "100"]));
    s.json(&["machine", "add", "rohan"]);
    rohan.json(&["machine", "add", "desk"]);
    let wants = [[format!("rohan/{there}"), here.clone()], [format!("desk/{here}"), there]];
    for (s, want) in [&s, &rohan].into_iter().zip(wants) {
        let started = std::time::Instant::now();
        let list = s.json(&["ls"]);
        assert!(started.elapsed() < std::time::Duration::from_secs(2), "took {:?}", started.elapsed());
        let mut got = addresses(&list);
        got.sort();
        assert_eq!(got, want, "each lists its own and the other's, nothing relayed back");
    }
    rohan.json(&["machine", "rm", "desk"]); // else it dials a stopped desk back up
}

#[test]
fn two_machines_that_added_each_other_reply_to_from_addresses() {
    let (mut b, mut a) = (Session::new(), Session::new()); // a stops first: it would dial b back up
    for (s, id, name) in [(&a, "core-a-id", "ahost"), (&b, "core-b-id", "bhost")] {
        let dir = s.root.join("state/herdr-core/test");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("core.json"), format!(r#"{{"id":"{id}","name":"{name}"}}"#)).unwrap();
    }
    a.env.extend([fake_ssh(&a, &[("desk", &b)]), ("HC_QUIET_MS".into(), "0".into())]);
    b.env.extend([fake_ssh(&b, &[("laptop", &a)]), ("HC_QUIET_MS".into(), "0".into())]);

    let ta = run(&a, &["sh", "-c", &script(&a, "r state=idle; cat")]);
    let tb = run(&b, &["sh", "-c", &script(&b, "r state=idle; cat")]);
    wait_until("agents report", || get(&a, &ta)["reported"] == true && get(&b, &tb)["reported"] == true);
    assert_eq!(a.json(&["server", "status"])["core"]["name"], "ahost");
    assert_eq!(b.json(&["server", "status"])["core"]["name"], "bhost");

    a.json(&["machine", "add", "desk"]);
    b.json(&["machine", "add", "laptop"]);
    wait_until("both connected", || {
        [&a, &b].iter().all(|s| s.json(&["machine", "ls"])["machines"][0]["state"] == "connected")
    });

    // B sends to A's terminal (which B did not start); A sees B's peer name in `from`.
    let from_b =
        b.cmd().env("HC_TERMINAL_ID", &tb).args(["send", &format!("laptop/{ta}"), "ping-from-b"]).output().unwrap();
    assert!(from_b.status.success(), "{}", String::from_utf8_lossy(&from_b.stderr));
    let expected_from = format!("bhost/{tb}");
    wait_until("A receives B's message", || {
        text(&a, &ta).contains(&format!("<hc from=\"{expected_from}\">ping-from-b</hc>"))
    });

    // A replies to the exact `from` address it was given: routes over A's machine link `desk`.
    let reply = a.cmd().env("HC_TERMINAL_ID", &ta).args(["send", &expected_from, "pong-from-a"]).output().unwrap();
    assert!(reply.status.success(), "{}", String::from_utf8_lossy(&reply.stderr));
    wait_until("B receives A's reply", || text(&b, &tb).contains(&format!("<hc from=\"ahost/{ta}\">pong-from-a</hc>")));

    b.json(&["machine", "rm", "laptop"]); // else it dials a stopped a back up
}

#[test]
fn two_machines_that_added_each_other_never_echo_events_back() {
    let (mut rohan, mut s) = (Session::new(), Session::new()); // s stops first: it would dial rohan back up
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    rohan.env.push(fake_ssh(&rohan, &[("desk", &s)]));
    run(&s, &["sleep", "100"]);
    run(&rohan, &["sleep", "100"]);
    s.json(&["machine", "add", "rohan"]);
    rohan.json(&["machine", "add", "desk"]);
    wait_until("both connected", || {
        [&s, &rohan].iter().all(|s| s.json(&["machine", "ls"])["machines"][0]["state"] == "connected")
    });
    let mut c = s.connect();
    c.call(1, "events.subscribe", json!({}));
    // A plain subscription only receives events; make changes on a separate connection.
    s.connect().call(2, "doc.set", json!({"name": "app", "value": 1, "version": 0}));
    // Two sleeping terminals and one document change: a handful of events, not a storm.
    c.reader.get_ref().set_read_timeout(Some(std::time::Duration::from_millis(100))).unwrap();
    let (started, mut events) = (std::time::Instant::now(), 0);
    while started.elapsed() < std::time::Duration::from_secs(2) {
        let mut line = String::new();
        events += usize::from(std::io::BufRead::read_line(&mut c.reader, &mut line).is_ok_and(|n| n > 0));
    }
    assert!(events < 20, "{events} events in 2 s");
    rohan.json(&["machine", "rm", "desk"]); // else it dials a stopped desk back up
}

#[test]
fn terminals_on_another_machine_work_like_local_ones() {
    let (rohan, s) = with_rohan_env(&[("HC_TEST_SSH_DELAY", "0.4")]); // a login as slow as a real one
    let local = run(&s, &["sh", "-c", "sleep 100"]);
    let t = run(&s, &["--on", "rohan", "--name", "echo", "sh", "-c", "pwd; while read l; do echo got-$l; done"]);
    assert_eq!(t, "rohan/t1");
    assert_eq!(addresses(&rohan.json(&["ls"])), ["t1"], "on rohan it is its own");
    assert_eq!(addresses(&s.json(&["ls"])), [local.as_str(), "rohan/t1"]);

    wait_until("its output", || text(&s, &t).contains(&rohan.root.display().to_string()));
    s.json(&["send", "rohan/echo", "hello"]);
    wait_until("the reply", || text(&s, "rohan/echo").contains("got-hello"));
    assert_eq!(get(&s, &t)["name"], "echo");

    let done = run(&s, &["--on", "rohan", "sh", "-c", "sleep 0.3; exit 3"]);
    let w = s.json(&["wait", &done]);
    assert_eq!((w["terminal"].as_str(), w["exit_code"].as_i64()), (Some(done.as_str()), Some(3)), "{w}");
    // A restart there closes the line; a call right then waits for the redial.
    rohan.hc(&["server", "restart"]);
    assert!(text(&s, &t).contains("got-hello"), "no 'unreachable' in between");
    assert_eq!(s.json(&["kill", &t])["state"], "finished");
    s.json(&["rm", &t]);
    assert_eq!(s.err(&["--json", "read", "nope/t1"]).1["error"]["kind"], "machine_unknown");
}

#[test]
fn removing_a_live_remote_terminal_suggests_killing_it_there() {
    let (_rohan, s) = with_rohan();
    let local = run(&s, &["sleep", "100"]);
    let remote = run(&s, &["--on", "rohan", "--name", "worker", "sleep", "100"]);
    assert_eq!(remote, format!("rohan/{local}"));

    let (_, local_error) = s.err(&["rm", &local]);
    assert_eq!(local_error["error"]["hint"], format!("kill it first: hc kill {local}"));
    for address in [remote.as_str(), "rohan/worker"] {
        let (_, error) = s.err(&["rm", address]);
        assert_eq!(error["error"]["kind"], "live");
        assert_eq!(error["error"]["hint"], format!("kill it first: hc kill {address}"));
    }
    let (_, error) = s.err(&["rm", "rohan/t999999"]);
    assert_eq!(error["error"]["kind"], "not_found");

    let (_, error) = s.err(&["rm", &remote]);
    let address = error["error"]["hint"].as_str().unwrap().strip_prefix("kill it first: hc kill ").unwrap();
    assert_eq!(s.json(&["kill", address])["state"], "finished");
    assert_eq!(get(&s, &local)["state"], "live");
    assert_eq!(s.json(&["rm", &remote])["removed"], remote);
}

/// A local agent (it reports status; what is typed into it shows on its
/// screen) that starts `child` on rohan; returns both addresses.
fn parent_with_child_on_rohan(s: &Session, child: &str) -> (String, String) {
    let parent = run(s, &["sh", "-c", &script(s, "r state=idle; cat")]);
    wait_until("the parent reports", || get(s, &parent)["reported"] == true);
    let out = s
        .cmd()
        .env("HC_TERMINAL_ID", &parent)
        .args(["--json", "run", "--bg", "--on", "rohan", "sh", "-c", child])
        .output()
        .unwrap();
    let started: Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)));
    assert_eq!(started["parent"], parent.as_str(), "{started}");
    (parent, started["address"].as_str().unwrap().into())
}

#[test]
fn a_first_foreground_remote_child_can_reach_only_its_parent() {
    let (rohan, s) = with_rohan();
    let parent = run(&s, &["sleep", "100"]);
    let unrelated = run(&s, &["sleep", "100"]);
    let core_id = s.json(&["server", "status"])["core"]["id"].as_str().unwrap().to_string();
    let probe = format!("{BIN} --json get {core_id}/{parent}");
    let out = s
        .cmd()
        .env("HC_TERMINAL_ID", &parent)
        .args(["--json", "run", "--on", "rohan", "--no-notify", "sh", "-c", &probe])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["wait"]["exit_code"], 0, "{result}");
    assert!(result["output"].as_str().unwrap().contains("\"state\":\"live\""), "{result}");
    let (_, denied) = rohan.err(&["--json", "get", &format!("{core_id}/{unrelated}")]);
    assert_eq!(denied["error"]["kind"], "denied", "{denied}");
}

#[test]
fn failed_or_detached_remote_runs_do_not_grant_access_to_the_caller() {
    let (rohan, s) = with_rohan();
    let remote_parent = run(&rohan, &["sleep", "100"]);
    let core_id = s.json(&["server", "status"])["core"]["id"].as_str().unwrap().to_string();
    for args in [
        vec!["--no-parent", "true"],
        vec!["--parent", &remote_parent, "true"],
        vec!["missing-program-for-callback-test"],
    ] {
        let parent = run(&s, &["sleep", "100"]);
        let out = s
            .cmd()
            .env("HC_TERMINAL_ID", &parent)
            .args(["--json", "run", "--on", "rohan", "--no-notify"])
            .args(&args)
            .output()
            .unwrap();
        if args.len() == 1 {
            assert!(!out.status.success());
            let error: Value = serde_json::from_slice(&out.stderr).unwrap();
            assert_eq!(error["error"]["kind"], "spawn_failed", "{error}");
        } else {
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            let result: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(
                result["parent"],
                if args[0] == "--parent" { json!(format!("rohan/{remote_parent}")) } else { Value::Null },
                "{result}"
            );
        }
        let (_, denied) = rohan.err(&["--json", "get", &format!("{core_id}/{parent}")]);
        assert_eq!(denied["error"]["kind"], "denied", "{denied}");
    }
}

#[test]
fn a_failed_remote_launch_preserves_a_concurrent_and_then_established_grant() {
    use std::process::Stdio;

    let (rohan, s) = with_rohan();
    wait_until("SSH line connected", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
    let parent = run(&s, &["sleep", "100"]);
    let core_id = s.json(&["server", "status"])["core"]["id"].as_str().unwrap().to_string();
    let address = format!("{core_id}/{parent}");
    let started = rohan.root.join("started");
    let probe = script(&rohan, &format!("touch '{}'; w release; {BIN} --json get {address}", started.display()));
    let mut foreground = s
        .cmd()
        .env("HC_TERMINAL_ID", &parent)
        .args(["--json", "run", "--on", "rohan", "--no-notify", "sh", "-c", &probe])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_until("remote child started or launch failed", || {
        started.exists() || foreground.try_wait().unwrap().is_some()
    });
    if !started.exists() {
        let out = foreground.wait_with_output().unwrap();
        panic!("remote run exited before the child started: {}\n{}", out.status, String::from_utf8_lossy(&out.stderr));
    }
    for pending in [true, false] {
        let failed = s
            .cmd()
            .env("HC_TERMINAL_ID", &parent)
            .args(["--json", "run", "--on", "rohan", "missing-program-for-callback-test"])
            .output()
            .unwrap();
        assert!(!failed.status.success());
        let error: Value = serde_json::from_slice(&failed.stderr).unwrap();
        assert_eq!(error["error"]["kind"], "spawn_failed", "{error}");
        assert_eq!(rohan.json(&["get", &address])["state"], "live");
        if pending {
            touch(&rohan, "release");
            wait_until("foreground run completes", || foreground.try_wait().unwrap().is_some());
        }
    }
    let out = foreground.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["wait"]["exit_code"], 0, "{result}");
}

#[test]
fn a_child_on_another_machine_reports_back_to_its_parent() {
    let (rohan, s) = with_rohan_env(&[("HC_QUIET_MS", "0")]);
    let (parent, child) = parent_with_child_on_rohan(&s, &script(&s, "r state=working; w go; exit 3"));
    let parent_there = get(&rohan, "t1")["parent"].as_str().unwrap().to_string();
    assert!(parent_there.ends_with(&format!("/{parent}")), "{parent_there}");

    let said = rohan.cmd().env("HC_TERMINAL_ID", "t1").args(["send", &parent_there, "hi-parent"]).output().unwrap();
    assert!(said.status.success(), "{}", String::from_utf8_lossy(&said.stderr));
    wait_until("the child's message", || text(&s, &parent).contains(&format!("<hc from=\"{child}\">hi-parent</hc>")));

    let other = run(&s, &["sh", "-c", &script(&s, "r state=idle; cat")]);
    let prefix = parent_there.split('/').next().unwrap();
    let (_, refused) = rohan.err(&["--json", "send", &format!("{prefix}/{other}"), "x"]);
    assert_eq!(refused["error"]["kind"], "denied", "only its parents: {refused}");

    touch(&s, "go");
    wait_until("the exit note", || {
        text(&s, &parent).contains(&format!("<hc>{child} exited (exit 3). Read: hc read {child}</hc>"))
    });
}

#[test]
fn a_send_from_a_plain_shell_on_another_machine_arrives_as_is() {
    let (_rohan, s) = with_rohan();
    let agent = run(&s, &["--on", "rohan", "sh", "-c", &script(&s, "r state=idle; cat")]);
    wait_until("the agent reports", || get(&s, &agent)["reported"] == true);
    s.json(&["send", &agent, "hello-plain"]);
    wait_until("the text", || text(&s, &agent).contains("hello-plain"));
    assert!(!text(&s, &agent).contains("<hc"), "a shell is not an agent: {}", text(&s, &agent));
}

#[test]
fn a_remote_templates_readiness_wait_leaves_its_child_able_to_report_back() {
    let mut rohan = Session::new();
    rohan.env.extend(
        [("HC_READY_MS", "3000"), ("HC_STARTED_MS", "100"), ("HC_QUIET_MS", "0"), ("HC_HEARTBEAT_MS", "100")]
            .map(|(k, v)| (k.into(), v.into())),
    );
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    s.env.extend(
        [("HC_READY_MS", "3000"), ("HC_STARTED_MS", "0"), ("HC_QUIET_MS", "0"), ("HC_HEARTBEAT_MS", "100")]
            .map(|(k, v)| (k.into(), v.into())),
    );
    let config = s.root.join("config/herdr-core/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    // Readiness must exceed the base call timeout, with room for normal scheduling gaps.
    std::fs::write(config, "machine_timeout = 2\n").unwrap();
    let templates = rohan.root.join("config/herdr-core/templates");
    std::fs::create_dir_all(&templates).unwrap();
    rohan.json(&["server", "start"]);
    s.json(&["machine", "add", "rohan"]);
    let parent = run(&s, &["sh", "-c", &script(&s, "r state=idle; cat")]);
    wait_until("parent reported", || get(&s, &parent)["reported"] == true);

    for (name, command, sent) in [
        ("mute", "stty -echo; cat", false),
        ("slow", "stty -echo; sleep 1; printf \"\\033]7501;state=idle\\033\\\\\"; cat", true),
    ] {
        std::fs::write(templates.join(format!("{name}.md")), format!("---\ncommand: sh -c '{command}'\n---\nhello\n"))
            .unwrap();
        let out = s
            .cmd()
            .env("HC_TERMINAL_ID", &parent)
            .args(["--json", "run", "--bg", "--on", "rohan", name, "task"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let started: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(started["first_message"]["sent"], sent, "{started}");
        if !sent {
            assert!(started["first_message"]["reason"].as_str().unwrap().contains("never reported"), "{started}");
        }
        let child = started["address"].as_str().unwrap();
        let local = child.strip_prefix("rohan/").unwrap();
        let parent_there = get(&rohan, local)["parent"].as_str().unwrap().to_string();
        let said = rohan.cmd().env("HC_TERMINAL_ID", local).args(["send", &parent_there, name]).output().unwrap();
        assert!(said.status.success(), "{}", String::from_utf8_lossy(&said.stderr));
        wait_until("child reports back", || text(&s, &parent).contains(&format!("<hc from=\"{child}\">{name}</hc>")));
    }
}

#[test]
fn waiting_on_children_counts_the_ones_on_other_machines() {
    let (_rohan, s) = with_rohan();
    let (parent, child) = parent_with_child_on_rohan(&s, &script(&s, "r state=working; w go; r state=idle; sleep 100"));
    let wait = |mode: &str, timeout: &str| {
        let out = s
            .cmd()
            .env("HC_TERMINAL_ID", &parent)
            .args(["--json", "wait", "--children", mode, "--timeout", timeout])
            .output()
            .unwrap();
        serde_json::from_slice::<Value>(&out.stdout)
            .unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)))
    };
    let still = wait("all", "0.5");
    assert_eq!((&still["ended"], &still["children"][0]["terminal"]), (&json!(false), &json!(child)), "{still}");
    let still = wait("any", "0.5");
    assert_eq!((&still["reason"], &still["children"][0]["terminal"]), (&json!("timeout"), &json!(child)), "{still}");

    touch(&s, "go");
    let any = wait("any", "10");
    assert_eq!(
        (&any["ended"], &any["terminal"], &any["children"][0]["terminal"]),
        (&json!(true), &json!(parent), &json!(child)),
        "{any}"
    );
    let all = wait("all", "10");
    assert_eq!((&all["ended"], &all["children"][0]["status"]), (&json!(true), &json!("idle")), "{all}");
    let any = wait("any", "0.5");
    assert_eq!(
        (&any["ended"], &any["reason"], &any["children"]),
        (&json!(true), &json!("children"), &json!([])),
        "{any}"
    );
}

#[test]
fn a_child_ends_with_its_parent_on_another_machine_too() {
    let (rohan, s) = with_rohan();
    // `--rm`: the parent is forgotten at once, but its children there still hear.
    let parent = run(&s, &["--rm", "sh", "-c", &script(&s, "r state=idle; w go")]);
    let out =
        s.cmd().env("HC_TERMINAL_ID", &parent).args(["run", "--bg", "--on", "rohan", "sleep", "100"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    touch(&s, "go");
    wait_until("the child there ended", || get(&rohan, "t1")["state"] == "finished");
}

#[test]
fn a_note_made_while_the_line_is_down_arrives_when_it_is_back() {
    let (rohan, s) = with_rohan_env(&[("HC_QUIET_MS", "0")]);
    let (parent, child) = parent_with_child_on_rohan(&s, &script(&s, "r state=working; w go; exit 4"));
    std::fs::write(s.root.join("down"), "").unwrap();
    rohan.hc(&["server", "restart"]);
    wait_until("rohan unreachable", || s.json(&["machine", "ls"])["machines"][0]["state"] == "unreachable");
    touch(&s, "go");
    wait_until("it exited there", || get(&rohan, "t1")["state"] == "finished");
    rohan.hc(&["server", "restart"]); // the note is kept across a restart there too
    std::fs::remove_file(s.root.join("down")).unwrap();
    wait_until("the exit note", || text(&s, &parent).contains(&format!("{child} exited (exit 4)")));
}

/// The next event's params for which `pick` holds.
fn next_params(conn: &mut Conn, pick: impl Fn(&Value) -> bool) -> Value {
    next_event(conn, |m| m["method"] == "event" && pick(&m["params"]))["params"].clone()
}

#[test]
fn events_cover_terminals_on_other_machines() {
    let (rohan, s) = with_rohan();
    let mut all = s.connect();
    all.call(1, "events.subscribe", json!({}));
    let t = run(&s, &["--on", "rohan", "sh", "-c", &script(&s, "r state=working; w go; r state=idle; sleep 100")]);
    let created = next_params(&mut all, |e| e["type"] == "created" && e["terminal"] == t.as_str());
    assert_eq!(created["data"]["address"], t.as_str(), "its record speaks as seen from here: {created}");

    touch(&s, "go");
    let idle = next_params(&mut all, |e| {
        e["type"] == "status" && e["terminal"] == t.as_str() && e["data"]["status"]["state"] == "idle"
    });
    assert!(idle["seq"].as_u64().unwrap() > created["seq"].as_u64().unwrap(), "one ordered stream");

    let mut one = s.connect();
    let snap = one.call(1, "events.subscribe", json!({"terminal": t}));
    let terminals = snap["result"]["terminals"].as_array().unwrap().clone();
    assert_eq!((terminals.len(), &terminals[0]["status"]["state"]), (1, &json!("idle")), "{snap}");
    let remote_time = get(&rohan, t.split_once('/').unwrap().1)["status_ms"].clone();
    assert!(remote_time.is_u64(), "{remote_time}");
    assert_eq!(terminals[0]["status_ms"], remote_time, "snapshot must use the machine's status timestamp");
    s.json(&["kill", &t]);
    next_params(&mut one, |e| e["type"] == "finished" && e["terminal"] == t.as_str());
}

#[test]
fn the_picker_starts_a_shell_on_another_machine() {
    let (rohan, s) = with_rohan();
    std::fs::write(rohan.root.join(".zshrc"), "").unwrap(); // a login zsh there skips its first-run setup
    let outer = run(&s, &[&s.bin.display().to_string()]);
    let mut v = Viewer::attach(&s, &outer, 100, 30, json!({}));
    v.shows("new on rohan");
    v.typed(b"on rohan\r");
    wait_until("a shell there", || addresses(&s.json(&["ls"])).contains(&"rohan/t1".to_string()));
    v.typed(b"echo hi-from-$HC_TERMINAL_ID\r");
    v.shows("hi-from-t1"); // rohan's t1: here it would be t2
}

#[test]
fn a_shell_or_a_shell_line_there_uses_that_machines_own_shell() {
    let mut rohan = Session::new();
    let shell = rohan.root.join("rohans-shell");
    std::fs::write(&shell, "#!/bin/sh\necho rohans own shell\nexec sleep 100\n").unwrap();
    std::fs::set_permissions(&shell, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    rohan.env.push(("SHELL".into(), shell.display().to_string()));
    rohan.json(&["server", "start"]);
    let mut s = Session::new();
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    s.json(&["machine", "add", "rohan"]);
    let mut conn = s.connect();

    let t = conn.call(1, "terminal.run", json!({"on": "rohan"}))["result"]["address"].as_str().unwrap().to_string();
    wait_until("its shell", || text(&s, &t).contains("rohans own shell"));
    let mut own = vec![shell.display().to_string()];
    if cfg!(target_os = "macos") {
        own.push("-l".into()); // macOS starts its own shells as login shells
    }
    assert_eq!(get(&s, &t)["argv"], json!(own));

    let line = "echo $((6 * 7))";
    let r = conn.call(2, "terminal.run", json!({"on": "rohan", "line": line, "wait": true}))["result"].clone();
    assert!(r["output"].as_str().unwrap().contains("42"), "{r}");
    assert_eq!(r["argv"], json!(["sh", "-c", line]));
    let both = conn.call(3, "terminal.run", json!({"argv": ["true"], "line": "true"}));
    assert_eq!(both["error"]["data"]["kind"], "invalid_params", "{both}");
}

#[test]
fn attaching_to_a_terminal_on_another_machine() {
    let (rohan, s) = with_rohan();
    let t = run(&s, &["--on", "rohan", "sh", "-c", "echo ready; read l; echo got-$l; read l"]);
    let size = |s: &Session, t: &str| (get(s, t)["cols"].as_u64(), get(s, t)["rows"].as_u64());

    let mut v = Viewer::attach(&s, &t, 100, 30, json!({}));
    v.shows("ready");
    assert_eq!(size(&rohan, "t1"), (Some(100), Some(30)), "the viewer's size reaches the program there");
    v.typed(b"hi\r");
    v.shows("got-hi");
    v.conn.send(v.channel, wire::CLOSE, b"");
    v.until("the relay closed", |v| v.closed.is_some());
    let mut v = Viewer::attach(&s, &t, 80, 24, json!({"size_control": true, "resumed": true}));
    v.shows("got-hi");
    assert_eq!((v.leads, v.screen.size()), (Some(false), (100, 30)));
    v.typed(b"bye\r");
    v.until("the end", |v| v.closed.is_some());
}

#[test]
fn remote_observer_receives_grid_and_paint_including_after_reconnect() {
    use herdr_core::wire;
    use std::time::Duration;
    let (rohan, s) = with_rohan();
    let t = run(&s, &["--on", "rohan", "sh", "-c", "echo retained; exec sleep 100"]);
    wait_until("retained", || text(&rohan, "t1").contains("retained"));
    let mut leader = Viewer::attach(&rohan, "t1", 12, 24, json!({}));
    let mut observer = Viewer::attach(&s, &t, 11, 10, json!({"observe": true, "resize_notifications": true}));
    let check = |observer: &mut Viewer, cols: u16, rows: u16| {
        let mut frames: Vec<_> = observer.conn.stash.drain(..).collect();
        let until = std::time::Instant::now() + Duration::from_secs(5);
        observer.screen = ghostty_vt::Terminal::new(cols, rows, 1 << 20);
        let mut sized = false;
        loop {
            for (ch, kind, payload) in frames.drain(..) {
                if ch != observer.channel {
                    continue;
                }
                if kind == wire::RESIZE {
                    assert_eq!(payload, [cols.to_le_bytes(), rows.to_le_bytes()].concat());
                    sized = true;
                } else if kind == wire::DATA && sized {
                    observer.screen.write(&payload);
                }
            }
            if sized && observer.text().contains("retained") {
                break;
            }
            assert!(std::time::Instant::now() < until, "missing remote grid or paint");
            if let Some(frame) = observer.conn.read(Duration::from_millis(100)) {
                frames.push(frame);
            }
        }
    };
    check(&mut observer, 12, 24);
    leader.conn.send(leader.channel, wire::RESIZE, &[80, 0, 24, 0]);
    check(&mut observer, 80, 24);
    std::fs::write(s.root.join("down"), "").unwrap();
    rohan.json(&["server", "restart"]);
    wait_until("remote disconnected", || s.json(&["machine", "ls"])["machines"][0]["state"] == "unreachable");
    observer.shows("[line to rohan lost; reconnecting...]");
    let mut leader = Viewer::attach(&rohan, "t1", 90, 30, json!({}));
    std::fs::remove_file(s.root.join("down")).unwrap();
    check(&mut observer, 90, 30);
    leader.conn.send(leader.channel, wire::RESIZE, &[100, 0, 40, 0]);
    check(&mut observer, 100, 40);
}

#[test]
fn a_viewer_there_keeps_up_past_one_window_of_output() {
    let (_rohan, s) = with_rohan();
    let t = run(&s, &["--on", "rohan", "sh", "-c", "read l; seq 1 100000; echo all-done; sleep 100"]);
    let mut v = Viewer::attach(&s, &t, 100, 30, json!({}));
    v.typed(b"go\r");
    v.shows("all-done");
    assert!(v.received > herdr_core::wire::WINDOW, "more than a stream starts with");
}

#[test]
fn reconnect_preserves_a_viewers_scrollback() {
    let (rohan, s) = with_rohan();
    let script = r"echo ready; read l; printf '\033[2J\033[Htop-row\nsecond-row\nthird-row\nfourth-row\nbottom-row'; exec sleep 100";
    let t = run(&s, &["--on", "rohan", "sh", "-c", script]);
    let mut viewer = Viewer::attach(&s, &t, 12, 5, json!({}));
    viewer.shows("ready");
    viewer.typed(b"start\r");
    viewer.shows("bottom-row");
    let before = viewer.text();
    assert_eq!(before.matches("top-row").count(), 1, "{before:?}");

    let down = s.root.join("down");
    std::fs::write(&down, "").unwrap();
    rohan.hc(&["server", "restart"]);
    wait_until("rohan unreachable", || s.json(&["machine", "ls"])["machines"][0]["state"] == "unreachable");
    viewer.shows("[line lost]");
    assert_eq!(viewer.text(), before.replace("bottom-row", "[line lost]"));
    let notice_end = viewer.raw.len();

    std::fs::remove_file(down).unwrap();
    viewer.until("the screen replays", |v| String::from_utf8_lossy(&v.raw[notice_end..]).contains("bottom-row"));
    let after = viewer.text();
    eprintln!("Before reconnect: {before:?}\nAfter reconnect: {after:?}");
    assert_eq!(after, before, "the reconnect must not add the old screen or notice to history");
}

#[test]
fn a_viewer_rides_out_a_dropped_line_without_reattaching() {
    let (rohan, s) = with_rohan();
    let t = run(&s, &["--on", "rohan", "sh", "-c", "echo ready; while read l; do echo got-$l; done"]);
    let mut v = Viewer::attach(&s, &t, 100, 30, json!({}));
    v.shows("ready");
    std::fs::write(s.root.join("down"), "").unwrap();
    rohan.hc(&["server", "restart"]); // the line drops; the program keeps running there
    wait_until("rohan unreachable", || s.json(&["machine", "ls"])["machines"][0]["state"] == "unreachable");
    v.shows("lost"); // the viewer hears it, and stays open
    assert!(v.closed.is_none(), "the stream stays open while the line is down");
    std::fs::remove_file(s.root.join("down")).unwrap();
    // A live machine line does not mean this viewer has been reattached yet.
    // Probe until input reaches the program through this viewer's stream.
    wait_until("the viewer's input back", || {
        v.typed(b"probe\r");
        text(&rohan, "t1").contains("got-probe")
    });
    v.typed(b"after\r");
    v.shows("got-after"); // same viewer, typing and output both ways again
}

#[test]
fn returning_viewers_keep_the_last_active_viewers_size() {
    let (rohan, s) = with_rohan();
    let mark = rohan.root.join("mark");
    let body = format!("while :; do cat {} 2>/dev/null; sleep 0.05; done", mark.display());
    let t = run(&s, &["--on", "rohan", "sh", "-c", &body]);
    let mut viewers: Vec<_> = (0..8).map(|_| Viewer::attach(&s, &t, 200, 120, json!({}))).collect();
    let size = || (get(&rohan, "t1")["cols"].as_u64().unwrap(), get(&rohan, "t1")["rows"].as_u64().unwrap());
    let active = &mut viewers[0];
    active.conn.send(active.channel, herdr_core::wire::RESIZE, &[109, 0, 33, 0]);
    wait_until("the visible viewer leads", || size() == (109, 33));

    std::fs::write(s.root.join("down"), "").unwrap();
    rohan.hc(&["server", "restart"]);
    wait_until("rohan unreachable", || s.json(&["machine", "ls"])["machines"][0]["state"] == "unreachable");
    std::fs::remove_file(s.root.join("down")).unwrap();
    wait_until("rohan back", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
    std::fs::write(&mark, "MARK-restored\n").unwrap();
    for viewer in &mut viewers {
        viewer.shows("MARK-restored");
    }
    assert_eq!(size(), (109, 33), "a hidden viewer must not take the size on recovery");
}

#[test]
fn a_viewer_back_after_a_dropped_line_does_not_take_the_size() {
    let (rohan, s) = with_rohan();
    let mark = rohan.root.join("mark");
    let shows_mark = format!("while :; do cat {} 2>/dev/null; sleep 0.05; done", mark.display());
    let t = run(&s, &["--on", "rohan", "sh", "-c", &shows_mark]);
    let size = |t: &str| (get(&rohan, t)["cols"].as_u64().unwrap(), get(&rohan, t)["rows"].as_u64().unwrap());
    let mut away = Viewer::attach(&s, &t, 100, 30, json!({}));
    away.conn.send(away.channel, herdr_core::wire::RESIZE, &[120, 0, 40, 0]);
    wait_until("its latest size there", || size("t1") == (120, 40));

    std::fs::write(s.root.join("down"), "").unwrap();
    rohan.hc(&["server", "restart"]);
    wait_until("rohan unreachable", || s.json(&["machine", "ls"])["machines"][0]["state"] == "unreachable");
    let mut here = Viewer::attach(&rohan, "t1", 80, 24, json!({}));
    assert_eq!(size("t1"), (80, 24));
    std::fs::remove_file(s.root.join("down")).unwrap();
    wait_until("rohan back", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
    std::fs::write(&mark, "MARK-back\n").unwrap();
    away.shows("MARK-back"); // reattached there
    assert_eq!(size("t1"), (80, 24), "coming back is not activity");

    here.conn.send(here.channel, wire::CLOSE, b"");
    here.until("the far-end viewer detached", |v| v.closed.is_some());
    assert_eq!(size("t1"), (80, 24), "leaving keeps the last grid");
    away.conn.send(away.channel, wire::FOCUS, &[1]);
    wait_until("focus claims the preferred grid", || size("t1") == (120, 40));
}

#[test]
fn a_run_or_wait_there_rides_out_a_dropped_line() {
    let (rohan, s) = with_rohan();
    let state = |s: &Session| s.json(&["machine", "ls"])["machines"][0]["state"].clone();
    let drop_line = || {
        std::fs::write(s.root.join("down"), "").unwrap();
        rohan.hc(&["server", "restart"]);
        wait_until("rohan unreachable", || state(&s) == "unreachable");
        std::fs::remove_file(s.root.join("down")).unwrap();
    };
    // A waited run: the line drops while it runs; it still ends with its output and code.
    let body = script(&s, "echo started; w go; echo finished-fine; exit 3");
    let waited = {
        let mut cmd = s.cmd();
        cmd.args(["run", "--on", "rohan", "--timeout", "30", "sh", "-c", &body]);
        std::thread::spawn(move || cmd.output().unwrap())
    };
    wait_until("started there", || rohan.json(&["ls"])["terminals"].as_array().is_some_and(|t| !t.is_empty()));
    drop_line();
    touch(&s, "go");
    let out = waited.join().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("finished-fine"), "{text} / {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(out.status.code(), Some(3), "its own exit code");

    // A wait on a terminal there, the same.
    let t = run(&s, &["--on", "rohan", "sh", "-c", &script(&s, "w go2; exit 0")]);
    let waiting = {
        let mut cmd = s.cmd();
        cmd.args(["wait", &t, "--timeout", "30"]);
        std::thread::spawn(move || cmd.output().unwrap())
    };
    std::thread::sleep(std::time::Duration::from_millis(300));
    drop_line();
    touch(&s, "go2");
    let out = waiting.join().unwrap();
    let r: Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
    assert_eq!(r["reason"], "exit", "{r} / {}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn a_machine_that_drops_off_is_shown_not_waited_on_and_comes_back() {
    let (rohan, s) = with_rohan();
    run(&s, &["--on", "rohan", "sh", "-c", "sleep 100"]);
    assert_eq!(s.json(&["machine", "ls"])["machines"][0]["state"], "connected");

    std::fs::write(s.root.join("down"), "").unwrap();
    rohan.hc(&["server", "restart"]); // drops the line; the terminal keeps running there
    wait_until("rohan unreachable", || s.json(&["machine", "ls"])["machines"][0]["state"] == "unreachable");
    let list = s.json(&["ls"]);
    assert_eq!(list["machines"][0]["state"], "unreachable", "{list}");
    assert!(addresses(&list).is_empty());
    assert_eq!(s.err(&["--json", "read", "rohan/t1"]).1["error"]["kind"], "unavailable");

    std::fs::remove_file(s.root.join("down")).unwrap();
    wait_until("rohan back", || s.json(&["machine", "ls"])["machines"][0]["state"] == "connected");
    assert_eq!(addresses(&s.json(&["ls"])), ["rohan/t1"]);
}
