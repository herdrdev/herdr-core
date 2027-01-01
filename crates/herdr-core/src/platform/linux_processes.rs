//! The processes that may be younger than a sweep's token, without reading
//! `/proc/<pid>/stat` of every process on the machine at each look: thousands
//! on a busy host, for every exec.
//!
//! An older process cannot carry the token, nor descend from one that does: a
//! child starts after its parent, and orphans only go to an ancestor or init.
//! So once its start was read it can be skipped, for as long as its pid is
//! still its own. A pidfd tells: it names one process for good, and reports
//! its exit before the pid can go to another.

use std::collections::BTreeMap;

/// Pid, parent pid, start in clock ticks (`u64::MAX` when unknown).
pub type Process = (i32, i32, u64);

/// One look at the system.
trait Look {
    /// Names one process for good.
    type Handle;
    /// The next pid listed.
    fn next(&mut self) -> Option<i32>;
    /// None also when no more can be held.
    fn open(&mut self, pid: i32) -> Option<Self::Handle>;
    /// Also true when that can't be told.
    fn exited(&mut self, handle: &Self::Handle) -> bool;
    /// Parent and start; None for a zombie or none at all.
    fn stat(&mut self, pid: i32) -> Option<(i32, u64)>;
}

/// Every live process that started at `oldest` or later. `known` keeps the starts that were read, each with the handle
/// that says whose it is.
fn since<L: Look>(look: &mut L, known: &mut BTreeMap<i32, (L::Handle, u64)>, oldest: u64) -> Vec<Process> {
    // What is not listed any more stays behind in `before` and is dropped with it.
    let mut before = std::mem::take(known);
    let mut found = Vec::new();
    while let Some(pid) = look.next() {
        // Only now that it is listed: a pid that changed hands before had its old process exit.
        let handle = match before.remove(&pid).filter(|(handle, _)| !look.exited(handle)) {
            Some((handle, started)) if started < oldest => {
                known.insert(pid, (handle, started));
                continue;
            }
            // Before its start is read: the other way round, a pid that changes hands in between leaves the old
            // process's start with the new one's handle.
            _ => look.open(pid),
        };
        let Some((parent, started)) = look.stat(pid) else { continue };
        if let Some(handle) = handle {
            known.insert(pid, (handle, started));
        }
        if started >= oldest {
            found.push((pid, parent, started));
        }
    }
    found
}

/// The name, in parentheses, may hold anything, also bytes that are no UTF-8.
fn parse_stat(line: &[u8]) -> Option<(i32, u64)> {
    let name_end = line.iter().rposition(|b| *b == b')')?;
    let mut fields = std::str::from_utf8(&line[name_end + 1..]).ok()?.split_whitespace();
    let (state, parent) = (fields.next()?, fields.next()?.parse().ok()?);
    let started = fields.nth(17).and_then(|t| t.parse().ok()).unwrap_or(u64::MAX); // field 22
    (state != "Z" && state != "X").then_some((parent, started))
}

#[cfg(target_os = "linux")]
pub use proc::processes;

#[cfg(target_os = "linux")]
mod proc {
    use super::{BTreeMap, Look, Process, parse_stat, since};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::sync::{LazyLock, mpsc};

    type Ask = (u64, mpsc::Sender<Vec<Process>>);

    /// The thread that keeps the pidfds, in a file table of its own: thousands of them, and none of the files that
    /// this process may open goes to them. Where it can't have one (before Linux 5.9) it ends at once.
    static KEEPER: LazyLock<mpsc::Sender<Ask>> = LazyLock::new(|| {
        let (ask, asked) = mpsc::channel::<Ask>();
        let keep = move || {
            if unsafe { libc::syscall(libc::SYS_close_range, 3, u32::MAX, libc::CLOSE_RANGE_UNSHARE) } != 0 {
                return;
            }
            let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) };
            // A new file gets the lowest free number: a few stay free for the listing and what is read.
            keep(asked, limit.rlim_cur.min(65536) as i32 - 8);
        };
        let _ = std::thread::Builder::new().name(super::KEEPER_NAME.into()).spawn(keep);
        ask
    });

    /// Answers until a process can't be held: to read those for one caller at a time takes longer than each caller
    /// reading them all.
    pub(super) fn keep(asked: mpsc::Receiver<Ask>, last: i32) {
        let mut known = BTreeMap::new();
        for (oldest, answer) in asked {
            let mut look = Proc::new(last);
            let _ = answer.send(since(&mut look, &mut known, oldest));
            if look.full {
                return;
            }
        }
    }

    /// Every live process that started at `oldest` (clock ticks) or later; zombies left out.
    pub fn processes(oldest: u64) -> Vec<Process> {
        let (answer, answered) = mpsc::channel();
        let kept = KEEPER.send((oldest, answer)).ok().and_then(|()| answered.recv().ok());
        kept.unwrap_or_else(|| since(&mut Proc::new(-1), &mut BTreeMap::new(), oldest))
    }

    pub(super) struct Proc {
        listing: Option<std::fs::ReadDir>,
        /// Files up to this number may be held.
        last: i32,
        /// A process that is there could not be held.
        full: bool,
    }

    impl Proc {
        pub(super) fn new(last: i32) -> Proc {
            Proc { listing: None, last, full: false }
        }
    }

    impl Look for Proc {
        type Handle = OwnedFd;

        fn next(&mut self) -> Option<i32> {
            if self.listing.is_none() {
                self.listing = std::fs::read_dir("/proc").ok();
            }
            self.listing.as_mut()?.flatten().find_map(|e| e.file_name().to_str()?.parse().ok())
        }

        fn open(&mut self, pid: i32) -> Option<OwnedFd> {
            if self.last < 0 {
                self.full = true;
                return None;
            }
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32;
            if fd < 0 {
                // EINVAL and ENOENT too say that it is gone, when it goes during the call.
                let error = std::io::Error::last_os_error().raw_os_error();
                self.full |= !matches!(error, Some(libc::ESRCH | libc::EINVAL | libc::ENOENT));
                return None;
            }
            let handle = unsafe { OwnedFd::from_raw_fd(fd) };
            self.full |= fd >= self.last;
            (fd < self.last).then_some(handle)
        }

        fn exited(&mut self, handle: &OwnedFd) -> bool {
            let mut poll = libc::pollfd { fd: handle.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            unsafe { libc::poll(&mut poll, 1, 0) != 0 }
        }

        fn stat(&mut self, pid: i32) -> Option<(i32, u64)> {
            parse_stat(&std::fs::read(format!("/proc/{pid}/stat")).ok()?)
        }
    }
}

#[cfg(target_os = "linux")]
const KEEPER_NAME: &str = "hc-processes";

#[cfg(test)]
#[path = "linux_processes_tests.rs"]
mod tests;
