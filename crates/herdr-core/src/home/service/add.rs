use super::{EnrollmentPolicy, InviteArgs, Location, book, invoke_invite, manage};
use crate::home::net::error;
use crate::machines::{self, Reach};
use crate::paths::Paths;
use clap::Args;
use serde_json::{Value, json};
use std::io::{self, IsTerminal};

#[derive(Args)]
pub struct HomeAddArgs {
    /// How ssh reaches it: `vps`, `can@10.0.0.7`, `can@10.0.0.7:2222`, a Host from ~/.ssh/config.
    #[arg(required_unless_present = "via", conflicts_with = "via")]
    pub(super) target: Option<String>,
    /// Reach it with this command instead of ssh (same as `hc machine add --via`).
    #[arg(long, value_name = "COMMAND")]
    pub(super) via: Option<String>,
    /// Name other Home members will see (default: the target's core name).
    #[arg(long)]
    pub(super) name: Option<String>,
    #[command(flatten)]
    policy: EnrollmentPolicy,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RemoteShell {
    Unix,
    Windows,
}

enum HomeControl {
    Local,
    Remote(RemoteManager),
}

struct RemoteManager {
    stream: crate::platform::Stream,
    machine: String,
    home: book::HomeAddr,
    shell: RemoteShell,
    roster: Value,
}

fn at_terminal() -> bool {
    io::stdin().is_terminal() && io::stderr().is_terminal()
}

fn format_remote_err(target: &str, err: crate::rpc::RpcError) -> io::Error {
    let msg = if err.message.starts_with(&format!("{target}: ")) {
        err.message
    } else {
        format!("{target}: {}", err.message)
    };
    if err.hint.trim().is_empty() { error(msg) } else { error(format!("{msg} ({})", err.hint.trim())) }
}

fn host_machine(stream: &crate::platform::Stream, host: &super::super::member::HomeHost) -> io::Result<Option<String>> {
    let listed = crate::client::call(stream, "machine.list", json!({})).map_err(|e| error(e.message))?;
    let expected_target = format!("home:{}", host.host_key);
    let machines = listed["machines"].as_array().into_iter().flatten();
    let ssh = machines.clone().find(|m| m["home"] != true && m["id"].as_str() == Some(host.host_core_id.as_str()));
    let home = || {
        machines.into_iter().find(|m| {
            m["home"] == true
                && m["id"].as_str() == Some(host.host_core_id.as_str())
                && m["target"].as_str() == Some(expected_target.as_str())
        })
    };
    Ok(ssh.or_else(home).and_then(|m| m["name"].as_str()).map(str::to_owned))
}

fn resolve_home_control(location: &Location, paths: &Paths) -> io::Result<HomeControl> {
    if manage(location, json!({"method": "status"})).is_ok() {
        return Ok(HomeControl::Local);
    }
    Ok(HomeControl::Remote(connect_remote_home(paths, || {
        error(
            "no local Home runs here and no reachable Home host core was found; run this on the Home machine or on a device connected to it",
        )
    })?))
}

fn connect_remote_home(paths: &Paths, no_host: impl FnOnce() -> io::Error) -> io::Result<RemoteManager> {
    let Some(host) = super::super::member::home_host_info(paths)? else {
        return Err(no_host());
    };
    let stream = crate::client::connect_or_start(paths).map_err(super::rpc_io)?;
    let hello = crate::client::call(&stream, "hello", json!({})).map_err(super::rpc_io)?;
    if hello["core"]["id"].as_str() == Some(host.host_core_id.as_str()) {
        return Err(no_host());
    }
    let machine = host_machine(&stream, &host)?
        .ok_or_else(|| error("no local Home runs here and this device cannot reach the Home host core"))?;
    let (shell, roster) = probe_remote_shell(&stream, &machine)?;
    Ok(RemoteManager { stream, machine, home: host.addr, shell, roster })
}

fn is_definitive_shell_missing(err: &crate::rpc::RpcError) -> bool {
    let lower = err.message.to_ascii_lowercase();
    matches!(err.kind.as_str(), "not_found" | "spawn_failed")
        && (lower.contains("no such file")
            || lower.contains("not found")
            || lower.contains("cannot find the file")
            || lower.contains("os error 2"))
}

pub(super) fn validate_inbound_selectors(selectors: &[String]) -> io::Result<()> {
    for selector in selectors {
        if super::validate_member_selector(selector).is_ok() {
            continue;
        }
        return Err(error(format!(
            "invalid --inbound selector {selector:?}; use everyone, nobody, a member name, or a member key"
        )));
    }
    Ok(())
}

fn windows_cmd_quote(arg: &str) -> String {
    if arg.is_empty() || arg.contains([' ', '\t', '"', '&', '|', '<', '>', '^']) {
        format!("\"{}\"", arg.replace('"', "\"\""))
    } else {
        arg.to_owned()
    }
}

/// Builds the 5-argument `cmd.exe /d /s /c <script>` shape recognized by `platform::is_shell_line`
/// on Windows so `machine.exec` passes the script raw without MSVC CRT argument quoting.
fn build_windows_home_exec_argv(hc_args: &[String]) -> Vec<String> {
    let joined = hc_args.iter().map(|a| windows_cmd_quote(a)).collect::<Vec<_>>().join(" ");
    let script = format!(
        "if exist \"%LOCALAPPDATA%\\Programs\\herdr-core\\herdr-core.exe\" (\"%LOCALAPPDATA%\\Programs\\herdr-core\\herdr-core.exe\" {joined}) \
         else if exist \"%LOCALAPPDATA%\\herdr\\herdr-core.exe\" (\"%LOCALAPPDATA%\\herdr\\herdr-core.exe\" {joined}) \
         else (herdr-core {joined})"
    );
    vec!["cmd.exe".into(), "/d".into(), "/s".into(), "/c".into(), script]
}

fn build_unix_home_exec_argv(hc_args: &[String]) -> Vec<String> {
    let mut unix_argv = vec![
        "sh".to_string(),
        "-c".to_string(),
        format!(
            "{}; [ -x \"$p\" ] || {{ echo \"hc: command not found\" >&2; exit 127; }}; exec \"$p\" \"$@\"",
            machines::UNIX_FIND_HC
        ),
        "--".to_string(),
    ];
    unix_argv.extend(hc_args.iter().cloned());
    unix_argv
}

fn decode_exec_field(field: &Value) -> String {
    field.as_str().and_then(crate::put::decode).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default()
}

fn parse_exec_result(host_machine: &str, res: Value) -> io::Result<Value> {
    if res["code"] != 0 {
        let stderr = decode_exec_field(&res["stderr"]);
        let stderr = stderr.trim();
        if let Some(err) = machines::parse_stderr_json_error(stderr) {
            return Err(format_remote_err(host_machine, err));
        }
        let detail = if stderr.is_empty() { "remote Home command failed" } else { stderr };
        return Err(error(format!("{host_machine}: {detail}")));
    }
    let stdout = decode_exec_field(&res["stdout"]);
    for line in stdout.lines().rev() {
        if let Ok(val) = serde_json::from_str::<Value>(line.trim()) {
            return Ok(val);
        }
    }
    Err(error(format!("{host_machine}: unexpected reply from Home command")))
}

/// Probes the remote Home host's launcher using a pure read-only `home ls` call so
/// mutating commands (`invite`, `--cancel`) run strictly once on the detected shell.
fn probe_remote_shell(stream: &crate::platform::Stream, host_machine: &str) -> io::Result<(RemoteShell, Value)> {
    let probe_args = ["--json".to_string(), "home".to_string(), "ls".to_string()];
    let run = |argv: Vec<String>| -> Result<Value, crate::rpc::RpcError> {
        crate::client::call(stream, "machine.exec", json!({"on": host_machine, "argv": argv}))
    };
    let (shell, res) = match run(build_unix_home_exec_argv(&probe_args)) {
        Ok(res) if res["code"] == 0 => (RemoteShell::Unix, res),
        Ok(res) => {
            let stderr = decode_exec_field(&res["stderr"]);
            let code = res["code"].as_i64().and_then(|c| i32::try_from(c).ok());
            if (code == Some(127) && !stderr.contains("hc: command not found") && !stderr.contains("{\"error\":"))
                || machines::looks_like_windows_shell_error(code, &stderr)
            {
                (RemoteShell::Windows, run(build_windows_home_exec_argv(&probe_args)).map_err(|e| error(e.message))?)
            } else {
                (RemoteShell::Unix, res)
            }
        }
        Err(e) if is_definitive_shell_missing(&e) => {
            (RemoteShell::Windows, run(build_windows_home_exec_argv(&probe_args)).map_err(|e| error(e.message))?)
        }
        Err(e) => return Err(error(e.message)),
    };
    let roster = parse_exec_result(host_machine, res)?;
    Ok((shell, roster))
}

pub(super) fn remote_manage(paths: &Paths, hc_args: &[String], local_err: io::Error) -> io::Result<Value> {
    let remote = connect_remote_home(paths, || local_err)?;
    if hc_args == ["--json", "home", "ls"] {
        return Ok(remote.roster);
    }
    let mut reply = remote.exec(hc_args)?;
    if let Some(token) = reply["token"].as_str() {
        let decoded = book::Invite::decode(token)?;
        if !decoded.home.identity_matches(&remote.home) {
            return Err(error("remote Home returned an invitation for a different Home identity"));
        }
        reply.as_object_mut().unwrap().remove("ssh_host");
    }
    Ok(reply)
}

impl RemoteManager {
    fn exec(&self, hc_args: &[String]) -> io::Result<Value> {
        let argv = match self.shell {
            RemoteShell::Unix => build_unix_home_exec_argv(hc_args),
            RemoteShell::Windows => build_windows_home_exec_argv(hc_args),
        };
        let res = crate::client::call(&self.stream, "machine.exec", json!({"on": self.machine, "argv": argv}))
            .map_err(super::rpc_io)?;
        parse_exec_result(&self.machine, res)
    }
}

struct MintedInvite {
    token: String,
    id: String,
}

fn inbound_args_for_mint(expected_inbound: &book::Inbound) -> Vec<String> {
    match expected_inbound {
        book::Inbound::Everyone => Vec::new(),
        book::Inbound::Nobody => vec!["nobody".into()],
        book::Inbound::Selected(keys) => keys.iter().map(ToString::to_string).collect(),
    }
}

fn mint_invite(
    location: &Location,
    control: &HomeControl,
    args: &HomeAddArgs,
    expected_inbound: &book::Inbound,
) -> io::Result<MintedInvite> {
    let invite = InviteArgs {
        policy: EnrollmentPolicy { inbound: inbound_args_for_mint(expected_inbound), ..args.policy.clone() },
        ..Default::default()
    };
    let reply = control.invite(location, invite)?;
    let token =
        reply["token"].as_str().map(str::to_owned).ok_or_else(|| error("Home did not return an invitation token"))?;
    let decoded = book::Invite::decode(&token)?;
    if let HomeControl::Remote(remote) = control
        && !decoded.home.identity_matches(&remote.home)
    {
        return Err(error(
            "remote Home returned an invitation for a different Home identity; refusing to enroll the target",
        ));
    }
    let hash: String = book::hash(&decoded.token).iter().map(|b| format!("{b:02x}")).collect();
    let id = hash[..hash.len().min(16)].to_owned();
    if reply["outbound_off"].as_bool() != Some(args.policy.outbound_off()) {
        let reason = "Home returned an invitation with the wrong outbound policy";
        return Err(match cancel_unused_invite(location, control, &id) {
            Ok(()) => error(reason),
            Err(err) => error(format!("{reason}; also failed to cancel unused invitation {id}: {err}")),
        });
    }
    Ok(MintedInvite { token, id })
}

impl HomeControl {
    fn invite(&self, location: &Location, args: InviteArgs) -> io::Result<Value> {
        match self {
            Self::Local => invoke_invite(location, &args),
            Self::Remote(remote) => remote.exec(&super::invite_cli_args(&args)?),
        }
    }
}

fn cancel_unused_invite(location: &Location, control: &HomeControl, prefix: &str) -> io::Result<()> {
    control.invite(location, InviteArgs { cancel: Some(prefix.into()), ..Default::default() })?;
    Ok(())
}

fn check_invite_status(location: &Location, control: &HomeControl, id: &str) -> io::Result<Value> {
    let out = control.invite(location, InviteArgs { status: Some(id.into()), ..Default::default() })?;
    if !out["used"].is_boolean() {
        return Err(error("Home returned an unexpected invitation status"));
    }
    Ok(out)
}

/// Resolves `--inbound` selectors against the authenticated Home's member roster so post-join
/// verification compares the complete key set.
fn resolve_expected_inbound_from_roster(selectors: &[String], roster: &Value) -> io::Result<book::Inbound> {
    match selectors {
        [] => Ok(book::Inbound::Everyone),
        [one] if one == "everyone" => Ok(book::Inbound::Everyone),
        [one] if one == "nobody" => Ok(book::Inbound::Nobody),
        selected => {
            let members = roster["members"]
                .as_array()
                .ok_or_else(|| error("Home did not return a member list to resolve --inbound selectors"))?;
            let mut keys = std::collections::BTreeSet::new();
            for sel in selected {
                let matched = members
                    .iter()
                    .find(|m| m["name"].as_str() == Some(sel.as_str()) || m["key"].as_str() == Some(sel.as_str()))
                    .and_then(|m| m["key"].as_str())
                    .and_then(|k| k.parse::<iroh::EndpointId>().ok())
                    .ok_or_else(|| error(format!("no Home member named {sel}")))?;
                keys.insert(matched);
            }
            Ok(book::Inbound::Selected(keys))
        }
    }
}

fn resolve_expected_inbound(
    location: &Location,
    control: &HomeControl,
    selectors: &[String],
) -> io::Result<book::Inbound> {
    match selectors {
        [] => Ok(book::Inbound::Everyone),
        [one] if one == "everyone" => Ok(book::Inbound::Everyone),
        [one] if one == "nobody" => Ok(book::Inbound::Nobody),
        _ => {
            let owned;
            let roster = match control {
                HomeControl::Local => {
                    owned = manage(location, json!({"method": "ls"}))?;
                    &owned
                }
                HomeControl::Remote(remote) => &remote.roster,
            };
            resolve_expected_inbound_from_roster(selectors, roster)
        }
    }
}

struct ConfirmedMember {
    name: String,
    key: String,
    outbound_off: bool,
    expires_at: Option<u64>,
}

fn verify_enrolled_policy(
    status: &Value,
    args: &HomeAddArgs,
    expected_inbound: &book::Inbound,
    target: &str,
) -> io::Result<ConfirmedMember> {
    let member = status.get("member").filter(|v| v.is_object()).ok_or_else(|| {
        error(format!("{target} redeemed the invitation, but Home has no member record; check `hc home ls`"))
    })?;
    let actual_name = member["name"]
        .as_str()
        .filter(|s| crate::addr::check_name(s).is_ok())
        .ok_or_else(|| error(format!("{target} enrolled with an invalid member name on Home; check `hc home ls`")))?
        .to_owned();
    let actual_key = status["key"]
        .as_str()
        .filter(|k| k.parse::<iroh::EndpointId>().is_ok())
        .ok_or_else(|| error(format!("{target} enrolled with an invalid member key on Home; check `hc home ls`")))?
        .to_owned();
    let policy: book::Policy = if member["policy"].is_null() {
        book::Policy::default()
    } else {
        serde_json::from_value(member["policy"].clone()).map_err(|_| {
            error(format!("{target} enrolled as {actual_name} with an unreadable policy; check `hc home ls`"))
        })?
    };
    let want_outbound_off = args.policy.outbound_off();
    if want_outbound_off != policy.outbound_off {
        let state = if want_outbound_off { "without outbound off" } else { "with unexpected outbound off" };
        return Err(error(format!("{target} enrolled as {actual_name} {state}; check `hc home ls`")));
    }
    if args.policy.temp && policy.expires_at.is_none() {
        return Err(error(format!("{target} enrolled as {actual_name} without temporary expiry; check `hc home ls`")));
    }
    if !args.policy.temp && policy.expires_at.is_some() {
        return Err(error(format!(
            "{target} enrolled as {actual_name} with unexpected temporary expiry; check `hc home ls`"
        )));
    }
    if policy.inbound != *expected_inbound {
        return Err(error(format!(
            "{target} enrolled as {actual_name} without the requested --inbound policy; check `hc home ls`"
        )));
    }
    Ok(ConfirmedMember {
        name: actual_name,
        key: actual_key,
        outbound_off: policy.outbound_off,
        expires_at: policy.expires_at,
    })
}

#[allow(clippy::too_many_arguments)]
fn finish_add(
    location: &Location,
    paths: &Paths,
    control: &HomeControl,
    args: &HomeAddArgs,
    expected_inbound: &book::Inbound,
    target: &str,
    reach: Reach<'_>,
    minted: &MintedInvite,
) -> io::Result<Value> {
    let joined = match machines::join_over_ssh(paths, reach, args.name.as_deref(), &minted.token) {
        Ok(res) => res,
        Err(err) => {
            let remote_err = format_remote_err(target, err);
            // Distinguish a failed redemption from a lost/errored SSH reply after enrollment
            // for both local and remote Home control.
            if let Ok(status) = check_invite_status(location, control, &minted.id)
                && status["used"] == true
            {
                return match verify_enrolled_policy(&status, args, expected_inbound, target) {
                    Ok(confirmed) => Err(error(format!(
                        "{target} already enrolled in Home as {} (key {}), but the SSH command failed afterward: {remote_err}",
                        confirmed.name, confirmed.key
                    ))),
                    Err(policy_err) => Err(error(format!("{policy_err}; SSH command also failed: {remote_err}"))),
                };
            }
            if let Err(cancel_err) = cancel_unused_invite(location, control, &minted.id) {
                return Err(error(format!(
                    "{remote_err}; also failed to cancel unused invitation {}: {cancel_err}",
                    minted.id
                )));
            }
            return Err(remote_err);
        }
    };
    let claimed_key = joined["key"].as_str().unwrap_or_default().to_owned();

    // Confirm redemption and full policy strictly against the Home's authoritative status.
    // Never fall back to untrusted target stdout if Home cannot confirm redemption.
    let status = match check_invite_status(location, control, &minted.id) {
        Ok(status) => status,
        Err(status_err) => {
            return Err(error(format!(
                "{target} reported joining, but Home could not confirm invitation {} ({status_err}); check `hc home ls` and run `hc home invite --cancel {}` if unused",
                minted.id, minted.id
            )));
        }
    };
    if status["used"] != true {
        let base = format!("{target} reported joining, but invitation {} was not redeemed on Home", minted.id);
        return Err(match cancel_unused_invite(location, control, &minted.id) {
            Ok(()) => error(base),
            Err(cancel_err) => {
                error(format!("{base}; also failed to cancel unused invitation {}: {cancel_err}", minted.id))
            }
        });
    }
    if status["key"].as_str() != Some(claimed_key.as_str()) {
        return Err(error(format!(
            "{target} reported a different key than Home's redemption record for invitation {}; check `hc home ls`",
            minted.id
        )));
    }
    let confirmed = verify_enrolled_policy(&status, args, expected_inbound, target)?;

    let mut out = json!({
        "added": confirmed.name,
        "key": confirmed.key,
        "target": target,
        "temp": args.policy.temp,
        "outbound_off": confirmed.outbound_off,
    });
    if let Some(ttl) = args.policy.ttl {
        out["ttl"] = ttl.into();
    }
    if let Some(expires_at) = confirmed.expires_at {
        out["expires_at"] = expires_at.into();
    }
    Ok(out)
}

pub(super) fn run(location: &Location, args: HomeAddArgs) -> io::Result<Value> {
    if args.policy.temp != args.policy.ttl.is_some() || args.policy.ttl == Some(0) {
        return Err(error("give --temp and --ttl together"));
    }
    validate_inbound_selectors(&args.policy.inbound)?;
    if let Some(name) = &args.name {
        crate::addr::check_name(name).map_err(|e| error(e.message))?;
    }
    let paths = Paths::from_env().map_err(|e| error(e.message))?;
    let target = args.via.clone().or_else(|| args.target.clone().map(machines::ssh_target)).unwrap_or_default();
    let reach = Reach { target: &target, via: args.via.is_some() };
    machines::check_target(reach).map_err(|e| error(e.message))?;

    // Probe Home control, enrollment-verification support, and requested `--inbound` selectors
    // using read-only calls BEFORE touching the target machine or minting any invitation.
    let control = resolve_home_control(location, &paths)?;
    let expected_inbound = resolve_expected_inbound(location, &control, &args.policy.inbound)?;

    if at_terminal() && !reach.via {
        machines::login(&paths, reach).map_err(|e| format_remote_err(&target, e))?;
    }
    match machines::probe_home_ready(&paths, reach) {
        Ok(()) => {}
        Err(e) if matches!(e.kind.as_str(), "hc_missing" | "incompatible") => {
            if at_terminal() {
                let what = if e.kind == "hc_missing" { "has no hc" } else { "has an hc too old to talk to" };
                eprint!("{target} {what}. Copy this hc ({}) there? [Y/n] ", env!("CARGO_PKG_VERSION"));
                let mut answer = String::new();
                io::stdin().read_line(&mut answer)?;
                if answer.trim().to_lowercase().starts_with('n') {
                    return Err(format_remote_err(&target, e));
                }
            }
            let version = machines::install(&paths, reach, None).map_err(|err| format_remote_err(&target, err))?;
            eprintln!("{target} now has {version}");
        }
        Err(e) => return Err(format_remote_err(&target, e)),
    }

    let minted = mint_invite(location, &control, &args, &expected_inbound)?;
    finish_add(location, &paths, &control, &args, &expected_inbound, &target, reach, &minted)
        .map_err(|e| error(machines::redact_invite_secret(&e.to_string(), &minted.token)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;

    fn sample_args() -> HomeAddArgs {
        HomeAddArgs { target: Some("box1".into()), via: None, name: None, policy: EnrollmentPolicy::default() }
    }

    #[test]
    fn inbound_selector_validation_rejects_shell_metacharacters_and_accepts_valid_values() {
        let key = SecretKey::generate().public().to_string();
        assert!(validate_inbound_selectors(&[]).is_ok());
        assert!(validate_inbound_selectors(&["everyone".into()]).is_ok());
        assert!(validate_inbound_selectors(&["nobody".into()]).is_ok());
        assert!(validate_inbound_selectors(&["desk".into(), key]).is_ok());
        for bad in ["desk & calc", "desk%PATH%", "desk;id", "desk\"x", "", "t7", "UPPER"] {
            assert!(validate_inbound_selectors(&[bad.into()]).is_err(), "selector {bad:?} must be rejected");
        }
    }

    #[test]
    fn windows_home_exec_uses_five_arg_cmd_shell_line_shape() {
        let argv = build_windows_home_exec_argv(&[
            "--json".into(),
            "home".into(),
            "invite".into(),
            "--status".into(),
            "abcd".into(),
        ]);
        assert_eq!(argv.len(), 5, "must match platform::is_shell_line 5-arg form: {argv:?}");
        assert_eq!(&argv[..4], ["cmd.exe", "/d", "/s", "/c"]);
        assert!(argv[4].contains("--json home invite --status abcd"), "{}", argv[4]);
    }

    #[test]
    fn verify_enrolled_policy_checks_outbound_expiry_and_full_resolved_inbound_key_sets() {
        let key = SecretKey::generate().public();
        let owner = SecretKey::generate().public();
        let other = SecretKey::generate().public();
        let roster = json!({
            "members": [
                {"name": "owner", "key": owner},
                {"name": "other", "key": other},
            ]
        });
        let expected_owner = resolve_expected_inbound_from_roster(&["owner".into()], &roster).unwrap();
        assert_eq!(expected_owner, book::Inbound::Selected(std::collections::BTreeSet::from([owner])));
        assert_eq!(inbound_args_for_mint(&expected_owner), vec![owner.to_string()]);
        assert_eq!(inbound_args_for_mint(&book::Inbound::Nobody), vec!["nobody".to_string()]);
        assert!(inbound_args_for_mint(&book::Inbound::Everyone).is_empty());
        assert!(resolve_expected_inbound_from_roster(&["unknown".into()], &roster).is_err());

        let mut args = sample_args();
        args.policy.temp = true;
        args.policy.ttl = Some(300);
        args.policy.inbound = vec!["owner".into()];

        // Even when an older Home's `invite_status` omits `expected_inbound`, named selectors are
        // verified against the complete resolved key set from the Home roster.
        let older_status = json!({
            "used": true,
            "key": key,
            "member": {
                "key": key,
                "name": "box1",
                "policy": {
                    "inbound": {"selected": [owner]},
                    "outbound_off": true,
                    "expires_at": 1_900_000_000u64,
                }
            }
        });
        let confirmed = verify_enrolled_policy(&older_status, &args, &expected_owner, "box1").unwrap();
        assert_eq!(confirmed.name, "box1");
        assert_eq!(confirmed.key, key.to_string());
        assert!(confirmed.outbound_off);
        assert_eq!(confirmed.expires_at, Some(1_900_000_000));

        // Different selected member (e.g. `other` instead of `owner`) MUST fail even when `expected_inbound` is absent!
        let mut wrong_selected = older_status.clone();
        wrong_selected["member"]["policy"]["inbound"] = json!({"selected": [other]});
        assert!(verify_enrolled_policy(&wrong_selected, &args, &expected_owner, "box1").is_err());

        // Missing temporary expiry is rejected for --temp.
        let mut no_expiry = older_status.clone();
        no_expiry["member"]["policy"]["expires_at"] = Value::Null;
        assert!(verify_enrolled_policy(&no_expiry, &args, &expected_owner, "box1").is_err());

        // Unexpected outbound_off = false is rejected.
        let mut out_on = older_status.clone();
        out_on["member"]["policy"]["outbound_off"] = false.into();
        assert!(verify_enrolled_policy(&out_on, &args, &expected_owner, "box1").is_err());

        // Inbound mismatch (everyone instead of selected owner) is rejected.
        let mut wrong_in = older_status.clone();
        wrong_in["member"]["policy"]["inbound"] = "everyone".into();
        assert!(verify_enrolled_policy(&wrong_in, &args, &expected_owner, "box1").is_err());

        // Non-temp add rejects unexpected temporary expiry.
        let non_temp = sample_args();
        assert!(verify_enrolled_policy(&older_status, &non_temp, &book::Inbound::Everyone, "box1").is_err());
    }
}
