//! One cgroup per terminal under a holder that systemd runs as its own
//! service (#189): the kernel and systemd-oomd can then act on one terminal
//! instead of every terminal in the holder.
#![cfg(target_os = "linux")]

mod common;
use common::*;
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn shutdown_guards() -> Vec<String> {
    let out = std::process::Command::new("systemctl")
        .args(["--user", "list-units", "--all", "--plain", "--no-legend", "hc-shutdown-*"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.split_whitespace().next().map(String::from)).collect()
}

/// Stops the shutdown guard the session's core made, once the session is gone.
struct Guards(Vec<String>);

impl Drop for Guards {
    fn drop(&mut self) {
        let new: Vec<String> = shutdown_guards().into_iter().filter(|g| !self.0.contains(g)).collect();
        if !new.is_empty() {
            let _ = std::process::Command::new("systemctl").args(["--user", "stop"]).args(&new).status();
        }
    }
}

/// A session whose core and holder start as real systemd user services:
/// the user's own runtime dir, with its own HC_SESSION so nothing else is touched.
fn systemd_session() -> Session {
    let mut s = Session::new();
    let run = format!("/run/user/{}", unsafe { libc::getuid() });
    assert!(PathBuf::from(&run).join("systemd/private").exists(), "no systemd user manager at {run}");
    s.env.push(("XDG_RUNTIME_DIR".into(), run));
    s.env.push(("HC_SESSION".into(), format!("cg{}", std::process::id())));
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
#[ignore = "needs cgroup v2 and a systemd user manager: starts real hc-serve/hc-hold user services"]
fn each_terminal_gets_its_own_cgroup_under_the_holder_service() {
    let _guards = Guards(shutdown_guards()); // dropped after the session
    let s = systemd_session();
    let program = "python3 -I -c 'b = bytearray(16 << 20); import time; time.sleep(60)'";
    let (a, b) = (run(&s, &["sh", "-c", program]), run(&s, &["sh", "-c", program]));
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

    // An ended terminal leaves no group behind.
    s.hc(&["kill", &a]);
    let deadline = Instant::now() + Duration::from_secs(10);
    while ga.exists() {
        assert!(Instant::now() < deadline, "{ga:?} still there after {a} ended");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(gb.exists(), "{b} keeps its group");
}
