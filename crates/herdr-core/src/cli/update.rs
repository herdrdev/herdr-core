//! `hc update`: swap this hc for another build, keep the terminals running.

use super::*;

/// What a binary says it is (`hc 0.2.0`), if it is a working hc.
pub(super) fn version_of(path: &std::path::Path) -> Option<String> {
    let out = std::process::Command::new(path).arg("--version").stdin(std::process::Stdio::null()).output().ok()?;
    let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && v.starts_with("hc ")).then_some(v)
}

/// A release name for `--version`: `0.1.4` (it goes into a URL).
pub(super) fn release_version(s: &str) -> Result<String, String> {
    let parts: Vec<&str> = s.split('.').collect();
    let number = |p: &&str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    if parts.len() == 3 && parts.iter().all(number) {
        Ok(s.into())
    } else {
        Err(format!("expected a release like 0.1.4, got {s:?}"))
    }
}

/// `hc 0.1.9` is older than `hc 0.2.0`; anything unparsed is not older.
pub(super) fn older(a: &str, b: &str) -> bool {
    let parts = |v: &str| -> Option<Vec<u64>> {
        v.strip_prefix("hc ")?.split(['.', '-']).take(3).map(|p| p.parse().ok()).collect()
    };
    matches!((parts(a), parts(b)), (Some(a), Some(b)) if a < b)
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
    if let Some(home_version) = crate::home::running_version()
        && (home_version.is_empty() || older(&format!("hc {home_version}"), &this))
        && let Ok(exe) = std::env::current_exe()
    {
        match crate::home::restart_with(&exe) {
            Ok(()) => {
                out.json["home_restarted"] = true.into();
                out.human.push_str("; older Home restarted");
            }
            Err(err) => {
                out.json["home_restarted"] = false.into();
                out.human.push_str(&format!("; older Home could not be restarted ({err}); run `hc home init` with `--ip` or `--host` again if this is a public Home"));
            }
        }
    }
    Ok(out)
}

/// Finds a working installed `hc` when `--from` is the running binary itself:
/// first the binary running this session's core, then the default user install
/// directory (never grabbing unrelated binaries from PATH).
fn find_installed_other_than(paths: &Paths, exclude: &std::path::Path) -> Option<(std::path::PathBuf, String)> {
    let mut candidates = Vec::new();
    if let Some(stream) = client::connect_existing(paths)
        && let Ok(status) = client::call(&stream, "server.status", json!({}))
        && let Some(pid) = status["pid"].as_u64().and_then(|p| u32::try_from(p).ok())
        && let Some(exe) = crate::platform::process_exe(pid)
    {
        candidates.push(exe);
    }
    candidates.extend(crate::platform::default_install_candidates());
    for candidate in candidates {
        if let Ok(canon) = candidate.canonicalize()
            && canon.is_file()
            && canon != exclude
            && let Some(version) = version_of(&canon)
        {
            return Some((canon, version));
        }
    }
    None
}

/// Swaps the binary this hc runs from for `from`, then restarts the core
/// the planned way: every terminal keeps running. One swap path, for people
/// and for apps that bundle hc.
pub(super) fn update(paths: &Paths, from: &std::path::Path, force: bool) -> Result<Out, RpcError> {
    let source = crate::platform::update_source(from);
    let from = source.as_path();
    let refused = |why: String, hint: &str| RpcError::new("refused", why, hint);
    let exe = std::env::current_exe().and_then(|e| e.canonicalize()).map_err(|e| RpcError::internal(e.to_string()))?;
    let from_canon = from.canonicalize().ok();
    let (dest, dest_version) = if from_canon.as_deref() == Some(exe.as_path()) {
        let (path, version) = find_installed_other_than(paths, &exe).ok_or_else(|| {
            refused(
                format!("{} is the --from source itself; refusing to replace it in place", exe.display()),
                &format!("run your installed hc instead: hc update --from {}", from.display()),
            )
        })?;
        (path, Some(version))
    } else {
        (exe.clone(), None)
    };
    let shown = dest.display().to_string();
    if let Some(manager) = client::installed_by_path(&dest) {
        let how = match manager {
            "homebrew" => "brew upgrade herdr-core",
            "nix" => "update it in your Nix configuration",
            "mise" => "mise upgrade herdr-core",
            "scoop" => "scoop update herdr-core",
            _ => {
                return Err(refused(
                    format!("{} isn't writable by you", dest.parent().unwrap().display()),
                    "update herdr-core the way it was installed (package manager, or sudo)",
                ));
            }
        };
        return Err(refused(format!("{shown} belongs to {manager}"), how));
    }
    let was = dest_version.unwrap_or_else(|| format!("hc {}", env!("CARGO_PKG_VERSION")));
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
    let status = if dest != exe {
        let out = std::process::Command::new(&dest)
            .args(["--json", "server", "restart"])
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| RpcError::internal(e.to_string()))?;
        if !out.status.success() {
            return Err(RpcError::internal(String::from_utf8_lossy(&out.stderr).trim().to_string()));
        }
        serde_json::from_slice(&out.stdout).map_err(|e| RpcError::internal(e.to_string()))?
    } else {
        call(paths, "server.status", json!({}))?
    };
    let mut human = format!(
        "{shown}: {was} -> {now}; core running again (pid {}), terminals kept{}",
        status["pid"],
        crate::platform::privacy_upgrade_notice(&dest)
    );
    let mut json = json!({"path": shown, "was": was, "now": now, "restarted": restarted, "pid": status["pid"]});
    if crate::home::running_version().is_some() {
        match crate::home::restart_with(&dest) {
            Ok(()) => {
                json["home_restarted"] = true.into();
                human.push_str("; Home restarted");
            }
            Err(err) => {
                json["home_restarted"] = false.into();
                human.push_str(&format!("; Home could not be restarted ({err}); run `hc home init` with `--ip` or `--host` again if this is a public Home"));
            }
        }
    }
    Ok(Out { json, human })
}
