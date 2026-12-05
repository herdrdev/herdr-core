//! macOS protected-folder access probes and the careful recovery for the
//! poisoned kernel TCC cache: the probe runs in the holder, whose privacy
//! responsibility is the one terminal programs inherit.

use crate::holder_proto as proto;
use crate::rpc::RpcError;
use crate::runtime::{Core, State, now_ms};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

/// Slow enough to be noiseless beside a terminal stream, fast enough that a
/// worktree under a protected folder is not left unreadable for long.
pub const PROBE_INTERVAL: Duration = Duration::from_secs(5 * 60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
const AUTO_HEAL_GAP: Duration = Duration::from_secs(60 * 60);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PrivacyFolder {
    /// Stable short name: `downloads`, `documents` or `desktop`.
    pub key: String,
    pub path: String,
    /// The `tccutil` service without the `kTCCService` prefix.
    pub service: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PrivacyAccess {
    /// Directory contents can be read.
    Accessible,
    /// The exact kernel-cache fingerprint: listing fails with EPERM while
    /// stat succeeds and a newly-created file can be written and read back.
    Poisoned,
    /// Access is denied without the poisoning fingerprint.
    Denied,
    /// The probe could not classify what it observed.
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PrivacyFolderReport {
    #[serde(flatten)]
    pub folder: PrivacyFolder,
    pub access: PrivacyAccess,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PrivacyReport {
    pub folders: Vec<PrivacyFolderReport>,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct HolderPrivacyReport {
    /// The holder instance, matching `server.status`'s holder information.
    pub holder: String,
    pub holder_pid: u32,
    pub at_ms: u64,
    pub folders: Vec<PrivacyFolderReport>,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct PrivacyResetResult {
    pub service: String,
    pub client: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct PrivacyHealResult {
    /// Whether the exact poisoned-cache fingerprint was observed.
    pub needed: bool,
    /// Every poisoned holder/folder pair reads again. False also means a
    /// permission prompt or a missing grant may still need the person.
    pub recovered: bool,
    pub resets: Vec<PrivacyResetResult>,
    pub reports: Vec<HolderPrivacyReport>,
}

/// The process macOS holds responsible, and the signing identity we infer
/// from its executable. Both are best-effort facts, not proof of TCC's client.
#[derive(Clone, Debug)]
pub(crate) struct ResponsibleClient {
    pub responsible_pid: u32,
    pub executable: Option<PathBuf>,
    pub identifier: Option<String>,
}

pub struct PrivacyState {
    next_probe: u32,
    waiting: HashMap<(String, u32), oneshot::Sender<PrivacyReport>>,
    latest: BTreeMap<String, (u64, u32, PrivacyReport)>,
    auto_healed: HashMap<String, Instant>,
}

impl Default for PrivacyState {
    fn default() -> Self {
        Self { next_probe: 1, waiting: HashMap::new(), latest: BTreeMap::new(), auto_healed: HashMap::new() }
    }
}

fn standard_folders(home: &Path) -> Vec<PrivacyFolder> {
    [
        ("downloads", "Downloads", "SystemPolicyDownloadsFolder"),
        ("documents", "Documents", "SystemPolicyDocumentsFolder"),
        ("desktop", "Desktop", "SystemPolicyDesktopFolder"),
    ]
    .into_iter()
    .map(|(key, name, service)| PrivacyFolder {
        key: key.into(),
        path: home.join(name).display().to_string(),
        service: service.into(),
    })
    .collect()
}

fn inside(path: &Path, root: &Path) -> bool {
    if path.starts_with(root) {
        return true;
    }
    match (std::fs::canonicalize(path), std::fs::canonicalize(root)) {
        (Ok(path), Ok(root)) => path.starts_with(root),
        _ => false,
    }
}

/// The standard protected folders any live terminal is or was working in.
/// Initial, current and last foreground folders all count: a shell can move
/// back, and the foreground observer can momentarily lose a process.
pub(crate) fn folders_in_use(home: &Path, cwds: &[String]) -> Vec<PrivacyFolder> {
    standard_folders(home)
        .into_iter()
        .filter(|folder| {
            let root = Path::new(&folder.path);
            cwds.iter().map(Path::new).any(|cwd| inside(cwd, root))
        })
        .collect()
}

fn terminal_cwds(core: &Core) -> Vec<String> {
    let st = core.lock();
    let mut cwds = BTreeSet::new();
    for terminal in st.reg.terminals.values().filter(|t| t.is_live()) {
        cwds.insert(terminal.cwd.clone());
        if let Some(cwd) = &terminal.last_cwd {
            cwds.insert(cwd.clone());
        }
        if let Some(foreground) = &terminal.foreground {
            cwds.insert(foreground.cwd.clone());
        }
    }
    cwds.into_iter().collect()
}

fn folders_to_probe(core: &Core) -> Vec<PrivacyFolder> {
    let Some(home) = std::env::var_os("HOME") else { return Vec::new() };
    folders_in_use(Path::new(&home), &terminal_cwds(core))
}

struct ProbeWait {
    instance: String,
    pid: u32,
    seq: u32,
    answer: oneshot::Receiver<PrivacyReport>,
}

/// Queue one probe in every holder that declared support. The holder does the
/// filesystem IO because its process is the responsible privacy subject whose
/// kernel cache terminal programs use.
fn send_probe(core: &Arc<Core>, folders: Vec<PrivacyFolder>) -> Vec<ProbeWait> {
    if folders.is_empty() {
        return Vec::new();
    }
    let mut st = core.lock();
    let seq = st.privacy.next_probe;
    st.privacy.next_probe = st.privacy.next_probe.wrapping_add(1).max(1);
    let frame = proto::json_frame(proto::PRIVACY_PROBE, seq, &proto::PrivacyProbe { folders });
    let links: Vec<(String, u32)> =
        st.holders.iter().filter(|link| link.privacy_probe).map(|link| (link.instance.clone(), link.pid)).collect();
    let mut waits = Vec::new();
    for (instance, pid) in links {
        let (tx, answer) = oneshot::channel();
        st.privacy.waiting.insert((instance.clone(), seq), tx);
        if let Some(link) = st.holders.iter().find(|link| link.instance == instance) {
            link.send(&frame);
        }
        waits.push(ProbeWait { instance, pid, seq, answer });
    }
    waits
}

fn cleanup_probe(core: &Arc<Core>, seq: u32) {
    core.lock().privacy.waiting.retain(|(_, waiting), _| *waiting != seq);
}

fn no_probe() -> RpcError {
    RpcError::new(
        "unavailable",
        "no holder can probe macOS privacy access",
        "start a new terminal so a current holder adopts it; holders from older builds cannot be verified",
    )
}

async fn probe_folders(core: &Arc<Core>, folders: Vec<PrivacyFolder>) -> Result<Vec<HolderPrivacyReport>, RpcError> {
    let waits = send_probe(core, folders);
    if waits.is_empty() {
        return Err(no_probe());
    }
    let deadline = tokio::time::Instant::now() + PROBE_TIMEOUT;
    let mut reports = Vec::new();
    for wait in waits {
        let answer = match tokio::time::timeout_at(deadline, wait.answer).await {
            Ok(Ok(report)) => report,
            Ok(Err(_)) => {
                cleanup_probe(core, wait.seq);
                return Err(RpcError::new(
                    "unavailable",
                    "the holder closed the macOS privacy probe",
                    "retry; if it repeats, run hc server restart and check holder.log",
                ));
            }
            Err(_) => {
                cleanup_probe(core, wait.seq);
                return Err(RpcError::new(
                    "unavailable",
                    "the macOS privacy probe did not answer",
                    "a permission prompt may be waiting; answer it, then retry",
                ));
            }
        };
        reports.push(HolderPrivacyReport {
            holder: wait.instance,
            holder_pid: wait.pid,
            at_ms: now_ms(),
            folders: answer.folders,
        });
    }
    Ok(reports)
}

/// Probe the protected folders live terminals use. Empty means nothing is
/// protected right now, not that no holder answered.
pub(crate) async fn probe(core: &Arc<Core>) -> Result<Vec<HolderPrivacyReport>, RpcError> {
    let folders = folders_to_probe(core);
    if folders.is_empty() {
        return Ok(Vec::new());
    }
    probe_folders(core, folders).await
}

/// Forget a holder that left, and wake any probe waiting for it.
pub(crate) fn remove_holder(st: &mut State, instance: &str) {
    st.privacy.latest.remove(instance);
    st.privacy.waiting.retain(|(holder, _), _| holder != instance);
}

/// Records a holder's answer. Detection logging happens on transitions only;
/// `server.status` carries the latest state for clients.
pub(crate) fn report(st: &mut State, instance: &str, seq: u32, report: PrivacyReport) {
    let prior = st.privacy.latest.get(instance).cloned();
    let pid = st.holders.iter().find(|link| link.instance == instance).map_or(0, |link| link.pid);
    let fresh = prior.as_ref().is_none_or(|(_, prior_seq, _)| seq >= *prior_seq);
    let was: BTreeSet<&str> = prior
        .as_ref()
        .filter(|_| fresh)
        .map(|(_, _, report)| {
            report
                .folders
                .iter()
                .filter(|folder| folder.access == PrivacyAccess::Poisoned)
                .map(|folder| folder.folder.key.as_str())
                .collect()
        })
        .unwrap_or_default();
    for folder in report.folders.iter().filter(|folder| fresh && folder.access == PrivacyAccess::Poisoned) {
        if !was.contains(folder.folder.key.as_str()) {
            let _ = writeln!(
                std::io::stderr(),
                "core: macOS privacy cache poisoned: {} cannot be read while fresh writes still succeed (holder pid {}); run `hc server heal`",
                folder.folder.path,
                pid
            );
        }
    }
    if fresh {
        st.privacy.latest.insert(instance.into(), (now_ms(), seq, report.clone()));
    }
    if let Some(tx) = st.privacy.waiting.remove(&(instance.into(), seq)) {
        let _ = tx.send(report);
    }
}

/// Latest probe state for connected holders, suitable for `server.status`.
pub(crate) fn latest(st: &State) -> Vec<HolderPrivacyReport> {
    st.holders
        .iter()
        .filter_map(|link| {
            let (at_ms, _, report) = st.privacy.latest.get(&link.instance)?;
            Some(HolderPrivacyReport {
                holder: link.instance.clone(),
                holder_pid: link.pid,
                at_ms: *at_ms,
                folders: report.folders.clone(),
            })
        })
        .collect()
}

#[derive(Clone)]
struct Target {
    holder: String,
    holder_pid: u32,
    folder: PrivacyFolder,
}

fn poisoned(reports: &[HolderPrivacyReport]) -> Vec<Target> {
    let mut seen = BTreeSet::new();
    let mut targets = Vec::new();
    for report in reports {
        for folder in report.folders.iter().filter(|folder| folder.access == PrivacyAccess::Poisoned) {
            if seen.insert((report.holder.clone(), folder.folder.key.clone())) {
                targets.push(Target {
                    holder: report.holder.clone(),
                    holder_pid: report.holder_pid,
                    folder: folder.folder.clone(),
                });
            }
        }
    }
    targets
}

fn valid_client(client: &str) -> bool {
    !client.is_empty()
        && client.len() <= 256
        && client.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

fn client_error(detail: String) -> RpcError {
    RpcError::new(
        "unavailable",
        format!("cannot determine the macOS privacy client ({detail})"),
        "set tcc_client = \"dev.herdr.core\" (or the responsible app's bundle id) in config.toml, then retry",
    )
}

async fn detected_client(pid: u32) -> Result<String, RpcError> {
    let client = tokio::task::spawn_blocking(move || crate::platform::privacy_client(pid))
        .await
        .map_err(|e| RpcError::internal(format!("privacy client lookup ended: {e}")))?
        .map_err(|error| client_error(format!("holder pid {pid}: {error}")))?;
    client.identifier.filter(|id| valid_client(id)).ok_or_else(|| {
        let executable =
            client.executable.as_deref().map(|path| path.display().to_string()).unwrap_or("unknown".into());
        client_error(format!("responsible pid {}, executable {executable}", client.responsible_pid))
    })
}

async fn reset_one(service: String, client: String) -> PrivacyResetResult {
    let (service2, client2) = (service.clone(), client.clone());
    let result = tokio::task::spawn_blocking(move || crate::platform::privacy_reset(&service2, &client2)).await;
    let error = match result {
        Ok(Ok(())) => None,
        Ok(Err(error)) => Some(error.to_string()),
        Err(error) => Some(error.to_string()),
    };
    PrivacyResetResult { service, client, ok: error.is_none(), error }
}

fn target_folders(targets: &[Target]) -> Vec<PrivacyFolder> {
    let mut folders = BTreeMap::new();
    for target in targets {
        folders.entry(target.folder.key.clone()).or_insert_with(|| target.folder.clone());
    }
    folders.into_values().collect()
}

fn recovered(targets: &[Target], after: &[HolderPrivacyReport]) -> bool {
    targets.iter().all(|target| {
        after
            .iter()
            .find(|report| report.holder == target.holder)
            .and_then(|report| report.folders.iter().find(|folder| folder.folder.key == target.folder.key))
            .is_some_and(|folder| folder.access == PrivacyAccess::Accessible)
    })
}

async fn heal_after_probe(core: &Arc<Core>, before: Vec<HolderPrivacyReport>) -> Result<PrivacyHealResult, RpcError> {
    let targets = poisoned(&before);
    if targets.is_empty() {
        return Ok(PrivacyHealResult { needed: false, recovered: false, resets: Vec::new(), reports: before });
    }
    let settings = crate::config::load(&core.paths.config)?;
    let configured = settings.tcc_client.as_deref().map(str::trim).filter(|client| !client.is_empty());
    if let Some(client) = configured.filter(|client| !valid_client(client)) {
        return Err(RpcError::new(
            "config",
            format!("tcc_client {client:?} is not a bundle identifier"),
            "fix ~/.config/herdr-core/config.toml, then retry",
        ));
    }

    let mut jobs = BTreeSet::new();
    for target in &targets {
        let client = match configured {
            Some(client) => client.to_string(),
            None => detected_client(target.holder_pid).await?,
        };
        jobs.insert((target.folder.service.clone(), client));
    }
    let mut resets = Vec::new();
    for (service, client) in jobs {
        resets.push(reset_one(service, client).await);
    }
    let failed: Vec<String> = resets
        .iter()
        .filter(|reset| !reset.ok)
        .map(|reset| {
            format!("{} for {}: {}", reset.service, reset.client, reset.error.as_deref().unwrap_or("unknown error"))
        })
        .collect();
    if !failed.is_empty() {
        return Err(RpcError::new(
            "unavailable",
            format!("macOS privacy reset failed ({})", failed.join("; ")),
            "check the client id; resetting the wrong client can remove that app's folder grant",
        ));
    }

    tokio::time::sleep(Duration::from_millis(500)).await;
    let after = probe_folders(core, target_folders(&targets)).await.map_err(|error| {
        RpcError::new(
            "unavailable",
            format!("privacy access was reset, but verification failed: {}", error.message),
            "answer the macOS permission prompt, then run hc server status",
        )
    })?;
    Ok(PrivacyHealResult { needed: true, recovered: recovered(&targets, &after), resets, reports: after })
}

/// Verify the fingerprint, reset only the observed poisoned folder services,
/// then verify again in the same holder privacy context.
pub async fn heal(core: &Arc<Core>) -> Result<PrivacyHealResult, RpcError> {
    if !crate::platform::privacy_supported() {
        return Err(RpcError::new("unavailable", "macOS privacy recovery is supported only on macOS", ""));
    }
    let before = probe(core).await?;
    heal_after_probe(core, before).await
}

impl Core {
    /// Probe on a slow timer. The probe itself is a directory listing; only an
    /// EPERM there triggers the one-file write/read fingerprint check.
    pub async fn watch_privacy(self: Arc<Self>) {
        if !crate::platform::privacy_supported() {
            return;
        }
        loop {
            if let Ok(reports) = probe(&self).await {
                self.maybe_auto_heal(reports).await;
            }
            tokio::time::sleep(PROBE_INTERVAL).await;
        }
    }

    async fn maybe_auto_heal(self: &Arc<Self>, reports: Vec<HolderPrivacyReport>) {
        if !self.settings().tcc_auto_heal.unwrap_or(false) {
            return;
        }
        let now = Instant::now();
        let mut due = Vec::new();
        {
            let mut st = self.lock();
            for report in &reports {
                for folder in report.folders.iter().filter(|folder| folder.access == PrivacyAccess::Poisoned) {
                    let key = format!("{}:{}", report.holder, folder.folder.key);
                    let due_at =
                        st.privacy.auto_healed.get(&key).is_none_or(|at| now.duration_since(*at) >= AUTO_HEAL_GAP);
                    if due_at {
                        due.push((key, folder.folder.path.clone()));
                    }
                }
            }
            for (key, _) in &due {
                st.privacy.auto_healed.insert(key.clone(), now);
            }
        }
        if due.is_empty() {
            return;
        }
        let folders = due.iter().map(|(_, path)| path.as_str()).collect::<Vec<_>>().join(", ");
        let _ = writeln!(std::io::stderr(), "core: attempting configured macOS privacy auto-heal for {folders}");
        match heal_after_probe(self, reports).await {
            Ok(result) if result.recovered => eprintln!("core: macOS privacy auto-heal recovered access"),
            Ok(_) => {
                eprintln!("core: macOS privacy auto-heal reset access; verification is waiting for a grant or prompt")
            }
            Err(error) => eprintln!("core: macOS privacy auto-heal failed: {}", error.message),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_folders_are_matched_from_nested_and_unrelated_cwds() {
        let home = Path::new("/home/alice");
        let cwds = vec!["/home/alice/Documents/project".into(), "/tmp".into(), "/home/alice/Desktop".into()];
        let keys: Vec<_> = folders_in_use(home, &cwds).into_iter().map(|folder| folder.key).collect();
        assert_eq!(keys, ["documents", "desktop"]);
    }

    #[test]
    fn protected_folder_matching_does_not_confuse_similar_names() {
        let home = Path::new("/home/alice");
        let cwds = vec!["/home/alice/Documents-old".into(), "/home/alice/Downloaded".into()];
        assert!(folders_in_use(home, &cwds).is_empty());
    }

    #[test]
    fn tcc_clients_are_reverse_dns_like_tokens() {
        assert!(valid_client("dev.herdr.core") && valid_client("com.mitchellh.ghostty"));
        for bad in ["", "dev herdr core", "dev.herdr.core;rm", "dev/herdr/core", "dev.herdr.core\n"] {
            assert!(!valid_client(bad), "{bad:?}");
        }
    }

    #[test]
    fn recovery_requires_every_original_holder_folder_pair() {
        let folder = PrivacyFolder {
            key: "documents".into(),
            path: "/home/alice/Documents".into(),
            service: "SystemPolicyDocumentsFolder".into(),
        };
        let target = Target { holder: "h1".into(), holder_pid: 10, folder: folder.clone() };
        let mut report = PrivacyFolderReport { folder, access: PrivacyAccess::Denied, detail: None };
        let after =
            vec![HolderPrivacyReport { holder: "h1".into(), holder_pid: 10, at_ms: 1, folders: vec![report.clone()] }];
        assert!(!recovered(&[target.clone()], &after));
        report.access = PrivacyAccess::Accessible;
        let after = vec![HolderPrivacyReport { holder: "h1".into(), holder_pid: 10, at_ms: 1, folders: vec![report] }];
        assert!(recovered(&[target], &after));
    }
}
