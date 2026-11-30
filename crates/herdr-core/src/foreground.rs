//! What runs in a terminal right now: its foreground process and that
//! process's folder. Raw facts, read about twice a second; clients name and
//! draw programs themselves.

use crate::runtime::Core;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

#[derive(Serialize, Deserialize, JsonSchema, Clone, Debug, PartialEq)]
pub struct Foreground {
    /// The foreground process group's leader.
    pub pid: i32,
    /// Its name as the OS has it (`node`, `vim`, `sh`).
    pub name: String,
    pub argv: Vec<String>,
    /// Its working directory now (resolved by the OS).
    pub cwd: String,
}

/// The facts about `pid`, if it is still there to read.
#[cfg(target_os = "linux")]
pub fn about(pid: i32) -> Option<Foreground> {
    let name = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?.trim_end().to_string();
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let argv =
        cmdline.split(|b| *b == 0).filter(|a| !a.is_empty()).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
    let cwd = process_cwd(pid)?;
    Some(Foreground { pid, name, argv, cwd })
}

/// A pseudo console has no foreground group: this is the program the
/// platform put in front, with the folder and command line Windows keeps in
/// its memory. None for a 32-bit process, whose own copy of them lives elsewhere.
#[cfg(windows)]
pub fn about(pid: i32) -> Option<Foreground> {
    use std::ffi::c_void;
    use std::mem::{MaybeUninit, size_of};
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation};
    use windows_sys::Win32::Foundation::{HANDLE, UNICODE_STRING};
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::*;

    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, 0, pid as u32) };
    if raw.is_null() {
        return None;
    }
    let process = unsafe { OwnedHandle::from_raw_handle(raw) };
    let h = process.as_raw_handle() as HANDLE;
    let mut wow64 = 0;
    if unsafe { IsWow64Process(h, &mut wow64) } == 0 || wow64 != 0 {
        return None;
    }
    let read = |at: *const c_void, into: *mut c_void, len: usize| {
        let mut n = 0;
        unsafe { ReadProcessMemory(h, at, into, len, &mut n) != 0 && n == len }
    };
    fn value<T>(read: impl Fn(*const c_void, *mut c_void, usize) -> bool, at: *const c_void) -> Option<T> {
        let mut v = MaybeUninit::<T>::uninit();
        read(at, v.as_mut_ptr().cast(), size_of::<T>()).then(|| unsafe { v.assume_init() })
    }
    let text = |s: UNICODE_STRING| -> Option<Vec<u16>> {
        let mut buf = vec![0u16; s.Length as usize / 2];
        read(s.Buffer.cast(), buf.as_mut_ptr().cast(), buf.len() * 2).then_some(buf)
    };

    let mut basic: PROCESS_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    let size = size_of::<PROCESS_BASIC_INFORMATION>() as u32;
    let status =
        unsafe { NtQueryInformationProcess(h, ProcessBasicInformation, (&raw mut basic).cast(), size, &mut 0) };
    if status != 0 || basic.PebBaseAddress.is_null() {
        return None;
    }
    let peb: PEB = value(read, basic.PebBaseAddress.cast())?;
    let params: RTL_USER_PROCESS_PARAMETERS = value(read, peb.ProcessParameters.cast())?;
    // CurrentDirectory.DosPath: right after the standard handles, in what the SDK calls Reserved2.
    let dir: UNICODE_STRING = value(read, peb.ProcessParameters.cast::<u8>().wrapping_add(0x38).cast())?;
    let mut cwd = String::from_utf16(&text(dir)?).ok()?;
    if cwd.len() > 3 && cwd.ends_with('\\') {
        cwd.pop(); // Windows keeps C:\dir\; only a drive's root has one
    }
    let image = String::from_utf16(&text(params.ImagePathName)?).ok()?;
    let name = image.rsplit('\\').next().unwrap_or(&image).to_string();

    let argv = crate::platform::split_command_line(text(params.CommandLine)?)
        .ok()?
        .into_iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    Some(Foreground { pid, name, argv, cwd })
}

#[cfg(target_os = "macos")]
pub fn about(pid: i32) -> Option<Foreground> {
    let mut name = [0u8; 256];
    let n = unsafe { libc::proc_name(pid, name.as_mut_ptr().cast(), name.len() as u32) };
    let name = String::from_utf8_lossy(&name[..n.max(0) as usize]).into_owned();
    let cwd = process_cwd(pid)?;
    let (argv, _) = procargs(pid)?;
    Some(Foreground { pid, name, argv, cwd })
}

/// The agent in foreground group `pgid`: the oldest process in it, other than
/// its leader, that reads the terminal (its stdin is the terminal), else the
/// leader. Under a wrapper without job control (`sh loop.sh` running `while :;
/// do claude; done`) the agent shares its wrapper's group, and this tells one
/// agent from the next. An agent's own helpers (MCP servers, tool shells) read
/// pipes, so they never count; a program it runs on the terminal (an editor) does.
/// Returns it with when it started (`started`), so a pid used again later is
/// not taken for it.
pub fn agent(pgid: i32) -> (i32, u64) {
    if pgid <= 0 {
        return (pgid, 0);
    }
    let oldest = readers(pgid).into_iter().filter(|(pid, _)| *pid != pgid).min_by_key(|&(_, at)| (at == 0, at));
    oldest.unwrap_or_else(|| (pgid, started(pgid)))
}

/// When process `pid` started, on a clock of the OS's own: only compared with
/// itself. 0 when unknown (or gone).
#[cfg(target_os = "linux")]
pub fn started(pid: i32) -> u64 {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    // starttime is field 22: the 20th after the command's closing parenthesis.
    stat.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().nth(19)?.parse().ok()).unwrap_or(0)
}

#[cfg(target_os = "macos")]
pub fn started(pid: i32) -> u64 {
    let mut usage: libc::rusage_info_v0 = unsafe { std::mem::zeroed() };
    let read = unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V0, (&raw mut usage).cast()) };
    if read == 0 { usage.ri_proc_start_abstime } else { 0 }
}

#[cfg(windows)]
pub fn started(_pid: i32) -> u64 {
    0 // mail compares it only where the OS has process groups to look into
}

/// (pid, start) of each process in group `pgid` whose stdin is its terminal.
#[cfg(target_os = "linux")]
fn readers(pgid: i32) -> Vec<(i32, u64)> {
    use std::os::unix::fs::MetadataExt;
    // /proc/<pid>/stat's tty_nr: the kernel's encoding of a device number.
    let tty_nr = |dev: u64| {
        let (major, minor) = (u64::from(libc::major(dev)), u64::from(libc::minor(dev)));
        (minor & 0xff) | (major << 8) | ((minor & !0xff) << 12)
    };
    let (mut out, mut todo) = (Vec::new(), vec![pgid]);
    // The group's members descend from its leader: walk its children.
    while let Some(pid) = todo.pop() {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { continue };
        let Some((_, rest)) = stat.rsplit_once(')') else { continue };
        let fields: Vec<u64> = rest.split_whitespace().skip(1).map(|f| f.parse().unwrap_or(0)).collect();
        // After the state: ppid, pgrp, session, tty_nr, ... starttime (field 22).
        if fields.get(1) != Some(&(pgid as u64)) {
            continue; // another group, and what it started is not in this one
        }
        let tty = fields.get(3).copied().unwrap_or(0);
        let stdin = std::fs::metadata(format!("/proc/{pid}/fd/0")).map(|m| tty_nr(m.rdev()));
        if tty != 0 && stdin.is_ok_and(|dev| dev == tty) {
            out.push((pid, fields.get(18).copied().unwrap_or(0)));
        }
        for task in std::fs::read_dir(format!("/proc/{pid}/task")).into_iter().flatten().flatten() {
            let children = std::fs::read_to_string(task.path().join("children")).unwrap_or_default();
            todo.extend(children.split_whitespace().filter_map(|c| c.parse::<i32>().ok()));
        }
    }
    out
}

#[cfg(target_os = "macos")]
fn readers(pgid: i32) -> Vec<(i32, u64)> {
    use std::mem::{size_of, zeroed};
    const PROC_PGRP_ONLY: u32 = 2;
    const PROC_PIDFDVNODEINFO: libc::c_int = 1;
    // <sys/proc_info.h>: struct vnode_fdinfo.
    #[repr(C)]
    struct FileInfo {
        openflags: u32,
        status: u32,
        offset: i64,
        kind: i32,
        guardflags: u32,
    }
    #[repr(C)]
    struct VnodeFdInfo {
        file: FileInfo,
        vnode: libc::vnode_info,
    }
    let mut pids = vec![0i32; 256];
    let size = (pids.len() * size_of::<i32>()) as libc::c_int;
    let got = unsafe { libc::proc_listpids(PROC_PGRP_ONLY, pgid as u32, pids.as_mut_ptr().cast(), size) };
    pids.truncate(got.max(0) as usize / size_of::<i32>());
    pids.into_iter()
        .filter(|&pid| pid > 0)
        .filter_map(|pid| {
            let mut info: libc::proc_bsdinfo = unsafe { zeroed() };
            let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
            let got = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
            let mut fd: VnodeFdInfo = unsafe { zeroed() };
            let fd_size = size_of::<VnodeFdInfo>() as libc::c_int;
            let read = unsafe { libc::proc_pidfdinfo(pid, 0, PROC_PIDFDVNODEINFO, (&raw mut fd).cast(), fd_size) };
            let stat = &fd.vnode.vi_stat;
            let on_tty = got == size
                && read == fd_size
                && info.e_tdev != u32::MAX
                && u32::from(stat.vst_mode) & u32::from(libc::S_IFMT) == u32::from(libc::S_IFCHR)
                && stat.vst_rdev == info.e_tdev;
            on_tty.then(|| (pid, started(pid)))
        })
        .collect()
}

#[cfg(windows)]
fn readers(_pgid: i32) -> Vec<(i32, u64)> {
    Vec::new() // a pseudo console has no process groups to look into
}

#[cfg(target_os = "linux")]
pub(crate) fn process_cwd(pid: i32) -> Option<String> {
    Some(std::fs::read_link(format!("/proc/{pid}/cwd")).ok()?.display().to_string())
}

#[cfg(windows)]
pub(crate) fn process_cwd(pid: i32) -> Option<String> {
    about(pid).map(|p| p.cwd)
}

#[cfg(target_os = "macos")]
pub(crate) fn process_cwd(pid: i32) -> Option<String> {
    let mut vnode: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    if unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0, (&raw mut vnode).cast(), size) } != size {
        return None;
    }
    let path = unsafe { std::ffi::CStr::from_ptr(vnode.pvi_cdir.vip_path.as_ptr().cast()) };
    Some(path.to_string_lossy().into_owned())
}

/// KERN_PROCARGS2: argc, the executable path, the arguments, then the
/// environment, each NUL-terminated. Returns (arguments, environment).
#[cfg(target_os = "macos")]
pub fn procargs(pid: i32) -> Option<(Vec<String>, Vec<u8>)> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size: libc::size_t = 0;
    let call = |buf: *mut libc::c_void, size: &mut libc::size_t, mib: &mut [i32; 3]| unsafe {
        libc::sysctl(mib.as_mut_ptr(), 3, buf, size, std::ptr::null_mut(), 0)
    };
    if call(std::ptr::null_mut(), &mut size, &mut mib) != 0 || size < 4 {
        return None;
    }
    let mut buf = vec![0u8; size];
    if call(buf.as_mut_ptr().cast(), &mut size, &mut mib) != 0 {
        return None;
    }
    buf.truncate(size);
    let argc = i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?) as usize;
    let mut rest = &buf[4..];
    let one = |r: &[u8]| -> Option<usize> { r.iter().position(|b| *b == 0) };
    rest = &rest[one(rest)? + 1..]; // the executable path
    while rest.first() == Some(&0) {
        rest = &rest[1..]; // its padding
    }
    let mut argv = Vec::with_capacity(argc);
    for _ in 0..argc {
        let end = one(rest)?;
        argv.push(String::from_utf8_lossy(&rest[..end]).into_owned());
        rest = &rest[end + 1..];
    }
    Some((argv, rest.to_vec()))
}

pub(crate) fn shell_root(root: &Foreground) -> bool {
    // Command and script wrappers can share their foreground group with a live agent.
    if root.argv.iter().skip(1).any(|arg| {
        (!arg.starts_with('-') && !arg.starts_with('+'))
            || matches!(arg.split('=').next(), Some("--command" | "--commands"))
            || (arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('c'))
    }) {
        return false;
    }
    let program =
        if root.name.is_empty() { root.argv.first().map(String::as_str).unwrap_or_default() } else { &root.name };
    let name = program.rsplit('/').next().unwrap_or(program);
    matches!(name, "sh" | "bash" | "zsh" | "fish" | "nu" | "dash" | "ksh" | "tcsh")
}

impl Core {
    /// Keeps every live terminal's `foreground` current, with an event on each change.
    pub async fn watch_foreground(self: Arc<Self>) {
        let ms = std::env::var("HC_FOREGROUND_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(500);
        // Looks at once when the core starts: mail waits until it knows who reads each terminal.
        loop {
            let live: Vec<u32> = self.lock().reg.terminals.values().filter(|t| t.is_live()).map(|t| t.id()).collect();
            for id in live {
                self.reconcile_resume(id);
                let pgid = self.foreground(id).await;
                let now = (pgid > 0).then(|| about(pgid)).flatten();
                let (agent, agent_started) = if now.is_some() { agent(pgid) } else { (0, 0) };
                let mut st = self.lock();
                let Some(t) = st.reg.terminals.get_mut(&id).filter(|t| t.is_live()) else {
                    continue;
                };
                let at_shell = crate::platform::foreground_tracks_jobs()
                    && now.as_ref().is_some_and(|n| Some(n.pid as u32) == t.pid && shell_root(n));
                let change = (at_shell && (t.status.is_some() || !t.records.is_empty())).then(|| {
                    t.first_task_turn = None;
                    crate::status::reset(t)
                });
                let foreground_changed = t.foreground != now;
                if let Some(f) = &now {
                    t.last_cwd = Some(f.cwd.clone());
                }
                t.foreground = now.clone();
                (t.agent, t.agent_started) = (agent, agent_started);
                if change.is_some() || foreground_changed {
                    self.save_soon();
                }
                if let Some(change) = change {
                    self.status_changed(&mut st, id, change);
                }
                if foreground_changed {
                    self.emit(&mut st, "foreground", id, serde_json::to_value(&now).unwrap_or_default());
                }
            }
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_flags_keep_shell_roots_from_clearing_live_status() {
        for shell in ["sh", "bash", "zsh", "fish", "nu", "dash", "ksh", "tcsh"] {
            let mut root = Foreground { pid: 1, name: shell.into(), argv: vec![shell.into()], cwd: "/".into() };
            assert!(shell_root(&root), "{shell}");
            for arg in ["-i", "-li", "--login", "--no-config"] {
                root.argv = vec![shell.into(), arg.into()];
                assert!(shell_root(&root), "{shell} {arg}");
            }
            for arg in ["-c", "-cecho", "-ic echo", "--command", "--command=echo", "--commands", "--commands=echo"] {
                root.argv = vec![shell.into(), arg.into()];
                assert!(!shell_root(&root), "{shell} {arg}");
            }
        }
    }
}
