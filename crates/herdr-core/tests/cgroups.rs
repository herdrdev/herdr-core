#![cfg(target_os = "linux")]

mod common;
#[path = "../src/platform/systemd/shutdown_guard.rs"]
mod shutdown_guard;

use common::*;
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

    assert!(s.hc(&["kill", &b]).status.success());
    wait_until("fallback terminal finished", || get(&s, &b)["state"] == "finished");
    assert!(!unused.exists(), "the unused cgroup was not swept");
    assert_eq!(cgroup(get(&s, &a)["pid"].as_u64().unwrap()), ga);
}
