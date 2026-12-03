//! One cgroup per terminal (#189). systemd starts a holder as its own service
//! with `Delegate=yes`; that holder moves into a `holder` leaf and starts each
//! program in a group named after its terminal, so the kernel and systemd-oomd
//! can see, limit or end one terminal instead of all of them.
//!
//! A holder divides its cgroup only if its core set [`DELEGATED`] and it is the only
//! process there; otherwise programs start in the holder's own cgroup.

use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The binary alone can't tell delegation: an older core can start this holder without it.
pub const DELEGATED: &str = "HC_CGROUP_DELEGATED";

/// Where the holder itself runs once its cgroup is divided: a cgroup with children holds no processes.
const LEAF: &str = "holder";

/// The holder's service cgroup, once divided; None: programs start where the holder is.
static ROOT: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Divides the holder's cgroup when its core delegated it. Call once, before any program starts.
pub fn setup() {
    ROOT.get_or_init(|| {
        divide().unwrap_or_else(|e| {
            eprintln!("holder: terminals share the holder's cgroup: {e}");
            None
        })
    });
}

fn divide() -> io::Result<Option<PathBuf>> {
    if std::env::var_os(DELEGATED).is_none() {
        return Ok(None);
    }
    let Some(root) = own(&fs::read_to_string("/proc/self/cgroup")?) else { return Ok(None) };
    if !alone(&fs::read_to_string(root.join("cgroup.procs"))?, std::process::id()) {
        return Ok(None);
    }
    let leaf = root.join(LEAF);
    make(&leaf)?;
    fs::write(leaf.join("cgroup.procs"), "0")?;
    let wanted = controllers(&fs::read_to_string(root.join("cgroup.controllers"))?);
    if !wanted.is_empty() {
        // Without them terminals still get their own groups; they just can't be limited.
        if let Err(e) = fs::write(root.join("cgroup.subtree_control"), &wanted) {
            eprintln!("holder: terminal cgroups without {wanted}: {e}");
        }
    }
    Ok(Some(root))
}

/// Where a program joins its terminal's group, opened before it forks.
pub struct Group(File);

/// Makes `name`'s group. None: this holder doesn't divide its cgroup, or it couldn't.
pub fn group(name: &str) -> Option<Group> {
    let dir = ROOT.get()?.as_ref()?.join(name);
    match make(&dir).and_then(|()| fs::OpenOptions::new().write(true).open(dir.join("cgroup.procs"))) {
        Ok(procs) => Some(Group(procs)),
        Err(e) => {
            eprintln!("holder: {name} starts in the holder's cgroup: {e}");
            let _ = fs::remove_dir(&dir);
            None
        }
    }
}

impl Group {
    /// Moves the calling process into the group. Async-signal-safe, for between fork and exec;
    /// a failure leaves the program where it was, as it would start without groups.
    pub fn join(&self) {
        unsafe { libc::write(self.0.as_raw_fd(), b"0".as_ptr().cast(), 1) };
    }
}

/// Removes every empty terminal group, late ones too; callers serialize it with `group()` and its spawn.
pub fn sweep() {
    let Some(Some(root)) = ROOT.get() else { return };
    for dir in fs::read_dir(root).into_iter().flatten().flatten() {
        if dir.file_name() != LEAF && dir.file_type().is_ok_and(|t| t.is_dir()) {
            let _ = fs::remove_dir(dir.path()); // EBUSY while anything runs in it
        }
    }
}

/// Creates the cgroup `dir`, or finds it left from before; an error names it.
fn make(dir: &Path) -> io::Result<()> {
    match fs::create_dir(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => {
            Err(io::Error::new(e.kind(), format!("{}: {e}", dir.display())))
        }
        _ => Ok(()),
    }
}

/// The cgroup in `/proc/self/cgroup` on pure v2 only: systemd-oomd ignores hybrid setups.
fn own(proc_self_cgroup: &str) -> Option<PathBuf> {
    let mut lines = proc_self_cgroup.lines();
    let path = lines.next()?.strip_prefix("0::")?.trim();
    if lines.next().is_some() {
        return None;
    }
    let path = path.strip_prefix('/')?;
    (!path.is_empty() && !path.split('/').any(|p| p == "..")).then(|| Path::new("/sys/fs/cgroup").join(path))
}

/// Whether `pid` is the only process in a cgroup whose `cgroup.procs` reads `procs`.
fn alone(procs: &str, pid: u32) -> bool {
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
            super::own(service).as_deref(),
            Some(Path::new("/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service/app.slice/hc-hold-1.service"))
        );
        let hybrid = "12:memory:/user.slice\n1:name=systemd:/x\n0::/x/hc-hold-1.service\n";
        for none in [hybrid, "12:memory:/user.slice\n", "0::/\n", "0::/a/../b\n", "", "0::relative\n"] {
            assert_eq!(super::own(none), None, "{none:?}");
        }
    }

    #[test]
    fn only_a_holder_alone_in_its_cgroup_divides_it() {
        assert!(super::alone("42\n", 42));
        assert!(!super::alone("41\n42\n", 42), "shared with its core");
        assert!(!super::alone("41\n", 42));
        assert!(!super::alone("", 42));
    }

    #[test]
    fn terminal_groups_get_memory_and_pids_when_offered() {
        assert_eq!(super::controllers("cpuset cpu io memory hugetlb pids rdma misc\n"), "+memory +pids");
        assert_eq!(super::controllers("cpu pids"), "+pids");
        assert_eq!(super::controllers(""), "");
    }
}
