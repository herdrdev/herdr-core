#![cfg(target_os = "linux")]

mod common;
#[path = "../src/platform/systemd/shutdown_guard.rs"]
mod shutdown_guard;

use common::framed::Framed;
use common::*;
use herdr_core::holder_proto as proto;
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

struct Guard(std::process::Command);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.status();
    }
}

fn systemd_session() -> (Guard, Session) {
    let uid = unsafe { libc::getuid() };
    let run = format!("/run/user/{uid}");
    assert!(PathBuf::from(&run).join("systemd/private").exists(), "no systemd user manager at {run}");
    let linger = std::process::Command::new("loginctl")
        .env_remove("DBUS_SYSTEM_BUS_ADDRESS")
        .args(["show-user", &uid.to_string(), "-p", "Linger", "--value"])
        .output()
        .unwrap();
    assert!(
        linger.status.success() && linger.stdout.trim_ascii() == b"yes",
        "systemd lingering must already be enabled for the test account"
    );
    let mut s = Session::new();
    s.env.extend([
        ("XDG_RUNTIME_DIR".into(), run),
        ("HC_SOCKET".into(), s.root.join("core.sock").display().to_string()),
    ]);
    let log = s.root.join("state/herdr-core/test/core.log");
    let mut stop = s.program("systemctl");
    stop.args(["--user", "stop", &shutdown_guard::shutdown_guard(&log)]);
    (Guard(stop), s)
}

/// The cgroup a process is in, as a path under /sys/fs/cgroup.
fn cgroup(pid: u64) -> PathBuf {
    let own = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
    let path = own.lines().find_map(|l| l.strip_prefix("0::")).expect("a cgroup v2 path");
    PathBuf::from("/sys/fs/cgroup").join(path.trim_start_matches('/'))
}

fn name(dir: &std::path::Path) -> String {
    dir.file_name().unwrap().to_string_lossy().into_owned()
}

#[test]
#[ignore = "needs cgroup v2 and a systemd user manager with lingering already enabled"]
fn each_terminal_gets_its_own_cgroup_under_the_holder_service() {
    let (_guard, s) = systemd_session();
    let a = run(&s, &["python3", "-I", "-c", "b = bytearray(16 << 20); import time; time.sleep(60)"]);
    let pid_file = s.root.join("child.pid");
    let b = run(&s, &["sh", "-c", "sleep 60 & echo $! > \"$1\"; wait", "sh", pid_file.to_str().unwrap()]);
    let (pa, pb) = (get(&s, &a)["pid"].as_u64().unwrap(), get(&s, &b)["pid"].as_u64().unwrap());
    let (ga, gb) = (cgroup(pa), cgroup(pb));

    assert_eq!(name(&ga), a, "{ga:?}");
    assert_eq!(name(&gb), b, "{gb:?}");
    wait_until("the terminal starts a child", || fs::read_to_string(&pid_file).is_ok_and(|s| s.ends_with('\n')));
    let child_pid = fs::read_to_string(pid_file).unwrap().trim().parse().unwrap();
    assert_eq!(cgroup(child_pid), gb);
    let service = ga.parent().unwrap().to_path_buf();
    assert_eq!(gb.parent().unwrap(), service);
    assert!(name(&service).starts_with("hc-hold-") && name(&service).ends_with(".service"), "{service:?}");
    let holder = std::fs::read_to_string(service.join("holder/cgroup.procs")).unwrap();
    assert_eq!(holder.lines().count(), 1, "only the holder: {holder:?}");
    assert!(std::fs::read_to_string(service.join("cgroup.procs")).unwrap().trim().is_empty());

    let deadline = Instant::now() + Duration::from_secs(10);
    let charged =
        |g: &PathBuf| std::fs::read_to_string(g.join("memory.current")).unwrap().trim().parse::<u64>().unwrap();
    while charged(&ga) < 16 << 20 {
        assert!(Instant::now() < deadline, "{a} charged {} bytes", charged(&ga));
        std::thread::sleep(Duration::from_millis(50));
    }

    let control = service.join(".control");
    std::fs::create_dir(&control).unwrap();

    assert!(s.hc(&["kill", &a]).status.success());
    wait_until("terminal finished", || get(&s, &a)["state"] == "finished");
    assert!(!ga.exists(), "{ga:?} still there after {a} ended");
    assert!(gb.exists(), "{b} keeps its group");
    assert!(control.is_dir(), "systemd's group survives terminal cleanup");
}

#[test]
#[ignore = "needs cgroup v2 and a systemd user manager with lingering already enabled"]
fn terminal_starts_when_its_cgroup_cannot_be_created() {
    let (_guard, s) = systemd_session();
    let a = run(&s, &["sleep", "60"]);
    let ga = cgroup(get(&s, &a)["pid"].as_u64().unwrap());
    assert_eq!(name(&ga), a, "{ga:?}");
    let service = ga.parent().unwrap();
    let limit = service.join("cgroup.max.descendants");

    fs::write(&limit, "0").unwrap();
    let b = run(&s, &["sleep", "60"]);
    assert_eq!(cgroup(get(&s, &b)["pid"].as_u64().unwrap()), service.join("holder"));

    fs::write(&limit, "max").unwrap();
    let c = run(&s, &["sleep", "60"]);
    assert_eq!(cgroup(get(&s, &c)["pid"].as_u64().unwrap()), service.join(&c));
    assert!(ga.exists(), "{a} keeps its group");
}

#[test]
#[ignore = "needs cgroup v2 and a non-root systemd user manager with lingering already enabled"]
fn terminal_starts_when_it_cannot_join_its_cgroup() {
    let (_guard, s) = systemd_session();
    let a = run(&s, &["sleep", "60"]);
    let ga = cgroup(get(&s, &a)["pid"].as_u64().unwrap());
    assert_eq!(name(&ga), a, "{ga:?}");
    let service = ga.parent().unwrap();
    let procs = service.join("cgroup.procs");
    let perms = fs::metadata(&procs).unwrap().permissions();
    // Migration checks write access at the common ancestor, not just the destination.
    fs::set_permissions(&procs, fs::Permissions::from_mode(perms.mode() & !0o222)).unwrap();
    let b = run(&s, &["sleep", "60"]);
    fs::set_permissions(&procs, perms).unwrap();
    assert_eq!(cgroup(get(&s, &b)["pid"].as_u64().unwrap()), service.join("holder"));
    let unused = service.join(&b);
    assert!(unused.is_dir(), "the destination was created");
    let (_, refused) = s.err(&["sleep", &b]); // stopping the group would stop nothing
    assert_eq!(refused["error"]["kind"], "unavailable", "{refused}");
    assert!(get(&s, &b).get("asleep").is_none());

    assert!(s.hc(&["kill", &b]).status.success());
    wait_until("fallback terminal finished", || get(&s, &b)["state"] == "finished");
    assert!(!unused.exists(), "the unused cgroup was not swept");
    assert_eq!(cgroup(get(&s, &a)["pid"].as_u64().unwrap()), ga);
}

/// Touches `mb` MB, then answers each line it reads.
fn holding(mb: u32) -> String {
    format!(
        "import sys\nb = bytearray({mb} << 20)\nfor i in range(0, len(b), 4096): b[i] = 1\n\
         print('ready', flush=True)\nfor l in sys.stdin: print('got', l.strip(), sum(b[::4096]), flush=True)"
    )
}

fn swap_free_mb() -> u64 {
    let meminfo = fs::read_to_string("/proc/meminfo").unwrap();
    let kb = meminfo.lines().find_map(|l| l.strip_prefix("SwapFree:")).unwrap().trim();
    kb.trim_end_matches(" kB").parse::<u64>().unwrap() / 1024
}

#[test]
#[ignore = "needs cgroup v2 and a systemd user manager with lingering already enabled"]
fn a_sleeping_terminal_leaves_ram_and_goes_on_where_it_was_when_used() {
    let (_guard, s) = systemd_session();
    let t = run(&s, &["python3", "-I", "-c", &holding(64)]);
    wait_until("it holds its memory", || text(&s, &t).contains("ready"));
    let mut events = Framed::open_at(&s.root.join("core.sock"));
    events.call("events.subscribe", json!({"terminal": t}));
    let mut asleep_event = || loop {
        let (channel, _, payload) = events.read(Duration::from_secs(10)).expect("an event");
        let event: Value = serde_json::from_slice(&payload).unwrap_or_default();
        if channel != 0 && event["params"]["type"] == "sleep" {
            break event["params"]["data"]["asleep"].clone();
        }
    };

    let slept = s.json(&["sleep", &t]);
    assert_eq!(slept["asleep"], true, "{slept}");
    let (before, after) = (slept["ram_before"].as_u64().unwrap(), slept["ram_after"].as_u64().unwrap());
    assert!(before >= 64 << 20, "{slept}");
    if swap_free_mb() > 128 {
        assert!(after < before / 4, "most of it left RAM: {slept}");
    }
    assert_eq!(get(&s, &t)["asleep"], true);
    assert_eq!(asleep_event(), true);
    assert!(text(&s, &t).contains("ready"), "still readable, and reading doesn't wake it");
    assert_eq!(get(&s, &t)["asleep"], true);

    // A new core finds it asleep; typing wakes it with its memory intact.
    s.json(&["server", "restart"]);
    assert_eq!(get(&s, &t)["asleep"], true);
    s.hc(&["keys", &t, "h", "i", "enter"]);
    wait_until("it answers", || text(&s, &t).contains(&format!("got hi {}", 64 << 8)));
    wait_until("it is awake", || get(&s, &t).get("asleep").is_none());

    assert_eq!(s.json(&["sleep", &t])["asleep"], true);
    assert_eq!(s.json(&["ls"])["terminals"][0]["asleep"], true);
    let table = String::from_utf8(s.hc(&["ls", "--table"]).stdout).unwrap();
    assert!(table.contains("running, asleep"), "{table}");
    // A wake that fails says so.
    let freeze = cgroup(get(&s, &t)["pid"].as_u64().unwrap()).join("cgroup.freeze");
    fs::set_permissions(&freeze, fs::Permissions::from_mode(0o444)).unwrap();
    let (_, refused) = s.err(&["wake", &t]);
    assert!(refused["error"]["message"].as_str().unwrap().contains("still asleep"), "{refused}");
    fs::set_permissions(&freeze, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(s.json(&["wake", &t])["asleep"], false);
    assert!(get(&s, &t).get("asleep").is_none());

    // An older core couldn't wake it: its holder does when one takes over.
    assert_eq!(s.json(&["sleep", &t])["asleep"], true);
    assert_eq!(fs::read_to_string(&freeze).unwrap().trim(), "1");
    let mut sockets = fs::read_dir(&s.root).unwrap().map(|f| f.unwrap().path());
    let holder = sockets.find(|p| p.to_string_lossy().contains(".holder.")).expect("its holder's socket");
    let (mut older, _) = common::holder::raw_hello_mode(&holder, false);
    assert_eq!(fs::read_to_string(&freeze).unwrap().trim(), "0");
    common::holder::raw_send(&mut older, proto::json_frame(proto::GOODBYE, 0, &proto::Goodbye::Shutdown));
    while !matches!(proto::read(&mut older), Ok(Some((proto::BYE, ..))) | Ok(None) | Err(_)) {}
}

#[test]
#[ignore = "needs cgroup v2 and a systemd user manager with lingering already enabled"]
fn typing_while_a_terminal_falls_asleep_is_never_lost() {
    let (_guard, s) = systemd_session();
    let t = run(&s, &["python3", "-I", "-c", &holding(64)]);
    wait_until("it holds its memory", || text(&s, &t).contains("ready"));
    for n in 0..12 {
        std::thread::scope(|scope| {
            scope.spawn(|| s.hc(&["sleep", &t])); // wins or loses: both are fine
            std::thread::sleep(Duration::from_millis(n * 7));
            assert!(s.hc(&["send", &t, &format!("line{n}")]).status.success());
        });
        wait_until("it answers", || text(&s, &t).contains(&format!("got line{n} ")));
    }
}

#[test]
#[ignore = "needs cgroup v2 and a systemd user manager with lingering already enabled"]
fn nothing_stays_stopped_when_a_sleeping_terminal_ends() {
    let (_guard, s) = systemd_session();
    let said = s.root.join("said");
    // A background job that beats until its file is gone, under a program that answers a hangup.
    let start = |name: &str| {
        let beat = s.root.join(name);
        fs::write(&beat, "").unwrap();
        let program = "setsid sh -c 'while [ -e \"$1\" ]; do echo >> \"$1\"; sleep 0.1; done' sh \"$1\" & \
                       trap 'echo bye > \"$2\"; exit' HUP; while :; do sleep 0.1; done";
        let t = run(&s, &["sh", "-c", program, "sh", beat.to_str().unwrap(), said.to_str().unwrap()]);
        wait_until("its background job runs", || beats(&beat) > 0);
        assert_eq!(s.json(&["sleep", &t])["asleep"], true);
        let seen = beats(&beat);
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(beats(&beat), seen, "stopped while asleep");
        (t, beat, seen)
    };
    let goes_on = |beat: &PathBuf, seen: usize| {
        wait_until("its background job goes on", || beats(beat) > seen);
        fs::rename(beat, beat.with_extension("over")).unwrap(); // its file is gone: it ends
    };

    // Its program dies alone (the kernel, out of memory): what it left running goes on.
    let (t, beat, seen) = start("killed");
    unsafe { libc::kill(get(&s, &t)["pid"].as_i64().unwrap() as i32, libc::SIGKILL) };
    wait_until("it finished", || get(&s, &t)["state"] == "finished");
    assert!(get(&s, &t).get("asleep").is_none());
    goes_on(&beat, seen);

    // Ending it lets its program act on the hangup.
    let (t, beat, seen) = start("ended");
    s.json(&["kill", &t]);
    assert_eq!(fs::read_to_string(&said).unwrap(), "bye\n");
    goes_on(&beat, seen);

    let (_, beat, seen) = start("stopped");
    s.json(&["server", "stop"]);
    goes_on(&beat, seen);
}

#[test]
#[ignore = "needs cgroup v2 and a systemd user manager with lingering already enabled"]
fn a_program_that_dies_while_falling_asleep_is_not_asleep() {
    let (_guard, s) = systemd_session();
    let t =
        run(&s, &["python3", "-c", "import time; b = b'x' * (200 << 20); print('ready', flush=True); time.sleep(99)"]);
    wait_until("it holds its memory", || text(&s, &t).contains("ready"));
    let pid = get(&s, &t)["pid"].as_u64().unwrap();
    let events = cgroup(pid).join("cgroup.events");
    std::thread::scope(|scope| {
        let sleep = scope.spawn(|| s.hc(&["sleep", &t]));
        wait_until("it stopped", || fs::read_to_string(&events).unwrap().contains("frozen 1"));
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        sleep.join().unwrap(); // it may have been asleep for a moment before it died
    });
    wait_until("it finished", || get(&s, &t)["state"] == "finished");
    assert!(get(&s, &t).get("asleep").is_none());
}

fn beats(file: &PathBuf) -> usize {
    fs::read(file).map_or(0, |b| b.len())
}

#[test]
fn a_terminal_without_its_own_cgroup_cannot_sleep_and_says_why() {
    let s = Session::new(); // no systemd: the holder can't divide its cgroup
    let t = run(&s, &["sh", "-c", "read x; echo got $x"]);
    let (_, refused) = s.err(&["sleep", &t]);
    assert_eq!(refused["error"]["kind"], "unavailable", "{refused}");
    assert!(refused["error"]["message"].as_str().unwrap().contains("its own cgroup"), "{refused}");
    s.hc(&["keys", &t, "o", "k", "enter"]);
    wait_until("it still answers", || text(&s, &t).contains("got ok"));
}

#[test]
fn a_working_terminal_or_the_callers_own_is_not_put_to_sleep() {
    let s = Session::new();
    let agent = executable(&s, &format!("#!/bin/sh\n{}", script(&s, "r state=working; sleep 100")));
    let t = run(&s, &[&agent]);
    wait_until("it works", || get(&s, &t)["status"]["state"] == "working");
    let (_, refused) = s.err(&["sleep", &t]);
    assert!(refused["error"]["message"].as_str().unwrap().contains("is working"), "{refused}");

    let said = s.root.join("said");
    let own = format!("{} sleep $HC_TERMINAL_ID 2> {}", s.bin.display(), said.display());
    run(&s, &["sh", "-c", &own]);
    wait_until("its own is refused", || fs::read_to_string(&said).is_ok_and(|e| e.contains("itself")));
}

/// A detached job that dropped its environment outlives its holder; it must not stay stopped.
#[test]
#[ignore = "requires a delegated cgroup v2 user manager"]
fn a_job_left_by_a_killed_holder_does_not_stay_stopped() {
    let (_stop, s) = systemd_session();
    let (pid, ended) = (s.root.join("pid"), s.root.join("ended"));
    let job = "echo $$ > \"$0\"; while :; do sleep 0.1; done";
    let script = format!(
        "trap 'echo bye > {}; exit' HUP; (env -i PATH=$PATH setsid sh -c '{job}' {} &); while :; do sleep 0.1; done",
        ended.display(),
        pid.display()
    );
    let t = run(&s, &["sh", "-c", &script]);
    wait_until("its job runs", || fs::read_to_string(&pid).is_ok_and(|p| p.ends_with('\n')));
    let job: i32 = fs::read_to_string(&pid).unwrap().trim().parse().unwrap();
    let group = cgroup(job as u64);
    assert_eq!(s.json(&["sleep", &t])["asleep"], true);
    let holder = fs::read_to_string(group.parent().unwrap().join("holder/cgroup.procs")).unwrap();
    unsafe { libc::kill(holder.trim().parse().unwrap(), libc::SIGKILL) };
    let frozen = || fs::read_to_string(group.join("cgroup.events")).unwrap().contains("frozen 1");
    wait_until("its job goes on", || !frozen());
    unsafe { libc::kill(job, libc::SIGKILL) };
    wait_until("its program ended by itself", || ended.exists());
}
