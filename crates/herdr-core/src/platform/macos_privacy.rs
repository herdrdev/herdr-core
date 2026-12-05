//! macOS TCC probing and reset mechanics. The decision about what is safe to
//! reset lives in `privacy.rs`; this file only observes folders, resolves the
//! responsible executable identity, and invokes `/usr/bin/tccutil` when asked.

use crate::privacy::{
    PrivacyAccess, PrivacyFolder, PrivacyFolderReport, PrivacyReport, ResponsibleClient, UnlinkedProcess,
};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The scan never walks further than this, so a hostile or broken process
/// tree cannot turn a five-minute probe into real work.
const SCAN_CAP: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IoOutcome {
    Success,
    Eperm,
    Permission,
    Other,
}

fn error_outcome(error: &io::Error) -> IoOutcome {
    match error.raw_os_error() {
        Some(libc::EPERM) => IoOutcome::Eperm,
        Some(libc::EACCES) => IoOutcome::Permission,
        _ if error.kind() == io::ErrorKind::PermissionDenied => IoOutcome::Permission,
        _ => IoOutcome::Other,
    }
}

fn outcome(result: &io::Result<()>) -> IoOutcome {
    match result {
        Ok(()) => IoOutcome::Success,
        Err(error) => error_outcome(error),
    }
}

/// Only this exact combination is the poisoned-cache fingerprint. It cannot
/// be distinguished from a deliberate "Don't Allow" at the syscall level —
/// fresh files punch through a folder denial either way — so it only ever
/// informs a warning; resetting is always the person's own decision.
fn classify(read: IoOutcome, stat: IoOutcome, write: Option<IoOutcome>) -> PrivacyAccess {
    match read {
        IoOutcome::Success => return PrivacyAccess::Accessible,
        IoOutcome::Permission => return PrivacyAccess::Denied,
        IoOutcome::Other => return PrivacyAccess::Unknown,
        IoOutcome::Eperm => {}
    }
    match stat {
        IoOutcome::Success => {}
        IoOutcome::Eperm | IoOutcome::Permission => return PrivacyAccess::Denied,
        IoOutcome::Other => return PrivacyAccess::Unknown,
    }
    match write {
        Some(IoOutcome::Success) => PrivacyAccess::Poisoned,
        Some(IoOutcome::Eperm | IoOutcome::Permission) => PrivacyAccess::Denied,
        Some(IoOutcome::Other) | None => PrivacyAccess::Unknown,
    }
}

/// Force at least one directory read. Creating `read_dir` alone is not enough
/// evidence on every filesystem: the first error can appear on iteration.
fn read_folder(path: &Path) -> io::Result<()> {
    let mut entries = std::fs::read_dir(path)?;
    if let Some(entry) = entries.next() {
        entry?;
    }
    Ok(())
}

/// Create a new hidden file, read it back through its path, then unlink it.
/// macOS stamps such a file with a per-file `com.apple.macl` grant, which is
/// exactly why this succeeds while the poisoned folder verdict denies reads.
fn write_probe(dir: &Path) -> io::Result<()> {
    let file = dir.join(format!(".hc-privacy-probe-{}-{}", std::process::id(), crate::platform::random_hex()));
    let result = (|| {
        {
            let mut created = std::fs::OpenOptions::new().write(true).create_new(true).open(&file)?;
            created.write_all(b"hc\n")?;
        }
        if std::fs::read(&file)? != b"hc\n" {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "probe readback differed"));
        }
        Ok(())
    })();
    let cleanup = std::fs::remove_file(&file);
    match (result, cleanup) {
        (Err(error), _) => Err(error),
        (Ok(()), Err(error)) if error.kind() != io::ErrorKind::NotFound => Err(error),
        (Ok(()), _) => Ok(()),
    }
}

fn report(folder: &PrivacyFolder, access: PrivacyAccess, detail: Option<String>) -> PrivacyFolderReport {
    PrivacyFolderReport { folder: folder.clone(), access, detail }
}

fn probe_one(folder: &PrivacyFolder) -> PrivacyFolderReport {
    let path = Path::new(&folder.path);
    let read = read_folder(path);
    let read_outcome = outcome(&read);
    if read_outcome == IoOutcome::Success {
        return report(folder, PrivacyAccess::Accessible, None);
    }
    let read_error = read.as_ref().err().map(|e| e.to_string()).unwrap_or_default();
    if read_outcome != IoOutcome::Eperm {
        let access = classify(read_outcome, IoOutcome::Success, None);
        return report(folder, access, Some(format!("read_dir: {read_error}")));
    }

    let stat = std::fs::metadata(path).map(|_| ());
    let stat_outcome = outcome(&stat);
    if stat_outcome != IoOutcome::Success {
        let stat_error = stat.as_ref().err().map(|e| e.to_string()).unwrap_or_default();
        let access = classify(read_outcome, stat_outcome, None);
        return report(folder, access, Some(format!("read_dir: {read_error}; stat: {stat_error}")));
    }

    let write = write_probe(path);
    let write_outcome = outcome(&write);
    let access = classify(read_outcome, stat_outcome, Some(write_outcome));
    let detail = match (access, write.err()) {
        (PrivacyAccess::Poisoned, _) => {
            Some("read_dir failed with EPERM; stat succeeded; a fresh file wrote and read back".into())
        }
        (_, Some(error)) => Some(format!("read_dir: {read_error}; write probe: {error}")),
        _ => None,
    };
    report(folder, access, detail)
}

pub fn probe(folders: &[PrivacyFolder]) -> PrivacyReport {
    PrivacyReport { folders: folders.iter().map(probe_one).collect(), unlinked: unlinked(std::process::id()) }
}

fn children_of(pid: u32) -> Vec<u32> {
    // The buffer size is in bytes, but the return value is the number of
    // pids written — not bytes (verified empirically on macOS 26: one child
    // returns 1 with the pid in the first slot). The null-buffer sizing call
    // returns garbage, so a fixed generous buffer is the safe shape.
    let mut pids = vec![0i32; 1024];
    let capacity = (pids.len() * 4) as i32;
    let count = unsafe { libc::proc_listchildpids(pid as libc::pid_t, pids.as_mut_ptr().cast(), capacity) };
    if count <= 0 {
        return Vec::new();
    }
    pids.truncate((count as usize).min(pids.len()));
    pids.into_iter().filter(|pid| *pid > 0).map(|pid| pid as u32).collect()
}

/// Every process below the holder, breadth-first so the scan cap cuts deep
/// leaf processes rather than whole sibling panes. The holder is the ancestor
/// of everything terminal programs run, so this covers the whole tree macOS
/// can hold it responsible for.
fn descendants(root: u32) -> Vec<u32> {
    let mut seen = Vec::new();
    let mut known = std::collections::HashSet::new();
    let mut queue = std::collections::VecDeque::from([root]);
    while let Some(pid) = queue.pop_front() {
        for child in children_of(pid) {
            if child != root && known.insert(child) {
                seen.push(child);
                if seen.len() < SCAN_CAP {
                    queue.push_back(child);
                }
            }
        }
        if seen.len() >= SCAN_CAP {
            break;
        }
    }
    seen
}

fn exe_path(pid: u32) -> io::Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut buf = [0u8; 4096];
    let len = unsafe { libc::proc_pidpath(pid as libc::c_int, buf.as_mut_ptr().cast(), buf.len() as u32) };
    // Verified empirically on macOS 26: proc_pidpath never returns negative.
    // A zero return covers every failure with errno discriminating — ENOENT
    // when the executable was unlinked, ESRCH when the process just exited.
    if len <= 0 {
        return Err(io::Error::last_os_error());
    }
    let end = buf.iter().position(|b| *b == 0).unwrap_or(len as usize);
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(&buf[..end])))
}

fn cstr(bytes: &[libc::c_char]) -> String {
    let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    let raw: Vec<u8> = bytes[..end].iter().map(|c| *c as u8).collect();
    String::from_utf8_lossy(&raw).into_owned()
}

/// xnu sys/proc.h: a zombie's executable is gone already, but it is not
/// poisoning anything — it is waiting for its parent to reap it.
const SZOMB: u32 = 5;

/// The decision half of the unlinked scan, pure so it tests without
/// processes. `exe` is the executable probe: the resolved path and whether
/// it still exists, or the errno when the kernel resolves nothing. Answers
/// the executable path to report — None when the kernel has none — or None
/// for the outer option when this process is not a re-poisoning suspect.
fn classify_process(status: u32, exe: &Result<(String, bool), i32>) -> Option<Option<String>> {
    if status == SZOMB {
        return None;
    }
    match exe {
        Ok((_, true)) => None,
        // The kernel still resolves a path but nothing lives there: the
        // binary was renamed away or replaced non-atomically underneath the
        // running process.
        Ok((path, false)) => Some(Some(path.clone())),
        // ENOENT: the kernel has no path at all — the executable was
        // unlinked in place. ESRCH means the process exited between the
        // scan and the probe, EPERM that we may not look — neither is a
        // suspect.
        Err(errno) if *errno == libc::ENOENT => Some(None),
        Err(_) => None,
    }
}

fn process_info(pid: u32) -> Option<libc::proc_bsdinfo> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    let written = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        )
    };
    (written >= size).then_some(info)
}

fn process_name(info: &libc::proc_bsdinfo) -> Option<String> {
    let name = cstr(&info.pbi_name);
    if !name.is_empty() {
        return Some(name);
    }
    let comm = cstr(&info.pbi_comm);
    (!comm.is_empty()).then_some(comm)
}

/// Live descendants of `root` whose executable file is gone: the kernel
/// resolves no path for them, or the path it resolves no longer exists. tccd
/// cannot build an attribution chain for such a process and caches a denial
/// for its whole responsible tree — the re-poisoning loop of herdr-core#508.
/// Limit (verified empirically): an atomic replace at the same path keeps the
/// kernel's cached path valid, so in-place updates are not detected — only
/// unlink and rename-away are.
pub fn unlinked(root: u32) -> Vec<UnlinkedProcess> {
    descendants(root)
        .into_iter()
        .filter_map(|pid| {
            let info = process_info(pid)?;
            let exe = match exe_path(pid) {
                Ok(path) => Ok((path.display().to_string(), path.exists())),
                Err(error) => Err(error.raw_os_error().unwrap_or(0)),
            };
            let executable = classify_process(info.pbi_status, &exe)?;
            Some(UnlinkedProcess { pid, name: process_name(&info).unwrap_or_else(|| "?".into()), executable })
        })
        .collect()
}

type Responsible = unsafe extern "C" fn(libc::pid_t) -> libc::pid_t;

fn responsible_pid(pid: u32) -> io::Result<u32> {
    let symbol = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"responsibility_get_pid_responsible_for_pid".as_ptr()) };
    if symbol.is_null() {
        return Err(io::Error::new(io::ErrorKind::Unsupported, "responsibility lookup unavailable"));
    }
    let lookup: Responsible = unsafe { std::mem::transmute(symbol) };
    let responsible = unsafe { lookup(pid as libc::pid_t) };
    if responsible > 0 {
        Ok(responsible as u32)
    } else {
        Err(io::Error::new(io::ErrorKind::NotFound, format!("no responsible process for pid {pid}")))
    }
}

fn bundle_info(exe: &Path) -> Option<PathBuf> {
    let app = exe.ancestors().find(|path| path.extension().is_some_and(|ext| ext == "app"))?;
    let info = app.join("Contents/Info.plist");
    info.is_file().then_some(info)
}

fn plist_identifier(info: &Path) -> Option<String> {
    let out = Command::new("/usr/bin/plutil")
        .args(["-extract", "CFBundleIdentifier", "raw", "-o", "-"])
        .arg(info)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let identifier = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!identifier.is_empty()).then_some(identifier)
}

fn identifier_in_codesign(text: &str) -> Option<String> {
    text.lines()
        .filter_map(|line| line.strip_prefix("Identifier="))
        .map(str::trim)
        .find(|id| !id.is_empty())
        .map(Into::into)
}

/// The signing identifier, unless the binary is ad-hoc signed: those carry
/// the linker's identifier (`a.out`, `herdr_core-<hash>`), and TCC keys them
/// by cdhash rather than identifier, so resetting one would reset nothing.
fn identifier_from_signed_output(text: &str) -> Option<String> {
    if text.lines().any(|line| line.strip_prefix("Signature=").is_some_and(|sig| sig.trim() == "adhoc")) {
        return None;
    }
    identifier_in_codesign(text)
}

fn codesign_identifier(exe: &Path) -> Option<String> {
    let out = Command::new("/usr/bin/codesign").arg("-dv").arg(exe).output().ok()?;
    identifier_from_signed_output(&String::from_utf8_lossy(&out.stderr))
        .or_else(|| identifier_from_signed_output(&String::from_utf8_lossy(&out.stdout)))
}

fn executable_identifier(exe: &Path) -> Option<String> {
    bundle_info(exe).and_then(|info| plist_identifier(&info)).or_else(|| codesign_identifier(exe))
}

/// Best-effort TCC client discovery: first the process macOS holds responsible,
/// then the bundle identifier of its executable, then its signing identifier.
/// An unbundled or replaced executable can still leave this unknown; callers
/// must not guess in that case.
pub fn client(pid: u32) -> io::Result<ResponsibleClient> {
    let responsible = responsible_pid(pid)?;
    let executable = super::process_exe(responsible);
    let identifier = executable.as_deref().and_then(executable_identifier);
    Ok(ResponsibleClient { responsible_pid: responsible, executable, identifier })
}

pub fn reset(service: &str, client: &str) -> io::Result<()> {
    let out = Command::new("/usr/bin/tccutil").args(["reset", service, client]).output()?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let detail = if stderr.is_empty() { stdout } else { stderr };
    Err(io::Error::other(if detail.is_empty() { format!("tccutil exited with {}", out.status) } else { detail }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_exact_eperm_stat_write_fingerprint_is_poisoned() {
        assert_eq!(classify(IoOutcome::Eperm, IoOutcome::Success, Some(IoOutcome::Success)), PrivacyAccess::Poisoned);
        assert_eq!(classify(IoOutcome::Success, IoOutcome::Success, None), PrivacyAccess::Accessible);
        for (read, stat, write) in [
            (IoOutcome::Permission, IoOutcome::Success, Some(IoOutcome::Success)),
            (IoOutcome::Eperm, IoOutcome::Eperm, Some(IoOutcome::Success)),
            (IoOutcome::Eperm, IoOutcome::Success, Some(IoOutcome::Eperm)),
            (IoOutcome::Eperm, IoOutcome::Success, Some(IoOutcome::Permission)),
        ] {
            assert_ne!(classify(read, stat, write), PrivacyAccess::Poisoned, "{read:?} {stat:?} {write:?}");
        }
    }

    #[test]
    fn codesign_identifier_is_read_from_its_diagnostic_output() {
        let text = "Executable=/Applications/Herdr Core.app/Contents/MacOS/herdr-core\nIdentifier=dev.herdr.core\nFormat=app bundle\n";
        assert_eq!(identifier_in_codesign(text).as_deref(), Some("dev.herdr.core"));
        assert_eq!(identifier_in_codesign("Identifier=\n"), None);
    }

    #[test]
    fn adhoc_signed_binaries_yield_no_identifier() {
        let linker = "Executable=/tmp/herdr-core\nIdentifier=herdr_core-629c69bcddc1771c\nFormat=Mach-O thin (arm64)\nSignature=adhoc\n";
        assert_eq!(identifier_from_signed_output(linker), None);
        let aout = "Executable=/opt/homebrew/bin/gh\nIdentifier=a.out\nSignature=adhoc\n";
        assert_eq!(identifier_from_signed_output(aout), None);
        let signed = "Executable=/Applications/Herdr Core.app/Contents/MacOS/herdr-core\nIdentifier=dev.herdr.core\nSignature=Developer ID Application: Example\n";
        assert_eq!(identifier_from_signed_output(signed).as_deref(), Some("dev.herdr.core"));
    }

    #[test]
    fn write_probe_creates_reads_back_and_cleans_up() {
        let dir = std::env::temp_dir().join(format!(
            "hc-privacy-test-{}-{}",
            std::process::id(),
            crate::platform::random_hex()
        ));
        std::fs::create_dir(&dir).unwrap();
        write_probe(&dir).unwrap();
        assert!(std::fs::read_dir(&dir).unwrap().next().is_none(), "the probe file is removed");
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn descendants_finds_spawned_children() {
        let mut child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let found = descendants(std::process::id());
        let _ = child.kill();
        let _ = child.wait();
        assert!(found.contains(&child.id()));
    }

    // The end-to-end shape of unlinked() — spawn a copy of a binary, delete
    // it underneath the running process, detect it — was verified empirically
    // on macOS 26 during development: proc_listchildpids returns a pid count
    // (not bytes), proc_pidpath answers length zero for every failure with
    // errno discriminating unlinked (ENOENT) from exited (ESRCH), and
    // proc_pidinfo keeps answering for the rest of the process's life. It is
    // not a unit test because the only reliable fixture is a copy of the test
    // binary itself, which the suite's watchdog reaps before the scan can
    // observe it; the decision logic is tested through classify_process.

    #[test]
    fn classify_process_flags_only_genuinely_unlinked_executables() {
        const RUNNING: u32 = 3; // SSLEEP — any non-zombie state
        let present = Ok(("/bin/sleep".to_string(), true));
        let missing = Ok(("/tmp/build/server".to_string(), false));
        let unlinked = Err(libc::ENOENT);
        let exited = Err(libc::ESRCH);
        let denied = Err(libc::EPERM);
        // Not suspects: zombies, processes whose executable exists, exited or
        // unreadable processes.
        assert_eq!(classify_process(SZOMB, &missing), None);
        assert_eq!(classify_process(RUNNING, &present), None);
        assert_eq!(classify_process(RUNNING, &exited), None);
        assert_eq!(classify_process(RUNNING, &denied), None);
        // Suspects: path resolved but gone (renamed away), or no path at all.
        assert_eq!(classify_process(RUNNING, &missing), Some(Some("/tmp/build/server".to_string())));
        assert_eq!(classify_process(RUNNING, &unlinked), Some(None));
    }
}
