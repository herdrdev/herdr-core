//! macOS TCC probing and reset mechanics. The decision about what is safe to
//! reset lives in `privacy.rs`; this file only observes folders, resolves the
//! responsible executable identity, and invokes `/usr/bin/tccutil` when asked.

use crate::privacy::{PrivacyAccess, PrivacyFolder, PrivacyFolderReport, PrivacyReport, ResponsibleClient};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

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

/// Only this exact combination is the poisoned kernel cache. A plain denial
/// must never be reset: the write probe then fails too, or the first error is
/// not EPERM, or even stat cannot be performed.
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
    let file = dir.join(format!(".hc-privacy-probe-{}-{}", std::process::id(), super::random_hex()));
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
    PrivacyReport { folders: folders.iter().map(probe_one).collect() }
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

fn codesign_identifier(exe: &Path) -> Option<String> {
    let out = Command::new("/usr/bin/codesign").arg("-dv").arg(exe).output().ok()?;
    identifier_in_codesign(&String::from_utf8_lossy(&out.stderr))
        .or_else(|| identifier_in_codesign(&String::from_utf8_lossy(&out.stdout)))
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
}
