use crate::*;

#[test]
fn a_core_that_never_joined_advertises_home_without_starting_it() {
    let session = Session::new();
    session.json(&["server", "start"]);

    let hello = rpc(&session, "hello", json!({}));
    assert!(hello["result"]["features"].as_array().unwrap().contains(&json!("home")));
    assert!(hello["result"]["methods"].as_array().unwrap().contains(&json!("home.status")));
    assert_eq!(session.json(&["machine", "ls"])["machines"], json!([]));
    session.json(&["server", "stop"]);

    assert!(!session.root.join("state/herdr-home").exists());
    assert!(!session.root.join("run/herdr-core/home").exists());
    let state = session.root.join("state/herdr-core/test");
    assert!(
        !std::fs::read_dir(state)
            .unwrap()
            .any(|entry| { entry.unwrap().file_name().to_string_lossy().starts_with("home-") })
    );
}
#[test]
fn home_outlives_its_launching_terminal_and_recreates_its_socket_directory() {
    use std::process::Stdio;

    let home = Home(Session::new());
    home.init_in_terminal(&["--ip", "127.0.0.1"]);
    let before: Vec<_> =
        home.0.json(&["home", "ls"])["members"].as_array().unwrap().iter().map(|m| m["key"].clone()).collect();
    home.0.json(&["home", "stop"]);
    std::fs::remove_dir_all(home.0.root.join("run/herdr-core/home")).unwrap();
    let mut daemon = home.0.cmd().args(["home", "serve"]).stdin(Stdio::null()).spawn().unwrap();
    eventually(Duration::from_secs(5), || home.0.hc(&["home", "ls"]).status.success());
    let after: Vec<_> =
        home.0.json(&["home", "ls"])["members"].as_array().unwrap().iter().map(|m| m["key"].clone()).collect();
    assert_eq!(after, before);
    home.0.json(&["home", "stop"]);
    assert!(daemon.wait().unwrap().success());
}

#[test]
fn home_serve_reports_startup_failure_before_resolving_core_paths() {
    let session = Session::new();
    let failure = session.root.join("start-error");
    let output = session
        .cmd()
        .env("HC_SOCKET", "/".repeat(200))
        .env("HC_HOME_START_ERROR", &failure)
        .args(["home", "serve"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(failure.is_file(), "{}", String::from_utf8_lossy(&output.stderr));
}

#[test]
fn home_init_reports_the_bind_failure_without_waiting_for_startup() {
    let session = Session::new();
    let occupied = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = occupied.local_addr().unwrap().port().to_string();
    let start = Instant::now();
    let (code, error) = session.err(&["home", "init", "--ip", "127.0.0.1", "--port", &port]);
    assert_ne!(code, 0);
    assert!(error["error"]["message"].as_str().unwrap().contains("in use"), "{error}");
    assert!(start.elapsed() < Duration::from_secs(5));
    assert!(!session.root.join("state/herdr-home/test/home.json").exists());
    assert!(!session.root.join("state/herdr-core/test/home-member.json").exists());
    drop(occupied);
    Home(session).init(&["--ip", "127.0.0.1"]);
}

#[cfg(target_os = "linux")]
#[test]
fn operations_that_copy_or_start_the_core_executable_explain_when_it_was_deleted() {
    let target = Session::new();
    let mut session = Session::new();
    session.env.push(common::fake_ssh(&session, &[("target", &target)]));
    let executable = session.root.join("herdr-core");
    std::fs::copy(&session.bin, &executable).unwrap();
    let started = session.program(&executable).args(["server", "status"]).output().unwrap();
    assert!(started.status.success(), "{}", String::from_utf8_lossy(&started.stderr));
    session.json(&["machine", "add", "target"]);
    std::fs::remove_file(executable).unwrap();

    for (method, params) in [("home.init", json!({})), ("machine.update", json!({"machine": "target"}))] {
        let reply = rpc(&session, method, params);
        assert_eq!(reply["error"]["data"]["kind"], "needs_update", "{method}: {reply}");
        assert_eq!(reply["error"]["data"]["hint"], "restart the core with hc server restart");
    }
    assert!(!session.root.join("state/herdr-home/test/home.json").exists());
}

#[test]
fn waiting_home_serve_can_be_inspected_and_stopped_with_hc() {
    use std::process::Stdio;
    let home = Home::new();
    let server = home.state()["addr"]["server"].as_str().unwrap().to_string();
    home.0.json(&["home", "stop"]);
    let occupied = TcpListener::bind(&server).unwrap();
    let mut daemon = home.0.cmd().args(["home", "serve"]).stdin(Stdio::null()).spawn().unwrap();
    eventually(Duration::from_secs(5), || {
        let out = home.0.hc(&["--json", "home", "ls"]);
        if !out.status.success() {
            return false;
        }
        let val: Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
        val["waiting"].as_str().is_some_and(|w| w.contains(&server) && w.contains("in use"))
    });
    let (_, init_err) = home.0.err(&["home", "init"]);
    assert!(init_err["error"]["message"].as_str().unwrap().contains("waiting for"), "{init_err}");
    let log = std::fs::read_to_string(home.0.root.join("state/herdr-home/test/home.log")).unwrap();
    assert!(log.contains("Home: init failed:"), "{log}");
    assert_eq!(home.0.json(&["home", "stop"])["stopped"], true);
    assert!(daemon.wait().unwrap().success());
    drop(occupied);
}

#[test]
fn hc_update_on_a_waiting_home_keeps_it_retrying_until_the_port_frees() {
    use std::process::Stdio;
    let mut session = Session::new();
    let copy = session.root.join(".local/bin/herdr-core");
    std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
    std::fs::copy(common::BIN, &copy).unwrap();
    session.bin = copy;
    let home = Home(session);
    home.init(&["--ip", "127.0.0.1"]);
    let server = home.state()["addr"]["server"].as_str().unwrap().to_string();
    home.0.json(&["home", "stop"]);
    let occupied = TcpListener::bind(&server).unwrap();
    let mut old_daemon = home.0.cmd().args(["home", "serve"]).stdin(Stdio::null()).spawn().unwrap();
    eventually(Duration::from_secs(5), || {
        let out = home.0.hc(&["--json", "home", "ls"]);
        out.status.success()
            && serde_json::from_slice::<Value>(&out.stdout)
                .ok()
                .is_some_and(|v| v["waiting"].as_str().is_some_and(|w| w.contains("in use")))
    });
    let updated = home.0.json(&["update", "--from", common::BIN, "--force"]);
    assert_eq!(updated["home_restarted"], true, "{updated}");
    assert!(old_daemon.wait().unwrap().success());
    eventually(Duration::from_secs(5), || {
        let out = home.0.hc(&["--json", "home", "ls"]);
        out.status.success()
            && serde_json::from_slice::<Value>(&out.stdout)
                .ok()
                .is_some_and(|v| v["waiting"].as_str().is_some_and(|w| w.contains("in use")))
    });
    drop(occupied);
    eventually(Duration::from_secs(5), || {
        let out = home.0.hc(&["--json", "home", "ls"]);
        out.status.success()
            && serde_json::from_slice::<Value>(&out.stdout).ok().is_some_and(|v| v["waiting"].is_null())
    });
}

#[test]
fn a_new_address_preserves_home_and_member_keys() {
    let home = Home::new();
    let member = Session::new();
    let joined = join(&member, &home.invite(), &["--name", "boat"]);
    let original = home.state();

    // Changing port or host while Home is running is refused.
    let port = free_port();
    let (_, running_port) = home.0.err(&["home", "init", "--port", &port]);
    assert!(running_port["error"]["message"].as_str().unwrap().contains("stop the Home"), "{running_port}");
    let (_, running_host) = home.0.err(&["home", "init", "--host", "localhost", "--port", &port]);
    assert!(running_host["error"]["message"].as_str().unwrap().contains("stop the Home"), "{running_host}");

    // Matching --ip alone restarts a stopped Home unchanged and preserves any saved custom QAD setting.
    home.0.json(&["home", "stop"]);
    let mut with_qad = home.state();
    let (custom_qad, restarted) = with_free_port(|port| {
        with_qad["addr"]["qad"] = json!(port.parse::<u16>().unwrap());
        std::fs::write(home.0.root.join("state/herdr-home/test/home.json"), serde_json::to_vec(&with_qad).unwrap())
            .unwrap();
        json_output(home.0.hc(&["--json", "home", "init", "--ip", "127.0.0.1"]))
    });
    assert_eq!(restarted["listening"], original["addr"]["server"]);
    assert_eq!(
        restarted["qad_port"],
        custom_qad.parse::<u16>().unwrap(),
        "unchanged resume must preserve saved QAD port: {restarted}"
    );
    assert!(restarted.get("moved").is_none());
    assert_eq!(home.state()["addr"]["server"], original["addr"]["server"]);

    // Re-running `hc home init` on a stopped Home with a different address moves it directly,
    // prints that offline devices may need a new invite, and preserves Home/CA/member keys.
    home.0.json(&["home", "stop"]);
    let (port, moved_json) = home.init(&["--host", "localhost"]);
    assert_eq!(moved_json["moved"], true, "{moved_json}");
    assert_eq!(moved_json["listening"], format!("localhost:{port}"));
    let moved = home.state();
    assert_eq!(original["ca"], moved["ca"]);
    assert_eq!(original["addr"]["key"], moved["addr"]["key"]);
    assert_ne!(original["cert"], moved["cert"]);
    let token = home.invite();
    assert_eq!(join(&member, &token, &["--name", "boat"]), joined);
    assert_eq!(join(&member, &token, &["--name", "boat"]), joined);
    assert_eq!(load(&member, "state/herdr-core/test/home-member.json")["home"]["server"], moved["addr"]["server"]);

    // Human output on a TTY move prints the offline-devices note.
    home.0.json(&["home", "stop"]);
    let (port2, moved) = home.init_in_terminal(&["--ip", "127.0.0.1"]);
    let screen = moved["output"].as_str().unwrap();
    assert!(
        screen.contains(&format!("Home moved to 127.0.0.1:{port2}. Devices that were offline may need a new invite.")),
        "unexpected human move output:\n{screen}"
    );
}

#[test]
fn private_home_init_recovers_a_stale_primary_and_can_move_to_public() {
    let home = Home(Session::new());
    let (port, init) = home.init(&[]);
    assert_eq!(init["relay_off"], true, "{init}");
    assert_eq!(init["qad_port"], Value::Null, "{init}");
    assert!(init.get("keeps_running_after_logout").is_none(), "private Home should emit no linger warnings: {init}");

    let before = home.state();
    home.0.json(&["home", "stop"]);
    let mut stale = before.clone();
    stale["addr"]["server"] = format!("192.0.2.123:{port}").into();
    let state_path = home.0.root.join("state/herdr-home/test/home.json");
    std::fs::write(&state_path, serde_json::to_vec(&stale).unwrap()).unwrap();
    let recovered = home.0.json(&["home", "init"]);
    assert_eq!(recovered["listening"], init["listening"]);
    assert_eq!(recovered["moved"], true);
    let after = home.state();
    assert_eq!(after["addr"]["key"], before["addr"]["key"]);
    assert_eq!(after["addr"]["ca_sha256"], before["addr"]["ca_sha256"]);

    // Moving a stopped private Home to public (--host) turns the relay on with the default QAD port.
    home.0.json(&["home", "stop"]);
    let (pub_port, moved) = home.init(&["--host", "localhost"]);
    assert_eq!(moved["moved"], true, "{moved}");
    assert_eq!(moved["relay_off"], false, "{moved}");
    assert_eq!(moved["listening"], format!("localhost:{pub_port}"));
    assert_eq!(moved["qad_port"], pub_port.parse::<u16>().unwrap());

    // Running plain `hc home init` (no --ip/--host) on a stopped public Home moves it back to private.
    home.0.json(&["home", "stop"]);
    let (_, back_private) = home.init(&[]);
    assert_eq!(back_private["moved"], true, "{back_private}");
    assert_eq!(back_private["relay_off"], true, "{back_private}");
    assert_eq!(back_private["qad_port"], Value::Null, "{back_private}");
}

#[test]
fn hc_update_restarts_a_running_home_on_the_new_binary() {
    let mut session = Session::new();
    let copy = session.root.join(".local/bin/herdr-core");
    std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
    std::fs::copy(common::BIN, &copy).unwrap();
    session.bin = copy;
    let home = Home(session);
    home.init(&["--ip", "127.0.0.1"]);
    let before = home.state();
    let updated = home.0.json(&["update", "--from", common::BIN, "--force"]);
    assert_eq!(updated["home_restarted"], true, "{updated}");
    assert_eq!(home.state()["addr"]["key"], before["addr"]["key"]);
    assert_eq!(home.state()["addr"]["server"], before["addr"]["server"]);
    assert_ne!(home.state()["addr"]["relay_off"], true, "update must keep public mode");
    assert_eq!(home.state()["addr"]["qad"], before["addr"]["qad"], "update must preserve saved qad");
    assert!(home.0.hc(&["home", "ls"]).status.success());

    // If restarting Home fails during update, the message points to `hc home init` (the Home was stopped without disabling auto-start).
    std::fs::write(home.0.root.join("state/herdr-home/test/home.json"), b"{corrupt").unwrap();
    let failed = home.0.hc(&["update", "--from", common::BIN, "--force"]);
    assert!(failed.status.success(), "{}", String::from_utf8_lossy(&failed.stderr));
    let out: Value = serde_json::from_slice(&failed.stdout).unwrap();
    assert_eq!(out["home_restarted"], false, "{out}");
    assert!(!home.0.hc(&["home", "ls"]).status.success());
}

#[test]
fn leaving_the_home_on_the_home_machine_still_allows_restart_and_update() {
    let mut session = Session::new();
    let copy = session.root.join(".local/bin/herdr-core");
    std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
    std::fs::copy(common::BIN, &copy).unwrap();
    session.bin = copy;
    let home = Home(session);
    home.init(&["--ip", "127.0.0.1"]);
    let before = home.state();
    let owner_key = home.0.json(&["home", "status"])["key"].as_str().unwrap().to_owned();
    assert_eq!(before["book"]["host"], owner_key, "fresh Home sets book.host to designated member key");

    // A joining member receives the signed book with `host` identifying the Home machine's member key.
    let client = Session::new();
    join(&client, &home.invite(), &["--name", "desk"]);
    let client_payload = load(&client, "state/herdr-core/test/home-member.json")["snapshot"]["book"]["payload"]
        .as_str()
        .unwrap()
        .to_owned();
    let client_book: Value = serde_json::from_str(&client_payload).unwrap();
    assert_eq!(client_book["host"], owner_key, "{client_book}");

    eventually(Duration::from_secs(8), || client.hc(&["home", "ls"]).status.success());

    assert_eq!(home.0.json(&["home", "leave"])["left"], true);
    assert_eq!(home.0.json(&["home", "status"])["joined"], false);
    assert!(home.state()["book"].get("host").is_none(), "leaving clears book.host");

    let updated = home.0.json(&["update", "--from", common::BIN, "--force"]);
    assert_eq!(updated["home_restarted"], true, "{updated}");
    assert!(home.0.hc(&["home", "ls"]).status.success());

    home.0.json(&["home", "stop"]);
    let restarted = home.0.json(&["home", "init", "--ip", "127.0.0.1"]);
    assert_eq!(restarted["listening"], before["addr"]["server"]);
    assert!(home.state()["book"].get("host").is_none());
    let rejoined = join(&home.0, &home.invite(), &[]);
    assert_ne!(rejoined["key"], owner_key);
    assert_eq!(home.state()["book"]["host"], rejoined["key"]);
    eventually(Duration::from_secs(8), || client.hc(&["home", "ls"]).status.success());
}

#[test]
fn a_replacement_core_on_the_home_host_joins_as_an_ordinary_member() {
    let home = Home::new();
    let owner = home.state()["designated"].clone();
    assert_eq!(home.0.json(&["home", "leave"])["left"], true);
    home.0.json(&["server", "stop"]);
    std::fs::remove_file(home.0.root.join("state/herdr-core/test/core.json")).unwrap();
    home.0.json(&["server", "start"]);

    let joined = join(&home.0, &home.invite(), &["--name", "replacement"]);
    assert_eq!(joined["joined"], "replacement");
    assert_eq!(home.state()["designated"], owner);
    assert!(home.state()["book"].get("host").is_none());
    eventually(Duration::from_secs(8), || home.0.json(&["home", "status"])["control"] == "connected");
}

#[test]
fn home_outlives_the_core_and_sessions_stay_isolated() {
    let home = Home::new();
    let owner = home.state()["designated"].clone();
    let invite = home.invite();
    home.0.json(&["server", "stop"]);
    let member = Session::new();
    let joined = join(&member, &invite, &["--name", "still-listening"]);
    assert!(!home.0.connect_ok(), "joining uses the Home daemon while its core is stopped");
    let list = home.0.json(&["home", "ls"]);
    assert!(home.0.connect_ok(), "home ls restarts the core to call its API");
    let members = list["members"].as_array().unwrap();
    assert!(members.iter().any(|m| m["core"]["id"] == owner));
    assert!(members.iter().any(|m| m["key"] == joined["key"]));
    // Another HC_SESSION uses its own Home state dir and socket, never touching this Home.
    let other_ls = home.0.cmd().env("HC_SESSION", "another").args(["--json", "home", "ls"]).output().unwrap();
    assert!(!other_ls.status.success());
    let other_stop = home.0.cmd().env("HC_SESSION", "another").args(["--json", "home", "stop"]).output().unwrap();
    assert!(!other_stop.status.success());
    assert!(home.0.hc(&["home", "ls"]).status.success(), "the first session's Home is still running");
    assert!(!home.0.root.join("state/herdr-core/another/home-member.json").exists());
    assert!(!home.0.root.join("state/herdr-home/another").exists());
    with_free_port(|port| {
        json_output(
            home.0
                .cmd()
                .env("HC_SESSION", "another")
                .args(["--json", "home", "init", "--ip", "127.0.0.1", "--port", port])
                .output()
                .unwrap(),
        )
    });
    assert!(home.0.root.join("state/herdr-home/another/home.json").is_file());
    assert!(home.0.root.join("run/herdr-core/home/another.sock").exists());
    assert!(home.0.cmd().env("HC_SESSION", "another").args(["--json", "home", "stop"]).status().unwrap().success());
    assert!(home.0.cmd().env("HC_SESSION", "another").args(["--json", "server", "stop"]).status().unwrap().success());
    assert!(home.0.hc(&["home", "ls"]).status.success(), "stopping the other session kept the first Home running");
}

#[cfg(target_os = "linux")]
#[test]
fn home_and_core_starts_isolate_agent_environment() {
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;

    let setup_polluted = |s: &mut Session| {
        std::fs::write(
            s.root.join(".bash_profile"),
            "export LOGIN_ONLY=from-profile\nexport PATH=\"$HOME/login-bin:$PATH\"\n",
        )
        .unwrap();
        for (dir, out) in [("login-bin", "login"), ("agent-bin", "agent")] {
            let dir_path = s.root.join(dir);
            std::fs::create_dir_all(&dir_path).unwrap();
            let tool = dir_path.join("which-tool");
            std::fs::write(&tool, format!("#!/bin/sh\nprintf '%s' '{out}'\n")).unwrap();
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let agent_bin = s.root.join("agent-bin");
        s.env.extend([
            ("SHELL".into(), "/bin/bash".into()),
            ("CLAUDECODE".into(), "1".into()),
            ("CODEX_CI".into(), "1".into()),
            ("CODEX_THREAD_ID".into(), "agent-123".into()),
            ("FOO".into(), "bar".into()),
            ("PATH".into(), format!("{}:/usr/bin:/bin", agent_bin.display())),
        ]);
    };

    let proc_env = |pid: u64| -> BTreeMap<String, String> {
        let raw = std::fs::read(format!("/proc/{pid}/environ")).unwrap();
        raw.split(|&b| b == 0)
            .filter_map(|entry| {
                let text = String::from_utf8_lossy(entry);
                text.split_once('=').map(|(k, v)| (k.to_owned(), v.to_owned()))
            })
            .collect()
    };

    let assert_proc_clean = |pid: u64, root: &std::path::Path, label: &str| {
        let env = proc_env(pid);
        for banned in ["CLAUDECODE", "CODEX_CI", "CODEX_THREAD_ID", "FOO"] {
            assert!(!env.contains_key(banned), "{label}: {banned} leaked into pid {pid}: {env:?}");
        }
        assert_eq!(env.get("HC_TEST_ISOLATED").map(String::as_str), Some("1"), "{label}: lost test isolation");
        assert_eq!(env.get("LOGIN_ONLY").map(String::as_str), Some("from-profile"), "{label}: missing login export");
        let path = env.get("PATH").cloned().unwrap_or_default();
        let login_dir = root.join("login-bin").display().to_string();
        let agent_dir = root.join("agent-bin").display().to_string();
        let login_pos = path.find(&login_dir).unwrap_or_else(|| panic!("{label}: login-bin missing from PATH={path}"));
        if let Some(agent_pos) = path.find(&agent_dir) {
            assert!(login_pos < agent_pos, "{label}: agent-bin preceded login-bin in PATH={path}");
        }
    };

    let assert_core_clean = |s: &Session, label: &str| {
        let pid = s.json(&["server", "status"])["pid"].as_u64().unwrap();
        assert_proc_clean(pid, &s.root, label);
        let out = s.hc(&[
            "exec",
            "printf '%s|%s|%s|%s|%s|' \"${LOGIN_ONLY-}\" \"${CLAUDECODE-}\" \"${CODEX_CI-}\" \"${CODEX_THREAD_ID-}\" \"${FOO-}\"; which-tool",
        ]);
        assert!(out.status.success(), "{label}: {}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "from-profile|||||login", "{label}");
    };

    // 1. `hc home init` (private Home) isolates both Home service and designated core.
    let mut home_session = Session::new();
    let installed = home_session.root.join(".local/bin/herdr-core");
    std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
    std::fs::copy(common::BIN, &installed).unwrap();
    home_session.bin = installed;
    setup_polluted(&mut home_session);
    let home = Home(home_session);
    let (port, _) = home.init(&[]);
    let home_pid = home_socket_status(&home.0)["pid"].as_u64().unwrap();
    assert_proc_clean(home_pid, &home.0.root, "home init daemon");
    assert_core_clean(&home.0, "home init core");

    // 2. Restarting Home (`hc home stop` + `hc home init`) and core (`hc server restart`) stay isolated.
    home.0.json(&["home", "stop"]);
    home.0.json(&["home", "init", "--port", &port]);
    let restarted_home_pid = home_socket_status(&home.0)["pid"].as_u64().unwrap();
    assert_proc_clean(restarted_home_pid, &home.0.root, "home restart daemon");
    home.0.json(&["server", "restart"]);
    assert_core_clean(&home.0, "server restart core");

    // 3. `hc join` isolates the member core it starts.
    let mut member = Session::new();
    setup_polluted(&mut member);
    join(&member, &home.invite(), &["--name", "member"]);
    assert_core_clean(&member, "join core");

    // 4. `hc home add` isolates the target core it starts even when SSH target shell has agent vars.
    let mut target = Session::new();
    setup_polluted(&mut target);
    let polluted_ssh = home.0.root.join("polluted-ssh");
    let tr = target.root.display();
    let tbin = target.bin.parent().unwrap().display();
    std::fs::write(
        &polluted_ssh,
        format!(
            "#!/bin/sh\nshift\nexec env -i HOME={tr} SHELL=/bin/bash \
             PATH={tr}/agent-bin:{tbin}:/usr/bin:/bin \
             CLAUDECODE=1 CODEX_CI=1 CODEX_THREAD_ID=agent-123 FOO=bar \
             HC_SESSION=test HC_TEST_ISOLATED=1 HC_SETTLE_MS=0 \
             XDG_RUNTIME_DIR={tr}/run XDG_STATE_HOME={tr}/state XDG_CONFIG_HOME={tr}/config \
             sh -c \"$*\"\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&polluted_ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let via = format!("{} target", polluted_ssh.display());
    home.0.json(&["home", "add", "--via", &via, "--name", "target"]);
    assert_core_clean(&target, "home add target core");

    // 5. `hc update --from` isolates both core and restarted Home (running core, and stopped core with dest != exe).
    let updated = home.0.json(&["update", "--from", common::BIN, "--force"]);
    assert_eq!(updated["home_restarted"], true, "{updated}");
    assert_proc_clean(home_socket_status(&home.0)["pid"].as_u64().unwrap(), &home.0.root, "update daemon");
    assert_core_clean(&home.0, "update running core");

    home.0.json(&["server", "stop"]);
    let stopped_update =
        home.0.program(common::BIN).args(["--json", "update", "--from", common::BIN, "--force"]).output().unwrap();
    assert!(stopped_update.status.success(), "{}", String::from_utf8_lossy(&stopped_update.stderr));
    assert_proc_clean(home_socket_status(&home.0)["pid"].as_u64().unwrap(), &home.0.root, "update stopped daemon");
    assert_core_clean(&home.0, "update stopped core (dest != exe)");
}
