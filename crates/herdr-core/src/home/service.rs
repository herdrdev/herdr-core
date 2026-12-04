use super::book::{self, Enroll, HomeAddr, Invite, LeaveRequest, RemovalProbe, Revocation, Server, Snapshot, clock};
use super::net::{self, error};
use crate::paths::{Paths, write_secret};
use crate::platform;
use crate::rpc::RpcError;
use clap::{Args, Subcommand, ValueEnum};
use iroh::SecretKey;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{self, Read, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

mod add;
mod daemon;
mod https;
mod state;
#[cfg(test)]
mod tests;

pub use add::HomeAddArgs;
use state::State;

const START_ERROR: &str = "HC_HOME_START_ERROR";
const START_SOCKET: &str = "HC_HOME_START_SOCKET";
const DEFAULT_PRIVATE_PORT: u16 = 7501;
#[derive(Subcommand)]
pub enum HomeCmd {
    /// Create and start a Home on this machine (private LAN/tailnet by default; pass --ip or --host for public with relay).
    #[command(
        after_help = "Anyone with a shell as the OS user running Home can manage it. Run untrusted sandboxes under a separate OS account.\n\nJSON result fields\n  listening (host:port), relay_off (boolean), qad_port (port or null).\n  Optional fields are moved (true after an address change), keeps_running_after_logout\n  (boolean), and logout_linger_user (string)."
    )]
    Init {
        /// Public IPv4 or IPv6 address clients will use (enables the relay).
        #[arg(long, conflicts_with = "host")]
        ip: Option<IpAddr>,
        /// Public DNS name clients will use (enables the relay).
        #[arg(long)]
        host: Option<String>,
        /// Port to listen on (default: 7501 private, 443 public).
        #[arg(long)]
        port: Option<u16>,
    },
    /// Run this Home in the foreground.
    #[command(hide = true)]
    Serve,
    /// Print a one-use invitation that expires in ten minutes.
    #[command(
        after_help = "JSON result fields\n  New invite: token (the code to pass to hc join), id, expires_in_secs,\n  outbound_off, and ssh_host (local Home hostname, when available).\n  --list: invites, each with id, expires_in_secs, temp, outbound_off, inbound,\n  optional ttl (seconds), and optional inbound_names (member names).\n  --cancel: cancelled (number of invites cancelled)."
    )]
    Invite(InviteArgs),
    /// Add a machine to your Home over SSH (installs Herdr there when missing).
    #[command(
        after_help = "JSON result fields\n  added (member name), key (member key), target (SSH target or --via command),\n  temp and outbound_off (booleans). Temporary members also include ttl (seconds)\n  and expires_at (Unix seconds)."
    )]
    Add(HomeAddArgs),
    /// List enrolled devices.
    #[command(
        after_help = "JSON result fields\n  members, each with key, name, core (null for clients or an object with id\n  and name), online, optional policy, and optional inbound_names. The default\n  policy is inbound everyone and outbound on. Policy fields are inbound\n  (everyone, nobody, or an object with selected member keys), outbound_off,\n  and expires_at (Unix seconds or null). The recent_joins array has name,\n  key, kind, and joined_at (Unix seconds). Optional waiting explains why Home\n  is still starting."
    )]
    Ls,
    /// Remove a member across the Home.
    #[command(after_help = "JSON result fields\n  removed (the removed member key).")]
    Rm {
        /// Member name or key.
        member: String,
    },
    /// See or change a member's terminal access.
    #[command(
        after_help = "JSON result fields\n  member (same record as home ls, excluding online and inbound_names),\n  policy (current access), optional inbound_names (member names), and optional\n  warning (string)."
    )]
    Access {
        /// Member name or key.
        member: String,
        /// Who can open terminals here: everyone, nobody, or comma-separated members.
        #[arg(long, value_delimiter = ',')]
        inbound: Vec<String>,
        /// Allow opening or controlling terminals on other machines (off allows reporting to the parent only).
        #[arg(long)]
        outbound: Option<Outbound>,
    },
    /// Block a member on this core even when the Home is offline.
    #[command(after_help = "JSON result fields\n  key (member key), blocked (boolean).")]
    Block(crate::api::HomeBlockParams),
    /// Show this core's Home enrollment, control connection state, and local blocks.
    #[command(
        after_help = "JSON result fields\n  joined (boolean), blocked (array of objects with key and optional name).\n  When enrolled: home_id, address (host:port), key, name (when known), control\n  (connected, offline, or removed), and optional control_error (string).\n  Optional shadowed lists objects with member and machine names for SSH entries\n  that take precedence."
    )]
    Status,
    /// Forget this core's Home enrollment (local terminals keep running).
    #[command(
        after_help = "JSON result fields\n  left (boolean), optional home_notified (boolean), and optional name\n  (departed member name)."
    )]
    Leave,
    /// Stop this Home process.
    #[command(after_help = "JSON result fields\n  stopped (true).")]
    Stop,
}

#[derive(Args, Clone, Default, Serialize, Deserialize)]
struct EnrollmentPolicy {
    /// Enroll a temporary sandbox (defaults to outbound off; override with `--outbound on`).
    #[arg(long, requires = "ttl")]
    pub(super) temp: bool,
    /// Sandbox lifetime from joining, e.g. 30m or 4h.
    #[arg(long, requires = "temp", value_parser = ttl)]
    pub(super) ttl: Option<u64>,
    /// Who can open terminals there: everyone, nobody, or comma-separated members.
    #[arg(long, value_delimiter = ',')]
    pub(super) inbound: Vec<String>,
    /// Allow opening or controlling terminals on other machines (off allows reporting to the parent only).
    #[arg(long)]
    #[serde(default)]
    pub(super) outbound: Option<Outbound>,
}

impl EnrollmentPolicy {
    fn outbound_off(&self) -> bool {
        self.outbound.map_or(self.temp, |setting| matches!(setting, Outbound::Off))
    }
}

#[derive(Args, Default, Serialize, Deserialize)]
pub struct InviteArgs {
    #[command(flatten)]
    #[serde(flatten)]
    policy: EnrollmentPolicy,
    /// List pending unused invitations without printing their secret codes.
    #[arg(long, conflicts_with_all = ["cancel", "temp", "ttl", "inbound", "outbound"])]
    #[serde(default)]
    pub(super) list: bool,
    /// Cancel pending unused invitations (all, or pass an id prefix from --list).
    #[arg(long, num_args = 0..=1, default_missing_value = "", conflicts_with_all = ["temp", "ttl", "inbound", "outbound"])]
    #[serde(default)]
    pub(super) cancel: Option<String>,
    /// Query whether a specific invitation id prefix was redeemed (internal, used by `hc home add`).
    #[arg(long, hide = true, value_name = "ID", conflicts_with_all = ["temp", "ttl", "inbound", "outbound", "list", "cancel"])]
    #[serde(default)]
    pub(super) status: Option<String>,
}

impl InviteArgs {
    pub(crate) fn is_restricted(&self) -> bool {
        self.policy.temp || !self.policy.inbound.is_empty() || self.policy.outbound_off()
    }
}

#[derive(Clone, Copy, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outbound {
    On,
    Off,
}

fn ttl(input: &str) -> Result<u64, String> {
    let digits = input.trim_end_matches(['s', 'm', 'h', 'd']);
    let factor = match &input[digits.len()..] {
        "" | "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => 0,
    };
    digits
        .parse::<u64>()
        .ok()
        .and_then(|qty| qty.checked_mul(factor))
        .filter(|&secs| secs > 0 && secs <= u64::MAX - clock())
        .ok_or_else(|| "use a positive duration in seconds, minutes, hours or days".into())
}

#[derive(Args)]
pub struct Join {
    /// An invite code (`herdr-home/0:...`) or an SSH host running the Home (e.g. `vps`).
    pub(super) target: Option<String>,
    /// Name other members will see.
    #[arg(long)]
    pub(super) name: Option<String>,
}

struct Location {
    session: String,
    state: PathBuf,
    socket: PathBuf,
}

impl Location {
    fn new() -> io::Result<Self> {
        let session = crate::paths::session_name().map_err(|e| error(e.message))?;
        let root = std::env::var_os("XDG_STATE_HOME")
            .filter(|value| !value.is_empty())
            .map_or_else(|| platform::data_dirs().0, PathBuf::from);
        let state = root.join("herdr-home").join(&session);
        let socket = std::env::var_os(START_SOCKET)
            .filter(|value| !value.is_empty())
            .map_or_else(|| platform::home_endpoint(&state, &session), PathBuf::from);
        if socket.as_os_str().len() > platform::MAX_SOCKET_PATH {
            return Err(error(format!(
                "the Home socket path for session {session:?} is too long here ({} bytes; this system allows {})",
                socket.as_os_str().len(),
                platform::MAX_SOCKET_PATH,
            )));
        }
        Ok(Self { session, state, socket })
    }
}

fn rpc_io(e: crate::rpc::RpcError) -> io::Error {
    if e.hint.trim().is_empty() { error(e.message) } else { error(format!("{} ({})", e.message, e.hint.trim())) }
}

fn is_no_local_home(err: &io::Error) -> bool {
    matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused)
}

fn validate_member_selector(member: &str) -> io::Result<()> {
    if crate::addr::check_name(member).is_ok() || member.parse::<iroh::EndpointId>().is_ok() {
        Ok(())
    } else {
        Err(error(format!("invalid Home member {member:?}")))
    }
}

fn invite_cli_args(args: &InviteArgs) -> io::Result<Vec<String>> {
    let mut cmd = vec!["--json".into(), "home".into(), "invite".into()];
    if args.list {
        cmd.push("--list".into());
    } else if let Some(prefix) = &args.cancel {
        cmd.push("--cancel".into());
        if !prefix.is_empty() {
            if !prefix.chars().all(|c| c.is_ascii_hexdigit()) {
                return Err(error(format!("invalid invitation id prefix {prefix:?}")));
            }
            cmd.push(prefix.clone());
        }
    } else if let Some(id) = &args.status {
        if !id.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(error(format!("invalid invitation id {id:?}")));
        }
        cmd.push("--status".into());
        cmd.push(id.clone());
    } else {
        if args.policy.temp {
            cmd.push("--temp".into());
            if let Some(secs) = args.policy.ttl {
                cmd.push("--ttl".into());
                cmd.push(format!("{secs}s"));
            }
        }
        if !args.policy.inbound.is_empty() {
            add::validate_inbound_selectors(&args.policy.inbound)?;
            cmd.push("--inbound".into());
            cmd.push(args.policy.inbound.join(","));
        }
        if let Some(outbound) = args.policy.outbound {
            cmd.push("--outbound".into());
            cmd.push(match outbound {
                Outbound::On => "on".into(),
                Outbound::Off => "off".into(),
            });
        }
    }
    Ok(cmd)
}

fn invoke_invite(location: &Location, args: &InviteArgs) -> io::Result<Value> {
    if args.list {
        return manage(location, json!({"method": "invite_list"}));
    }
    if let Some(prefix) = &args.cancel {
        return manage(location, json!({"method": "invite_cancel", "prefix": prefix}));
    }
    if let Some(id) = &args.status {
        return manage(location, json!({"method": "invite_status", "id": id}));
    }
    let mut out = manage(location, json!({"method": "invite", "args": args}))?;
    out["ssh_host"] = platform::hostname().into();
    Ok(out)
}

fn manage_or_remote(
    local: io::Result<Value>,
    remote_args: impl FnOnce() -> io::Result<Vec<String>>,
) -> io::Result<Value> {
    match local {
        Err(err) if is_no_local_home(&err) => {
            let paths = Paths::from_env().map_err(rpc_io)?;
            add::remote_manage(&paths, &remote_args()?, err)
        }
        result => result,
    }
}

pub fn run(cmd: HomeCmd) -> Result<Value, RpcError> {
    let encode = |err: serde_json::Error| RpcError::internal(err.to_string());
    match cmd {
        HomeCmd::Block(params) => {
            let paths = Paths::from_env()?;
            let stream = crate::client::connect_or_start(&paths)?;
            crate::client::call(&stream, "home.block", serde_json::to_value(params).map_err(encode)?)
        }
        HomeCmd::Status => {
            let paths = Paths::from_env()?;
            if let Some(stream) = crate::client::connect_if_listening(&paths)? {
                crate::client::call(&stream, "home.status", json!({}))
            } else {
                serde_json::to_value(super::member::status_offline(&paths)?).map_err(encode)
            }
        }
        HomeCmd::Leave => {
            let paths = Paths::from_env()?;
            if let Some(stream) = crate::client::connect_if_listening(&paths)? {
                crate::client::call(&stream, "home.leave", json!({}))
            } else {
                let left = super::member::leave_offline(&paths)?;
                serde_json::to_value(left).map_err(encode)
            }
        }
        cmd => run_service_command(cmd).map_err(|err| RpcError::new("home", err.to_string(), "")),
    }
}

fn run_service_command(cmd: HomeCmd) -> io::Result<Value> {
    let location = Location::new()?;
    let file = location.state.join("home.json");
    match cmd {
        HomeCmd::Serve => {
            let startup_failure =
                std::env::var_os(START_ERROR).map(PathBuf::from).unwrap_or_else(|| location.state.join("start-error"));
            let result =
                serve_runtime().and_then(|runtime| runtime.block_on(daemon::serve(location, &startup_failure)));
            if let Err(reason) = &result {
                let _ = write_secret(&startup_failure, reason.to_string().as_bytes());
            }
            result.map(|()| Value::Null)
        }
        HomeCmd::Init { ip, host, port } => {
            let result = init(&location, &file, ip, host, port);
            if let Err(err) = &result
                && file.exists()
                && let Ok(mut log) =
                    std::fs::OpenOptions::new().create(true).append(true).open(location.state.join("home.log"))
            {
                let _ = writeln!(log, "Home: init failed: {err}");
            }
            result
        }
        HomeCmd::Ls => manage_or_remote(manage(&location, json!({"method": "ls"})), || {
            Ok(vec!["--json".into(), "home".into(), "ls".into()])
        }),
        HomeCmd::Invite(args) => manage_or_remote(invoke_invite(&location, &args), || invite_cli_args(&args)),
        HomeCmd::Add(args) => add::run(&location, args),
        HomeCmd::Rm { member } => {
            manage_or_remote(manage(&location, json!({"method": "rm", "member": member})), || {
                validate_member_selector(&member)?;
                Ok(vec!["--json".into(), "home".into(), "rm".into(), member])
            })
        }
        HomeCmd::Access { member, inbound, outbound } => manage_or_remote(
            manage(&location, json!({"method": "access", "member": member, "inbound": inbound, "outbound": outbound})),
            || {
                validate_member_selector(&member)?;
                add::validate_inbound_selectors(&inbound)?;
                let mut args = vec!["--json".into(), "home".into(), "access".into(), member];
                if !inbound.is_empty() {
                    args.extend(["--inbound".into(), inbound.join(",")]);
                }
                if let Some(outbound) = outbound {
                    args.extend([
                        "--outbound".into(),
                        match outbound {
                            Outbound::On => "on",
                            Outbound::Off => "off",
                        }
                        .into(),
                    ]);
                }
                Ok(args)
            },
        ),
        HomeCmd::Stop => {
            if !location.state.exists() {
                return Err(io::Error::new(io::ErrorKind::NotFound, "no Home runs here; start one with hc home init"));
            }
            let _init = lock_file(location.state.join("init.lock"))?;
            stop_process(&location)?;
            platform::disable_home_service(&location.session);
            Ok(json!({"stopped": true}))
        }
        HomeCmd::Block(_) | HomeCmd::Status | HomeCmd::Leave => unreachable!(),
    }
}

fn default_qad(server: &Server, relay_off: bool) -> Option<u16> {
    if relay_off {
        return None;
    }
    if !platform::QAD_IPV6_LOOPBACK && server.host.parse::<std::net::Ipv6Addr>().is_ok_and(|ip| ip.is_loopback()) {
        return None;
    }
    Some(server.port)
}

/// Spawns `hc home serve` with the same environment isolation core autostart uses.
fn spawn_home(exe: &Path, location: &Location, log: &Path, startup_failure: Option<&Path>) -> io::Result<()> {
    let mut cmd = std::process::Command::new(exe);
    let clean = platform::core_environment(&mut cmd, &location.state, true);
    cmd.args(["home", "serve"]);
    if let Some(failure) = startup_failure {
        cmd.env(START_SOCKET, &location.socket).env(START_ERROR, failure);
    }
    crate::client::spawn_service(cmd, log, clean)
}

fn init(
    location: &Location,
    file: &Path,
    ip: Option<IpAddr>,
    host: Option<String>,
    port: Option<u16>,
) -> io::Result<Value> {
    let paths = Paths::from_env().map_err(|e| error(e.message))?;
    platform::tighten_private_dir(&location.state)?;
    platform::tighten_private_dir(location.socket.parent().expect("socket has a parent"))?;
    let _init = lock_file(location.state.join("init.lock"))?;
    let rt = runtime()?;
    let running = manage(location, json!({"method": "status"})).ok();
    let public_arg = host.or_else(|| ip.map(|ip| ip.to_string()));
    let pick_private = || {
        rt.block_on(net::private_ips())
            .into_iter()
            .next()
            .unwrap_or(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST))
            .to_string()
    };
    let (mut state, server, relay_off, fresh) = match std::fs::read(file) {
        Ok(bytes) => {
            let saved = serde_json::from_slice::<State>(&bytes)?;
            let (req_host, req_port, req_relay_off) = match public_arg {
                Some(host) => {
                    (host, port.unwrap_or(if saved.addr.relay_off { 443 } else { saved.addr.server.port }), false)
                }
                None if saved.addr.relay_off => {
                    let host = &saved.addr.server.host;
                    let keep_primary = running.is_some()
                        || host.parse::<IpAddr>().is_ok_and(|ip| rt.block_on(net::private_ips()).contains(&ip));
                    (
                        if keep_primary { host.clone() } else { pick_private() },
                        port.unwrap_or(saved.addr.server.port),
                        true,
                    )
                }
                None => (pick_private(), port.unwrap_or(DEFAULT_PRIVATE_PORT), true),
            };
            let req_server = Server::new(req_host, req_port)?;
            (saved, req_server, req_relay_off, false)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let (server, relay_off) = match public_arg {
                Some(host) => (Server::new(host, port.unwrap_or(443))?, false),
                None => (Server::new(pick_private(), port.unwrap_or(DEFAULT_PRIVATE_PORT))?, true),
            };
            let qad_port = default_qad(&server, relay_off);
            let fresh = State::new(server.clone(), qad_port, relay_off)?;
            (fresh, server, relay_off, true)
        }
        Err(e) => return Err(e),
    };
    let moved = !fresh && (state.addr.server != server || state.addr.relay_off != relay_off);
    let qad_port = if !fresh && !moved { state.addr.qad } else { default_qad(&server, relay_off) };
    if let Some(status) = running {
        if let Some(waiting) = status["waiting"].as_str() {
            return Err(error(format!("Home is running but {waiting}")));
        }
        if moved {
            return Err(error("stop the Home before changing its address"));
        }
    } else {
        let _running = lock_file(location.state.join("home.lock"))?;
        let mut candidate = state.addr.clone();
        candidate.server = server.clone();
        candidate.qad = qad_port;
        candidate.relay_off = relay_off;
        let binds = rt.block_on(net::binds_for_home(&candidate));
        let bound = https::check_binds(&binds, &candidate).map_err(|err| {
            if port.is_none() && err.kind() == io::ErrorKind::AddrInUse {
                error(format!(
                    "Home port {} is already in use. Run `hc home init` with `--port` to choose another port.",
                    server.port
                ))
            } else {
                err
            }
        })?;
        let known = rt.block_on(net::known_servers(&server, &bound));
        state.addr.server = server.clone();
        state.addr.qad = qad_port;
        state.addr.relay_off = relay_off;
        let changed = state.set_known(known);
        if fresh || moved || changed || state.renewal_due() {
            https::issue_leaf(&mut state)?;
        }
        state.include_owner(file, &paths, fresh)?;
        drop(_running);
        let startup_failure = location.state.join("start-error");
        match std::fs::remove_file(&startup_failure) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        let exe = std::env::current_exe()?;
        let log = location.state.join("home.log");
        if !platform::install_home_service(&exe, &location.session, &log)? {
            spawn_home(&exe, location, &log, Some(&startup_failure))?;
        }
        crate::client::wait_for_startup(&location.socket, "Home", || std::fs::read_to_string(&startup_failure).ok())
            .map_err(error)?;
        confirm_listening(location, &startup_failure, &log)?;
        if state.book.host.is_some() {
            super::member::notify_core(&paths)?;
        }
    }
    let mut out = json!({
        "listening": server,
        "qad_port": qad_port,
        "relay_off": relay_off,
    });
    if moved {
        out["moved"] = true.into();
    }
    if !relay_off {
        let (keeps_running_after_logout, logout_linger_user) = rt.block_on(platform::home_logout_linger());
        if let Some(keeps) = keeps_running_after_logout {
            out["keeps_running_after_logout"] = keeps.into();
        }
        if let Some(user) = logout_linger_user {
            out["logout_linger_user"] = user.into();
        }
    }
    Ok(out)
}

fn confirm_listening(location: &Location, startup_failure: &Path, log: &Path) -> io::Result<()> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match manage(location, json!({"method": "status"})) {
            Ok(status) => match status["waiting"].as_str() {
                None => return Ok(()),
                Some(msg) if msg.starts_with("starting on ") && std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Some(msg) => return Err(error(format!("Home is running but {msg}"))),
            },
            Err(_) => {
                if let Ok(reason) = std::fs::read_to_string(startup_failure) {
                    let reason = reason.trim();
                    if !reason.is_empty() {
                        return Err(error(reason));
                    }
                }
                return Err(error(format!("Home exited during startup; see {}", log.display())));
            }
        }
    }
}

fn stop_process(location: &Location) -> io::Result<()> {
    match manage(location, json!({"method": "stop"})) {
        Ok(_) => {}
        Err(err) if is_no_local_home(&err) => {}
        Err(err) => return Err(err),
    }
    let running = open_lock(location.state.join("home.lock"))?;
    let start = std::time::Instant::now();
    while !platform::try_lock(&running) {
        if start.elapsed() >= Duration::from_secs(5) {
            return Err(error("Home did not stop within 5 seconds"));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Ok(())
}

pub(super) fn runtime() -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread().enable_all().build()
}

fn serve_runtime() -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()
}

fn lock_file(path: PathBuf) -> io::Result<std::fs::File> {
    let lock = open_lock(path)?;
    if !platform::try_lock(&lock) {
        return Err(error("another Home operation is running"));
    }
    Ok(lock)
}

fn open_lock(path: PathBuf) -> io::Result<std::fs::File> {
    std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path)
}

fn manage(location: &Location, request: Value) -> io::Result<Value> {
    let mut stream = platform::connect(&location.socket).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
            io::Error::new(e.kind(), "no Home runs here; start one with hc home init")
        }
        _ => error(format!("cannot connect to Home: {e}")),
    })?;
    let bytes = serde_json::to_vec(&request)?;
    stream.write_all(&(bytes.len() as u32).to_be_bytes())?;
    stream.write_all(&bytes)?;
    let mut len = [0; 4];
    stream.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > book::MAX_BOOK {
        return Err(error("Home response too large"));
    }
    let mut response = vec![0; len];
    stream.read_exact(&mut response)?;
    let response: Value = serde_json::from_slice(&response)?;
    match response["error"].as_str() {
        Some(reason) => Err(error(reason)),
        None => Ok(response["result"].clone()),
    }
}

pub(crate) fn running_version() -> Option<String> {
    let location = Location::new().ok()?;
    if platform::connect(&location.socket).is_err() {
        return None;
    }
    match manage(&location, json!({"method": "status"})) {
        Ok(value) => Some(value["version"].as_str().unwrap_or_default().to_string()),
        Err(_) => Some(String::new()),
    }
}

pub(super) fn restore_host(home: &HomeAddr, key: iroh::EndpointId) -> io::Result<bool> {
    match manage(&Location::new()?, json!({"method": "restore_host", "home": home.key, "key": key})) {
        Ok(result) => Ok(result.as_bool().unwrap_or(false)),
        Err(err) if is_no_local_home(&err) => Ok(false),
        Err(err) => Err(err),
    }
}

pub(crate) fn restart_with(exe: &Path) -> io::Result<()> {
    let location = Location::new()?;
    let _init = lock_file(location.state.join("init.lock"))?;
    let was_waiting = manage(&location, json!({"method": "status"})).ok().is_some_and(|v| v["waiting"].is_string());
    // Keep any installed auto-start unit/LaunchAgent/Run entry enabled while swapping binaries.
    stop_process(&location)?;
    let log = location.state.join("home.log");
    let startup_failure = location.state.join("start-error");
    let _ = std::fs::remove_file(&startup_failure);
    let failure_path = (!was_waiting).then_some(startup_failure.as_path());
    if !platform::install_home_service(exe, &location.session, &log)? {
        spawn_home(exe, &location, &log, failure_path)?;
    }
    crate::client::wait_for_startup(&location.socket, "Home", || {
        failure_path.and_then(|path| std::fs::read_to_string(path).ok())
    })
    .map_err(error)?;
    if !was_waiting {
        confirm_listening(&location, &startup_failure, &log)?;
    }
    Ok(())
}

fn read_tty_invite(mut reader: impl io::BufRead) -> io::Result<Invite> {
    let mut input = String::new();
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 || line.trim().is_empty() {
            break;
        }
        input.push_str(&line);
        if input.len() > book::MAX_JOIN {
            return Err(error("Home invitation is too large"));
        }
        let clean: String = input.chars().filter(|c| !c.is_whitespace()).collect();
        if !clean.starts_with("herdr-home/0:") && !"herdr-home/0:".starts_with(&clean) {
            break;
        }
        if let Ok(invite) = Invite::decode(&input) {
            return Ok(invite);
        }
    }
    Invite::decode(&input)
}

pub fn join(paths: &Paths, mut args: Join) -> io::Result<Value> {
    use std::io::IsTerminal;
    let invite = match args.target.take() {
        Some(arg) => {
            let trimmed: String = arg.chars().filter(|c| !c.is_whitespace()).collect();
            let raw = if trimmed.starts_with("herdr-home/") {
                if trimmed.len() > book::MAX_JOIN {
                    return Err(error("Home invitation is too large"));
                }
                arg
            } else {
                crate::machines::fetch_home_invite(paths, &arg)?
            };
            Invite::decode(&raw)?
        }
        None if io::stdin().is_terminal() => {
            eprint!("Invite code (or run 'hc join <ssh-host>'): ");
            let _ = io::stderr().flush();
            let reader = io::BufReader::new(io::stdin().take((book::MAX_JOIN + 1) as u64));
            read_tty_invite(reader)?
        }
        None => {
            let mut input = String::new();
            io::stdin().take((book::MAX_JOIN + 1) as u64).read_to_string(&mut input)?;
            if input.len() > book::MAX_JOIN {
                return Err(error("Home invitation is too large"));
            }
            Invite::decode(&input)?
        }
    };
    super::member::join(paths, args, invite)
}

#[doc(hidden)]
pub fn join_client(paths: &Paths, invite: &str, name: Option<&str>) -> io::Result<Value> {
    let invite = Invite::decode(invite)?;
    super::member::join_client(paths, name.map(str::to_owned), invite)
}

pub(super) async fn enroll(addr: &HomeAddr, request: Enroll) -> io::Result<Snapshot> {
    tokio::time::timeout(Duration::from_secs(10), https::enroll(addr, request)).await.map_err(error)?
}

pub(super) async fn removed(addr: &HomeAddr, key: &SecretKey) -> io::Result<Option<Revocation>> {
    let probe = RemovalProbe::new(addr.key, key);
    let budget = recovery_budget(addr);
    tokio::time::timeout(budget, https::removed(addr, probe)).await.map_err(error)?
}

pub(super) async fn leave(addr: &HomeAddr, key: &SecretKey) -> io::Result<()> {
    let request = LeaveRequest::new(addr.key, key);
    let budget = recovery_budget(addr);
    tokio::time::timeout(budget, https::leave(addr, request)).await.map_err(error)?
}

fn recovery_budget(addr: &HomeAddr) -> Duration {
    Duration::from_secs((addr.servers().count().clamp(1, 5) as u64) * 2 + 1)
}
