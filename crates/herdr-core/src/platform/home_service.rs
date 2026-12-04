//! Persistent per-user Home service installation across Linux (systemd user
//! unit), macOS (LaunchAgent), and Windows (HKCU Run logon start).
//! Isolated test environments (custom XDG runtime/state dirs) are never
//! registered with the host's real service manager.

use std::io;
use std::path::Path;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::PathBuf;

/// Installs and (on systemd/launchd) starts the persistent Home service.
/// Returns `Ok(true)` if the service manager already started `hc home serve`,
/// or `Ok(false)` when the caller should spawn `hc home serve` directly now.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos", windows)), allow(unused_variables))]
pub(crate) fn install_home_service(exe: &Path, session: &str, log: &Path) -> io::Result<bool> {
    #[cfg(target_os = "linux")]
    {
        install_systemd(exe, session, log)
    }
    #[cfg(target_os = "macos")]
    {
        install_launchagent(exe, session, log)
    }
    #[cfg(windows)]
    {
        let _ = log;
        install_windows_run(exe, session)?;
        Ok(false)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        Ok(false)
    }
}

/// Removes or disables the persistent Home auto-start entry on explicit stop.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos", windows)), allow(unused_variables))]
pub(crate) fn disable_home_service(session: &str) {
    #[cfg(target_os = "linux")]
    disable_systemd(session);
    #[cfg(target_os = "macos")]
    disable_launchagent(session);
    #[cfg(windows)]
    disable_windows_run(session);
}

/// On Linux with a systemd user manager, tries to enable linger and observes
/// whether the Home will survive logout. Returns `(None, None)` elsewhere.
pub(crate) async fn home_logout_linger() -> (Option<bool>, Option<String>) {
    #[cfg(target_os = "linux")]
    {
        super::systemd::ensure_and_observe_linger().await
    }
    #[cfg(not(target_os = "linux"))]
    {
        (None, None)
    }
}

#[cfg(any(test, target_os = "linux", target_os = "macos"))]
fn session_slug(session: &str) -> String {
    if session.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) && !session.is_empty() {
        session.to_string()
    } else {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(session.as_bytes());
        digest[..8].iter().map(|b| format!("{b:02x}")).collect()
    }
}

#[cfg(any(test, target_os = "linux"))]
fn systemd_unit_name(session: &str) -> String {
    if session == "default" {
        "herdr-home.service".into()
    } else {
        format!("herdr-home-{}.service", session_slug(session))
    }
}

#[cfg(any(test, target_os = "linux"))]
fn systemd_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '\\' | '"' => {
                out.push('\\');
                out.push(c);
            }
            '%' => out.push_str("%%"),
            '$' => out.push_str("$$"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(any(test, target_os = "linux"))]
fn systemd_env_quote(key: &str, value: &str) -> String {
    let mut out = String::from("Environment=\"");
    out.push_str(key);
    out.push('=');
    for c in value.chars() {
        match c {
            '\\' | '"' => {
                out.push('\\');
                out.push(c);
            }
            '%' => out.push_str("%%"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(any(test, target_os = "linux"))]
fn systemd_unit(
    exe: &Path,
    session: &str,
    log: &Path,
    extra_env: &[(&str, &str)],
    systemd_version: u32,
) -> io::Result<String> {
    let exe_str = exe.to_str().ok_or_else(|| io::Error::other("executable path is not UTF-8"))?;
    let log_str = log.to_str().ok_or_else(|| io::Error::other("log path is not UTF-8"))?;
    let service_type = if systemd_version >= 240 { "exec" } else { "simple" };
    let exec_start = if systemd_version >= 240 {
        format!("{} home serve", systemd_quote(exe_str))
    } else {
        format!(
            "/bin/sh -c {} {} {} home serve",
            systemd_quote("exec \"$@\" 2>>\"$0\""),
            systemd_quote(log_str),
            systemd_quote(exe_str)
        )
    };
    let stderr =
        if systemd_version >= 240 { format!("append:{}", log_str.replace('%', "%%")) } else { "journal".into() };
    let mut unit = format!(
        "[Unit]\n\
         Description=Herdr Home\n\
         After=network-online.target\n\
         \n\
         [Service]\n\
         Type={service_type}\n\
         ExecStart={exec_start}\n\
         Restart=on-failure\n\
         RestartSec=2\n\
         KillMode=process\n\
         LimitNOFILE=65536\n\
         StandardOutput=null\n\
         StandardError={stderr}\n"
    );
    if systemd_version >= 243 {
        unit.push_str("OOMPolicy=continue\n");
    }
    if session != "default" {
        unit.push_str(&systemd_env_quote("HC_SESSION", session));
        unit.push('\n');
    }
    for (k, v) in extra_env {
        unit.push_str(&systemd_env_quote(k, v));
        unit.push('\n');
    }
    unit.push_str("\n[Install]\nWantedBy=default.target\n");
    Ok(unit)
}

#[cfg(target_os = "linux")]
fn systemd_unit_dir() -> PathBuf {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map_or_else(|| super::data_dirs().1, PathBuf::from);
    config.join("systemd/user")
}

#[cfg(target_os = "linux")]
fn install_systemd(exe: &Path, session: &str, log: &Path) -> io::Result<bool> {
    use std::process::{Command, Stdio};
    let Ok(run) = super::systemd::manager() else {
        return Ok(false);
    };
    let unit_name = systemd_unit_name(session);
    let dir = systemd_unit_dir();
    std::fs::create_dir_all(&dir)?;
    let mut env_pairs = Vec::new();
    for key in ["XDG_STATE_HOME", "XDG_CONFIG_HOME"] {
        if let Ok(val) = std::env::var(key)
            && !val.is_empty()
        {
            env_pairs.push((key, val));
        }
    }
    let refs: Vec<(&str, &str)> = env_pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let content = systemd_unit(exe, session, log, &refs, super::systemd::version())?;
    crate::paths::write_atomic(&dir.join(&unit_name), content.as_bytes())?;

    let systemctl =
        |args: &[&str]| Command::new("systemctl").env("XDG_RUNTIME_DIR", &run).args(args).stdin(Stdio::null()).output();
    for args in
        [&["--user", "daemon-reload"][..], &["--user", "enable", &unit_name], &["--user", "restart", &unit_name]]
    {
        match systemctl(args) {
            Ok(out) if out.status.success() => {}
            Ok(out) => {
                eprintln!(
                    "hc: systemctl {} failed ({}); starting Home directly",
                    args.join(" "),
                    String::from_utf8_lossy(&out.stderr).trim()
                );
                return Ok(false);
            }
            Err(err) => {
                eprintln!("hc: systemctl {} unavailable ({err}); starting Home directly", args.join(" "));
                return Ok(false);
            }
        }
    }
    Ok(true)
}

#[cfg(target_os = "linux")]
fn disable_systemd(session: &str) {
    use std::process::{Command, Stdio};
    let Ok(run) = super::systemd::manager() else { return };
    let unit_name = systemd_unit_name(session);
    let _ = Command::new("systemctl")
        .env("XDG_RUNTIME_DIR", &run)
        .args(["--user", "disable", &unit_name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(any(test, target_os = "macos"))]
fn launchagent_label(session: &str) -> String {
    if session == "default" { "dev.herdr.home".into() } else { format!("dev.herdr.home.{}", session_slug(session)) }
}

#[cfg(any(test, target_os = "macos"))]
fn xml_escape(value: &str) -> io::Result<String> {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\t' | '\n' => out.push(c),
            c if c < ' ' || c == '\u{fffe}' || c == '\u{ffff}' => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "launchd value contains an XML control character",
                ));
            }
            c => out.push(c),
        }
    }
    Ok(out)
}

#[cfg(any(test, target_os = "macos"))]
fn launchagent_plist(exe: &Path, session: &str, log: &Path, extra_env: &[(&str, &str)]) -> io::Result<String> {
    let exe_str = exe.to_str().ok_or_else(|| io::Error::other("executable path is not UTF-8"))?;
    let log_str = log.to_str().ok_or_else(|| io::Error::other("log path is not UTF-8"))?;
    let label = launchagent_label(session);
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n",
    );
    out.push_str(&format!("\t<key>Label</key>\n\t<string>{}</string>\n", xml_escape(&label)?));
    out.push_str("\t<key>ProgramArguments</key>\n\t<array>\n");
    out.push_str(&format!("\t\t<string>{}</string>\n", xml_escape(exe_str)?));
    out.push_str("\t\t<string>home</string>\n\t\t<string>serve</string>\n\t</array>\n");
    if session != "default" || !extra_env.is_empty() {
        out.push_str("\t<key>EnvironmentVariables</key>\n\t<dict>\n");
        if session != "default" {
            out.push_str(&format!("\t\t<key>HC_SESSION</key>\n\t\t<string>{}</string>\n", xml_escape(session)?));
        }
        for (k, v) in extra_env {
            out.push_str(&format!("\t\t<key>{}</key>\n\t\t<string>{}</string>\n", xml_escape(k)?, xml_escape(v)?));
        }
        out.push_str("\t</dict>\n");
    }
    out.push_str("\t<key>RunAtLoad</key>\n\t<true/>\n");
    out.push_str("\t<key>KeepAlive</key>\n\t<dict>\n\t\t<key>SuccessfulExit</key>\n\t\t<false/>\n\t</dict>\n");
    out.push_str("\t<key>StandardInPath</key>\n\t<string>/dev/null</string>\n");
    out.push_str("\t<key>StandardOutPath</key>\n\t<string>/dev/null</string>\n");
    out.push_str(&format!("\t<key>StandardErrorPath</key>\n\t<string>{}</string>\n", xml_escape(log_str)?));
    out.push_str("\t<key>SoftResourceLimits</key>\n\t<dict>\n\t\t<key>NumberOfFiles</key>\n\t\t<integer>8192</integer>\n\t</dict>\n");
    out.push_str("\t<key>HardResourceLimits</key>\n\t<dict>\n\t\t<key>NumberOfFiles</key>\n\t\t<integer>65536</integer>\n\t</dict>\n");
    out.push_str("\t<key>ProcessType</key>\n\t<string>Interactive</string>\n");
    out.push_str("</dict>\n</plist>\n");
    Ok(out)
}

#[cfg(target_os = "macos")]
fn macos_real_home() -> Option<PathBuf> {
    if std::env::var_os("HC_TEST_ISOLATED").is_some() {
        return None;
    }
    let home = std::env::home_dir()?;
    if home.starts_with("/tmp") || home.starts_with("/var/tmp") || home.starts_with("/private/tmp") {
        return None;
    }
    Some(home)
}

#[cfg(target_os = "macos")]
fn install_launchagent(exe: &Path, session: &str, log: &Path) -> io::Result<bool> {
    use std::process::{Command, Stdio};
    let Some(home) = macos_real_home() else { return Ok(false) };
    let agents = home.join("Library/LaunchAgents");
    std::fs::create_dir_all(&agents)?;
    let label = launchagent_label(session);
    let plist_path = agents.join(format!("{label}.plist"));
    let exe = super::core_executable(exe);
    let mut env_pairs = Vec::new();
    for key in ["XDG_RUNTIME_DIR", "XDG_STATE_HOME", "XDG_CONFIG_HOME"] {
        if let Ok(val) = std::env::var(key)
            && !val.is_empty()
        {
            env_pairs.push((key, val));
        }
    }
    let refs: Vec<(&str, &str)> = env_pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let contents = launchagent_plist(&exe, session, log, &refs)?;
    std::fs::OpenOptions::new().create(true).append(true).open(log)?;
    crate::paths::write_atomic(&plist_path, contents.as_bytes())?;

    let domain = format!("gui/{}", unsafe { libc::getuid() });
    let target = format!("{domain}/{label}");
    let _ = Command::new("/bin/launchctl")
        .args(["bootout", &target])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let bootstrapped =
        Command::new("/bin/launchctl").arg("bootstrap").arg(&domain).arg(&plist_path).stdin(Stdio::null()).output();
    match bootstrapped {
        Ok(out) if out.status.success() => {
            let _ = Command::new("/bin/launchctl")
                .args(["kickstart", "-k", &target])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            Ok(true)
        }
        Ok(out) => {
            eprintln!(
                "hc: LaunchAgent saved to {} but launchctl bootstrap failed ({}); starting Home directly",
                plist_path.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
            Ok(false)
        }
        Err(err) => {
            eprintln!("hc: launchctl unavailable ({err}); starting Home directly");
            Ok(false)
        }
    }
}

#[cfg(target_os = "macos")]
fn disable_launchagent(session: &str) {
    use std::process::{Command, Stdio};
    let Some(home) = macos_real_home() else { return };
    let label = launchagent_label(session);
    let domain = format!("gui/{}", unsafe { libc::getuid() });
    let target = format!("{domain}/{label}");
    let _ = Command::new("/bin/launchctl")
        .args(["bootout", &target])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = std::fs::remove_file(home.join("Library/LaunchAgents").join(format!("{label}.plist")));
}

#[cfg(any(test, windows))]
fn windows_run_command(exe: &Path) -> io::Result<String> {
    let exe_str = exe.to_str().ok_or_else(|| io::Error::other("executable path is not UTF-8"))?;
    Ok(format!("\"{}\" home serve", exe_str.replace('"', "")))
}

#[cfg(windows)]
const WINDOWS_RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const WINDOWS_RUN_VALUE: &str = "HerdrHome";

#[cfg(windows)]
fn windows_persistent_session(session: &str) -> bool {
    session == "default"
        && std::env::var_os("XDG_STATE_HOME").is_none_or(|v| v.is_empty())
        && std::env::var_os("XDG_CONFIG_HOME").is_none_or(|v| v.is_empty())
}

#[cfg(windows)]
fn install_windows_run(exe: &Path, session: &str) -> io::Result<()> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    if !windows_persistent_session(session) {
        return Ok(());
    }
    let command = windows_run_command(exe)?;
    let out = Command::new("reg")
        .args(["add", WINDOWS_RUN_KEY, "/v", WINDOWS_RUN_VALUE, "/t", "REG_SZ", "/d", &command, "/f"])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .stdin(Stdio::null())
        .output()?;
    if !out.status.success() {
        eprintln!("hc: could not register Home logon startup: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

#[cfg(windows)]
fn disable_windows_run(session: &str) {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    if !windows_persistent_session(session) {
        return;
    }
    let _ = Command::new("reg")
        .args(["delete", WINDOWS_RUN_KEY, "/v", WINDOWS_RUN_VALUE, "/f"])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn systemd_unit_quotes_paths_and_restarts_on_failure() {
        let unit = systemd_unit(
            Path::new("/home/u/.local/bin/hc"),
            "default",
            Path::new("/home/u/.local/state/herdr-home/default/home.log"),
            &[],
            255,
        )
        .unwrap();
        assert!(unit.contains("Type=exec\n"));
        assert!(unit.contains("ExecStart=\"/home/u/.local/bin/hc\" home serve\n"));
        assert!(unit.contains("Restart=on-failure\n"));
        assert!(unit.contains("LimitNOFILE=65536\n"));
        assert!(unit.contains("WantedBy=default.target\n"));
        assert!(unit.contains("StandardError=append:/home/u/.local/state/herdr-home/default/home.log\n"));
        assert!(!unit.contains("HC_SESSION"));
        assert_eq!(systemd_unit_name("default"), "herdr-home.service");
        assert_eq!(systemd_unit_name("work"), "herdr-home-work.service");

        let custom = systemd_unit(
            Path::new("/opt/a $100%dir/hc"),
            "work",
            Path::new("/var/log/a%b.log"),
            &[("XDG_STATE_HOME", "/srv/state%1")],
            239,
        )
        .unwrap();
        assert!(custom.contains("Type=simple\n"));
        assert!(custom.contains("ExecStart=/bin/sh -c "));
        assert!(custom.contains("/opt/a $$100%%dir/hc"));
        assert!(custom.contains("Environment=\"HC_SESSION=work\"\n"));
        assert!(custom.contains("Environment=\"XDG_STATE_HOME=/srv/state%%1\"\n"));
    }

    #[test]
    fn launchagent_plist_restarts_only_on_failure_and_escapes_xml() {
        let plist = launchagent_plist(
            Path::new("/Users/u/Applications/Herdr & Core.app/Contents/MacOS/herdr-core"),
            "default",
            Path::new("/Users/u/.local/state/herdr-home/default/home.log"),
            &[],
        )
        .unwrap();
        assert!(plist.contains("<string>dev.herdr.home</string>"));
        assert!(
            plist.contains("<string>/Users/u/Applications/Herdr &amp; Core.app/Contents/MacOS/herdr-core</string>")
        );
        assert!(plist.contains("<key>RunAtLoad</key>\n\t<true/>"));
        assert!(plist.contains("<key>SuccessfulExit</key>\n\t\t<false/>"));
        assert!(plist.contains("<key>SoftResourceLimits</key>\n\t<dict>\n\t\t<key>NumberOfFiles</key>\n\t\t<integer>8192</integer>\n\t</dict>"));
        assert!(plist.contains("<key>HardResourceLimits</key>\n\t<dict>\n\t\t<key>NumberOfFiles</key>\n\t\t<integer>65536</integer>\n\t</dict>"));
        assert!(!plist.contains("HC_SESSION"));
        assert_eq!(launchagent_label("work"), "dev.herdr.home.work");
    }

    #[test]
    fn windows_run_command_quotes_executable_for_home_serve() {
        let cmd = windows_run_command(Path::new(r"C:\Program Files\Herdr\herdr-core.exe")).unwrap();
        assert_eq!(cmd, r#""C:\Program Files\Herdr\herdr-core.exe" home serve"#);
    }
}
