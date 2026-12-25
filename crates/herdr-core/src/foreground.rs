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
    /// Its working directory (from the OS, or a terminal report if access is denied).
    pub cwd: String,
}

/// The facts about `pid`, if it is still there to read.
#[cfg(target_os = "linux")]
fn about(pid: i32, reported_cwd: impl FnOnce() -> Option<String>) -> Option<Foreground> {
    let name = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?.trim_end().to_string();
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let argv =
        cmdline.split(|b| *b == 0).filter(|a| !a.is_empty()).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
    let cwd = match read_process_cwd(pid) {
        Ok(cwd) => cwd,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => reported_cwd()?,
        Err(_) => return None,
    };
    Some(Foreground { pid, name, argv, cwd })
}

/// A pseudo console has no foreground group: this is the program the
/// platform put in front, with the folder and command line Windows keeps in
/// its memory. None for a 32-bit process, whose own copy of them lives elsewhere.
#[cfg(windows)]
fn about(pid: i32, _reported_cwd: impl FnOnce() -> Option<String>) -> Option<Foreground> {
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
fn about(pid: i32, _reported_cwd: impl FnOnce() -> Option<String>) -> Option<Foreground> {
    let mut name = [0u8; 256];
    let n = unsafe { libc::proc_name(pid, name.as_mut_ptr().cast(), name.len() as u32) };
    let name = String::from_utf8_lossy(&name[..n.max(0) as usize]).into_owned();
    let cwd = process_cwd(pid)?;
    let (argv, _) = procargs(pid)?;
    Some(Foreground { pid, name, argv, cwd })
}

#[cfg(target_os = "linux")]
pub(crate) fn process_cwd(pid: i32) -> Option<String> {
    read_process_cwd(pid).ok()
}

#[cfg(target_os = "linux")]
fn read_process_cwd(pid: i32) -> std::io::Result<String> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).map(|path| path.display().to_string())
}

#[cfg(windows)]
pub(crate) fn process_cwd(pid: i32) -> Option<String> {
    about(pid, || None).map(|p| p.cwd)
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

fn shell_root(root: &Foreground) -> bool {
    let program =
        if root.name.is_empty() { root.argv.first().map(String::as_str).unwrap_or_default() } else { &root.name };
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let lower = name.to_ascii_lowercase();
    // Short and long options that take a value: when it is the next argument, it is not a script.
    let (short, long): (&str, &[&str]) = match lower.strip_suffix(".exe").unwrap_or(&lower) {
        "fish" => {
            ("Cdfop", &["--init-command", "--debug", "--debug-output", "--features", "--profile", "--profile-startup"])
        }
        "bash" => ("oO", &["--rcfile", "--init-file"]),
        "zsh" => ("o", &[]),
        "sh" | "nu" | "dash" | "ksh" | "tcsh" | "pwsh" | "powershell" | "cmd" => ("", &[]),
        _ => return false,
    };
    // Command and script wrappers can share their foreground group with a live agent.
    let mut args = root.argv.iter().skip(1);
    while let Some(arg) = args.next() {
        let value_is_next = if arg.starts_with("--") {
            if matches!(arg.split('=').next(), Some("--command" | "--commands")) {
                return false;
            }
            long.contains(&arg.as_str())
        } else {
            let Some(flags) = arg.strip_prefix(['-', '+']) else { return false };
            let (flags, value) = flags.split_at(flags.find(|flag| short.contains(flag)).unwrap_or(flags.len()));
            if flags.contains('c') {
                return false;
            }
            value.len() == 1
        };
        if value_is_next {
            args.next();
        }
    }
    true
}

fn reported_directory(report: &str, hostname: &str) -> Option<String> {
    let (uri, escaped) = match report.split_once(':')? {
        ("file", uri) => (uri, true),
        ("kitty-shell-cwd", uri) => (uri, false),
        _ => return None,
    };
    let path = if let Some(uri) = uri.strip_prefix("//") {
        let (host, path) = uri.split_at(uri.find('/')?);
        if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") && !host.eq_ignore_ascii_case(hostname) {
            return None;
        }
        path
    } else {
        uri
    };
    if !path.starts_with('/') {
        return None;
    }

    let path = if escaped {
        let mut bytes = path.bytes();
        let mut decoded = Vec::with_capacity(path.len());
        while let Some(b) = bytes.next() {
            decoded.push(match b {
                b'%' => {
                    let hi = char::from(bytes.next()?).to_digit(16)?;
                    let lo = char::from(bytes.next()?).to_digit(16)?;
                    ((hi << 4) | lo) as u8
                }
                b'?' | b'#' => return None,
                _ => b,
            });
        }
        String::from_utf8(decoded).ok()?
    } else {
        path.to_owned()
    };
    (!path.starts_with("//") && !path.chars().any(char::is_control)).then_some(path)
}

impl Core {
    /// Keeps every live terminal's `foreground` current, with an event on each change.
    pub async fn watch_foreground(self: Arc<Self>) {
        let ms = std::env::var("HC_FOREGROUND_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(500);
        let hostname = crate::platform::hostname();
        loop {
            tokio::time::sleep(Duration::from_millis(ms)).await;
            let live: Vec<u32> = self.lock().reg.terminals.values().filter(|t| t.is_live()).map(|t| t.id()).collect();
            for id in live {
                self.reconcile_resume(id);
                let before = self.lock().reg.terminals.get(&id).map(crate::status::facts);
                let pgid = self.foreground(id).await;
                let now = (pgid > 0).then_some(pgid).and_then(|pid| {
                    about(pid, || {
                        let st = self.lock();
                        reported_directory(st.screens.get(&id)?.reported_pwd()?, &hostname)
                    })
                });
                let idle_shell = now
                    .as_ref()
                    .filter(|n| shell_root(n) && !crate::platform::group_has_child(n.pid as u32))
                    .map(|n| n.pid as u32);
                let mut st = self.lock();
                let Some(t) = st.reg.terminals.get_mut(&id).filter(|t| t.is_live()) else {
                    continue;
                };
                let at_shell = crate::platform::foreground_tracks_jobs() && idle_shell.is_some() && idle_shell == t.pid;
                let change = (at_shell && crate::status::left_behind(t, before)).then(|| {
                    t.first_task_turn = None;
                    crate::status::reset(t)
                });
                let foreground_changed = t.foreground != now;
                if let Some(f) = &now {
                    t.last_cwd = Some(f.cwd.clone());
                }
                t.foreground = now.clone();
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
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_reports_accept_local_absolute_paths_only() {
        for (report, path) in [
            ("file:/tmp", "/tmp"),
            ("file:///", "/"),
            ("file://LOCALHOST/tmp/a%20b%23c", "/tmp/a b#c"),
            ("file://host/tmp/%C3%A9", "/tmp/\u{e9}"),
            ("kitty-shell-cwd://host/tmp/a%20b#c", "/tmp/a%20b#c"),
        ] {
            assert_eq!(reported_directory(report, "host").as_deref(), Some(path), "{report}");
        }
        for report in [
            "",
            "https://host/tmp",
            "file://elsewhere/tmp",
            "file://host",
            "file:relative/path",
            "file:///tmp?query",
            "file:///tmp#fragment",
            "file:///%2Felsewhere/tmp",
            "file:///tmp/%00",
            "file:///tmp/%A",
            "file:///tmp/%FF",
        ] {
            assert_eq!(reported_directory(report, "host"), None, "{report}");
        }
    }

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

    #[test]
    fn an_options_value_is_not_a_script() {
        let at_prompt = |argv: &[&str]| {
            shell_root(&Foreground {
                pid: 1,
                name: argv[0].into(),
                argv: argv.iter().map(|arg| arg.to_string()).collect(),
                cwd: "/".into(),
            })
        };
        for argv in [
            &["fish", "-C", "agent"][..],
            &["fish", "-iC", "agent"],
            &["fish", "-Cagent --resume abc"],
            &["fish", "--init-command", "agent", "-i"],
            &["bash", "--rcfile", "file", "-i"],
            &["bash", "-o", "vi", "-O", "extglob"],
            &["zsh", "-o", "vi"],
        ] {
            assert!(at_prompt(argv), "{argv:?}");
        }
        for argv in [
            &["fish", "-C", "setup", "-c", "agent"][..],
            &["fish", "-C", "setup", "script.fish"],
            &["fish", "-cC", "agent"],
            &["bash", "--rcfile", "file", "script.sh"],
            &["bash", "-eo", "pipefail", "script.sh"],
            &["bash", "-eo", "pipefail", "-c", "agent"],
            &["bash", "-C", "script.sh"],
            &["zsh", "-C", "script.zsh"],
        ] {
            assert!(!at_prompt(argv), "{argv:?}");
        }
    }
}
