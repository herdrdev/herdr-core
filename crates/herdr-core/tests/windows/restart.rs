use super::*;

#[test]
fn recasing_a_unicode_pipe_extension_keeps_its_holder_across_restart() {
    let s = Session::new();
    let config = "config/herdr-core/config.toml";
    let write_socket = |extension| {
        s.file(config, &format!("socket = '\\\\.\\pipe\\hc-{}.{extension}'\n", s.name));
    };
    std::fs::create_dir_all(s.root.join("config/herdr-core")).unwrap();
    write_socket("É");
    let terminal = s.bg(&["ping", "-n", "120", "127.0.0.1"]);
    let program = s.json(&["get", &terminal])["pid"].as_u64().unwrap();
    let before = s.json(&["server", "status"]);
    assert!(before["holder"]["pid"].is_u64());

    write_socket("é");
    s.json(&["server", "restart"]);
    let after = s.json(&["server", "status"]);
    assert_ne!(before["pid"], after["pid"]);
    assert_eq!(before["holder"]["pid"], after["holder"]["pid"]);
    let state = s.json(&["get", &terminal]);
    assert_eq!(state["state"], "live", "{state}");
    assert_eq!(state["pid"].as_u64(), Some(program));
    assert!(alive(program));
}

#[test]
#[ignore = "requires the v0.1.22 Windows binary in HC_OLD_BIN"]
fn upgrade_from_v0_1_22_keeps_a_live_windows_terminal() {
    let old = std::env::var_os("HC_OLD_BIN").expect("set HC_OLD_BIN to the v0.1.22 Windows binary");
    let s = Session::new();
    let exe = installed(&s);
    std::fs::copy(old, &exe).unwrap();
    let version = hc_at(&s, &exe, &["--version"]);
    assert!(version.status.success() && String::from_utf8_lossy(&version.stdout).contains("0.1.22"), "{version:?}");
    let run = hc_at(&s, &exe, &["run", "--bg", "ping", "-n", "120", "127.0.0.1"]);
    assert!(run.status.success(), "{run:?}");
    let spawned: Value = serde_json::from_slice(&run.stdout).unwrap();
    let terminal = spawned["address"].as_str().unwrap();
    let program = s.json(&["get", terminal])["pid"].as_u64().unwrap();
    let before = s.json(&["server", "status"]);
    let holder = before["holder"]["pid"].as_u64().unwrap();
    let registry = s.root.join("state/herdr-core").join(&s.name).join("terminals.json");
    wait_until("v0.1.22 registry records the terminal without a holder PID map", || {
        std::fs::read(&registry).ok().and_then(|data| serde_json::from_slice::<Value>(&data).ok()).is_some_and(|reg| {
            reg.get("holder_pids").is_none()
                && reg["terminals"].as_object().is_some_and(|terms| {
                    terms.values().any(|term| term["pid"].as_u64() == Some(program) && term["holder"].is_string())
                })
        })
    });

    let new = release(&s.root.join("new"), "upgrade-from-v0.1.22");
    let update = hc_at(&s, &exe, &["update", "--from", new.to_str().unwrap()]);
    assert!(update.status.success(), "{update:?}");
    assert!(marked(&exe, "upgrade-from-v0.1.22"));
    assert_ne!(before["pid"], s.json(&["server", "status"])["pid"]);
    let after = s.json(&["get", terminal]);
    assert_eq!(after["state"], "live", "{after}");
    assert_eq!(after["pid"].as_u64(), Some(program));
    assert!(alive(program) && alive(holder));
}

#[test]
fn custom_pipes_with_the_same_stem_keep_both_sessions_across_restarts() {
    let sessions = [Session::new(), Session::new()];
    for (session, suffix) in sessions.iter().zip(["one", "two"]) {
        let socket = format!(r"\\.\pipe\hc-{}.{}", sessions[0].name, suffix);
        std::fs::create_dir_all(session.root.join("config/herdr-core")).unwrap();
        session.file("config/herdr-core/config.toml", &format!("socket = '{socket}'\n"));
        session.json(&["server", "start"]);
    }
    let terminals = sessions.each_ref().map(|session| {
        let terminal = session.bg(&["ping", "-n", "120", "127.0.0.1"]);
        let program = session.json(&["get", &terminal])["pid"].as_u64().unwrap();
        let holder = session.json(&["server", "status"])["holder"]["pid"].as_u64().unwrap();
        (terminal, program, holder)
    });
    assert_ne!(terminals[0].2, terminals[1].2);

    for restarting in &sessions {
        let before = restarting.json(&["server", "status"])["pid"].clone();
        restarting.json(&["server", "restart"]);
        assert_ne!(restarting.json(&["server", "status"])["pid"], before);
        for (session, (terminal, program, holder)) in sessions.iter().zip(&terminals) {
            let state = session.json(&["get", terminal]);
            assert_eq!(state["state"], "live", "{}: {state}", session.name);
            assert_eq!(state["pid"].as_u64(), Some(*program), "{}: {state}", session.name);
            assert!(alive(*program));
            let status = session.json(&["server", "status"]);
            assert_eq!(status["holder"]["pid"].as_u64(), Some(*holder), "{}: {status}", session.name);
        }
    }
}

#[test]
fn planned_restarts_preserve_the_environment_for_new_terminals() {
    let s = Session::new();
    let exe = installed(&s);
    let started = cmd_at(&exe, &s.name, &s.root)
        .env_remove("NO_COLOR")
        .env_remove("HC_UPDATER_ONLY")
        .env("HC_SESSION_VALUE", "original")
        .args(["server", "start"])
        .output()
        .unwrap();
    assert!(started.status.success(), "{}", String::from_utf8_lossy(&started.stderr));
    let probe =
        s.file("environment.ps1", r#"Write-Output "ENV:$env:NO_COLOR|$env:HC_SESSION_VALUE|$env:HC_UPDATER_ONLY""#);
    let new = release(&s.root.join("new"), "new-build");
    for args in [vec!["server", "restart"], vec!["update", "--from", new.to_str().unwrap()]] {
        let before = s.json(&["server", "status"])["pid"].clone();
        let out = cmd_at(&exe, &s.name, &s.root)
            .env("NO_COLOR", "1")
            .env("HC_SESSION_VALUE", "updater")
            .env("HC_UPDATER_ONLY", "leaked")
            .args(&args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        assert_ne!(s.json(&["server", "status"])["pid"], before);
        let (code, out) = s.out(&["run", "--timeout", "15", "powershell", "-NoProfile", "-File", &probe]);
        assert_eq!(code, 0, "{out}");
        assert!(out.contains("ENV:|original|"), "{args:?}: {out}");
        let (directory, prefix) = herdr_core::platform::endpoints(&s.root);
        let stream = herdr_core::platform::connect(&directory.join(format!("{prefix}{}.sock", s.name))).unwrap();
        let terminal = herdr_core::client::call(
            &stream,
            "terminal.run",
            json!({
                "argv": ["powershell", "-NoProfile", "-File", probe],
                "env": {"NO_COLOR": "1", "HC_SESSION_VALUE": "override"},
            }),
        )
        .unwrap();
        s.shows(terminal["address"].as_str().unwrap(), "ENV:1|override|");
    }
    s.json(&["server", "stop"]);
    let out = cmd_at(&exe, &s.name, &s.root)
        .env("NO_COLOR", "1")
        .env("HC_SESSION_VALUE", "fresh")
        .args(["server", "start"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let (_, out) = s.out(&["run", "--timeout", "15", "powershell", "-NoProfile", "-File", &probe]);
    assert!(out.contains("ENV:1|fresh|"), "a fresh start uses its caller's environment: {out}");
    let out = cmd_at(&exe, &s.name, &s.root).env_remove("NO_COLOR").args(["server", "restart"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let (_, out) = s.out(&["run", "--timeout", "15", "powershell", "-NoProfile", "-File", &probe]);
    assert!(out.contains("ENV:1|fresh|"), "an intentional NO_COLOR survives restart: {out}");
}

#[test]
fn fresh_restart_uses_the_callers_environment_and_keeps_running_programs() {
    let s = Session::new();
    let started = cmd(&s.name, &s.root)
        .env("NO_COLOR", "1")
        .env("HC_SESSION_VALUE", "dirty")
        .args(["server", "start"])
        .output()
        .unwrap();
    assert!(started.status.success(), "{}", String::from_utf8_lossy(&started.stderr));
    let t = s.bg(&["powershell", "-NoProfile", "-Command", "Start-Sleep -Seconds 100"]);
    let pid = s.json(&["get", &t])["pid"].clone();
    let out = cmd(&s.name, &s.root)
        .env_remove("NO_COLOR")
        .env("HC_SESSION_VALUE", "fresh")
        .args(["server", "restart", "--fresh"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(s.json(&["get", &t])["pid"], pid);
    let probe = s.file("fresh.ps1", r#"Write-Output "ENV:$env:NO_COLOR|$env:HC_SESSION_VALUE""#);
    let (code, out) = s.out(&["run", "--timeout", "15", "powershell", "-NoProfile", "-File", &probe]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("ENV:|fresh"), "{out}");
}

#[test]
fn a_copied_disks_restart_environment_does_not_replace_the_new_machines() {
    let s = Session::new();
    let machine = herdr_core::platform::machine_id().expect("Windows machine ID");
    let state = s.root.join("state/herdr-core").join(&s.name);
    std::fs::create_dir_all(&state).unwrap();
    let snapshot = json!({
        "machine_id": format!("other-{machine}"),
        "boot_id": null,
        "written_ms": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64,
        "vars": [(std::ffi::OsString::from("HC_SESSION_VALUE"), std::ffi::OsString::from("copied-machine"))],
    });
    std::fs::write(state.join("restart-env.json"), serde_json::to_vec(&snapshot).unwrap()).unwrap();
    let out = cmd(&s.name, &s.root).env("HC_SESSION_VALUE", "new-machine").args(["server", "start"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let (code, out) = s.out(&["run", "cmd", "/d", "/c", "echo %HC_SESSION_VALUE%"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("new-machine"), "{out}");
}

#[test]
fn a_core_started_from_cmd_keeps_its_environment_across_restart() {
    use std::os::windows::process::CommandExt;
    let s = Session::new();
    let mut launcher = Command::new("cmd");
    launcher.current_dir(&s.root);
    for (key, value) in cmd(&s.name, &s.root).get_envs() {
        match value {
            Some(value) => {
                launcher.env(key, value);
            }
            None => {
                launcher.env_remove(key);
            }
        }
    }
    // cd records cmd.exe's hidden =C: working-directory entry for the drive.
    let script = format!("cd /d \"{}\" && \"{BIN}\" server start", s.root.display());
    let out = launcher.env("HC_SESSION_VALUE", "saved-from-cmd").args(["/d", "/c"]).raw_arg(script).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let out = cmd(&s.name, &s.root).env("HC_SESSION_VALUE", "caller").args(["server", "restart"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let (code, out) = s.out(&["run", "cmd", "/d", "/c", "echo %HC_SESSION_VALUE%"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("saved-from-cmd"), "{out}");
}

#[test]
fn a_failed_environment_handoff_still_restarts_the_core() {
    let s = Session::new();
    let before = s.json(&["server", "start"])["pid"].clone();
    let blocked = s.root.join("state/herdr-core").join(&s.name).join("restart-env.json");
    std::fs::create_dir(&blocked).unwrap();
    let (code, _) = s.out(&["server", "restart"]);
    assert_eq!(code, 0);
    assert_ne!(s.json(&["server", "status"])["pid"], before);
    std::fs::remove_dir(blocked).unwrap();
}

#[test]
fn restart_and_a_core_crash_keep_terminals_and_stop_leaves_nothing() {
    let s = Session::new();
    let t = s.bg(&["ping", "-n", "120", "127.0.0.1"]);
    let program = s.json(&["get", &t])["pid"].as_u64().unwrap();
    let status = s.json(&["server", "status"]);
    let holder = status["holder"]["pid"].as_u64().unwrap();

    s.json(&["server", "restart"]);
    assert_eq!(s.json(&["get", &t])["state"], "live");

    let core = s.json(&["server", "status"])["pid"].as_u64().unwrap();
    Command::new("taskkill").args(["/F", "/PID", &core.to_string()]).output().unwrap();
    wait_until("core back", || !alive(core) && s.out(&["server", "status"]).0 == 0);
    let after = s.json(&["server", "status"]);
    assert_eq!(after["holder"]["pid"].as_u64(), Some(holder), "same holder: {after}");
    assert_eq!(s.json(&["get", &t])["state"], "live");

    let core = after["pid"].as_u64().unwrap();
    s.json(&["server", "stop"]);
    wait_until("nothing left", || ![program, holder, core].into_iter().any(alive));
}

#[test]
fn takeover_cancels_an_old_holder_pipe_stalled_under_conpty_output() {
    use herdr_core::{holder_proto as proto, platform};
    use std::io::Write;

    struct Holder(std::process::Child);
    impl Drop for Holder {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let s = Session::new();
    let (dir, prefix) = platform::endpoints(&s.root);
    let socket = dir.join(format!("{prefix}{}-raw.sock", s.name));
    let holder = cmd(&s.name, &s.root)
        .env("HC_HOLDER_GRACE_MS", "60000")
        .arg("hold")
        .arg("--socket")
        .arg(&socket)
        .spawn()
        .unwrap();
    let mut holder = Holder(holder);
    let hello = || {
        let mut conn = None;
        wait_until("holder listening", || {
            conn = platform::connect(&socket).ok();
            conn.is_some()
        });
        let mut conn = conn.unwrap();
        conn.write_all(&proto::json_frame(
            proto::HELLO,
            0,
            &proto::Hello { version: proto::VERSION, tail_offsets: true },
        ))
        .unwrap();
        let (kind, _, payload) = proto::read(&mut conn).unwrap().unwrap();
        assert_eq!(kind, proto::WELCOME);
        (conn, proto::parse::<proto::Welcome>(&payload).unwrap())
    };
    let (mut stuck, _) = hello();
    let started = s.root.join("flood-started");
    let flood = s.file(
        "stalled.ps1",
        r#"
param($started)
[IO.File]::WriteAllText($started, 'ready')
while ($true) { [Console]::WriteLine('x' * 120) }
"#,
    );
    let spawn = proto::Spawn {
        argv: ["powershell.exe", "-NoProfile", "-File", &flood, &started.to_string_lossy()]
            .into_iter()
            .map(str::to_string)
            .collect(),
        env: std::env::vars().collect(),
        cwd: s.root.to_string_lossy().into_owned(),
        cols: 120,
        rows: 24,
    };
    stuck.write_all(&proto::json_frame(proto::SPAWN, 1, &spawn)).unwrap();
    assert_eq!(proto::read(&mut stuck).unwrap().unwrap().0, proto::SPAWNED);
    wait_until("ConPTY flood started", || started.exists());
    std::thread::sleep(Duration::from_millis(250));
    stuck.write_all(&proto::json_frame(proto::GOODBYE, 0, &proto::Goodbye::Handover)).unwrap();

    let (mut next, welcome) = hello();
    assert_eq!(welcome.previous, "crash");
    assert_eq!(welcome.terminals.len(), 1);
    assert_eq!(proto::read(&mut next).unwrap().unwrap().0, proto::TAIL);
    assert_eq!(proto::read(&mut next).unwrap().unwrap().0, proto::OUTPUT);
    let program = welcome.terminals[0].pid as u64;
    next.write_all(&proto::json_frame(proto::GOODBYE, 0, &proto::Goodbye::Shutdown)).unwrap();
    wait_until("holder and program exit", || holder.0.try_wait().unwrap().is_some() && !alive(program));
}

#[test]
fn stopping_the_server_ends_a_flooded_conpty_and_its_holder() {
    let s = Session::new();
    let flood = s.file("flood.ps1", "while ($true) { [Console]::WriteLine('flood' * 20) }");
    let terminal = s.bg(&["powershell.exe", "-NoProfile", "-File", &flood]);
    s.shows(&terminal, "floodflood");
    let status = s.json(&["server", "status"]);
    let holder = status["holder"]["pid"].as_u64().unwrap();
    let core = status["pid"].as_u64().unwrap();
    let program = s.json(&["get", &terminal])["pid"].as_u64().unwrap();

    s.json(&["server", "stop"]);
    wait_until("core, holder and ConPTY program exit", || ![core, holder, program].into_iter().any(alive));
}
