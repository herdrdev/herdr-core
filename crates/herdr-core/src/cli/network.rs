//! `hc login`, `hc invite`, `hc join`, and `hc network …`.

use super::*;
use crate::api::{
    NetworkInviteCancelParams, NetworkInviteCreateParams, NetworkLoginStartParams, NetworkRelaysParams,
    RelayEndpointView,
};
use std::io::Write;

#[derive(clap::Args)]
pub(super) struct LoginArgs {
    /// Hosted Herdr Cloud URL (default: config `cloud_url`, else https://cloud.herdr.dev).
    #[arg(long, value_name = "URL")]
    pub cloud: Option<String>,
    /// Name for this device in the network.
    #[arg(long)]
    pub name: Option<String>,
}

#[derive(clap::Args)]
pub(super) struct InviteArgs {
    /// Grant admin privileges (default unless --ttl is set or --inbound or --outbound is restricted).
    #[arg(long, conflicts_with = "no_admin")]
    pub admin: bool,
    /// Invite as a non-admin device.
    #[arg(long, conflicts_with = "admin")]
    pub no_admin: bool,
    /// Who may connect to the invited device: everyone, nobody, or comma-separated names/keys.
    #[arg(long, value_name = "SCOPE")]
    pub inbound: Option<String>,
    /// Who the invited device may connect to: everyone, off, or comma-separated names/keys.
    #[arg(long, value_name = "SCOPE")]
    pub outbound: Option<String>,
    /// Member access duration (e.g. 2h, 7d); implies --no-admin.
    #[arg(long, value_name = "DURATION")]
    pub ttl: Option<String>,
    /// Hide the invited device from interactive pickers and client sidebars on this machine.
    #[arg(long, alias = "temp")]
    pub hidden: bool,
    /// List active pending invitations held by this core.
    #[arg(long, conflicts_with_all = ["cancel", "admin", "no_admin", "inbound", "outbound", "ttl", "hidden"])]
    pub list: bool,
    /// Cancel a pending invitation by id prefix, or omit ID to cancel all pending invitations.
    #[arg(
        long,
        value_name = "ID",
        num_args = 0..=1,
        default_missing_value = "",
        conflicts_with_all = ["list", "admin", "no_admin", "inbound", "outbound", "ttl", "hidden"]
    )]
    pub cancel: Option<String>,
}

#[derive(clap::Args)]
pub(super) struct JoinArgs {
    /// Invitation code (`herdr-invite/1:...`). Omit to read from stdin or a prompt.
    pub code: Option<String>,
    /// Name for this device in the network.
    #[arg(long)]
    pub name: Option<String>,
}

#[derive(Subcommand)]
pub(super) enum NetworkCmd {
    /// Start, wait for, or cancel browser approval on this core.
    #[command(subcommand)]
    Login(NetworkLoginCmd),
    /// Show network membership, relays, sync state, members, and local blocks.
    Status,
    /// Leave the network. With core running, an admin removes itself from the herd if another admin remains.
    Leave {
        /// Forget local credentials without announcing removal to the herd.
        #[arg(long)]
        local_only: bool,
    },
    /// Create a fresh self-hosted network using your own relay.
    New(NetworkNewArgs),
    /// Update the relay endpoint for a self-hosted network.
    Relays(NetworkRelaysArgs),
}

#[derive(Subcommand)]
pub(super) enum NetworkLoginCmd {
    /// Start browser approval and show its URL and code.
    Start(LoginArgs),
    /// Wait for approval and enroll this device.
    Wait,
    /// Cancel the pending login.
    Cancel,
}

#[derive(clap::Args)]
pub(super) struct NetworkNewArgs {
    /// Self-hosted relay HTTPS URL (e.g. https://relay.example.com).
    #[arg(long, value_name = "URL")]
    pub relay: String,
    /// SHA-256 hex digest of a custom CA certificate for the relay.
    #[arg(long, value_name = "HEX")]
    pub ca_sha256: Option<String>,
    /// Custom QUIC address discovery UDP port on the relay.
    #[arg(long, value_name = "PORT")]
    pub qad_port: Option<u16>,
    /// One-time claim token printed by `herdr-relay --self-hosted` to register genesis.
    #[arg(long, value_name = "TOKEN")]
    pub claim: Option<String>,
    /// Name for this device in the network.
    #[arg(long)]
    pub name: Option<String>,
}

#[derive(clap::Args)]
pub(super) struct NetworkRelaysArgs {
    /// New self-hosted relay HTTPS URL.
    #[arg(long = "set", value_name = "URL", required = true)]
    pub set: String,
    /// SHA-256 hex digest of a custom CA certificate for the relay.
    #[arg(long, value_name = "HEX")]
    pub ca_sha256: Option<String>,
    /// Custom QUIC address discovery UDP port on the relay.
    #[arg(long, value_name = "PORT")]
    pub qad_port: Option<u16>,
    /// One-time claim token from a new self-hosted relay when migrating to a different relay URL.
    #[arg(long, value_name = "TOKEN")]
    pub claim: Option<String>,
}

fn block_on<F: std::future::Future>(fut: F) -> Result<F::Output, RpcError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| RpcError::internal(e.to_string()))
        .map(|rt| rt.block_on(fut))
}

fn io_err(err: std::io::Error) -> RpcError {
    let kind = if crate::network::was_removed(&err) {
        "denied"
    } else if err.kind() == std::io::ErrorKind::InvalidInput {
        "invalid_params"
    } else if err.kind() == std::io::ErrorKind::AlreadyExists {
        "conflict"
    } else if err.kind() == std::io::ErrorKind::PermissionDenied {
        "denied"
    } else {
        "unavailable"
    };
    RpcError::new(kind, err.to_string(), "")
}

pub(super) fn format_remaining(exp: u64) -> String {
    let now = crate::runtime::now_ms() / 1000;
    let rem = exp.saturating_sub(now);
    if rem == 0 {
        return "expired".into();
    }
    if rem >= 86_400 {
        format!("{}d {}h", rem / 86_400, (rem % 86_400) / 3600)
    } else if rem >= 3600 {
        format!("{}h {}m", rem / 3600, (rem % 3600) / 60)
    } else if rem >= 60 {
        format!("{}m {}s", rem / 60, rem % 60)
    } else {
        format!("{rem}s")
    }
}

fn ensure_core_loaded(paths: &Paths, expect_peer: bool) {
    // `join_network` / `login_hosted` / `create_self_hosted_network` already notify a running core;
    // starting a stopped core loads `network.json` on boot, so avoid sending a duplicate reload.
    let Ok(stream) = client::connect_or_start(paths) else { return };
    if !expect_peer {
        return;
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        if let Ok(r) = client::call(&stream, "machine.list", json!({}))
            && r["machines"].as_array().is_some_and(|ms| ms.iter().any(|m| m["network"] == true))
        {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
}

pub(super) fn login(paths: &Paths, args: LoginArgs) -> Result<Out, RpcError> {
    let cloud_url = match args.cloud {
        Some(url) => url,
        None => crate::config::load(&paths.config)?.cloud_url(),
    };
    let res = block_on(crate::network::login_hosted(paths, &cloud_url, args.name, |start, fp, is_reattach| {
        if is_reattach {
            let _ = writeln!(
                std::io::stderr(),
                "This device is already logged in. Logging in again reconnects it.\n\
                 Commands running to or from other machines stop, and views of their terminals close."
            );
        }
        let _ = writeln!(std::io::stderr(), "Open this URL in your browser to approve this device:");
        let _ = writeln!(std::io::stderr(), "  {}", start.url);
        let _ = writeln!(std::io::stderr(), "Code:        {}", start.user_code);
        let _ = writeln!(std::io::stderr(), "Fingerprint: {fp}");
        let _ = writeln!(std::io::stderr(), "Waiting for approval...");
    }))?
    .map_err(io_err)?;
    ensure_core_loaded(paths, false);

    let role = if res.admin { "admin" } else { "member" };
    let relays = if res.relays.is_empty() { "-".into() } else { res.relays.join(", ") };
    let human = format!(
        "logged in to network {} ({role})\n  fingerprint: {}\n  relays:      {relays}\n  ticket:      expires in {}",
        &res.network_id[..res.network_id.len().min(16)],
        res.fingerprint,
        format_remaining(res.ticket_exp),
    );
    Ok(Out { json: to(&res), human })
}

pub(super) fn invite(
    args: InviteArgs,
    call: impl Fn(&str, Value) -> Result<Value, RpcError>,
    tty_size: Option<(u16, u16)>,
) -> Result<Out, RpcError> {
    if args.list {
        let r = call("network.invite.list", json!({}))?;
        return Ok(Out { human: format_invite_list(&r), json: r });
    }
    if let Some(id) = args.cancel {
        let id = (!id.is_empty()).then_some(id);
        let r = call("network.invite.cancel", to(&NetworkInviteCancelParams { id }))?;
        return Ok(Out { human: format_invite_cancel(&r), json: r });
    }
    let admin = if args.no_admin {
        Some(false)
    } else if args.admin {
        Some(true)
    } else {
        None
    };
    let params = NetworkInviteCreateParams {
        admin,
        inbound: args.inbound,
        outbound: args.outbound,
        ttl: args.ttl,
        hidden: args.hidden,
    };
    let r = call("network.invite.create", to(&params))?;
    Ok(Out { human: format_invite_created(&r, tty_size), json: r })
}

pub(super) fn format_invite_created(r: &Value, tty_size: Option<(u16, u16)>) -> String {
    let token = r["token"].as_str().unwrap_or_default();
    let role = if r["admin"] == true { "admin" } else { "member" };
    let exp = r["expires_at"].as_u64().map(format_remaining).unwrap_or_else(|| "10m".into());
    let mut out =
        format!("Run 'hc join' on the other device and paste this {role} invite (expires in {exp}):\n  {token}");
    if let Some(warn) = r["os_warning"].as_str().filter(|s| !s.is_empty()) {
        out.push_str(&format!("\n\n{warn}"));
    }
    if let Some((cols, rows)) = tty_size
        && let Some(qr) = render_qr(token)
    {
        let need_rows = qr.rows + 1;
        if usize::from(cols) >= qr.cols && usize::from(rows) >= need_rows {
            out.push_str("\n\n");
            out.push_str(&qr.text);
        } else {
            out.push_str(&format!(
                "\n\nTerminal is too small for the QR code (need at least {}x{}; make the window bigger to scan).",
                qr.cols, need_rows
            ));
        }
    }
    out
}

pub(super) fn format_invite_list(r: &Value) -> String {
    let invites = r["invites"].as_array().map(Vec::as_slice).unwrap_or_default();
    if invites.is_empty() {
        return "No pending invitations.".into();
    }
    invites
        .iter()
        .map(|inv| {
            let id = inv["id"].as_str().unwrap_or("?");
            let role = if inv["admin"] == true { "admin" } else { "member" };
            let inbound = inv["inbound"].as_str().unwrap_or("everyone");
            let outbound = inv["outbound"].as_str().unwrap_or("everyone");
            let exp = inv["invite_expires_at"].as_u64().map(format_remaining).unwrap_or_else(|| "?".into());
            let member_exp = inv["expires_at_policy"]
                .as_u64()
                .map(|e| format!("  ttl: {}", format_remaining(e)))
                .unwrap_or_default();
            let joined =
                inv["joined"].as_str().map(|k| format!("  joined: {}", &k[..k.len().min(8)])).unwrap_or_default();
            format!("{id}  {role:<7} in: {inbound}, out: {outbound}{member_exp}{joined}  expires in {exp}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn format_invite_cancel(r: &Value) -> String {
    let n = r["cancelled"].as_u64().unwrap_or(0);
    let mut out = match n {
        0 => "No pending invitations to cancel.".into(),
        1 => "Cancelled 1 pending invitation.".into(),
        n => format!("Cancelled {n} pending invitations."),
    };
    if let Some(note) = r["note"].as_str().filter(|s| !s.is_empty()) {
        out.push_str(&format!("\n{note}"));
    }
    out
}

fn read_invite_code(given: Option<String>) -> Result<String, RpcError> {
    let code = match given {
        Some(c) => c,
        None => {
            if std::io::stdin().is_terminal() {
                let _ = write!(std::io::stderr(), "Paste invite code: ");
                let _ = std::io::stderr().flush();
                let mut line = String::new();
                std::io::stdin().read_line(&mut line).map_err(|e| RpcError::internal(e.to_string()))?;
                line
            } else {
                let mut buf = String::new();
                std::io::stdin().read_to_string(&mut buf).map_err(|e| RpcError::internal(e.to_string()))?;
                buf
            }
        }
    };
    let trimmed = code.trim().to_string();
    if trimmed.is_empty() {
        return Err(RpcError::new("usage", "invite code is empty", "pass an invite code or pipe it on stdin"));
    }
    Ok(trimmed)
}

pub(super) fn join(paths: &Paths, args: JoinArgs) -> Result<Out, RpcError> {
    let code = read_invite_code(args.code)?;
    let core_info = client::connect_existing(paths)
        .and_then(|stream| client::call(&stream, "server.status", json!({})).ok())
        .and_then(|st| serde_json::from_value::<crate::api::CoreInfo>(st["core"].clone()).ok());
    let res = block_on(crate::network::join_network(paths, &code, args.name, core_info))?.map_err(io_err)?;
    ensure_core_loaded(paths, true);
    let role = if res.admin { "admin" } else { "member" };
    let human = format!(
        "joined network {} as {role} ({})\n  key: {}",
        &res.network_id[..res.network_id.len().min(16)],
        res.mode,
        &res.key[..res.key.len().min(16)],
    );
    Ok(Out { json: to(&res), human })
}

pub(super) fn network(
    paths: &Paths,
    action: NetworkCmd,
    call: impl Fn(&str, Value) -> Result<Value, RpcError>,
) -> Result<Out, RpcError> {
    match action {
        NetworkCmd::Login(action) => match action {
            NetworkLoginCmd::Start(args) => {
                let result = call(
                    "network.login.start",
                    to(&NetworkLoginStartParams { name: args.name, cloud_url: args.cloud }),
                )?;
                let human = format!(
                    "Open {} in your browser.\nCode:        {}\nFingerprint: {}",
                    result["url"].as_str().unwrap_or_default(),
                    result["user_code"].as_str().unwrap_or_default(),
                    result["fingerprint"].as_str().unwrap_or_default()
                );
                Ok(Out { json: result, human })
            }
            NetworkLoginCmd::Wait => {
                let result = call("network.login.wait", json!({}))?;
                let human = format!("Joined the herd as {}.", result["name"].as_str().unwrap_or_default());
                Ok(Out { json: result, human })
            }
            NetworkLoginCmd::Cancel => {
                let result = call("network.login.cancel", json!({}))?;
                let human = if result["cancelled"] == true { "Login cancelled." } else { "No pending login." };
                Ok(Out { json: result, human: human.into() })
            }
        },
        NetworkCmd::Status => {
            let r = if let Some(stream) = client::connect_if_listening(paths)? {
                client::call(&stream, "network.status", json!({}))?
            } else {
                to(&crate::network::status_offline(paths)?)
            };
            Ok(Out { human: format_network_status(&r), json: r })
        }
        NetworkCmd::Leave { local_only } => {
            let r = if let Some(stream) = client::connect_if_listening(paths)? {
                client::call(&stream, "network.leave", json!({ "local_only": local_only }))?
            } else {
                to(&crate::network::leave_offline(paths)?)
            };
            let human = if r["revoked"] == true {
                "Left network and removed this device from the herd; local terminals are untouched.".into()
            } else if r["left"] == true {
                let mut msg = String::from("Left network; local terminals are untouched.");
                if let Some(note) = r["note"].as_str().filter(|s| !s.is_empty()) {
                    msg.push_str(&format!("\n{note}"));
                }
                msg
            } else {
                "Not joined to a network.".into()
            };
            Ok(Out { json: r, human })
        }
        NetworkCmd::New(args) => {
            let res = block_on(crate::network::create_self_hosted_network(
                paths,
                &args.relay,
                args.ca_sha256,
                args.qad_port,
                args.claim,
                args.name,
            ))?
            .map_err(io_err)?;
            ensure_core_loaded(paths, false);
            let claimed = if res.claimed { " (claimed on relay)" } else { "" };
            let human = format!(
                "created self-hosted network {}{claimed}\n  relay:       {}\n  fingerprint: {}",
                &res.network_id[..res.network_id.len().min(16)],
                res.relay_url,
                res.fingerprint,
            );
            Ok(Out { json: to(&res), human })
        }
        NetworkCmd::Relays(args) => {
            let params = NetworkRelaysParams {
                relays: vec![RelayEndpointView { url: args.set, qad_port: args.qad_port, ca_sha256: args.ca_sha256 }],
                claim_token: args.claim,
            };
            let r = call("network.relays", to(&params))?;
            let urls: Vec<&str> =
                r["relays"].as_array().into_iter().flatten().filter_map(|ep| ep["url"].as_str()).collect();
            let human = format!("updated network relays (rev {}): {}", r["rev"], urls.join(", "));
            Ok(Out { json: r, human })
        }
    }
}

pub(super) fn format_network_status(r: &Value) -> String {
    if r["joined"] != true {
        return String::from("Not joined to a network.");
    }
    let net_id = r["network_id"].as_str().unwrap_or("?");
    let short_net = &net_id[..net_id.len().min(16)];
    let mode = r["mode"].as_str().unwrap_or("?");
    let sync = r["sync_state"].as_str().unwrap_or("offline");
    let role = if r["admin"] == true { "admin" } else { "member" };
    let mut lines = vec![format!("network {short_net}  ({mode}, {sync}, {role}, rev {})", r["rev"])];
    if let Some(cloud) = r["cloud_url"].as_str() {
        lines.push(format!("  cloud:       {cloud}"));
    }
    if let Some(fp) = r["fingerprint"].as_str() {
        let name = r["own_name"].as_str().map(|n| format!(" ({n})")).unwrap_or_default();
        lines.push(format!("  this device: {fp}{name}"));
    }
    if let Some(relays) = r["relays"].as_array().filter(|a| !a.is_empty()) {
        let urls: Vec<&str> = relays.iter().filter_map(Value::as_str).collect();
        lines.push(format!("  relays:      {}", urls.join(", ")));
    }
    if let Some(exp) = r["ticket_exp"].as_u64() {
        lines.push(format!("  ticket:      expires in {}", format_remaining(exp)));
    }
    if r["equivocated"] == true {
        lines.push("  WARNING:     network is quarantined due to equivocation".into());
    }
    if let Some(err) = r["sync_error"].as_str() {
        lines.push(format!("  sync error:  {err}"));
    }
    if let Some(members) = r["members"].as_array().filter(|m| !m.is_empty()) {
        lines.push(String::new());
        lines.push("Members:".into());
        for m in members {
            let name = m["name"].as_str().unwrap_or("?");
            let mrole = if m["admin"] == true { "admin" } else { "member" };
            let self_tag = if m["is_self"] == true { " (you)" } else { "" };
            let blocked_tag = if m["blocked"] == true { " [blocked]" } else { "" };
            let inbound = m["inbound"].as_str().unwrap_or("everyone");
            let outbound = m["outbound"].as_str().unwrap_or("everyone");
            let exp =
                m["expires_at"].as_u64().map(|e| format!(", expires in {}", format_remaining(e))).unwrap_or_default();
            lines.push(format!("  {name:<16} {mrole:<7} in: {inbound}, out: {outbound}{exp}{self_tag}{blocked_tag}"));
        }
    }
    if let Some(blocked) = r["blocked"].as_array().filter(|b| !b.is_empty()) {
        let names: Vec<&str> =
            blocked.iter().filter_map(|m| m["name"].as_str().or_else(|| m["key"].as_str())).collect();
        lines.push(format!("Blocked locally: {}", names.join(", ")));
    }
    if let Some(shadowed) = r["shadowed"].as_array().filter(|s| !s.is_empty()) {
        for entry in shadowed {
            let member = entry["member"].as_str().unwrap_or("?");
            let machine = entry["machine"].as_str().unwrap_or("?");
            lines.push(format!(
                "Network member {member} is hidden by SSH machine {machine}; run `hc machine rm --ssh {machine}` to switch"
            ));
        }
    }
    lines.join("\n")
}
