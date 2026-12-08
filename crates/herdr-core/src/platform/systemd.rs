//! Linux: cores and holders run as systemd user services. They belong to the
//! user, not to whatever started them: a desktop crash, a logout or an ssh
//! login ending can't take them along, and an ssh login's environment never
//! becomes theirs.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::iter::Peekable;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::Bytes;

mod shutdown_guard;
use shutdown_guard::shutdown_guard;

/// What the login session decides. Programs get it from the user manager as
/// it is now; a service takes the caller's only when the caller isn't an ssh
/// login (desktops that don't share theirs with systemd: i3, startx).
pub(super) const SESSION: &[&str] = &[
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XAUTHORITY",
    "DBUS_SESSION_BUS_ADDRESS",
    "SSH_AUTH_SOCK",
    "XDG_SESSION_TYPE",
    "XDG_SESSION_CLASS",
    "XDG_SESSION_DESKTOP",
    "XDG_SESSION_ID",
    "XDG_CURRENT_DESKTOP",
    "DESKTOP_SESSION",
];

/// What systemd sets for a service: not a program's business, and a service
/// starting another must not pass its own on.
pub const SERVICE: &[&str] = &[
    "INVOCATION_ID",
    "RUNTIME_DIRECTORY",
    "JOURNAL_STREAM",
    "SYSTEMD_EXEC_PID",
    "MANAGERPID",
    "MANAGERPIDFDID",
    "MEMORY_PRESSURE_WATCH",
    "MEMORY_PRESSURE_WRITE",
    "NOTIFY_SOCKET",
    "WATCHDOG_PID",
    "WATCHDOG_USEC",
    "LISTEN_PID",
    "LISTEN_FDS",
    "LISTEN_FDNAMES",
    super::cgroup::DELEGATED,
];

pub(super) fn runtime_dir() -> PathBuf {
    PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() }))
}

/// The user's runtime dir when this process uses it and a user manager runs
/// there. Err(true): the default runtime dir but no manager (warn); Err(false):
/// a custom runtime dir (isolated sessions, tests), which stays on its own.
pub(super) fn manager() -> Result<PathBuf, bool> {
    let run = runtime_dir();
    let ours = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()).map_or_else(|| run.clone(), PathBuf::from);
    match (ours == run, run.join("systemd/private").exists()) {
        (true, true) => Ok(run),
        (default, _) => Err(default),
    }
}

pub(super) fn version() -> u32 {
    static VERSION: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *VERSION.get_or_init(|| {
        Command::new("systemd-run")
            .arg("--version")
            .output()
            .ok()
            .and_then(|out| String::from_utf8_lossy(&out.stdout).split_whitespace().nth(1)?.parse::<u32>().ok())
            .unwrap_or(u32::MAX)
    })
}

const NO_MANAGER: &str = "hc: no systemd user manager here: the core ends with whatever started it";

/// Starts `cmd` as a user service with stderr appended to `log`. None: no
/// user manager here, start it the plain way.
pub fn spawn(cmd: &Command, log: &Path, clean: bool) -> Option<io::Result<()>> {
    let run = match manager() {
        Ok(run) => run,
        Err(warn) => {
            if warn {
                eprintln!("{NO_MANAGER}");
            }
            return None;
        }
    };
    let guarded = match ensure_shutdown_guard(&run, log) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("hc: {e}; starting without shutdown ordering");
            false
        }
    };
    let mut caller: BTreeMap<String, String> = if clean { BTreeMap::new() } else { super::utf8_vars().collect() };
    let mut unset: Vec<&str> = super::SSH_LOGIN.to_vec();
    for (k, v) in cmd.get_envs() {
        let Some(k) = k.to_str() else { continue };
        match v.and_then(OsStr::to_str) {
            Some(v) => caller.insert(k.into(), v.into()),
            None => {
                unset.push(k);
                caller.remove(k)
            }
        };
    }
    let mut env = service_env(caller);
    env.insert("XDG_RUNTIME_DIR".into(), run.display().to_string());
    if clean {
        // Ordinary user-manager exports are the base, but may not select a different core.
        unset.extend(super::SESSION_PATHS.iter().copied().filter(|key| !env.contains_key(*key)));
    }
    let args: Vec<&OsStr> = cmd.get_args().collect();
    let name = format!("hc-{}-{}", args.first().and_then(|a| a.to_str()).unwrap_or("run"), &super::random_hex()[..8]);
    let here = std::env::current_dir().ok().filter(|d| d.is_dir()).unwrap_or_else(|| PathBuf::from("/"));
    let version = version();
    let dir = match write_environment(&run, &name, &env) {
        Ok(dir) => dir,
        Err(e) => return Some(Err(e)),
    };
    let command_arguments = service_command_args(cmd, log, version);
    let out = Command::new("systemd-run")
        .env_clear()
        .envs(&env)
        .args(unit_args(&name, &dir.join("environment"), &unset, log, &here, version))
        .args(guarded.then(|| shutdown_order(cmd, log)).into_iter().flat_map(|order| [OsString::from("-p"), order]))
        .args(delegation(cmd).into_iter().flat_map(|delegate| [OsString::from("-p"), delegate]))
        .args(command_arguments.iter().map(|argument| literal(argument)))
        .stdin(Stdio::null())
        .output();
    let started = match out {
        Ok(out) if out.status.success() => Ok(()),
        Ok(out) => Err(io::Error::other(format!("systemd-run: {}", String::from_utf8_lossy(&out.stderr).trim()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let _ = std::fs::remove_dir_all(&dir);
            eprintln!("{NO_MANAGER} (no systemd-run on PATH)");
            return None;
        }
        Err(e) => Err(io::Error::new(e.kind(), format!("systemd-run: {e}"))),
    };
    if started.is_ok() {
        linger();
    } else {
        let _ = std::fs::remove_dir_all(dir);
    }
    Some(started)
}

fn ensure_shutdown_guard(run: &Path, log: &Path) -> io::Result<()> {
    let name = shutdown_guard(log);
    let start = || {
        Command::new("systemctl")
            .env("XDG_RUNTIME_DIR", run)
            .args(["--user", "start", &name])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    if start() {
        return Ok(());
    }
    let out = Command::new("systemd-run")
        .env("XDG_RUNTIME_DIR", run)
        .args(["--user", "--quiet", "--collect", "--service-type=oneshot", "--unit", &name])
        .args(["-p", "RemainAfterExit=yes", "/bin/sh", "-c", ":"])
        .stdin(Stdio::null())
        .output()?;
    if out.status.success() || start() {
        Ok(())
    } else {
        Err(io::Error::other(format!("systemd shutdown guard: {}", String::from_utf8_lossy(&out.stderr).trim())))
    }
}

/// EnvironmentFile uses double-quote escaping, not shell evaluation. Literal
/// newlines are allowed inside quotes; neither $ nor % expands in its values.
fn environment_file(env: &BTreeMap<String, String>) -> String {
    let mut out = String::new();
    for (key, value) in env {
        out.push_str(key);
        out.push_str("=\"");
        for c in value.chars() {
            if matches!(c, '\\' | '"' | '$' | '`') {
                out.push('\\');
            }
            out.push(c);
        }
        out.push_str("\"\n");
    }
    out
}

/// Pre-create the private runtime directory so the file exists before systemd
/// reads it. The unit owns its lifetime: restarts keep it, final stops remove it.
fn write_environment(run: &Path, name: &str, env: &BTreeMap<String, String>) -> io::Result<PathBuf> {
    let dir = run.join(name);
    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    let result = (|| {
        let mut file =
            std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(dir.join("environment"))?;
        file.write_all(environment_file(env).as_bytes())
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(e);
    }
    Ok(dir)
}

/// The caller's environment as a service gets it: no ssh login's session, no
/// service's, and only names systemd accepts (a bash function's isn't one).
pub(super) fn service_env(mut env: BTreeMap<String, String>) -> BTreeMap<String, String> {
    let ssh = super::SSH_LOGIN.iter().any(|k| env.contains_key(*k));
    let valid = |k: &str| {
        k.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    env.retain(|k, _| {
        valid(k)
            && (!ssh || !SESSION.contains(&k.as_str()))
            && !SERVICE.contains(&k.as_str())
            && !super::SSH_LOGIN.contains(&k.as_str())
    });
    env
}

/// systemd-run's arguments for one hc service, without environment values.
/// OOMPolicy: a program killed for memory must not stop the whole service.
/// No ManagedOOMPreference: systemd rewrites its cgroup xattr on every property
/// change, and uresourced < 0.5.5 answers each rewrite with another change,
/// flooding the user manager until it starts nothing. KillMode: when the core
/// or holder exits, nothing else goes with it.
fn unit_args(name: &str, environment: &Path, unset: &[&str], log: &Path, here: &Path, version: u32) -> Vec<OsString> {
    let mut unset_environment_names = unset.to_vec();
    unset_environment_names.sort_unstable();
    unset_environment_names.dedup();
    let service_type = if version >= 240 { "--service-type=exec" } else { "--service-type=simple" };
    let supports_native_append_logging = version >= 240;
    let stderr_destination = if supports_native_append_logging {
        format!("StandardError=append:{}", log.display())
    } else {
        "StandardError=journal".into()
    };
    let mut out: Vec<OsString> = ["--user", "--quiet", "--collect", service_type].map(OsString::from).into();
    if version >= 243 {
        out.extend([OsString::from("-p"), OsString::from("OOMPolicy=continue")]);
    }
    for p in [
        format!("--unit={name}"),
        format!("EnvironmentFile={}", environment.display()),
        format!("RuntimeDirectory={name}"),
        "RuntimeDirectoryMode=0700".into(),
        "RuntimeDirectoryPreserve=restart".into(),
        format!("WorkingDirectory={}", here.display()),
        "KillMode=process".into(),
        "StandardOutput=null".into(),
        stderr_destination,
        format!("UnsetEnvironment={}", unset_environment_names.join(" ")),
    ] {
        if !p.starts_with("--") {
            out.push("-p".into());
        }
        out.push(p.into());
    }
    out
}

fn service_command_args(command: &Command, log_path: &Path, systemd_version: u32) -> Vec<OsString> {
    let mut command_arguments = Vec::new();
    let supports_native_append_logging = systemd_version >= 240;
    if !supports_native_append_logging {
        // exec preserves systemd's main PID; positional parameters prevent shell evaluation of paths.
        let append_stderr_and_exec_script = "exec \"$@\" 2>>\"$0\"";
        command_arguments.extend([
            OsString::from("/bin/sh"),
            "-c".into(),
            append_stderr_and_exec_script.into(),
            log_path.as_os_str().to_owned(),
        ]);
    }
    command_arguments.push(command.get_program().to_owned());
    command_arguments.extend(command.get_args().map(OsStr::to_owned));
    command_arguments
}

/// A holder gets its cgroup delegated, and the marker that tells it so; a core needs neither.
fn delegation(cmd: &Command) -> Vec<OsString> {
    if is_holder(cmd) {
        vec!["Delegate=yes".into(), format!("Environment={}=1", super::cgroup::DELEGATED).into()]
    } else {
        Vec::new()
    }
}

fn shutdown_order(cmd: &Command, log: &Path) -> OsString {
    let order = if is_holder(cmd) { "Before" } else { "After" };
    format!("{order}={}", shutdown_guard(log)).into()
}

fn is_holder(cmd: &Command) -> bool {
    cmd.get_args().next().is_some_and(|arg| arg == "hold")
}

// systemd expands $ in a service's command line; $$ is a plain $.
fn literal(arg: &OsStr) -> OsString {
    arg.to_string_lossy().replace('$', "$$").into()
}

static LOGOUT_LINGER: std::sync::Mutex<(Option<bool>, Option<String>)> = std::sync::Mutex::new((None, None));
static LINGER_CHANGED: tokio::sync::Notify = tokio::sync::Notify::const_new();

pub fn logout_linger() -> (Option<bool>, Option<String>) {
    LOGOUT_LINGER.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

pub fn start_logout_linger() {
    tokio::spawn(async {
        loop {
            let observed = observe_logout_linger().await;
            *LOGOUT_LINGER.lock().unwrap_or_else(|p| p.into_inner()) = observed;
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(60)) => {},
                _ = LINGER_CHANGED.notified() => {},
            }
        }
    });
    if manager().is_ok() {
        linger();
    }
}

pub(super) async fn ensure_and_observe_linger() -> (Option<bool>, Option<String>) {
    if manager().is_err() {
        return (None, None);
    }
    if let Some(user) = login_user()
        && linger_enabled(Path::new("/var/lib/systemd/linger"), &user) == Some(false)
    {
        let mut cmd = tokio::process::Command::new("loginctl");
        cmd.args(["--no-ask-password", "enable-linger", "--", &user]);
        let _ = stop_delay_command(cmd).await;
    }
    observe_logout_linger().await
}

async fn observe_logout_linger() -> (Option<bool>, Option<String>) {
    if manager().is_err() {
        return (None, None);
    }
    let Some(user) = login_user() else { return (None, None) };
    let linger = linger_enabled(Path::new("/var/lib/systemd/linger"), &user);
    let survives = match linger {
        Some(false) => logout_survival(linger, stop_delay().await.as_deref()),
        other => other,
    };
    (survives, Some(user))
}

fn linger_enabled(directory: &Path, user: &str) -> Option<bool> {
    let escaped: String = user
        .bytes()
        .map(|byte| match byte {
            b'\x07' => "\\a".into(),
            b'\x08' => "\\b".into(),
            b'\x0c' => "\\f".into(),
            b'\n' => "\\n".into(),
            b'\r' => "\\r".into(),
            b'\t' => "\\t".into(),
            b'\x0b' => "\\v".into(),
            b'\\' => "\\\\".into(),
            b'\'' => "\\'".into(),
            b'"' => "\\\"".into(),
            b' '..=b'~' => char::from(byte).to_string(),
            _ => format!("\\{:03o}", byte),
        })
        .collect();
    directory.join(escaped).try_exists().ok()
}

async fn stop_delay() -> Option<String> {
    let mut command = tokio::process::Command::new("busctl");
    command.args([
        "--timeout=1",
        "get-property",
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
        "UserStopDelayUSec",
    ]);
    stop_delay_command(command).await
}

async fn stop_delay_command(mut command: tokio::process::Command) -> Option<String> {
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true).process_group(0);
    let child = command.spawn().ok()?;
    // Kill the private group too, including helpers inheriting the output pipe.
    struct ProcessGroup(u32);
    impl Drop for ProcessGroup {
        fn drop(&mut self) {
            unsafe { libc::kill(-(self.0 as i32), libc::SIGKILL) };
        }
    }
    let group = ProcessGroup(child.id()?);
    let output = child.wait_with_output();
    tokio::pin!(output);
    let out = match tokio::time::timeout(std::time::Duration::from_secs(1), &mut output).await {
        Ok(out) => out.ok()?,
        Err(_) => {
            drop(group);
            let _ = output.await;
            return None;
        }
    };
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn logout_survival(linger: Option<bool>, stop_delay: Option<&str>) -> Option<bool> {
    if linger != Some(false) {
        return linger;
    }
    // Per-user finite delays override the global value; infinity means unset.
    // Only a finite global delay proves that logind will stop this manager.
    let delay = stop_delay?.strip_prefix("t ")?.trim().parse::<u64>().ok()?;
    (delay != u64::MAX).then_some(false)
}

fn login_user() -> Option<String> {
    super::unix::account().map(|(name, _)| name.to_string_lossy().into_owned())
}

/// Linger keeps the user manager alive independently of logind's stop delay.
fn linger() {
    let Some(user) = login_user() else { return };
    if linger_enabled(Path::new("/var/lib/systemd/linger"), &user) == Some(true) {
        return;
    }
    // Polkit can leave loginctl waiting for 25 seconds, longer than a
    // holder's handshake deadline. Try once per process, off the startup path.
    static ATTEMPT: std::sync::Once = std::sync::Once::new();
    ATTEMPT.call_once(|| {
        let _ = enable_linger(Command::new("loginctl"), user);
    });
}

fn enable_linger(mut command: Command, user: String) -> io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new().name("hc-linger".into()).spawn(move || {
        let enabled = command
            .args(["--no-ask-password", "enable-linger", "--", &user])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        LINGER_CHANGED.notify_one();
        if enabled {
            eprintln!("hc: turned on linger for {user}, so the core outlives your logins");
        } else {
            eprintln!(
                "hc: the core may stop when your last login ends; `sudo loginctl enable-linger -- {user}` keeps it"
            );
        }
    })
}

/// The user manager's environment now (a core may have started before the
/// desktop did). Blocks up to a second: call it off the core's thread.
pub fn manager_env() -> Option<BTreeMap<String, String>> {
    let run = manager().ok()?;
    let out = Command::new("busctl")
        .env("XDG_RUNTIME_DIR", run)
        .args(["--user", "--timeout=1", "get-property", "org.freedesktop.systemd1"])
        .args(["/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager", "Environment"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    parse_busctl_environment(&out.stdout)
}

fn parse_busctl_environment(reply_bytes: &[u8]) -> Option<BTreeMap<String, String>> {
    let reply_text = std::str::from_utf8(reply_bytes).ok()?;
    let mut header_fields = reply_text.trim().splitn(3, ' ');
    let signature = header_fields.next()?;
    if signature != "as" {
        return None;
    }
    let environment_entry_count = header_fields.next()?.parse::<usize>().ok()?;
    let mut remaining_reply = header_fields.next().unwrap_or_default().bytes().peekable();
    let mut environment = BTreeMap::new();
    for _ in 0..environment_entry_count {
        let environment_entry = parse_busctl_quoted_string(&mut remaining_reply)?;
        if let Some((variable_name, variable_value)) = environment_entry.split_once('=') {
            environment.insert(variable_name.into(), variable_value.into());
        }
    }
    if remaining_reply.any(|byte| !byte.is_ascii_whitespace()) {
        return None;
    }
    Some(environment)
}

fn parse_busctl_quoted_string(remaining_reply: &mut Peekable<Bytes<'_>>) -> Option<String> {
    while remaining_reply.peek().is_some_and(u8::is_ascii_whitespace) {
        remaining_reply.next();
    }
    if remaining_reply.next()? != b'"' {
        return None;
    }
    let mut decoded_bytes = Vec::new();
    loop {
        match remaining_reply.next()? {
            b'"' => break,
            b'\\' => decoded_bytes.push(decode_busctl_escape(remaining_reply)?),
            byte if byte.is_ascii_control() => return None,
            byte => decoded_bytes.push(byte),
        }
    }
    let has_invalid_delimiter = remaining_reply.peek().is_some_and(|byte| !byte.is_ascii_whitespace());
    if has_invalid_delimiter {
        return None;
    }
    // Octal escapes can encode individual bytes of a multibyte UTF-8 character.
    String::from_utf8(decoded_bytes).ok()
}

fn decode_busctl_escape(remaining_reply: &mut Peekable<Bytes<'_>>) -> Option<u8> {
    let escape_code = remaining_reply.next()?;
    let decoded_byte = match escape_code {
        b'a' => b'\x07',
        b'b' => b'\x08',
        b'f' => b'\x0c',
        b'n' => b'\n',
        b'r' => b'\r',
        b't' => b'\t',
        b'v' => b'\x0b',
        b'\\' => b'\\',
        b'\'' => b'\'',
        b'"' => b'"',
        b'0'..=b'3' => {
            let first_octal_digit = escape_code - b'0';
            let second_octal_digit = remaining_reply.next()?.checked_sub(b'0')?;
            let third_octal_digit = remaining_reply.next()?.checked_sub(b'0')?;
            if second_octal_digit > 7 || third_octal_digit > 7 {
                return None;
            }
            first_octal_digit * 64 + second_octal_digit * 8 + third_octal_digit
        }
        _ => return None,
    };
    if decoded_byte == b'\0' {
        return None;
    }
    Some(decoded_byte)
}

/// Puts the login session's variables the manager has into `env`.
pub fn apply_session(env: &mut BTreeMap<String, String>, manager: &BTreeMap<String, String>) {
    for &k in SESSION {
        if let Some(v) = manager.get(k) {
            env.insert(k.into(), v.clone());
        }
    }
}

#[cfg(test)]
mod tests;
