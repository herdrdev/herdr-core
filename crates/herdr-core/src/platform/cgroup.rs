//! Separate terminal cgroups let systemd-oomd kill one terminal without killing the holder.

use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// A holder can only divide its cgroup if the core launched it with `Delegate=yes`.
pub const DELEGATED: &str = "HC_CGROUP_DELEGATED";

/// Where the holder itself runs once its cgroup is divided: a cgroup with children holds no processes.
const LEAF: &str = "holder";

/// The holder's service cgroup, once divided; None: programs start where the holder is.
static ROOT: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Divides the holder's cgroup when its core delegated it. Call once, before any program starts.
pub fn setup() {
    ROOT.get_or_init(|| {
        setup_holder_cgroup().unwrap_or_else(|e| {
            let _ = writeln!(io::stderr(), "holder: terminals share the holder's cgroup: {e}");
            None
        })
    });
}

fn setup_holder_cgroup() -> io::Result<Option<PathBuf>> {
    if std::env::var_os(DELEGATED).is_none() {
        return Ok(None);
    }
    let Some(root) = parse_v2_cgroup_path(&fs::read_to_string("/proc/self/cgroup")?) else { return Ok(None) };
    if !is_only_process(&fs::read_to_string(root.join("cgroup.procs"))?, std::process::id()) {
        return Ok(None);
    }
    let leaf = root.join(LEAF);
    ensure_cgroup(&leaf)?;
    fs::write(leaf.join("cgroup.procs"), "0")?;
    let wanted = controllers(&fs::read_to_string(root.join("cgroup.controllers"))?);
    if !wanted.is_empty() {
        // Missing controllers do not prevent per-terminal process isolation.
        if let Err(e) = fs::write(root.join("cgroup.subtree_control"), &wanted) {
            let _ = writeln!(io::stderr(), "holder: terminal cgroups without {wanted}: {e}");
        }
    }
    Ok(Some(root))
}

/// Where a program joins its terminal's group, opened before it forks.
pub struct Group(File);

pub fn prepare_terminal_group(name: &str) -> Option<Group> {
    let root = ROOT.get()?.as_ref()?;
    match open_group(&root.join(name)) {
        Ok(group) => Some(group),
        Err(e) => {
            log_fallback(name, e);
            None
        }
    }
}

fn open_group(dir: &Path) -> io::Result<Group> {
    ensure_cgroup(dir)?;
    let procs = fs::OpenOptions::new().write(true).open(dir.join("cgroup.procs"))?;
    Ok(Group(procs))
}

fn log_fallback(name: &str, error: io::Error) {
    let _ = writeln!(io::stderr(), "holder: {name} stays in the holder's cgroup: {error}");
}

impl Group {
    /// Moves the child into its group or reports the error without blocking or aborting exec.
    pub fn join(&self, report_to: RawFd) {
        if unsafe { libc::write(self.0.as_raw_fd(), b"0".as_ptr().cast(), 1) } < 0 {
            let errno = io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO).to_ne_bytes();
            unsafe {
                libc::send(report_to, errno.as_ptr().cast(), errno.len(), libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL)
            };
        }
    }
}

pub fn report_join_error(name: &str, report_from: RawFd) {
    let mut errno = [0; size_of::<libc::c_int>()];
    let n = unsafe { libc::recv(report_from, errno.as_mut_ptr().cast(), errno.len(), libc::MSG_DONTWAIT) };
    if n == errno.len() as isize {
        log_fallback(name, io::Error::from_raw_os_error(libc::c_int::from_ne_bytes(errno)));
    }
}

pub fn remove_empty_terminal_groups() {
    let Some(Some(root)) = ROOT.get() else { return };
    for dir in fs::read_dir(root).into_iter().flatten().flatten() {
        if dir.file_name().to_str().is_some_and(crate::terminals::id_shaped)
            && dir.file_type().is_ok_and(|t| t.is_dir())
        {
            let _ = fs::remove_dir(dir.path()); // EBUSY while anything runs in it
        }
    }
}

/// Most of `memory.current` one request moves out, so waking never waits for a big program's rest.
const RECLAIM_STEP: u64 = 4 << 20;
/// A program too big (or a disk too slow) for this keeps the rest in RAM.
const RECLAIM_TIME: Duration = Duration::from_secs(30);

/// Asks the kernel to stop every process of terminal `name`, whose program is `pid`.
/// It does so a moment later: `frozen` says when.
pub fn freeze(name: &str, pid: u32) -> io::Result<()> {
    let dir = terminal_group(name)?;
    // It may have fallen back to the holder's group, or left for one of its own.
    let own = parse_v2_cgroup_path(&fs::read_to_string(format!("/proc/{pid}/cgroup"))?);
    if !own.is_some_and(|own| own.starts_with(&dir)) {
        return Err(io::Error::other("its program does not run in the terminal's own cgroup"));
    }
    if !dir.join("memory.reclaim").exists() {
        return Err(io::Error::other("moving memory out of RAM needs Linux 5.19 with the memory controller"));
    }
    fs::write(dir.join("cgroup.freeze"), "1")
}

pub fn thaw(name: &str) -> io::Result<()> {
    fs::write(terminal_group(name)?.join("cgroup.freeze"), "0")
}

/// Lets the terminal that `pid` runs in go on after its holder died asleep.
pub fn thaw_abandoned(pid: i32) {
    let own = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok().and_then(|own| parse_v2_cgroup_path(&own));
    if let Some(group) = own.as_deref().and_then(holders_terminal_group) {
        let _ = fs::write(group.join("cgroup.freeze"), "0");
    }
}

/// The terminal's cgroup `dir` is in, if a holder's service made one.
fn holders_terminal_group(dir: &Path) -> Option<&Path> {
    let holds = |d: &Path| d.file_name().is_some_and(|n| n.to_string_lossy().starts_with("hc-hold-"));
    dir.ancestors().find(|d| d.parent().is_some_and(holds))
}

/// Whether every process of terminal `name` has stopped.
pub fn frozen(name: &str) -> io::Result<bool> {
    let events = fs::read_to_string(terminal_group(name)?.join("cgroup.events"))?;
    Ok(events.lines().any(|l| l == "frozen 1"))
}

/// Moves terminal `name`'s memory to swap, or drops what can be read back from its
/// files, while `go_on` says so. Returns the bytes in RAM before and after: without
/// swap to move it to, most stays.
pub fn reclaim(name: &str, go_on: impl Fn() -> bool) -> io::Result<(u64, u64)> {
    let dir = terminal_group(name)?;
    let in_ram = || fs::read_to_string(dir.join("memory.current"))?.trim().parse().map_err(io::Error::other);
    let deadline = Instant::now() + RECLAIM_TIME;
    let before: u64 = in_ram()?;
    let mut now = before;
    while now > 0 && Instant::now() < deadline && go_on() {
        let moved = fs::write(dir.join("memory.reclaim"), now.min(RECLAIM_STEP).to_string());
        let left = in_ram()?;
        match moved {
            Ok(()) => {}
            // The kernel moved less than asked: go on only while that still helps.
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && left < now => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) => return Err(e),
        }
        now = left;
    }
    Ok((before, in_ram()?))
}

fn terminal_group(name: &str) -> io::Result<PathBuf> {
    let root = ROOT.get().and_then(Option::as_ref);
    root.map(|root| root.join(name)).ok_or_else(|| {
        io::Error::other("sleeping needs each terminal in its own cgroup: cgroup v2 and a systemd user manager")
    })
}

fn ensure_cgroup(dir: &Path) -> io::Result<()> {
    match fs::create_dir(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => {
            Err(io::Error::new(e.kind(), format!("{}: {e}", dir.display())))
        }
        _ => Ok(()),
    }
}

/// The cgroup in `/proc/self/cgroup` on pure v2 only: systemd-oomd ignores hybrid setups.
fn parse_v2_cgroup_path(proc_self_cgroup: &str) -> Option<PathBuf> {
    let mut lines = proc_self_cgroup.lines();
    let path = lines.next()?.strip_prefix("0::")?.trim();
    if lines.next().is_some() {
        return None;
    }
    let path = path.strip_prefix('/')?;
    (!path.is_empty() && !path.split('/').any(|p| p == "..")).then(|| Path::new("/sys/fs/cgroup").join(path))
}

fn is_only_process(procs: &str, pid: u32) -> bool {
    let mut lines = procs.split_whitespace();
    lines.next() == Some(&pid.to_string()) && lines.next().is_none()
}

/// The controllers terminal groups get, of those the parent offers: `+memory +pids`.
fn controllers(available: &str) -> String {
    let wanted = available.split_whitespace().filter(|c| matches!(*c, "memory" | "pids"));
    wanted.map(|c| format!("+{c}")).collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    #[test]
    fn only_a_holders_terminal_is_thawed_for_it() {
        let hold = Path::new("/sys/fs/cgroup/app.slice/hc-hold-1.service");
        assert_eq!(super::holders_terminal_group(&hold.join("t7/nested")), Some(&*hold.join("t7")));
        for other in [hold, Path::new("/sys/fs/cgroup/app.slice/docker-1.scope/init")] {
            assert_eq!(super::holders_terminal_group(other), None);
        }
    }

    #[test]
    fn only_a_pure_v2_cgroup_path_counts() {
        let service = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/hc-hold-1.service\n";
        assert_eq!(
            super::parse_v2_cgroup_path(service).as_deref(),
            Some(Path::new("/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service/app.slice/hc-hold-1.service"))
        );
        let hybrid = "12:memory:/user.slice\n1:name=systemd:/x\n0::/x/hc-hold-1.service\n";
        for none in [hybrid, "12:memory:/user.slice\n", "0::/\n", "0::/a/../b\n", "", "0::relative\n"] {
            assert_eq!(super::parse_v2_cgroup_path(none), None, "{none:?}");
        }
    }

    #[test]
    fn only_a_holder_alone_in_its_cgroup_divides_it() {
        assert!(super::is_only_process("42\n", 42));
        assert!(!super::is_only_process("41\n42\n", 42), "shared with its core");
        assert!(!super::is_only_process("41\n", 42));
        assert!(!super::is_only_process("", 42));
    }

    #[test]
    fn terminal_groups_get_memory_and_pids_when_offered() {
        assert_eq!(super::controllers("cpuset cpu io memory hugetlb pids rdma misc\n"), "+memory +pids");
        assert_eq!(super::controllers("cpu pids"), "+pids");
        assert_eq!(super::controllers(""), "");
    }
}
