//! `hc update`: swap this hc for another build, keep the terminals running.

use super::*;

/// What a binary says it is (`hc 0.2.0`), if it is a working hc.
pub(super) fn version_of(path: &std::path::Path) -> Option<String> {
    let out = std::process::Command::new(path).arg("--version").stdin(std::process::Stdio::null()).output().ok()?;
    let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && v.starts_with("hc ")).then_some(v)
}

/// A release name for `--version`: `0.1.4`, or Quoterm's `0.1.4-qt.2` (it goes into a URL).
pub(super) fn release_version(s: &str) -> Result<String, String> {
    if version_key(s).is_some() {
        Ok(s.into())
    } else {
        Err(format!("expected a release like 0.1.4 or 0.1.4-qt.1, got {s:?}"))
    }
}

/// `0.1.4` → (0, 1, 4, 0); Quoterm's `0.1.4-qt.2` → (0, 1, 4, 2): its own
/// releases on top of Herdr's 0.1.4, older than Herdr's 0.1.5. Quoterm's
/// releases count from qt.1: `qt.0` (or `qt.01`) is no release name, so it
/// can never sort level with Herdr's own 0.1.4.
fn version_key(s: &str) -> Option<(u64, u64, u64, u64)> {
    let number = |p: &str| (!p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())).then(|| p.parse().ok()).flatten();
    let (base, qt) = match s.split_once('-') {
        Some((base, suffix)) => {
            let n = suffix.strip_prefix("qt.")?;
            (base, number(n).filter(|_| !n.starts_with('0'))?)
        }
        None => (s, 0),
    };
    let mut parts = base.split('.').map(number);
    let key = (parts.next()??, parts.next()??, parts.next()??, qt);
    parts.next().is_none().then_some(key)
}

/// `hc 0.1.9` is older than `hc 0.2.0`, `hc 0.1.9` than `hc 0.1.9-qt.1`;
/// anything unparsed is not older.
pub(super) fn older(a: &str, b: &str) -> bool {
    let key = |v: &str| version_key(v.strip_prefix("hc ")?);
    matches!((key(a), key(b)), (Some(a), Some(b)) if a < b)
}

/// The installed binary can be current while a core started before it was
/// replaced is still running. Do not start a core just to check its version.
pub(super) fn up_to_date(paths: &Paths, release: &str, human: String) -> Result<Out, RpcError> {
    let this = format!("hc {}", env!("CARGO_PKG_VERSION"));
    let mut out = Out { json: json!({"release": release, "now": this, "updated": false}), human };
    if let Some(stream) = client::connect_existing(paths) {
        let status = client::call(&stream, "server.status", json!({}))?;
        if older(&format!("hc {}", status["version"].as_str().unwrap_or_default()), &this) {
            client::call(&stream, "server.restart", json!({}))?;
            wait_closed(&stream);
            let status = call(paths, "server.status", json!({}))?;
            out.json["restarted"] = true.into();
            out.json["pid"] = status["pid"].clone();
            out.human.push_str(&format!("; older core restarted (pid {}), terminals kept", status["pid"]));
        }
    }
    Ok(out)
}

/// Swaps the binary this hc runs from for `from`, then restarts the core
/// the planned way: every terminal keeps running. One swap path, for people
/// and for apps that bundle hc.
pub(super) fn update(paths: &Paths, from: &std::path::Path, force: bool) -> Result<Out, RpcError> {
    let source = crate::platform::update_source(from);
    let from = source.as_path();
    let refused = |why: String, hint: &str| RpcError::new("refused", why, hint);
    let dest = std::env::current_exe().and_then(|e| e.canonicalize()).map_err(|e| RpcError::internal(e.to_string()))?;
    let shown = dest.display().to_string();
    if let Some(manager) = client::installed_by() {
        let how = match manager {
            "homebrew" => "brew upgrade herdr-core",
            "nix" => "update it in your Nix configuration",
            "mise" => "mise upgrade herdr-core",
            _ => {
                return Err(refused(
                    format!("{} isn't writable by you", dest.parent().unwrap().display()),
                    "update herdr-core the way it was installed (package manager, or sudo)",
                ));
            }
        };
        return Err(refused(format!("{shown} belongs to {manager}"), how));
    }
    let was = format!("hc {}", env!("CARGO_PKG_VERSION"));
    let now = version_of(from).ok_or_else(|| refused(format!("{} is not a working hc", from.display()), ""))?;
    if older(&now, &was) && !force {
        return Err(refused(format!("{now} is older than this {was}"), "--force to go back anyway"));
    }
    // Staged beside it, checked, then swapped in: never a half-written hc.
    crate::platform::swap_in(from, &dest, |staged| version_of(staged).as_deref() == Some(now.as_str())).map_err(
        |e| match (e.kind(), crate::platform::bundle_update_hint()) {
            (std::io::ErrorKind::InvalidData, _) => refused(format!("the copy of {} does not run", from.display()), ""),
            (std::io::ErrorKind::InvalidInput, Some(hint)) => refused(e.to_string(), hint),
            _ => RpcError::internal(format!("cannot replace {shown}: {e}")),
        },
    )?;
    let restarted = match client::connect_existing(paths) {
        Some(stream) => {
            client::call(&stream, "server.restart", json!({}))?;
            wait_closed(&stream);
            true
        }
        None => false,
    };
    let status = call(paths, "server.status", json!({}))?;
    let human = format!(
        "{shown}: {was} -> {now}; core running again (pid {}), terminals kept{}",
        status["pid"],
        crate::platform::privacy_upgrade_notice(&dest)
    );
    Ok(Out {
        json: json!({"path": shown, "was": was, "now": now, "restarted": restarted, "pid": status["pid"]}),
        human,
    })
}
