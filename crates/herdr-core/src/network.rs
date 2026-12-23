//! Decentralized admin-device network membership, E2EE QUIC transport, and
//! hosted/self-hosted relay coordination.

pub mod chain;
pub(crate) mod client;
mod dispatch;
mod invites;
mod join;
mod links;
mod login;
mod login_rpc;
pub(crate) mod net;
mod proxy;
mod rpc;
pub(crate) mod store;
mod supervisor;
pub(crate) mod sync;

pub(crate) use join::join_network;
pub(crate) use links::Peer;
pub(crate) use login::{create_self_hosted_network, login_hosted};
pub(crate) use login_rpc::LoginFlow;
pub use login_rpc::{
    NetworkLoginCancelResult, NetworkLoginStartParams, NetworkLoginStartResult, NetworkLoginWaitResult,
};
pub(crate) use rpc::{leave, leave_offline, status, status_offline};
pub(crate) use supervisor::reload;
pub use sync::PendingInviteSummary;

use crate::machines::{Dialed, Machine};
use crate::rpc::RpcError;
use crate::runtime::Core;
use iroh::{Endpoint, EndpointId, SecretKey, Watcher};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

pub(crate) const TARGET: &str = "net:";
pub(crate) const FEATURE: &str = "network";
pub(crate) const DEFAULT_CLOUD_URL: &str = "https://cloud.herdr.dev";
pub(crate) const DEFAULT_PUBLIC_RELAYS: &[&str] = &["https://relay-eu1.herdr.dev", "https://relay-us1.herdr.dev"];

const REMOVED_MSG: &str = "network membership removed";

#[derive(Default)]
pub(crate) struct Enrollment(Mutex<EnrollmentState>);

#[derive(Default)]
struct EnrollmentState {
    sender: Option<tokio::sync::watch::Sender<()>>,
    removed_network: Option<[u8; 32]>,
    invites_owner: Option<([u8; 32], EndpointId)>,
    invites: Arc<Mutex<BTreeMap<String, sync::PendingInvite>>>,
}

impl Enrollment {
    pub(super) fn invites_for(
        &self,
        network_id: [u8; 32],
        own_key: EndpointId,
    ) -> Arc<Mutex<BTreeMap<String, sync::PendingInvite>>> {
        let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if state.invites_owner != Some((network_id, own_key)) {
            state.invites.lock().unwrap_or_else(|p| p.into_inner()).clear();
            state.invites_owner = Some((network_id, own_key));
        }
        Arc::clone(&state.invites)
    }

    pub(super) fn clear_invites(&self) {
        let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
        state.invites.lock().unwrap_or_else(|p| p.into_inner()).clear();
        state.invites_owner = None;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SyncState {
    #[default]
    Offline,
    Connected,
    KxMismatch,
    Removed,
    Equivocated,
}

impl SyncState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Offline => "offline",
            Self::Connected => "connected",
            Self::KxMismatch => "kx_mismatch",
            Self::Removed => "removed",
            Self::Equivocated => "equivocated",
        }
    }
}

struct View {
    local: store::LocalNetwork,
    state: chain::NetworkState,
    hints: store::Hints,
    peer_relays: store::PeerRelays,
    peer_cores: BTreeMap<EndpointId, crate::api::CoreInfo>,
    lines: Vec<links::Line>,
    shared: BTreeMap<EndpointId, links::Shared>,
    sync_conns: BTreeMap<EndpointId, Vec<iroh::endpoint::WeakConnectionHandle>>,
    peer_wake: BTreeMap<EndpointId, u64>,
    next_shared_id: u64,
}

impl View {
    fn trusts(&self, me: EndpointId, peer: EndpointId, outgoing: bool) -> bool {
        links::allowed(&self.state, &self.local.blocked, &self.local.seen_removed, me, peer, outgoing)
    }

    fn active_admin(&self, key: EndpointId, now: u64) -> bool {
        !self.local.blocked.contains(&key) && self.state.is_live_admin(key, now)
    }

    fn can_sync_peer(&self, me: EndpointId, peer: EndpointId) -> bool {
        links::can_sync(&self.state, &self.local.blocked, &self.local.seen_removed, me, peer)
    }

    fn peer_live(&self, key: EndpointId) -> bool {
        self.shared.get(&key).is_some_and(|s| s.is_live())
            || self
                .sync_conns
                .get(&key)
                .is_some_and(|c| c.iter().any(|w| w.upgrade().is_some_and(|c| c.close_reason().is_none())))
    }
}

pub(crate) struct Network {
    network_id: [u8; 32],
    secret_key: SecretKey,
    endpoint: Endpoint,
    view: Mutex<View>,
    invites: Arc<Mutex<BTreeMap<String, sync::PendingInvite>>>,
    writer_lock: tokio::sync::Mutex<()>,
    link_changed: tokio::sync::Notify,
    poll_now: tokio::sync::Notify,
    sync_state: Mutex<SyncState>,
    relay_migrating: std::sync::atomic::AtomicBool,
    instance: [u8; 32],
}

// --- Public API / RPC schema types -------------------------------------------

pub use chain::RelayEndpoint as RelayEndpointView;

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct NetworkBlockedMember {
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct NetworkShadowedMember {
    pub member: String,
    pub machine: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct NetworkMemberView {
    pub key: String,
    pub fingerprint: String,
    pub name: String,
    pub admin: bool,
    pub is_self: bool,
    pub blocked: bool,
    pub inbound: String,
    pub outbound: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_id: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct NetworkStatusResult {
    pub joined: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relays: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    #[serde(default)]
    pub admin: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticket_exp: Option<u64>,
    /// Hosted relay ticket state: ok, cut, expired, or unreachable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_state: Option<String>,
    #[serde(default)]
    pub equivocated: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<NetworkMemberView>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked: Vec<NetworkBlockedMember>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shadowed: Vec<NetworkShadowedMember>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct NetworkLeaveResult {
    pub left: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct NetworkBlockResult {
    pub key: String,
    pub blocked: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct NetworkInviteCreateParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admin: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbound: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outbound: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl: Option<String>,
    #[serde(default)]
    pub hidden: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct NetworkInviteResult {
    pub id: String,
    pub token: String,
    pub admin: bool,
    pub expires_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_warning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qr_svg: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct NetworkInviteCancelResult {
    pub cancelled: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct NetworkRevokeResult {
    pub key: String,
    pub name: String,
    pub rev: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct NetworkAccessResult {
    pub key: String,
    pub name: String,
    pub admin: bool,
    pub inbound: String,
    pub outbound: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    pub rev: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct NetworkRelaysResult {
    pub relays: Vec<RelayEndpointView>,
    pub rev: u64,
}

// --- Core integration helpers ------------------------------------------------

pub(super) fn peer_key(target: &str) -> Option<EndpointId> {
    target.strip_prefix(TARGET)?.parse().ok()
}

pub(crate) fn is_target(target: &str) -> bool {
    peer_key(target).is_some()
}

pub(super) fn is_network_machine(m: &Machine) -> bool {
    !m.via && is_target(&m.target)
}

pub(crate) async fn peer_closed(peer: Option<&Peer>) {
    match peer {
        Some(peer) => peer.closed().await,
        None => std::future::pending().await,
    }
}

pub(crate) fn colliding_ssh_machine(core: &Core, id: &str) -> Option<String> {
    core.lock().machines.iter().find(|m| !is_network_machine(m) && m.id == id).map(|m| m.name.clone())
}

pub(crate) fn identity_available(core: &Core, identity: &crate::api::CoreInfo) -> bool {
    let st = core.lock();
    identity.id != core.info.id
        && !st.machines.iter().any(|m| !is_network_machine(m) && m.id == identity.id)
        && !crate::remote::ssh_peer_claims(&st, &identity.id)
}

pub(crate) fn removed_error() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, REMOVED_MSG)
}

pub(crate) fn was_removed(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::PermissionDenied && err.to_string() == REMOVED_MSG
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    aws_lc_rs::rand::fill(&mut out).expect("system CSPRNG");
    out
}

pub(super) fn parse_scope(
    raw: &str,
    local: &store::LocalNetwork,
    state: &chain::NetworkState,
) -> Result<chain::Scope, RpcError> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(RpcError::invalid_params("scope cannot be empty"));
    }
    if s.eq_ignore_ascii_case("everyone") || s.eq_ignore_ascii_case("all") || s == "*" {
        return Ok(chain::Scope::Everyone);
    }
    if s.eq_ignore_ascii_case("nobody") || s.eq_ignore_ascii_case("off") || s.eq_ignore_ascii_case("none") {
        return Ok(chain::Scope::Nobody);
    }
    let mut keys = BTreeSet::new();
    for token in s.split(',') {
        let token = token.trim();
        if token.is_empty() {
            return Err(RpcError::invalid_params(format!("invalid scope list {raw:?}")));
        }
        let key = local.resolve_member(state, token).map_err(|msg| {
            RpcError::invalid_params(msg).with_hint("use `everyone`, `nobody`, or comma-separated member names/keys")
        })?;
        keys.insert(key);
    }
    Ok(if keys.is_empty() { chain::Scope::Nobody } else { chain::Scope::Selected(keys) })
}

pub(super) fn format_scope(scope: &chain::Scope, local: &store::LocalNetwork, state: &chain::NetworkState) -> String {
    match scope {
        chain::Scope::Everyone => "everyone".into(),
        chain::Scope::Nobody => "nobody".into(),
        chain::Scope::Selected(keys) if keys.is_empty() => "nobody".into(),
        chain::Scope::Selected(keys) => {
            keys.iter().map(|k| local.display_name_for(state, *k)).collect::<Vec<_>>().join(",")
        }
    }
}

fn disambiguate_machine_name(base: String, key: EndpointId, collides: impl Fn(&str) -> bool) -> String {
    if !collides(&base) {
        return base;
    }
    let hex = key.to_string();
    if !base.contains('~') {
        let tagged = format!("{base}~{}", &hex[..4]);
        if !collides(&tagged) {
            return tagged;
        }
    }
    for len in (8..hex.len()).step_by(4) {
        if !collides(&hex[..len]) {
            return hex[..len].to_owned();
        }
    }
    hex
}

pub(super) fn migrate_machine_id(st: &mut crate::runtime::State, old_id: &str, new_id: &str) {
    if let Some(line_state) = st.lines.remove(old_id) {
        st.lines.insert(new_id.to_string(), line_state);
    }
    if let Some(task) = st.line_tasks.remove(old_id) {
        st.line_tasks.insert(new_id.to_string(), task);
    }
}

pub(super) fn member_views(
    local: &store::LocalNetwork,
    state: &chain::NetworkState,
    peer_cores: &BTreeMap<EndpointId, crate::api::CoreInfo>,
    own_key: EndpointId,
) -> Vec<NetworkMemberView> {
    state
        .members
        .values()
        .map(|m| NetworkMemberView {
            key: m.key.to_string(),
            fingerprint: chain::fingerprint(m.key),
            name: local.display_name_for(state, m.key),
            admin: m.admin,
            is_self: m.key == own_key,
            blocked: local.blocked.contains(&m.key),
            inbound: format_scope(&m.policy.inbound, local, state),
            outbound: format_scope(&m.policy.outbound, local, state),
            expires_at: m.policy.expires_at,
            core_id: peer_cores.get(&m.key).map(|c| c.id.clone()),
        })
        .collect()
}

// --- Network implementation --------------------------------------------------

impl Network {
    /// Global lock order: `network.view` MUST always be acquired before `core.state`.
    fn lock_view(&self) -> std::sync::MutexGuard<'_, View> {
        debug_assert!(
            !crate::runtime::holding_state_lock(),
            "lock-order inversion: acquiring network.view while holding core.state"
        );
        self.view.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn id(&self) -> [u8; 32] {
        self.network_id
    }

    pub(crate) fn id_hex(&self) -> String {
        chain::hex_encode(&self.network_id)
    }

    pub(crate) fn own_key(&self) -> EndpointId {
        self.endpoint.id()
    }

    pub(crate) fn has_core(&self, id: &str) -> bool {
        let view = self.lock_view();
        let now = chain::clock();
        view.peer_cores.iter().any(|(key, info)| info.id == id && view.state.is_live_member(*key, now))
    }

    pub(crate) fn shadowed_name(&self, core_id: &str) -> Option<String> {
        let view = self.lock_view();
        let me = self.endpoint.id();
        view.peer_cores
            .iter()
            .find(|(key, info)| info.id == core_id && (view.trusts(me, **key, true) || view.trusts(me, **key, false)))
            .map(|(key, _)| view.local.display_name_for(&view.state, *key))
    }

    pub(crate) fn sync_machines(&self, core: &Arc<Core>) {
        self.reconcile(core, self.lock_view());
    }

    pub(super) fn trusts(&self, key: EndpointId, outgoing: bool) -> bool {
        self.lock_view().trusts(self.endpoint.id(), key, outgoing)
    }

    fn reconcile(&self, core: &Arc<Core>, mut view: std::sync::MutexGuard<'_, View>) {
        let me = self.endpoint.id();
        view.cut_lines(me);
        let now = chain::clock();
        self.invites
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|_, inv| inv.invite_expires_at > now && inv.requested_by.is_none_or(|r| view.active_admin(r, now)));
        let mut st = core.lock();
        let ssh_ids: BTreeSet<String> =
            st.machines.iter().filter(|m| !is_network_machine(m)).map(|m| m.id.clone()).collect();
        let mut taken_names: BTreeSet<String> =
            st.machines.iter().filter(|m| !is_network_machine(m)).map(|m| m.name.clone()).collect();

        let mut removed = Vec::new();
        st.machines.retain(|m| {
            if !is_network_machine(m) {
                return true;
            }
            let keep = m.target[TARGET.len()..].parse::<EndpointId>().ok().is_some_and(|key| {
                view.trusts(me, key, true)
                    && !ssh_ids.contains(&m.id)
                    && m.id != core.info.id
                    && view.peer_cores.get(&key).is_none_or(|c| !ssh_ids.contains(&c.id) && c.id != core.info.id)
            });
            if !keep {
                removed.push(m.id.clone());
            }
            keep
        });
        for id in removed {
            crate::remote::forget(core, &mut st, &id);
        }

        let mut added = Vec::new();
        let outgoing: Vec<(EndpointId, bool)> = view
            .state
            .members
            .values()
            .filter(|m| m.key != me && view.trusts(me, m.key, true))
            .map(|m| (m.key, view.local.hidden.contains(&m.key)))
            .collect();

        for (key, temporary) in outgoing {
            let learned = view.peer_cores.get(&key);
            if learned.is_some_and(|c| c.id == core.info.id || ssh_ids.contains(&c.id)) {
                continue;
            }
            let target = format!("{TARGET}{key}");
            let expected_id = learned.map(|c| c.id.clone()).unwrap_or_else(|| target.clone());
            let expected_host = learned.map(|c| c.name.clone()).unwrap_or_default();
            let name = disambiguate_machine_name(view.local.display_name_for(&view.state, key), key, |n| {
                n == core.info.name
                    || n == core.info.id
                    || taken_names.contains(n)
                    || st.peers.iter().any(|(other, p)| {
                        *other != expected_id
                            && (other == n || p.name == n)
                            && crate::remote::ssh_peer_claims(&st, other)
                    })
            });
            taken_names.insert(name.clone());
            crate::remote::assign_peer_name(core, &mut st, &expected_id, &name);

            if let Some(pos) = st.machines.iter().position(|m| m.target == target) {
                let (old_name, old_id) = (st.machines[pos].name.clone(), st.machines[pos].id.clone());
                st.machines[pos].host = expected_host;
                st.machines[pos].temporary = temporary;
                if old_id != expected_id {
                    st.machines[pos].id = expected_id.clone();
                    migrate_machine_id(&mut st, &old_id, &expected_id);
                }
                if old_name != name {
                    st.machines[pos].name = name.clone();
                    crate::remote::rename_mirror(core, &mut st, &expected_id, &old_name, &name);
                }
            } else {
                st.machines.push(Machine {
                    name,
                    target,
                    via: false,
                    temporary,
                    session: None,
                    id: expected_id.clone(),
                    host: expected_host,
                    version: String::new(),
                    keeps_running_after_logout: None,
                    logout_linger_user: None,
                });
                added.push(expected_id);
            }
        }

        let inbound: BTreeSet<&str> = view
            .state
            .members
            .keys()
            .filter(|&&key| key != me && view.trusts(me, key, false))
            .filter_map(|key| view.peer_cores.get(key).map(|info| info.id.as_str()))
            .collect();
        crate::remote::forget_network_peers(core, &mut st, &inbound);
        drop(st);
        drop(view);
        for id in added {
            crate::remote::keep_up(core, id);
        }
        core.changed.notify_waiters();
        self.link_changed.notify_waiters();
    }

    pub(super) fn teardown_machines(&self, core: &Arc<Core>) {
        let me = self.endpoint.id();
        let mut view = self.lock_view();
        view.state.members.clear();
        view.cut_lines(me);
        let mut st = core.lock();
        let mut removed = Vec::new();
        st.machines.retain(|m| {
            if is_network_machine(m) {
                removed.push(m.id.clone());
                false
            } else {
                true
            }
        });
        for id in removed {
            crate::remote::forget(core, &mut st, &id);
        }
        crate::remote::forget_network_peers(core, &mut st, &BTreeSet::new());
        drop(st);
        drop(view);
        core.changed.notify_waiters();
        self.link_changed.notify_waiters();
    }

    fn relay_endpoints(&self, view: &View) -> Vec<chain::RelayEndpoint> {
        relay_endpoints_for(&view.local.mode, &view.state)
    }

    fn relay_urls(&self, view: &View) -> Vec<iroh::RelayUrl> {
        self.relay_endpoints(view).iter().filter_map(|ep| net::relay_url(&ep.url).ok()).collect()
    }

    fn mirror_client(&self, view: &View) -> io::Result<client::HttpClient> {
        mirror_client_for(&view.local.mode)
    }

    fn own_name(&self, core: &Core, view: &View) -> String {
        view.local.self_name.clone().unwrap_or_else(|| core.info.name.clone())
    }

    pub(super) fn own_hints(&self, include_loopback: bool) -> Vec<SocketAddr> {
        let addr = self.endpoint.watch_addr().get();
        let mut hints: Vec<SocketAddr> = addr
            .ip_addrs()
            .copied()
            .filter(|a| net::routable(a.ip()) || (include_loopback && a.ip().is_loopback()))
            .collect();
        hints.sort_unstable_by_key(|a| (!net::tailnet(a.ip()), *a));
        hints.truncate(32);
        if include_loopback {
            for bound in self.endpoint.bound_sockets() {
                if bound.ip().is_loopback() && !hints.contains(&bound) {
                    hints.push(bound);
                }
            }
        }
        hints
    }

    pub(super) fn wake_peer_key(&self, key: EndpointId) {
        let mut view = self.lock_view();
        let entry = view.peer_wake.entry(key).or_insert(0);
        *entry = entry.wrapping_add(1);
        drop(view);
        self.link_changed.notify_waiters();
    }

    pub(crate) async fn dial(
        self: &Arc<Self>,
        core: &Arc<Core>,
        m: &Machine,
        hello: Value,
        allow_fallback: bool,
    ) -> Result<Dialed, RpcError> {
        let unavailable =
            |why: String| RpcError::new("unreachable", format!("cannot reach {}: {why}", m.name), "hc machine ls");
        let key = peer_key(&m.target).ok_or_else(|| RpcError::invalid_params("invalid network key"))?;
        if !self.trusts(key, true) {
            return Err(unavailable(REMOVED_MSG.into()));
        }
        let has_relays = !self.relay_urls(&self.lock_view()).is_empty();
        let connect_res = self
            .connect_with_fallback(key, allow_fallback, Duration::from_secs(10), |addr| self.connect_peer(core, addr))
            .await;
        let conn = match connect_res {
            Ok(Ok(conn)) => conn,
            Ok(Err(e)) if net::dial_kx_mismatch(&e) => {
                net::log_kx_mismatch();
                return Err(unavailable(net::KX_UPDATE.into()));
            }
            Ok(Err(e)) if e.kind() == io::ErrorKind::PermissionDenied => {
                return Err(RpcError::new("unreachable", e.to_string(), "hc machine ls"));
            }
            Ok(Err(e)) => return Err(unavailable(e.to_string())),
            Err(_) => {
                return Err(unavailable(
                    if has_relays { "no answer within 10 s" } else { "no relay configured and no answer within 10 s" }
                        .into(),
                ));
            }
        };
        let mut peer = self.keep(conn, true).map_err(|e| unavailable(e.to_string()))?;
        let peer_err = |e: &dyn std::fmt::Display| {
            links::close_reason_text(&peer.conn)
                .map_or_else(|| unavailable(e.to_string()), |r| RpcError::new("unreachable", r, "hc machine ls"))
        };
        let result = async {
            let (mut tx, rx) = peer.conn.open_bi().await.map_err(|e| peer_err(&e))?;
            let mut params = hello;
            params["generation"] = crate::api::GENERATION.into();
            let req = json!({"jsonrpc": "2.0", "id": 1, "method": "hello", "params": params});
            tx.write_all(format!("{req}\n").as_bytes()).await.map_err(|e| peer_err(&e))?;
            let mut output = BufReader::new(Box::new(rx) as crate::machines::Reader);
            let mut line = String::new();
            (&mut output).take(65_536).read_line(&mut line).await.map_err(|e| peer_err(&e))?;
            if line.is_empty()
                && let Some(reason) = links::close_reason_text(&peer.conn)
            {
                return Err(RpcError::new("unreachable", reason, "hc machine ls"));
            }
            let reply: Value = serde_json::from_str(&line).map_err(|e| peer_err(&e))?;
            if let Some(e) = reply.get("error") {
                return Err(RpcError::from_json(e));
            }
            if reply["result"]["framed"] != true || !peer.trusted() {
                return Err(unavailable("network peer protocol or trust changed".into()));
            }
            let peer_info: crate::api::CoreInfo = serde_json::from_value(reply["result"]["core"].clone())
                .map_err(|_| unavailable("network peer hello missing core identity".into()))?;
            self.bind_peer_core(core, key, &peer_info).map_err(unavailable)?;

            Ok((tx, output, reply["result"].clone()))
        };
        match tokio::time::timeout(Duration::from_secs(5), result).await {
            Ok(Ok((tx, output, hello))) => {
                peer.session = stream_session(&hello);
                Ok(Dialed {
                    child: None,
                    stdin: Box::new(tx),
                    stdout: output,
                    stderr: None,
                    hello,
                    network: Some(peer),
                })
            }
            failure => {
                peer.finish();
                match failure {
                    Ok(Err(e)) => Err(e),
                    _ => Err(unavailable("no hello within 5 s".into())),
                }
            }
        }
    }
}

pub(super) fn hosted_qad_port(url: &str) -> Option<u16> {
    let rest = url.strip_prefix("https://")?;
    let authority = rest.split('/').next()?;
    let host_port =
        authority.strip_prefix('[').and_then(|s| s.split_once(']').map(|(_, tail)| tail)).unwrap_or(authority);
    let port = host_port.rsplit_once(':').and_then(|(_, p)| p.parse::<u16>().ok()).unwrap_or(443);
    (port != 0).then_some(port)
}

pub(super) fn relay_endpoints_for(mode: &store::NetworkMode, state: &chain::NetworkState) -> Vec<chain::RelayEndpoint> {
    match mode {
        // Hosted mode strictly uses cloud-supplied relay inventory, never chain SetRelays.
        store::NetworkMode::Hosted { relays, .. } => {
            let urls: Vec<String> = if relays.is_empty() {
                DEFAULT_PUBLIC_RELAYS.iter().map(|s| (*s).into()).collect()
            } else {
                relays.clone()
            };
            urls.into_iter()
                .map(|url| {
                    let qad_port = hosted_qad_port(&url);
                    chain::RelayEndpoint { url, qad_port, ca_sha256: None }
                })
                .collect()
        }
        store::NetworkMode::SelfHosted { .. } => state.relays.clone(),
    }
}

pub(super) fn mirror_client_for(mode: &store::NetworkMode) -> io::Result<client::HttpClient> {
    match mode {
        store::NetworkMode::Hosted { cloud_url, .. } => client::HttpClient::cloud(cloud_url).map_err(io::Error::from),
        store::NetworkMode::SelfHosted { mirror_url, ca_sha256 } => {
            let pin = ca_sha256.as_deref().map(chain::hex_decode_32).transpose()?;
            client::HttpClient::relay(mirror_url, pin).map_err(io::Error::from)
        }
    }
}

fn stream_session(hello: &Value) -> Option<String> {
    if !crate::stream::supports(hello) {
        return None;
    }
    hello["stream_session"]
        .as_str()
        .filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_and_removed_helpers() {
        let key = SecretKey::generate().public();
        assert!(is_target(&format!("{TARGET}{key}")));
        assert!(!is_target(&format!("home:{key}")));
        assert!(!is_target("net:not-a-key"));
        assert!(was_removed(&removed_error()));
        assert!(!was_removed(&io::Error::new(io::ErrorKind::PermissionDenied, "other")));
    }

    #[test]
    fn disambiguate_machine_name_handles_collisions() {
        let key = SecretKey::generate().public();
        let hex = key.to_string();
        let taken = BTreeSet::from(["sshbox".to_string(), "both".to_string(), format!("both~{}", &hex[..4])]);

        let collides = |n: &str| n == "laptop" || taken.contains(n);
        assert_eq!(disambiguate_machine_name("dev".into(), key, collides), "dev");
        assert_eq!(disambiguate_machine_name("laptop".into(), key, collides), format!("laptop~{}", &hex[..4]));
        assert_eq!(disambiguate_machine_name("sshbox".into(), key, collides), format!("sshbox~{}", &hex[..4]));
        assert_eq!(disambiguate_machine_name("both".into(), key, collides), hex[..8]);
        assert_eq!(disambiguate_machine_name(format!("both~{}", &hex[..4]), key, collides), hex[..8]);
    }

    #[test]
    fn hosted_relay_endpoints_ignore_chain_set_relays() {
        let founder = SecretKey::generate();
        let genesis = chain::ChainEntry::sign_genesis(
            &chain::Op::Genesis {
                version: 1,
                created_at: 1_700_000_000,
                founding_admin: founder.public(),
                relays: vec![chain::RelayEndpoint {
                    url: "https://untrusted-chain-relay.example".into(),
                    qad_port: Some(7842),
                    ca_sha256: None,
                }],
                recovery_pubkey: None,
                salt: [1; 32],
            },
            &founder,
        )
        .unwrap();
        let state = chain::NetworkState::from_genesis(&genesis).unwrap();

        let hosted = store::NetworkMode::Hosted {
            cloud_url: DEFAULT_CLOUD_URL.into(),
            relays: vec!["https://relay-eu1.herdr.dev".into()],
        };
        let hosted_eps = relay_endpoints_for(&hosted, &state);
        assert_eq!(hosted_eps[0].url, "https://relay-eu1.herdr.dev");
        assert_eq!(hosted_eps[0].qad_port, Some(443));
        assert_eq!(hosted_qad_port("http://127.0.0.1:8080"), None);
        assert_eq!(hosted_qad_port("https://[::1]:8443"), Some(8443));

        let hosted_empty = store::NetworkMode::Hosted { cloud_url: DEFAULT_CLOUD_URL.into(), relays: vec![] };
        assert_eq!(relay_endpoints_for(&hosted_empty, &state).len(), DEFAULT_PUBLIC_RELAYS.len());

        let self_hosted = store::NetworkMode::SelfHosted {
            mirror_url: "https://untrusted-chain-relay.example".into(),
            ca_sha256: None,
        };
        assert_eq!(relay_endpoints_for(&self_hosted, &state), state.relays);
    }

    #[test]
    fn stream_session_requires_feature_and_valid_session() {
        let valid = "a".repeat(32);
        assert_eq!(
            stream_session(&serde_json::json!({
                "features": ["network_stream_v1"],
                "stream_session": valid,
            })),
            Some(valid.clone())
        );
        assert_eq!(stream_session(&serde_json::json!({"stream_session": valid})), None);
        assert_eq!(stream_session(&serde_json::json!({"features": ["network_stream_v1"]})), None);
        assert_eq!(
            stream_session(&serde_json::json!({
                "features": ["network_stream_v1"],
                "stream_session": "too-short",
            })),
            None
        );
        assert_eq!(
            stream_session(&serde_json::json!({
                "features": ["network_stream_v1"],
                "stream_session": "g".repeat(32),
            })),
            None
        );
    }
}
