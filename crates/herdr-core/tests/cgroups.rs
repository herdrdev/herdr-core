//! One cgroup per terminal under a holder that systemd runs as its own
//! service (#189): the kernel and systemd-oomd can then act on one terminal
//! instead of every terminal in the holder.
#![cfg(target_os = "linux")]

mod common;
#[path = "../src/platform/systemd/shutdown_guard.rs"]
mod shutdown_guard;

use common::*;
use std::path::PathBuf;
use std::time::{Duration, Instant};

struct Guard(std::process::Command);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.status();
    }
}

fn systemd_session() -> Session {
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
    s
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
    let _guard; // Drop after the session, which still uses the service.
    let s = systemd_session();
    let log = s.root.join("state/herdr-core/test/core.log");
    let mut stop = s.program("systemctl");
    stop.args(["--user", "stop", &shutdown_guard::shutdown_guard(&log)]);
    _guard = Guard(stop);
    let program = ["python3", "-I", "-c", "b = bytearray(16 << 20); import time; time.sleep(60)"];
    let (a, b) = (run(&s, &program), run(&s, &program));
    let (pa, pb) = (get(&s, &a)["pid"].as_u64().unwrap(), get(&s, &b)["pid"].as_u64().unwrap());
    let (ga, gb) = (cgroup(pa), cgroup(pb));

    // Each terminal has a group named after its address, side by side under the holder's service.
    assert_eq!(name(&ga), a, "{ga:?}");
    assert_eq!(name(&gb), b, "{gb:?}");
    let service = ga.parent().unwrap().to_path_buf();
    assert_eq!(gb.parent().unwrap(), service);
    assert!(name(&service).starts_with("hc-hold-") && name(&service).ends_with(".service"), "{service:?}");
    // The holder sits in a leaf of its own: a cgroup with children can't hold processes.
    let holder = std::fs::read_to_string(service.join("holder/cgroup.procs")).unwrap();
    assert_eq!(holder.lines().count(), 1, "only the holder: {holder:?}");
    assert!(std::fs::read_to_string(service.join("cgroup.procs")).unwrap().trim().is_empty());

    // Memory is charged to the terminal from its first byte, not to the holder.
    let deadline = Instant::now() + Duration::from_secs(10);
    let charged =
        |g: &PathBuf| std::fs::read_to_string(g.join("memory.current")).unwrap().trim().parse::<u64>().unwrap();
    while charged(&ga) < 16 << 20 {
        assert!(Instant::now() < deadline, "{a} charged {} bytes", charged(&ga));
        std::thread::sleep(Duration::from_millis(50));
    }

    let control = service.join(".control");
    std::fs::create_dir(&control).unwrap();

    // An ended terminal leaves no group behind.
    assert!(s.hc(&["kill", &a]).status.success());
    wait_until("terminal finished", || get(&s, &a)["state"] == "finished");
    assert!(!ga.exists(), "{ga:?} still there after {a} ended");
    assert!(gb.exists(), "{b} keeps its group");
    assert!(control.is_dir(), "systemd's group survives terminal cleanup");
}
