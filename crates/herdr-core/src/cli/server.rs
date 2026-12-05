//! `hc server …`: starting, stopping and restarting the core.

use super::*;

#[derive(Subcommand)]
pub(super) enum ServerCmd {
    /// Start a stopped core using this shell's environment.
    Start,
    Stop,
    Status,
    /// Repair macOS protected-folder access after the kernel TCC cache is poisoned.
    Heal,
    /// Restart the core with its existing environment. Running programs stay alive.
    ///
    /// If the core is stopped, it starts with the platform's default environment.
    /// Use --fresh to take this shell's environment.
    Restart {
        /// Take this shell's environment for new terminals; run from a terminal outside Herdr.
        #[arg(long)]
        fresh: bool,
    },
}

pub(super) fn describe_privacy_heal(result: &Value) -> String {
    if result["needed"] != true {
        if result["reports"].as_array().is_some_and(Vec::is_empty) {
            return "no macOS protected-folder terminal use to probe".into();
        }
        return "no poisoned macOS privacy cache observed".into();
    }
    let reset = |reset: &Value| {
        format!("{} for {}", reset["service"].as_str().unwrap_or("?"), reset["client"].as_str().unwrap_or("?"))
    };
    let resets: Vec<_> = result["resets"].as_array().into_iter().flatten().map(reset).collect();
    let what = if resets.is_empty() { "the poisoned services".into() } else { resets.join(", ") };
    let mut unlinked: Vec<String> = result["reports"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|holder| holder["unlinked"].as_array().into_iter().flatten())
        .filter_map(|process| {
            let pid = process["pid"].as_u64()?;
            let name = process["name"].as_str().unwrap_or("?");
            Some(format!("{name} (pid {pid})"))
        })
        .collect();
    unlinked.sort_unstable();
    unlinked.dedup();
    // A deleted-executable process re-poisons the cache right after the
    // reset — the person must restart its terminal, not reset again.
    let reminder = if unlinked.is_empty() {
        String::new()
    } else {
        format!("; restart the terminals of {}, which can re-poison the cache", unlinked.join(", "))
    };
    if result["recovered"] == true {
        format!("macOS privacy access recovered; reset {what}{reminder}")
    } else {
        format!(
            "reset {what}; access is not verified yet — answer the macOS permission prompt, then run hc server status{reminder}"
        )
    }
}

pub(super) fn restart(paths: &Paths, fresh: bool) -> Result<(), RpcError> {
    if fresh && std::env::var_os("HC_TERMINAL_ID").is_some() {
        eprintln!(
            "hc: this shell carries Herdr's environment; run --fresh from a terminal outside Herdr or unset unwanted variables first"
        );
    }
    let environment: std::collections::BTreeMap<_, _> =
        crate::platform::utf8_vars().filter(|(k, _)| !k.starts_with('=')).collect();
    let Some(stream) = client::connect_existing(paths) else {
        if fresh {
            crate::restart::prepare_start(paths, environment).map_err(|e| {
                RpcError::new("unavailable", e.to_string(), "retry hc server restart --fresh once the core is running")
            })?;
        }
        return Ok(());
    };
    let params = if fresh {
        let hello = client::call(&stream, "hello", json!({}))?;
        if !hello["features"].as_array().is_some_and(|f| f.contains(&json!("restart_environment"))) {
            return Err(RpcError::new(
                "refused",
                "--fresh needs a newer running core",
                "run hc update, then retry hc server restart --fresh",
            ));
        }
        json!({"environment": environment})
    } else {
        json!({})
    };
    client::call(&stream, "server.restart", params)?;
    wait_closed(&stream);
    Ok(())
}

/// Stops the core and returns once it has exited (its connection closes).
pub(super) fn stop(paths: &Paths) -> Result<Out, RpcError> {
    let Some(stream) = client::connect_existing(paths) else {
        crate::restart::discard_if_stopped(paths);
        return Ok(Out { json: json!({"stopped": false}), human: "no core running".into() });
    };
    let r = client::call(&stream, "server.stop", json!({}))?;
    wait_closed(&stream);
    Ok(Out { json: r, human: "core stopped".into() })
}

/// The core closes every connection when its process exits.
pub(super) fn wait_closed(stream: &crate::platform::Stream) {
    stream.set_read_timeout(Some(std::time::Duration::from_secs(30))).ok();
    let _ = (&*stream).read_to_end(&mut Vec::new());
}
