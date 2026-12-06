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
use std::time::Duration;
use tokio::sync::oneshot;

/// Slow enough to be noiseless beside a terminal stream, fast enough that a
/// worktree under a protected folder is not left unreadable for long.
pub const PROBE_INTERVAL: Duration = Duration::from_secs(5 * 60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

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
    /// The kernel-cache fingerprint: listing fails with EPERM while stat
    /// succeeds and a newly-created file can be written and read back. A
    /// deliberate "Don't Allow" can present the same fingerprint at the
    /// syscall level (fresh files punch through a folder denial), so only
    /// the person knows which one it is — resetting is always their call.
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

/// A live descendant of the holder whose executable file is gone. macOS
/// cannot build its TCC attribution chain, which is what re-poisons the
/// kernel cache right after a recovery (herdr-core#508). The fix is not a
/// reset: restart the terminal that runs it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UnlinkedProcess {
    pub pid: u32,
    /// The process name even when its path is already unresolvable.
    pub name: String,
    /// Its last executable path, when the kernel still resolves one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PrivacyReport {
    pub folders: Vec<PrivacyFolderReport>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unlinked: Vec<UnlinkedProcess>,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct HolderPrivacyReport {
    /// The holder instance, matching `server.status`'s holder information.
    pub holder: String,
    pub holder_pid: u32,
    pub at_ms: u64,
    pub folders: Vec<PrivacyFolderReport>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unlinked: Vec<UnlinkedProcess>,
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

/// A probe the core is waiting on. `full` means it covered every folder the
/// holder's terminals use, so folders missing from its answer are no longer
/// in use and drop out of the recorded state; anything else merges per folder.
struct PendingProbe {
    answer: oneshot::Sender<PrivacyReport>,
    full: bool,
}

pub struct PrivacyState {
    next_probe: u32,
    waiting: HashMap<(String, u32), PendingProbe>,
    latest: BTreeMap<String, (u64, u32, PrivacyReport)>,
}

impl Default for PrivacyState {
    fn default() -> Self {
        Self { next_probe: 1, waiting: HashMap::new(), latest: BTreeMap::new() }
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

/// Live-terminal working folders, grouped by the holder answerable for them.
/// Probing is scoped this way: a holder is never asked about folders none of
/// its terminals use, so one busy corner cannot prompt or block the rest.
fn cwds_by_holder(st: &State) -> BTreeMap<String, Vec<String>> {
    let mut grouped: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for terminal in st.reg.terminals.values().filter(|t| t.is_live()) {
        let Some(holder) = terminal.holder.clone() else { continue };
        let cwds = grouped.entry(holder).or_default();
        cwds.insert(terminal.cwd.clone());
        if let Some(cwd) = &terminal.last_cwd {
            cwds.insert(cwd.clone());
        }
        if let Some(foreground) = &terminal.foreground {
            cwds.insert(foreground.cwd.clone());
        }
    }
    grouped.into_iter().map(|(holder, cwds)| (holder, cwds.into_iter().collect())).collect()
}

/// The probe plan: which protected folders each holder must answer for.
fn probe_plan(core: &Core) -> BTreeMap<String, Vec<PrivacyFolder>> {
    let Some(home) = std::env::var_os("HOME") else { return BTreeMap::new() };
    let home = Path::new(&home);
    cwds_by_holder(&core.lock())
        .into_iter()
        .map(|(holder, cwds)| (holder, folders_in_use(home, &cwds)))
        .filter(|(_, folders)| !folders.is_empty())
        .collect()
}

struct ProbeWait {
    instance: String,
    pid: u32,
    seq: u32,
    answer: oneshot::Receiver<PrivacyReport>,
}

/// Queue one probe per holder in the plan. The holder does the filesystem IO
/// because its process is the responsible privacy subject whose kernel cache
/// terminal programs use.
fn send_probe(core: &Arc<Core>, plan: BTreeMap<String, Vec<PrivacyFolder>>, full: bool) -> Vec<ProbeWait> {
    if plan.is_empty() {
        return Vec::new();
    }
    let mut st = core.lock();
    let seq = st.privacy.next_probe;
    st.privacy.next_probe = st.privacy.next_probe.wrapping_add(1).max(1);
    let mut waits = Vec::new();
    for (instance, folders) in plan {
        let Some(index) = st.holders.iter().position(|link| link.instance == instance && link.privacy_probe) else {
            continue;
        };
        let frame = proto::json_frame(proto::PRIVACY_PROBE, seq, &proto::PrivacyProbe { folders });
        let (tx, answer) = oneshot::channel();
        st.privacy.waiting.insert((instance.clone(), seq), PendingProbe { answer: tx, full });
        let pid = st.holders[index].pid;
        st.holders[index].send(&frame);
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

async fn probe_planned(
    core: &Arc<Core>,
    plan: BTreeMap<String, Vec<PrivacyFolder>>,
    full: bool,
) -> Result<Vec<HolderPrivacyReport>, RpcError> {
    let waits = send_probe(core, plan, full);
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
            unlinked: answer.unlinked,
        });
    }
    Ok(reports)
}

/// Probe state only describes holders the current plan covers. A holder
/// whose terminals all left the protected folders keeps nothing — otherwise
/// warnings would outlive the very usage they describe.
fn retain_planned(st: &mut State, plan: &BTreeMap<String, Vec<PrivacyFolder>>) {
    st.privacy.latest.retain(|holder, _| plan.contains_key(holder));
}

/// Probe the protected folders live terminals use, per holder. Empty means
/// nothing is protected right now, not that no holder answered.
pub(crate) async fn probe(core: &Arc<Core>) -> Result<Vec<HolderPrivacyReport>, RpcError> {
    let plan = probe_plan(core);
    retain_planned(&mut core.lock(), &plan);
    if plan.is_empty() {
        return Ok(Vec::new());
    }
    probe_planned(core, plan, true).await
}

/// Forget a holder that left, and wake any probe waiting for it.
pub(crate) fn remove_holder(st: &mut State, instance: &str) {
    st.privacy.latest.remove(instance);
    st.privacy.waiting.retain(|(holder, _), _| holder != instance);
}

fn poisoned_keys(report: &PrivacyReport) -> BTreeSet<&str> {
    report
        .folders
        .iter()
        .filter(|folder| folder.access == PrivacyAccess::Poisoned)
        .map(|folder| folder.folder.key.as_str())
        .collect()
}

/// Records a holder's answer. A full answer replaces the holder's state (what
/// it does not cover is no longer in use); a targeted answer — verification
/// after a reset — merges per folder so the rest of the state survives.
/// Detection logging happens on transitions only; `server.status` carries
/// the latest state for clients.
pub(crate) fn report(st: &mut State, instance: &str, seq: u32, report: PrivacyReport) {
    let full = st.privacy.waiting.get(&(instance.into(), seq)).is_some_and(|pending| pending.full);
    let prior = st.privacy.latest.get(instance).cloned();
    let pid = st.holders.iter().find(|link| link.instance == instance).map_or(0, |link| link.pid);
    let fresh = prior.as_ref().is_none_or(|(_, prior_seq, _)| seq >= *prior_seq);
    if fresh {
        let was = prior.as_ref().map(|(_, _, prior)| poisoned_keys(prior)).unwrap_or_default();
        let folders: Vec<PrivacyFolderReport> = if full {
            report.folders.clone()
        } else {
            let mut by_key: BTreeMap<String, PrivacyFolderReport> = prior
                .as_ref()
                .map(|(_, _, prior)| {
                    prior.folders.iter().map(|folder| (folder.folder.key.clone(), folder.clone())).collect()
                })
                .unwrap_or_default();
            for folder in &report.folders {
                by_key.insert(folder.folder.key.clone(), folder.clone());
            }
            by_key.into_values().collect()
        };
        let merged = PrivacyReport { folders, unlinked: report.unlinked.clone() };
        for folder in merged.folders.iter().filter(|folder| folder.access == PrivacyAccess::Poisoned) {
            if !was.contains(folder.folder.key.as_str()) {
                let _ = writeln!(
                    std::io::stderr(),
                    "core: macOS privacy cache looks poisoned: {} cannot be read while fresh writes still succeed (holder pid {}); run `hc server heal`",
                    folder.folder.path,
                    pid
                );
            }
        }
        // Deleted-executable warnings only speak up alongside an actual
        // poisoned fingerprint: without one they are a possibility, not an
        // observation, and rebuilding under a long-running dev server would
        // nag people who are not affected at all.
        let any_poisoned = merged.folders.iter().any(|folder| folder.access == PrivacyAccess::Poisoned);
        let stale: BTreeSet<u32> = prior
            .as_ref()
            .map(|(_, _, prior)| prior.unlinked.iter().map(|process| process.pid).collect())
            .unwrap_or_default();
        for process in merged.unlinked.iter().filter(|process| !stale.contains(&process.pid)) {
            if any_poisoned {
                let _ = writeln!(
                    std::io::stderr(),
                    "core: pid {} ({}) runs a deleted executable, which can re-poison the macOS privacy cache; restart its terminal",
                    process.pid,
                    process.name
                );
            }
        }
        st.privacy.latest.insert(instance.into(), (now_ms(), seq, merged));
    }
    if let Some(pending) = st.privacy.waiting.remove(&(instance.into(), seq)) {
        let _ = pending.answer.send(report);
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
                unlinked: report.unlinked.clone(),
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

/// Bundle-identifier shape: reverse-DNS tokens. The dot rules out linker
/// identifiers like `herdr_core-<hash>` that ad-hoc signed binaries carry;
/// feeding one of those to `tccutil reset` would reset nothing real.
fn valid_client(client: &str) -> bool {
    let mut parts = client.split('.');
    client.len() <= 256
        && client.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        && parts.clone().count() >= 2
        && parts.all(|part| !part.is_empty() && !part.starts_with('-'))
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

/// Verification coverage after a reset, scoped to the holders that own each
/// poisoned folder — never a broadcast to unrelated holders.
fn target_plan(targets: &[Target]) -> BTreeMap<String, Vec<PrivacyFolder>> {
    let mut plan: BTreeMap<String, BTreeMap<String, PrivacyFolder>> = BTreeMap::new();
    for target in targets {
        plan.entry(target.holder.clone()).or_default().insert(target.folder.key.clone(), target.folder.clone());
    }
    plan.into_iter().map(|(holder, folders)| (holder, folders.into_values().collect())).collect()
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

fn verification_error(error: RpcError) -> RpcError {
    let RpcError { message, hint, .. } = error;
    let hint = if hint.is_empty() { "run hc server status".into() } else { hint };
    RpcError::new("unavailable", format!("privacy access was reset, but verification failed: {message}"), hint)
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
    let after = probe_planned(core, target_plan(&targets), false).await.map_err(verification_error)?;
    Ok(PrivacyHealResult { needed: true, recovered: recovered(&targets, &after), resets, reports: after })
}

/// Verify the fingerprint, reset only the observed poisoned folder services,
/// then verify again in the same holder privacy context. One heal at a time:
/// an overlapping reset can remove the grant the person just approved.
pub async fn heal(core: &Arc<Core>) -> Result<PrivacyHealResult, RpcError> {
    if !crate::platform::privacy_supported() {
        return Err(RpcError::new("unavailable", "macOS privacy recovery is supported only on macOS", ""));
    }
    let Ok(_in_flight) = core.privacy_heal.try_lock() else {
        return Err(RpcError::new(
            "unavailable",
            "a macOS privacy heal is already running",
            "wait for it; a permission prompt may be holding it",
        ));
    };
    let before = probe(core).await?;
    heal_after_probe(core, before).await
}

impl Core {
    /// Probe on a slow timer. The probe itself is a directory listing; only an
    /// EPERM there triggers the one-file write/read fingerprint check. The
    /// first round waits a little so the foreground observer can settle.
    pub async fn watch_privacy(self: Arc<Self>) {
        if !crate::platform::privacy_supported() {
            return;
        }
        tokio::time::sleep(Duration::from_secs(15)).await;
        loop {
            let _ = probe(&self).await;
            tokio::time::sleep(PROBE_INTERVAL).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(key: &str) -> PrivacyFolder {
        PrivacyFolder { key: key.into(), path: format!("/home/alice/{key}"), service: format!("Service{}", key) }
    }

    fn folder_report(key: &str, access: PrivacyAccess) -> PrivacyFolderReport {
        PrivacyFolderReport { folder: folder(key), access, detail: None }
    }

    fn answer(folders: Vec<PrivacyFolderReport>) -> PrivacyReport {
        PrivacyReport { folders, unlinked: Vec::new() }
    }

    fn holder_report(folders: Vec<PrivacyFolderReport>) -> HolderPrivacyReport {
        HolderPrivacyReport { holder: "h1".into(), holder_pid: 10, at_ms: 1, folders, unlinked: Vec::new() }
    }

    fn access_of(st: &State, key: &str) -> Option<PrivacyAccess> {
        st.privacy
            .latest
            .get("h1")
            .and_then(|(_, _, report)| report.folders.iter().find(|folder| folder.folder.key == key))
            .map(|folder| folder.access)
    }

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
    fn probe_plans_scope_folders_to_the_holder_whose_terminals_use_them() {
        let mut st = State::default();
        let mut reg = crate::terminals::Registry::default();
        for (cwd, holder) in [("/home/alice/Documents", "h1"), ("/home/alice/Downloads", "h2"), ("/tmp", "h2")] {
            let id = reg
                .create(
                    crate::terminals::NewTerminal { argv: vec!["sh".into()], cwd: cwd.into(), ..Default::default() },
                    0,
                )
                .unwrap();
            reg.terminals.get_mut(&id).unwrap().holder = Some(holder.into());
        }
        st.reg = reg;
        let grouped = cwds_by_holder(&st);
        assert_eq!(grouped.len(), 2);
        assert!(grouped["h1"].iter().any(|cwd| cwd.contains("Documents")));
        assert!(!grouped["h1"].iter().any(|cwd| cwd.contains("Downloads")));
        assert!(grouped["h2"].iter().any(|cwd| cwd.contains("Downloads")));
    }

    #[test]
    fn tcc_clients_are_reverse_dns_like_tokens() {
        assert!(valid_client("dev.herdr.core") && valid_client("com.mitchellh.ghostty"));
        for bad in [
            "",
            "dev herdr core",
            "dev.herdr.core;rm",
            "dev/herdr/core",
            "dev.herdr.core\n",
            // Degenerate dot shapes are not reverse-DNS identifiers.
            ".",
            "..",
            ".a",
            "a.",
            "-a.b",
            // Linker identifiers of ad-hoc signed binaries have no dot.
            "herdr_core-629c69bcddc1771c",
        ] {
            assert!(!valid_client(bad), "{bad:?}");
        }
    }

    #[test]
    fn targeted_reports_merge_per_folder_instead_of_replacing() {
        let mut st = State::default();
        report(
            &mut st,
            "h1",
            1,
            answer(vec![
                folder_report("downloads", PrivacyAccess::Poisoned),
                folder_report("documents", PrivacyAccess::Poisoned),
            ]),
        );
        // Verification after a reset covers only the reset folder; the rest of
        // the holder's state must survive it.
        report(&mut st, "h1", 2, answer(vec![folder_report("downloads", PrivacyAccess::Accessible)]));
        assert_eq!(access_of(&st, "downloads"), Some(PrivacyAccess::Accessible));
        assert_eq!(access_of(&st, "documents"), Some(PrivacyAccess::Poisoned));
    }

    #[test]
    fn full_reports_drop_folders_no_longer_in_use() {
        let mut st = State::default();
        report(
            &mut st,
            "h1",
            1,
            answer(vec![
                folder_report("downloads", PrivacyAccess::Poisoned),
                folder_report("documents", PrivacyAccess::Poisoned),
            ]),
        );
        let (tx, _rx) = oneshot::channel();
        st.privacy.waiting.insert(("h1".into(), 2), PendingProbe { answer: tx, full: true });
        report(&mut st, "h1", 2, answer(vec![folder_report("documents", PrivacyAccess::Accessible)]));
        assert_eq!(access_of(&st, "downloads"), None);
        assert_eq!(access_of(&st, "documents"), Some(PrivacyAccess::Accessible));
    }

    #[test]
    fn stale_reports_never_overwrite_newer_state_but_still_answer() {
        let mut st = State::default();
        report(&mut st, "h1", 5, answer(vec![folder_report("downloads", PrivacyAccess::Accessible)]));
        let (tx, mut rx) = oneshot::channel();
        st.privacy.waiting.insert(("h1".into(), 3), PendingProbe { answer: tx, full: true });
        report(&mut st, "h1", 3, answer(vec![folder_report("downloads", PrivacyAccess::Poisoned)]));
        assert_eq!(access_of(&st, "downloads"), Some(PrivacyAccess::Accessible));
        assert!(rx.try_recv().is_ok(), "the waiter still gets its answer");
        assert!(st.privacy.waiting.is_empty());
    }

    #[test]
    fn retain_planned_drops_phantoms_of_departed_usage() {
        let mut st = State::default();
        report(&mut st, "h1", 1, answer(vec![folder_report("downloads", PrivacyAccess::Poisoned)]));
        report(&mut st, "h2", 1, answer(vec![folder_report("documents", PrivacyAccess::Poisoned)]));
        // Only h2 still uses a protected folder; h1's warning must not outlive its usage.
        let plan = BTreeMap::from([("h2".to_string(), vec![folder("documents")])]);
        retain_planned(&mut st, &plan);
        assert_eq!(access_of(&st, "downloads"), None, "h1 state is dropped");
        assert!(st.privacy.latest.contains_key("h2"), "h2 state survives");
        // And an entirely empty plan clears everything.
        retain_planned(&mut st, &BTreeMap::new());
        assert!(st.privacy.latest.is_empty());
    }

    #[test]
    fn remove_holder_forgets_its_state_and_probes() {
        let mut st = State::default();
        report(&mut st, "h1", 1, answer(vec![folder_report("downloads", PrivacyAccess::Poisoned)]));
        let (tx, _rx) = oneshot::channel();
        st.privacy.waiting.insert(("h1".into(), 2), PendingProbe { answer: tx, full: true });
        remove_holder(&mut st, "h1");
        assert!(st.privacy.latest.is_empty() && st.privacy.waiting.is_empty());
    }

    #[test]
    fn verification_errors_keep_probe_specific_hints() {
        for (source, want) in [
            (
                RpcError::new(
                    "unavailable",
                    "the holder closed the macOS privacy probe",
                    "retry; if it repeats, run hc server restart and check holder.log",
                ),
                "retry; if it repeats, run hc server restart and check holder.log",
            ),
            (
                no_probe(),
                "start a new terminal so a current holder adopts it; holders from older builds cannot be verified",
            ),
            (RpcError::new("unavailable", "unexpected verification failure", ""), "run hc server status"),
        ] {
            let wrapped = verification_error(source);
            assert!(wrapped.message.starts_with("privacy access was reset, but verification failed: "), "{wrapped:?}");
            assert_eq!(wrapped.hint, want);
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
        let after = vec![holder_report(vec![report.clone()])];
        assert!(!recovered(std::slice::from_ref(&target), &after));
        report.access = PrivacyAccess::Accessible;
        let after = vec![holder_report(vec![report])];
        assert!(recovered(&[target], &after));
    }

    #[test]
    fn verification_plans_group_target_folders_by_holder() {
        let targets = vec![
            Target { holder: "h1".into(), holder_pid: 10, folder: folder("downloads") },
            Target { holder: "h1".into(), holder_pid: 10, folder: folder("documents") },
            Target { holder: "h2".into(), holder_pid: 20, folder: folder("downloads") },
        ];
        let plan = target_plan(&targets);
        assert_eq!(plan.len(), 2);
        assert_eq!(plan["h1"].len(), 2);
        assert_eq!(plan["h2"].len(), 1);
    }
}
