use super::*;

/// Runs `hc home invite --json` over the shared SSH login, if one is open.
pub fn fetch_home_invite(paths: &crate::paths::Paths, raw_target: &str) -> std::io::Result<String> {
    let target = ssh_target(raw_target.to_owned());
    check_target(Reach { target: &target, via: false }).map_err(|e| std::io::Error::other(e.message))?;
    let windows = is_windows(&target);
    let (status, stdout, stderr) = run_home_invite_ssh(paths, &target, raw_target, windows)?;
    if !status.success() && !windows && looks_like_windows_shell_error(status.code(), &stderr) {
        let (win_status, win_stdout, win_stderr) = run_home_invite_ssh(paths, &target, raw_target, true)?;
        if win_status.success() {
            return parse_ssh_invite_output(raw_target, &win_stdout);
        }
        return Err(std::io::Error::other(format_ssh_invite_error(raw_target, win_status.code(), &win_stderr)));
    }
    if !status.success() {
        return Err(std::io::Error::other(format_ssh_invite_error(raw_target, status.code(), &stderr)));
    }
    parse_ssh_invite_output(raw_target, &stdout)
}

pub(crate) fn looks_like_windows_shell_error(code: Option<i32>, stderr: &str) -> bool {
    code != Some(255)
        && !stderr.contains("hc: command not found")
        && !stderr.contains("{\"error\":")
        && (stderr.contains("is not recognized") || stderr.contains("CommandNotFoundException"))
}

pub(crate) const UNIX_FIND_HC: &str = "p=$HOME/.local/bin/herdr-core; [ -x \"$p\" ] || p=$(command -v herdr-core) || p=$(command -v hc) || p=$HOME/.local/bin/hc";

fn run_home_invite_ssh(
    paths: &crate::paths::Paths,
    target: &str,
    raw_target: &str,
    windows: bool,
) -> std::io::Result<(std::process::ExitStatus, String, String)> {
    use std::io::{IsTerminal, Read, Write};
    let remote =
        if windows { build_windows_hc_cmd("--json home invite") } else { build_unix_hc_cmd("--json home invite") };
    let mut cmd = ssh(paths, target, &["BatchMode=yes", "ConnectTimeout=10"]);
    cmd.env_remove("SSH_ASKPASS")
        .env("SSH_ASKPASS_REQUIRE", "never")
        .arg(target)
        .arg(&remote)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| {
        std::io::Error::other(format!(
            "could not fetch an invite from {raw_target} over ssh ({e}); run 'hc home invite' on the Home and paste the code into 'hc join'"
        ))
    })?;
    let mut stderr_pipe = child.stderr.take().expect("stderr piped");
    let echo_stderr = std::io::stderr().is_terminal();
    let stderr_reader = std::thread::spawn(move || {
        let mut captured = Vec::new();
        let mut buf = [0u8; 1024];
        while let Ok(n @ 1..) = stderr_pipe.read(&mut buf) {
            let chunk = &buf[..n];
            if echo_stderr && !chunk.trim_ascii_start().starts_with(b"{\"error\":") {
                let _ = std::io::stderr().write_all(chunk);
                let _ = std::io::stderr().flush();
            }
            if captured.len() < 16_384 {
                captured.extend_from_slice(&chunk[..n.min(16_384 - captured.len())]);
            }
        }
        String::from_utf8_lossy(&captured).into_owned()
    });
    let mut stdout = String::new();
    let _ = child.stdout.take().expect("stdout piped").take(65_536).read_to_string(&mut stdout);
    let status = child.wait()?;
    let stderr = stderr_reader.join().unwrap_or_default();
    Ok((status, stdout, stderr))
}

pub(super) fn parse_ssh_invite_output(host: &str, stdout: &str) -> std::io::Result<String> {
    for line in stdout.lines().rev() {
        if let Ok(value) = serde_json::from_str::<Value>(line.trim())
            && let Some(token) = value["token"].as_str()
        {
            return Ok(token.to_owned());
        }
    }
    Err(std::io::Error::other(format!("{host}: unexpected reply from hc home invite")))
}

fn hc_missing_err(target: &str) -> RpcError {
    RpcError::new("hc_missing", format!("hc is not installed on {target}"), "rerun `hc home add` to copy hc there")
}

fn run_with_windows_fallback(
    paths: &crate::paths::Paths,
    to: Reach<'_>,
    unix_cmd: &str,
    win_cmd: &str,
    stdin: &[u8],
) -> Result<std::process::Output, RpcError> {
    let windows = is_windows(to.target);
    let out = run_raw(paths, to, if windows { win_cmd } else { unix_cmd }, stdin)?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() && !windows && looks_like_windows_shell_error(out.status.code(), &stderr) {
        let win = run_raw(paths, to, win_cmd, stdin)?;
        let win_err = String::from_utf8_lossy(&win.stderr);
        if (win.status.success() || win_err.contains(NOT_HERE) || win_err.contains("{\"error\":"))
            && !is_windows(to.target)
        {
            WINDOWS.lock().unwrap_or_else(|p| p.into_inner()).push(to.target.to_string());
        }
        return Ok(win);
    }
    Ok(out)
}

pub(super) fn build_windows_hc_cmd(args: &str) -> String {
    format!(
        "cmd /d /c \"if exist {WINDOWS_HC} ({WINDOWS_HC} {args}) else (where herdr-core >nul 2>nul & if errorlevel 1 (echo {NOT_HERE} 1>&2 & exit /b 127) else (herdr-core {args}))\""
    )
}

fn build_unix_hc_cmd(args: &str) -> String {
    format!("sh -c '{UNIX_FIND_HC}; [ -x \"$p\" ] || {{ echo \"{NOT_HERE}\" >&2; exit 127; }}; exec \"$p\" {args}'")
}

pub(crate) fn parse_stderr_json_error(stderr: &str) -> Option<RpcError> {
    let err = stderr.lines().rev().find_map(|line| {
        let value: Value = serde_json::from_str(line.trim()).ok()?;
        value["error"]["message"].is_string().then(|| value["error"].clone())
    })?;
    let mut rpc = RpcError::from_json(&err);
    if rpc.kind == "internal"
        && let Some(kind) = err["kind"].as_str()
    {
        rpc.kind = kind.into();
    }
    if rpc.hint.is_empty()
        && let Some(hint) = err["hint"].as_str()
    {
        rpc.hint = hint.into();
    }
    Some(rpc)
}

/// Checks whether the target supports Home before minting an invitation.
pub fn probe_home_ready(paths: &crate::paths::Paths, to: Reach<'_>) -> Result<(), RpcError> {
    check_target(to)?;
    let args = "--json home status";
    let windows = is_windows(to.target);
    let cmd = if windows { build_windows_hc_cmd(args) } else { build_unix_hc_cmd(args) };
    let out = run_raw(paths, to, &cmd, b"")?;
    if let Some(result) = home_probe_reply(to.target, &out) {
        return result;
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    if wants_login(&stderr) {
        return Err(RpcError::new(
            "needs_login",
            format!("{} wants a login typed by a person (a password or a code)", to.target),
            "run this command in a terminal",
        ));
    }
    // Like the SSH dialer, probe again when the shell may have rejected the Unix command.
    if !windows
        && out.status.code() != Some(255)
        && let Ok(win) = run_raw(paths, to, &build_windows_hc_cmd(args), b"")
        && let Some(result) = home_probe_reply(to.target, &win)
    {
        if !is_windows(to.target) {
            WINDOWS.lock().unwrap_or_else(|p| p.into_inner()).push(to.target.to_string());
        }
        return result;
    }
    let why = stderr.lines().rfind(|l| !l.trim().is_empty()).unwrap_or("the connection closed");
    Err(unreachable(to, why.trim()))
}

fn home_probe_reply(target: &str, out: &std::process::Output) -> Option<Result<(), RpcError>> {
    let stdout = String::from_utf8_lossy(&out.stdout);
    if out.status.success() {
        return stdout
            .lines()
            .any(|line| serde_json::from_str::<Value>(line.trim()).is_ok_and(|val| val["joined"].is_boolean()))
            .then_some(Ok(()));
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    if stderr.lines().chain(stdout.lines()).any(|line| line.trim() == NOT_HERE) {
        return Some(Err(hc_missing_err(target)));
    }
    let mut rpc = parse_stderr_json_error(&stderr)?;
    if rpc.kind == "unknown_method" || (rpc.kind == "usage" && rpc.message.contains("unrecognized subcommand")) {
        return Some(Err(RpcError::new(
            "incompatible",
            format!("{target} has an older hc without Home support"),
            format!("run `hc update` on {target}"),
        )));
    }
    if !rpc.message.starts_with(&format!("{target}: ")) {
        rpc.message = format!("{target}: {}", rpc.message);
    }
    Some(Err(rpc))
}

pub(super) fn redact_secret(text: &str, token: &str, inner_token: Option<&str>) -> String {
    let mut out = if token.is_empty() { text.to_owned() } else { text.replace(token, "<redacted-invite>") };
    if let Some(inner) = inner_token.filter(|s| !s.is_empty()) {
        out = out.replace(inner, "<redacted-invite>");
    }
    out
}

pub(crate) fn redact_invite_secret(text: &str, token: &str) -> String {
    let inner = crate::home::invite_secret(token);
    redact_secret(text, token, inner.as_deref())
}

/// Runs `hc --json join` on a remote target over SSH or `--via`, passing the invite
/// token strictly via stdin (never argv or environment). Redacts the invite secret
/// from any remote error output and validates the returned member name and key.
pub fn join_over_ssh(
    paths: &crate::paths::Paths,
    to: Reach<'_>,
    name: Option<&str>,
    token: &str,
) -> Result<Value, RpcError> {
    check_target(to)?;
    if let Some(n) = name {
        check_name(n)?;
    }
    let inner_token = crate::home::invite_secret(token);
    let redact = |s: &str| redact_secret(s, token, inner_token.as_deref());
    let name_flag = name.map(|n| format!(" --name {n}")).unwrap_or_default();
    let join_args = format!("--json join{name_flag}");
    let unix_cmd = build_unix_hc_cmd(&join_args);
    let win_cmd = build_windows_hc_cmd(&join_args);
    let input = format!("{token}\n");
    let out = run_with_windows_fallback(paths, to, &unix_cmd, &win_cmd, input.as_bytes())?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        if out.status.code() == Some(127) || stderr.contains(NOT_HERE) {
            return Err(hc_missing_err(to.target));
        }
        if let Some(mut rpc) = parse_stderr_json_error(&stderr) {
            rpc.message = redact(&rpc.message);
            rpc.hint = redact(&rpc.hint);
            if !rpc.message.starts_with(&format!("{}: ", to.target)) {
                rpc.message = format!("{}: {}", to.target, rpc.message);
            }
            return Err(rpc);
        }
        let why = stderr.lines().rfind(|l| !l.trim().is_empty()).unwrap_or("hc join failed");
        return Err(RpcError::new("home", format!("{}: {}", to.target, redact(why.trim())), ""));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    for line in stdout.lines().rev() {
        if let Ok(val) = serde_json::from_str::<Value>(line.trim())
            && val["joined"].as_str().is_some_and(|s| check_name(s).is_ok())
            && val["key"].as_str().is_some_and(|k| k.parse::<iroh::EndpointId>().is_ok())
        {
            return Ok(val);
        }
    }
    Err(RpcError::new("home", format!("{}: unexpected or incomplete reply from hc join", to.target), ""))
}

pub(super) fn format_ssh_invite_error(host: &str, code: Option<i32>, stderr: &str) -> String {
    let trimmed = stderr.trim();
    if trimmed == NOT_HERE {
        return format!("{host}: hc: command not found");
    }
    if code == Some(255) {
        if wants_login(trimmed) {
            return format!(
                "SSH authentication failed for {host}; use an SSH key or agent, or run 'hc home invite' on the Home and paste the code into 'hc join'"
            );
        }
        let detail = trimmed.lines().rev().find(|l| !l.trim().is_empty()).map_or("connection failed", str::trim);
        return format!(
            "could not fetch an invite from {host} over ssh ({detail}); run 'hc home invite' on the Home and paste the code into 'hc join'"
        );
    }
    let remote_msg = parse_stderr_json_error(trimmed).map(|err| err.message).unwrap_or_else(|| {
        if trimmed.is_empty() {
            match code {
                Some(c) => format!("hc home invite exited with status {c}"),
                None => "hc home invite terminated".into(),
            }
        } else {
            trimmed.to_owned()
        }
    });
    format!("{host}: {remote_msg}")
}
