//! Separate terminal cgroups let systemd-oomd kill one terminal without killing the holder.

use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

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
