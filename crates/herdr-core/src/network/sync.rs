use super::chain::{
    self, ChainEntry, EquivocationProof, MAX_CHAIN_BYTES, MAX_CHAIN_ENTRIES, NetworkState, Op, RelayEndpoint, Scope,
};
use super::client::{AppendOutcome, ClientError, HttpClient};
use super::net::{self, NET_SYNC_ALPN};
use super::store;
use super::{Network, SyncState, View};
use crate::api::CoreInfo;
use crate::runtime::Core;
use iroh::endpoint::{Connection, WeakConnectionHandle};
use iroh::{EndpointAddr, EndpointId, Signature};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub(super) const MAX_SYNC_FRAME: usize = 4 * 1024 * 1024 + 64 * 1024;
pub(super) const MAX_JOIN_FRAME: usize = 16 * 1024;
pub(super) const SYNC_TIMEOUT: Duration = Duration::from_secs(15);
pub(super) const INVITE_TTL_SECS: u64 = 600;
pub(super) const CHAIN_PAGE_LIMIT: usize = 256;

const MAX_CAS_RETRIES: usize = 5;
const MAX_HINTS: usize = 32;
const MAX_PENDING_INVITES: usize = 64;
const PUSH_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_BACKGROUND_PUSHES: usize = 32;
const MAX_SYNC_CONNS_PER_PEER: usize = 4;

pub(super) fn bad_data(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

pub(super) fn denied(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, msg.into())
}

pub(super) fn timeout_err(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, msg)
}

pub(super) fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    a.iter().zip(b.iter()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub(super) fn hash_token(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

fn format_scope_short(scope: &Scope) -> String {
    match scope {
        Scope::Everyone => "everyone".into(),
        Scope::Nobody => "nobody".into(),
        Scope::Selected(keys) if keys.is_empty() => "nobody".into(),
        Scope::Selected(keys) => keys.iter().map(|k| k.to_string()[..8].to_string()).collect::<Vec<_>>().join(","),
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum SyncMsg {
    Hello {
        network_id: [u8; 32],
        rev: u64,
        head_hash: [u8; 32],
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        core_info: Option<CoreInfo>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        hints: Vec<SocketAddr>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        home_relay: Option<String>,
    },
    PushEntries {
        network_id: [u8; 32],
        entries: Vec<ChainEntry>,
    },
    JoinRequest {
        join_token: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        core_info: Option<CoreInfo>,
        join_pop_sig: Signature,
    },
    JoinResponse {
        entries: Vec<ChainEntry>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        names: BTreeMap<EndpointId, String>,
    },
    Ack {
        rev: u64,
    },
    Error {
        message: String,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct InviteRequest {
    pub admin: bool,
    pub inbound: Scope,
    pub outbound: Scope,
    pub expires_at: Option<u64>,
    pub ttl_secs: Option<u64>,
    pub hidden: bool,
}

#[derive(Clone)]
pub(crate) struct PendingInvite {
    pub id: String,
    pub token_hash: [u8; 32],
    /// Populated only on the value returned by `create_invite`; cleared before storing in `Network::invites`.
    pub join_token: String,
    pub admin: bool,
    pub inbound: Scope,
    pub outbound: Scope,
    pub expires_at_policy: Option<u64>,
    pub invite_expires_at: u64,
    pub reserved_by: Option<EndpointId>,
    pub hidden: bool,
}

impl fmt::Debug for PendingInvite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingInvite")
            .field("id", &self.id)
            .field("admin", &self.admin)
            .field("invite_expires_at", &self.invite_expires_at)
            .field("reserved_by", &self.reserved_by)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PendingInviteSummary {
    pub id: String,
    pub admin: bool,
    pub inbound: String,
    pub outbound: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_policy: Option<u64>,
    pub invite_expires_at: u64,
}

impl PendingInvite {
    fn summary(&self) -> PendingInviteSummary {
        PendingInviteSummary {
            id: self.id.clone(),
            admin: self.admin,
            inbound: format_scope_short(&self.inbound),
            outbound: format_scope_short(&self.outbound),
            expires_at_policy: self.expires_at_policy,
            invite_expires_at: self.invite_expires_at,
        }
    }
}

pub(super) async fn write_frame<T: Serialize, W: AsyncWrite + Unpin>(tx: &mut W, msg: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec(msg).map_err(|e| bad_data(format!("encode sync frame: {e}")))?;
    if bytes.len() > MAX_SYNC_FRAME {
        return Err(bad_data("sync frame exceeds maximum size"));
    }
    tx.write_all(&(bytes.len() as u32).to_be_bytes()).await?;
    tx.write_all(&bytes).await
}

pub(super) async fn read_frame<T: DeserializeOwned, R: AsyncRead + Unpin>(rx: &mut R, max_len: usize) -> io::Result<T> {
    let mut header = [0u8; 4];
    rx.read_exact(&mut header).await?;
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 || len > max_len {
        return Err(bad_data(format!("sync frame length {len} outside 1..={max_len}")));
    }
    let mut buf = vec![0u8; len];
    rx.read_exact(&mut buf).await?;
    serde_json::from_slice(&buf).map_err(|e| bad_data(format!("invalid sync JSON: {e}")))
}

enum ApplyOutcome {
    Unchanged,
    Applied {
        new_entries: Vec<ChainEntry>,
        next_state: NetworkState,
        seen_removed: BTreeSet<EndpointId>,
        own_removed: bool,
    },
    Equivocated {
        proof: EquivocationProof,
        union_revoked: BTreeSet<EndpointId>,
    },
    Gap,
}

fn apply_entries_pure(
    existing: &[ChainEntry],
    current_state: &NetworkState,
    existing_seen: &BTreeSet<EndpointId>,
    me: EndpointId,
    equivocated: Option<&EquivocationProof>,
    mut incoming: Vec<ChainEntry>,
) -> io::Result<ApplyOutcome> {
    if incoming.is_empty() {
        return Ok(ApplyOutcome::Unchanged);
    }
    if incoming.iter().any(|e| e.network_id != current_state.network_id) {
        return Err(bad_data("incoming entry network_id mismatch"));
    }
    incoming.sort_by_key(|e| e.rev);

    let mut scratch_entries = existing.to_vec();
    let mut scratch_state = current_state.clone();
    let mut seen_removed = existing_seen.clone();
    let mut new_entries = Vec::new();
    let mut total_bytes: usize = scratch_entries.iter().map(|e| e.payload.len()).sum();

    for entry in incoming {
        if entry.rev <= scratch_state.rev {
            let local_entry =
                scratch_entries.get(entry.rev as usize).ok_or_else(|| bad_data("local chain index mismatch"))?;
            if local_entry.entry_hash() == entry.entry_hash() {
                continue;
            }
            if entry.rev == 0 {
                return Err(bad_data("conflicting genesis entry"));
            }
            let prev_state = NetworkState::replay(&scratch_entries[..entry.rev as usize])?;
            let proof = chain::verify_equivocation(&prev_state, local_entry, &entry)
                .map_err(|_| bad_data("conflicting entry failed verification"))?;
            let mut union_revoked = chain::revoked_union(&prev_state, &proof);
            union_revoked.extend(scratch_state.revoked.iter().copied());
            return Ok(ApplyOutcome::Equivocated { proof, union_revoked });
        }
        if equivocated.is_some() {
            return Err(bad_data("network is quarantined due to equivocation"));
        }
        if entry.rev > scratch_state.rev.saturating_add(1) {
            return Ok(ApplyOutcome::Gap);
        }
        total_bytes = total_bytes.saturating_add(entry.payload.len());
        if scratch_entries.len() >= MAX_CHAIN_ENTRIES || total_bytes > MAX_CHAIN_BYTES {
            return Err(bad_data("chain exceeds maximum size"));
        }
        let applied = scratch_state.apply_with_meta(&entry)?;
        store::record_removed_keys(&mut seen_removed, &scratch_state, &applied.state, me);
        scratch_state = applied.state;
        scratch_entries.push(entry.clone());
        new_entries.push(entry);
    }

    if new_entries.is_empty() {
        return Ok(ApplyOutcome::Unchanged);
    }
    let own_removed = !scratch_state.is_live_member(me, chain::clock());
    Ok(ApplyOutcome::Applied { new_entries, next_state: scratch_state, seen_removed, own_removed })
}

fn prune_sync_conns(conns: &mut Vec<WeakConnectionHandle>) {
    conns.retain(|w| w.upgrade().is_some_and(|c| c.close_reason().is_none()));
}

fn live_client_sync(conns: &[WeakConnectionHandle]) -> Option<Connection> {
    conns.iter().filter_map(|w| w.upgrade()).find(|c| c.close_reason().is_none() && c.side().is_client())
}

fn track_sync_conn(view: &mut View, peer: EndpointId, conn: &Connection, replace_client: bool) -> bool {
    let slot = view.sync_conns.entry(peer).or_default();
    prune_sync_conns(slot);
    if replace_client {
        slot.retain(|w| {
            let Some(prev) = w.upgrade() else { return false };
            if prev.side().is_client() && prev.stable_id() != conn.stable_id() {
                prev.close(0u32.into(), b"replaced sync connection");
                return false;
            }
            prev.close_reason().is_none()
        });
        if slot.len() >= MAX_SYNC_CONNS_PER_PEER {
            if let Some(oldest) = slot.first().and_then(|w| w.upgrade()) {
                oldest.close(0u32.into(), b"replaced sync connection");
            }
            slot.remove(0);
        }
    } else if slot.len() >= MAX_SYNC_CONNS_PER_PEER {
        return false;
    }
    slot.push(conn.weak_handle());
    true
}

fn page_diverged(view: &View, entries: &[ChainEntry]) -> bool {
    entries.first().is_some_and(|first| first.rev > view.state.rev && first.prev_hash != view.state.head_hash)
}

fn allow_loopback_hints(relays: &[RelayEndpoint]) -> bool {
    relays.is_empty() || relays.iter().any(|r| net::is_loopback_url(&r.url))
}

fn filter_hints(raw: Vec<SocketAddr>, allow_loopback: bool) -> Vec<SocketAddr> {
    let mut hints: Vec<SocketAddr> = raw
        .into_iter()
        .filter(|a| a.port() != 0 && net::routable(a.ip()) && (allow_loopback || !a.ip().is_loopback()))
        .collect();
    hints.sort_unstable_by_key(|a| (!net::tailnet(a.ip()), *a));
    hints.dedup();
    hints.truncate(MAX_HINTS);
    hints
}

fn select_peer_relays(
    urls: &[iroh::RelayUrl],
    saved: Option<&str>,
    own_home: Option<&iroh::RelayUrl>,
    all_relays: bool,
) -> (Vec<iroh::RelayUrl>, bool) {
    let preferred = if all_relays {
        None
    } else {
        saved
            .and_then(|s| urls.iter().find(|u| u.as_str() == s))
            .cloned()
            .or_else(|| own_home.and_then(|own| urls.iter().find(|u| u.as_str() == own.as_str())).cloned())
    };
    if let Some(relay) = preferred { (vec![relay], urls.len() > 1) } else { (urls.to_vec(), false) }
}

impl Network {
    fn set_sync(&self, next: SyncState) {
        *self.sync_state.lock().unwrap_or_else(|p| p.into_inner()) = next;
    }

    pub(super) fn live_invites(&self, now: u64) -> std::sync::MutexGuard<'_, BTreeMap<String, PendingInvite>> {
        let mut invites = self.invites.lock().unwrap_or_else(|p| p.into_inner());
        invites.retain(|_, inv| inv.invite_expires_at > now);
        invites
    }

    pub(super) fn check_join_admissible(&self, view: &View, remote: EndpointId, now: u64) -> Result<bool, String> {
        if view.local.equivocation.is_some() {
            return Err("network is quarantined due to equivocation".into());
        }
        if !view.state.is_live_admin(self.endpoint.id(), now) {
            return Err("this device is not a live network admin".into());
        }
        if view.local.blocked.contains(&remote) {
            return Err("this device is blocked".into());
        }
        if view.state.revoked.contains(&remote) || view.local.seen_removed.contains(&remote) {
            return Err("this device key was revoked".into());
        }
        Ok(view.state.is_live_member(remote, now))
    }

    pub(super) async fn persist_view(&self, core: &Arc<Core>) -> io::Result<()> {
        let core = core.clone();
        let snapshot = self.lock_view().local.clone();
        tokio::task::spawn_blocking(move || store::save_matching_network(&core.paths, &snapshot))
            .await
            .map_err(io::Error::other)??;
        Ok(())
    }

    pub(super) fn record_peer_identity(
        &self,
        core: &Arc<Core>,
        remote: EndpointId,
        name: Option<&str>,
        core_info: Option<&CoreInfo>,
    ) -> (bool, bool) {
        let me = self.endpoint.id();
        let (name_added, can_terminal) = {
            let mut view = self.lock_view();
            let name_added = name.is_some_and(|n| view.local.record_first_seen_name(remote, n));
            (name_added, view.trusts(me, remote, true) || view.trusts(me, remote, false))
        };
        let core_changed = if can_terminal && let Some(info) = core_info {
            self.bind_peer_core(core, remote, info).unwrap_or(false)
        } else {
            false
        };
        (name_added, core_changed)
    }

    fn can_sync_peer(&self, peer: EndpointId) -> bool {
        self.lock_view().can_sync_peer(self.endpoint.id(), peer)
    }

    fn has_active_invites(&self) -> bool {
        !self.live_invites(chain::clock()).is_empty()
    }

    /// Builds a peer's `EndpointAddr`. When `all_relays` is false, prefers the peer's
    /// validated last-known home relay, or our own current home relay on first contact
    /// (avoiding cross-region fan-out). Returns `(addr, used_targeted_relay)`.
    pub(super) fn peer_endpoint_addr(
        &self,
        view: &View,
        peer_key: EndpointId,
        all_relays: bool,
    ) -> (EndpointAddr, bool) {
        let mut addr = EndpointAddr::new(peer_key);
        let urls = self.relay_urls(view);
        let own_home = self.endpoint.addr().relay_urls().next().cloned();
        let (relays, targeted) = select_peer_relays(
            &urls,
            view.peer_relays.get(&peer_key).map(String::as_str),
            own_home.as_ref(),
            all_relays,
        );
        for url in relays {
            addr = addr.with_relay_url(url);
        }
        let allow_lo = allow_loopback_hints(&self.relay_endpoints(view));
        if let Some(hints) = view.hints.get(&peer_key) {
            for &h in hints {
                if h.port() != 0 && net::routable(h.ip()) && (allow_lo || !h.ip().is_loopback()) {
                    addr = addr.with_ip_addr(h);
                }
            }
        }
        (addr, targeted)
    }

    pub(super) fn clear_peer_relay(&self, peer_key: EndpointId) {
        self.lock_view().peer_relays.remove(&peer_key);
    }

    /// Dials `key` via its targeted relay first, falling back to all configured relays once on
    /// non-fatal failure when `allow_fallback` is true. Clears any stale saved relay on fallback success.
    pub(super) async fn connect_with_fallback<T, F, Fut>(
        &self,
        key: EndpointId,
        allow_fallback: bool,
        slow_timeout: Duration,
        mut dial: F,
    ) -> Result<io::Result<T>, tokio::time::error::Elapsed>
    where
        F: FnMut(EndpointAddr) -> Fut,
        Fut: std::future::Future<Output = io::Result<T>>,
    {
        let (addr, targeted) = self.peer_endpoint_addr(&self.lock_view(), key, false);
        let first_timeout = if targeted && allow_fallback { Duration::from_secs(5) } else { slow_timeout };
        match tokio::time::timeout(first_timeout, dial(addr)).await {
            Ok(Ok(conn)) => Ok(Ok(conn)),
            Ok(Err(e)) if e.kind() == io::ErrorKind::PermissionDenied || net::dial_kx_mismatch(&e) => Ok(Err(e)),
            _ if targeted && allow_fallback => {
                let fallback_addr = self.peer_endpoint_addr(&self.lock_view(), key, true).0;
                let res = tokio::time::timeout(Duration::from_secs(5), dial(fallback_addr)).await;
                if matches!(res, Ok(Ok(_))) {
                    self.clear_peer_relay(key);
                }
                res
            }
            other => other,
        }
    }

    fn build_hello(&self, core: &Core, peer: EndpointId) -> SyncMsg {
        let me = self.endpoint.id();
        let (rev, head_hash, name, allow_lo, share_terminal) = {
            let view = self.lock_view();
            let share = view.trusts(me, peer, true) || view.trusts(me, peer, false);
            (
                view.state.rev,
                view.state.head_hash,
                self.own_name(core, &view),
                allow_loopback_hints(&self.relay_endpoints(&view)),
                share,
            )
        };
        let home_relay = self.endpoint.addr().relay_urls().next().map(ToString::to_string);
        SyncMsg::Hello {
            network_id: self.network_id,
            rev,
            head_hash,
            name: chain::valid_member_name(&name).then_some(name),
            core_info: share_terminal.then(|| core.info.clone()),
            hints: if share_terminal { filter_hints(self.own_hints(allow_lo), allow_lo) } else { Vec::new() },
            home_relay,
        }
    }

    pub(super) async fn append_op(&self, core: &Arc<Core>, op: Op) -> io::Result<ChainEntry> {
        let _writer = self.writer_lock.lock().await;
        self.append_op_locked(core, op).await
    }

    pub(super) async fn append_op_locked(&self, core: &Arc<Core>, op: Op) -> io::Result<ChainEntry> {
        let net_hex = chain::hex_encode(&self.network_id);

        for _ in 0..=MAX_CAS_RETRIES {
            let (client, entry, expected_prev) = {
                let view = self.lock_view();
                if view.local.equivocation.is_some() {
                    return Err(denied("network is quarantined due to equivocation"));
                }
                if !view.state.is_live_admin(self.endpoint.id(), chain::clock()) {
                    return Err(denied("this device is not a live network admin"));
                }
                let next_rev = view.state.rev.checked_add(1).ok_or_else(|| bad_data("chain rev overflow"))?;
                let entry =
                    ChainEntry::sign_next(self.network_id, next_rev, view.state.head_hash, &op, &self.secret_key)?;
                view.state.apply_entry(&entry)?;
                (self.mirror_client(&view)?, entry, chain::hex_encode(&view.state.head_hash))
            };

            match client.append(&self.secret_key, &net_hex, &expected_prev, &entry).await {
                Ok(AppendOutcome::Committed { rev, head_hash }) => {
                    if rev != entry.rev || head_hash != chain::hex_encode(&entry.entry_hash()) {
                        return Err(bad_data("mirror returned unexpected committed head"));
                    }
                    let extra_target = match &op {
                        Op::RevokeMember { target } | Op::SetPolicy { target, .. } | Op::SetExpiry { target, .. }
                            if *target != self.endpoint.id() =>
                        {
                            let view = self.lock_view();
                            let was_live = view.peer_live(*target);
                            Some((*target, self.peer_endpoint_addr(&view, *target, true).0, was_live))
                        }
                        _ => None,
                    };
                    self.apply_committed_entries(core, vec![entry.clone()]).await?;
                    // Push P2P strictly AFTER mirror 200 OK to prevent false equivocation on CAS races.
                    self.push_entries_to_peers(vec![entry.clone()], extra_target).await;
                    return Ok(entry);
                }
                Ok(AppendOutcome::Conflict { head_rev, missing, has_more, .. }) => {
                    let missing_len = missing.len();
                    let diverged = page_diverged(&self.lock_view(), &missing);
                    if !diverged && self.apply_committed_entries(core, missing).await? {
                        return Err(denied("this device is no longer a live network member"));
                    }
                    let need_pull = diverged
                        || missing_len >= CHAIN_PAGE_LIMIT
                        || head_rev > self.lock_view().state.rev
                        || has_more
                        || missing_len == 0;
                    if need_pull && self.pull_chain_pages(&client, core).await? {
                        return Err(denied("this device is no longer a live network member"));
                    }
                }
                Err(ClientError::NotLiveMember(msg)) => {
                    self.set_sync(SyncState::Removed);
                    return Err(denied(msg));
                }
                Err(err) => return Err(err.into()),
            }
        }
        Err(io::Error::other("network chain append conflicted repeatedly; please retry"))
    }

    pub(super) async fn pull_chain_pages(&self, client: &HttpClient, core: &Arc<Core>) -> io::Result<bool> {
        let mut since = self.lock_view().state.rev.saturating_add(1);
        let mut restarted_from_zero = false;
        for _ in 0..(MAX_CHAIN_ENTRIES / CHAIN_PAGE_LIMIT + 4) {
            let page = match client.chain_page(&self.secret_key, self.network_id, since, CHAIN_PAGE_LIMIT).await {
                Ok(page) => page,
                Err(ClientError::NotLiveMember(msg)) => {
                    self.set_sync(SyncState::Removed);
                    return Err(denied(msg));
                }
                Err(err) => return Err(err.into()),
            };
            if page.entries.is_empty() {
                break;
            }
            if !restarted_from_zero && page_diverged(&self.lock_view(), &page.entries) {
                // Forking mirror served a longer divergent chain: restart from rev 0 to prove equivocation.
                restarted_from_zero = true;
                since = 0;
                continue;
            }
            let last_rev = page.entries.last().map(|e| e.rev);
            if self.apply_committed_entries(core, page.entries).await? {
                return Ok(true);
            }
            let Some(next) = last_rev.filter(|&r| r >= since).map(|r| r.saturating_add(1)) else {
                break;
            };
            if !page.has_more {
                break;
            }
            since = if restarted_from_zero { next } else { self.lock_view().state.rev.saturating_add(1).max(next) };
        }
        Ok(false)
    }

    pub(super) async fn apply_committed_entries(
        &self,
        core: &Arc<Core>,
        incoming: Vec<ChainEntry>,
    ) -> io::Result<bool> {
        self.apply_committed_entries_from(core, None, incoming).await
    }

    async fn apply_committed_entries_from(
        &self,
        core: &Arc<Core>,
        from_peer: Option<EndpointId>,
        incoming: Vec<ChainEntry>,
    ) -> io::Result<bool> {
        if incoming.is_empty() {
            return Ok(false);
        }
        let me = self.endpoint.id();
        let outcome = {
            let mut view = self.lock_view();
            if let Some(peer) = from_peer
                && !view.can_sync_peer(me, peer)
            {
                return Err(denied("network access denied"));
            }
            match apply_entries_pure(
                &view.local.entries,
                &view.state,
                &view.local.seen_removed,
                me,
                view.local.equivocation.as_ref(),
                incoming,
            )? {
                ApplyOutcome::Unchanged => None,
                ApplyOutcome::Gap => {
                    drop(view);
                    self.poll_now.notify_one();
                    return Err(bad_data("chain gap detected; triggered mirror poll"));
                }
                ApplyOutcome::Equivocated { proof, union_revoked } => {
                    view.local.seen_removed.extend(union_revoked);
                    view.local.equivocation.get_or_insert(proof);
                    self.set_sync(SyncState::Equivocated);
                    self.reconcile(core, view);
                    Some(Err(bad_data("network equivocation detected: chain quarantined")))
                }
                ApplyOutcome::Applied { new_entries, next_state, seen_removed, own_removed } => {
                    view.local.entries.extend(new_entries);
                    view.local.seen_removed = seen_removed;
                    view.state = next_state;
                    let view_mut = &mut *view;
                    view_mut.peer_cores.retain(|k, _| view_mut.state.members.contains_key(k));
                    view_mut.hints.retain(|k, _| view_mut.state.members.contains_key(k));
                    view_mut.peer_relays.retain(|k, _| view_mut.state.members.contains_key(k));
                    view_mut.peer_wake.retain(|k, _| view_mut.state.members.contains_key(k));
                    if own_removed {
                        self.set_sync(SyncState::Removed);
                    }
                    self.reconcile(core, view);
                    Some(Ok(own_removed))
                }
            }
        };
        let Some(result) = outcome else { return Ok(false) };
        if let Err(err) = self.persist_view(core).await {
            eprintln!("core: failed to persist network chain update: {err}");
        }
        result
    }

    pub(super) async fn handle_sync_conn(self: Arc<Self>, core: Arc<Core>, conn: Connection) {
        let (me, remote) = (self.endpoint.id(), conn.remote_id());
        if remote == me {
            conn.close(1u32.into(), b"self sync");
            return;
        }
        enum Admit {
            Sync,
            PreauthJoin,
            Deny(&'static [u8]),
        }
        let stable_id = conn.stable_id();
        let admit = {
            let mut view = self.lock_view();
            if view.can_sync_peer(me, remote) {
                if track_sync_conn(&mut view, remote, &conn, false) {
                    Admit::Sync
                } else {
                    Admit::Deny(b"too many sync connections")
                }
            } else if self.check_join_admissible(&view, remote, chain::clock()).is_ok() {
                Admit::PreauthJoin
            } else {
                Admit::Deny(b"network access denied")
            }
        };
        match admit {
            Admit::Deny(reason) => {
                conn.close(2u32.into(), reason);
                return;
            }
            Admit::PreauthJoin => {
                if self.has_active_invites() {
                    self.handle_preauth_join_conn(&core, &conn, remote).await;
                } else {
                    conn.close(2u32.into(), b"network access denied");
                }
                return;
            }
            Admit::Sync => {}
        }

        loop {
            let changed = self.link_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if !self.can_sync_peer(remote) {
                conn.close(2u32.into(), b"network access changed");
                break;
            }
            let (mut tx, mut rx) = tokio::select! {
                biased;
                _ = changed => continue,
                accepted = conn.accept_bi() => match accepted { Ok(s) => s, Err(_) => break },
            };
            let Ok(Ok(msg)) =
                tokio::time::timeout(SYNC_TIMEOUT, read_frame::<SyncMsg, _>(&mut rx, MAX_SYNC_FRAME)).await
            else {
                break;
            };
            if !self.can_sync_peer(remote) {
                conn.close(2u32.into(), b"network access changed");
                break;
            }
            let reply = match msg {
                SyncMsg::Hello { network_id, rev, head_hash, name, core_info, hints, home_relay } => {
                    match self
                        .process_peer_hello(
                            &core, remote, network_id, rev, head_hash, name, core_info, hints, home_relay,
                        )
                        .await
                    {
                        Ok(()) => self.build_hello(&core, remote),
                        Err(message) => SyncMsg::Error { message },
                    }
                }
                SyncMsg::PushEntries { network_id, entries } if network_id == self.network_id => {
                    match self.apply_committed_entries_from(&core, Some(remote), entries).await {
                        Ok(_) => SyncMsg::Ack { rev: self.lock_view().state.rev },
                        Err(err) => SyncMsg::Error { message: err.to_string() },
                    }
                }
                SyncMsg::PushEntries { .. } => SyncMsg::Error { message: "network_id mismatch".into() },
                SyncMsg::JoinRequest { join_token, name, core_info, join_pop_sig } => {
                    match self.handle_join_request(&core, remote, join_token, name, core_info, join_pop_sig).await {
                        Ok(resp) => resp,
                        Err(message) => SyncMsg::Error { message },
                    }
                }
                _ => SyncMsg::Error { message: "unexpected sync message".into() },
            };
            let _ = tokio::time::timeout(SYNC_TIMEOUT, write_frame(&mut tx, &reply)).await;
            let _ = tx.finish();
        }

        let mut view = self.lock_view();
        if let Some(slot) = view.sync_conns.get_mut(&remote) {
            slot.retain(|w| w.upgrade().is_some_and(|c| c.close_reason().is_none() && c.stable_id() != stable_id));
            if slot.is_empty() {
                view.sync_conns.remove(&remote);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn process_peer_hello(
        &self,
        core: &Arc<Core>,
        remote: EndpointId,
        network_id: [u8; 32],
        peer_rev: u64,
        peer_head_hash: [u8; 32],
        name: Option<String>,
        core_info: Option<CoreInfo>,
        hints: Vec<SocketAddr>,
        home_relay: Option<String>,
    ) -> Result<(), String> {
        if network_id != self.network_id {
            return Err("network_id mismatch".into());
        }
        let me = self.endpoint.id();
        let (hints_to_save, relays_to_save, trigger_poll, should_wake) = {
            let mut view = self.lock_view();
            if !view.can_sync_peer(me, remote) {
                return Err("network access denied".into());
            }
            let can_terminal = view.trusts(me, remote, true) || view.trusts(me, remote, false);
            let hints_to_save = can_terminal
                .then(|| filter_hints(hints, allow_loopback_hints(&self.relay_endpoints(&view))))
                .filter(|f| !f.is_empty() && view.hints.get(&remote) != Some(f))
                .map(|f| {
                    view.hints.insert(remote, f);
                    view.hints.clone()
                });
            let relays_to_save = home_relay
                .filter(|raw| self.relay_urls(&view).iter().any(|u| u.as_str() == raw.as_str()))
                .filter(|url| view.peer_relays.get(&remote) != Some(url))
                .map(|url| {
                    view.peer_relays.insert(remote, url);
                    view.peer_relays.clone()
                });
            let trigger_poll =
                peer_rev > view.state.rev || (peer_rev == view.state.rev && peer_head_hash != view.state.head_hash);
            let should_wake = view.trusts(me, remote, true) && !view.shared.get(&remote).is_some_and(|s| s.is_live());
            (hints_to_save, relays_to_save, trigger_poll, should_wake)
        };
        let (name_added, core_changed) = self.record_peer_identity(core, remote, name.as_deref(), core_info.as_ref());
        if name_added || core_changed {
            self.reconcile(core, self.lock_view());
        }
        if should_wake {
            self.wake_peer_key(remote);
        }
        if trigger_poll {
            self.poll_now.notify_one();
        }
        if name_added {
            let _ = self.persist_view(core).await;
        }
        if let Some(relays) = relays_to_save {
            let _ = store::save_peer_relays(&core.paths, &relays);
        }
        if let Some(hints) = hints_to_save {
            let _ = store::save_hints(&core.paths, &hints);
        }
        Ok(())
    }

    pub(super) async fn sync_peer(&self, core: &Arc<Core>, peer_key: EndpointId, allow_fallback: bool) {
        let me = self.endpoint.id();
        if peer_key == me {
            return;
        }
        let existing_conn = {
            let view = self.lock_view();
            if !view.can_sync_peer(me, peer_key) {
                return;
            }
            view.sync_conns.get(&peer_key).and_then(|c| live_client_sync(c))
        };

        let conn = match existing_conn {
            Some(conn) => conn,
            None => {
                let dial = self
                    .connect_with_fallback(peer_key, allow_fallback, SYNC_TIMEOUT, |addr| async move {
                        self.endpoint.connect(addr, NET_SYNC_ALPN).await.map_err(io::Error::other)
                    })
                    .await;
                match dial {
                    Ok(Ok(conn)) => {
                        let mut view = self.lock_view();
                        if !view.can_sync_peer(me, peer_key) {
                            conn.close(2u32.into(), b"network access denied");
                            return;
                        }
                        track_sync_conn(&mut view, peer_key, &conn, true);
                        conn
                    }
                    Ok(Err(err)) => {
                        if net::dial_kx_mismatch(&err) {
                            net::log_kx_mismatch();
                            self.set_sync(SyncState::KxMismatch);
                        }
                        return;
                    }
                    Err(_) => return,
                }
            }
        };

        let hello = self.build_hello(core, peer_key);
        if let Ok(SyncMsg::Hello { network_id, rev, head_hash, name, core_info, hints, home_relay }) =
            exchange_frame(&conn, &hello, SYNC_TIMEOUT, MAX_SYNC_FRAME).await
        {
            let _ = self
                .process_peer_hello(core, peer_key, network_id, rev, head_hash, name, core_info, hints, home_relay)
                .await;
        }
    }

    pub(super) async fn push_entries_to_peers(
        &self,
        entries: Vec<ChainEntry>,
        extra_target: Option<(EndpointId, EndpointAddr, bool)>,
    ) {
        if entries.is_empty() {
            return;
        }
        let me = self.endpoint.id();
        let (active_conns, dial_targets, background_targets) = {
            let view = self.lock_view();
            let mut active = BTreeMap::new();
            let mut dial = BTreeMap::new();
            let mut bg = Vec::new();
            for (&p, conns) in &view.sync_conns {
                if view.can_sync_peer(me, p)
                    && let Some(c) = live_client_sync(conns)
                {
                    active.insert(p, c);
                }
            }
            for (&p, s) in &view.shared {
                if !active.contains_key(&p) && s.is_live() && view.can_sync_peer(me, p) {
                    dial.insert(p, self.peer_endpoint_addr(&view, p, false).0);
                }
            }
            if let Some((target, addr, was_live)) = extra_target
                && !active.contains_key(&target)
                && !dial.contains_key(&target)
            {
                if was_live {
                    dial.insert(target, addr);
                } else if !view.state.members.contains_key(&target) && bg.len() < MAX_BACKGROUND_PUSHES {
                    bg.push(addr);
                }
            }
            for &p in view.state.members.keys() {
                if p != me
                    && !active.contains_key(&p)
                    && !dial.contains_key(&p)
                    && view.can_sync_peer(me, p)
                    && bg.len() < MAX_BACKGROUND_PUSHES
                {
                    bg.push(self.peer_endpoint_addr(&view, p, false).0);
                }
            }
            (active, dial, bg)
        };

        let msg = Arc::new(SyncMsg::PushEntries { network_id: self.network_id, entries });
        let mut tasks = tokio::task::JoinSet::new();
        for (_, conn) in active_conns {
            let msg = msg.clone();
            tasks.spawn(async move {
                let _ = send_push(&conn, &msg).await;
            });
        }
        for (_, addr) in dial_targets {
            let (ep, msg) = (self.endpoint.clone(), msg.clone());
            tasks.spawn(async move {
                let _ = dial_and_push(ep, addr, &msg).await;
            });
        }
        for addr in background_targets {
            let (ep, msg) = (self.endpoint.clone(), msg.clone());
            tokio::spawn(async move {
                let _ = dial_and_push(ep, addr, &msg).await;
            });
        }
        while tasks.join_next().await.is_some() {}
    }

    pub(super) fn create_invite(&self, req: InviteRequest) -> io::Result<PendingInvite> {
        let now = chain::clock();
        {
            let view = self.lock_view();
            if view.local.equivocation.is_some() {
                return Err(denied("network is quarantined due to equivocation"));
            }
            if !view.state.is_live_admin(self.endpoint.id(), now) {
                return Err(denied("only live network admins can create invites"));
            }
        }
        if req.admin && (req.expires_at.is_some() || req.outbound != Scope::Everyone) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "admins must have no expiry and outbound=everyone",
            ));
        }
        if req.expires_at.is_some_and(|exp| exp <= now) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "member expiry must be in the future"));
        }

        let mut invites = self.live_invites(now);
        if invites.len() >= MAX_PENDING_INVITES {
            return Err(io::Error::other(format!("too many pending invites (limit {MAX_PENDING_INVITES})")));
        }
        let mut id = chain::hex_encode(&super::random_bytes::<4>());
        while invites.contains_key(&id) {
            id = chain::hex_encode(&super::random_bytes::<4>());
        }
        let join_token = chain::hex_encode(&super::random_bytes::<32>());
        let invite_expires_at = now.saturating_add(req.ttl_secs.unwrap_or(INVITE_TTL_SECS).clamp(1, INVITE_TTL_SECS));
        let stored = PendingInvite {
            id: id.clone(),
            token_hash: hash_token(&join_token),
            join_token: String::new(),
            admin: req.admin,
            inbound: req.inbound,
            outbound: req.outbound,
            expires_at_policy: req.expires_at,
            invite_expires_at,
            reserved_by: None,
            hidden: req.hidden,
        };
        invites.insert(id, stored.clone());
        Ok(PendingInvite { join_token, ..stored })
    }

    pub(crate) fn list_invites(&self) -> Vec<PendingInviteSummary> {
        let invites = self.live_invites(chain::clock());
        let mut out: Vec<PendingInviteSummary> = invites.values().map(PendingInvite::summary).collect();
        out.sort_by(|a, b| a.invite_expires_at.cmp(&b.invite_expires_at).then_with(|| a.id.cmp(&b.id)));
        out
    }

    pub(super) fn cancel_invite(&self, id: Option<&str>) -> usize {
        let mut invites = self.live_invites(chain::clock());
        match id {
            Some(target) => usize::from(invites.remove(target).is_some()),
            None => {
                let count = invites.len();
                invites.clear();
                count
            }
        }
    }
}

async fn exchange_frame(conn: &Connection, msg: &SyncMsg, limit: Duration, max_resp: usize) -> io::Result<SyncMsg> {
    tokio::time::timeout(limit, async {
        let (mut tx, mut rx) = conn.open_bi().await.map_err(net::error)?;
        write_frame(&mut tx, msg).await?;
        tx.finish().map_err(net::error)?;
        read_frame::<SyncMsg, _>(&mut rx, max_resp).await
    })
    .await
    .map_err(|_| timeout_err("sync frame timed out"))?
}

async fn send_push(conn: &Connection, msg: &SyncMsg) -> io::Result<()> {
    exchange_frame(conn, msg, PUSH_TIMEOUT, MAX_JOIN_FRAME).await.map(|_| ())
}

async fn dial_and_push(endpoint: iroh::Endpoint, addr: EndpointAddr, msg: &SyncMsg) -> io::Result<()> {
    let conn = tokio::time::timeout(PUSH_TIMEOUT, endpoint.connect(addr, NET_SYNC_ALPN))
        .await
        .map_err(|_| timeout_err("push dial timed out"))?
        .map_err(io::Error::other)?;
    let res = send_push(&conn, msg).await;
    conn.close(0u32.into(), b"push complete");
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;

    fn make_genesis(founder: &SecretKey) -> (ChainEntry, NetworkState) {
        let op = Op::Genesis {
            version: 1,
            created_at: 1_700_000_000,
            founding_admin: founder.public(),
            relays: vec![RelayEndpoint { url: "https://relay.example".into(), qad_port: None, ca_sha256: None }],
            recovery_pubkey: None,
            salt: [4u8; 32],
        };
        let entry = ChainEntry::sign_genesis(&op, founder).unwrap();
        (entry.clone(), NetworkState::from_genesis(&entry).unwrap())
    }

    fn make_add(s: &NetworkState, admin: &SecretKey, member: &SecretKey, is_admin: bool) -> ChainEntry {
        let op = Op::AddMember {
            key: member.public(),
            core_id: None,
            admin: is_admin,
            inbound: Scope::Everyone,
            outbound: Scope::Everyone,
            expires_at: None,
            pop_signature: chain::sign_join_pop(s.network_id, member),
        };
        ChainEntry::sign_next(s.network_id, s.rev + 1, s.head_hash, &op, admin).unwrap()
    }

    #[tokio::test]
    async fn framed_read_write_roundtrip_and_enforces_size_bounds() {
        let (mut a, mut b) = tokio::io::duplex(4096);
        write_frame(&mut a, &SyncMsg::Ack { rev: 42 }).await.unwrap();
        assert!(matches!(read_frame::<SyncMsg, _>(&mut b, MAX_JOIN_FRAME).await.unwrap(), SyncMsg::Ack { rev: 42 }));
        for bad_len in [MAX_JOIN_FRAME + 1, 0] {
            let (mut c, mut d) = tokio::io::duplex(64);
            c.write_all(&(bad_len as u32).to_be_bytes()).await.unwrap();
            assert_eq!(
                read_frame::<SyncMsg, _>(&mut d, MAX_JOIN_FRAME).await.err().unwrap().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn apply_entries_pure_detects_equivocation_and_ignores_forgeries() {
        let (founder, admin2, peer_a, peer_b) =
            (SecretKey::generate(), SecretKey::generate(), SecretKey::generate(), SecretKey::generate());
        let (e0, s0) = make_genesis(&founder);
        let e1 = make_add(&s0, &founder, &admin2, true);
        let s1 = s0.apply_entry(&e1).unwrap();
        let e2 = make_add(&s1, &founder, &peer_a, false);
        let s2 = s1.apply_entry(&e2).unwrap();
        let e3 = make_add(&s2, &founder, &peer_b, false);
        let s3 = s2.apply_entry(&e3).unwrap();

        let sign_revoke = |signer: &SecretKey, target: EndpointId| {
            ChainEntry::sign_next(s3.network_id, 4, s3.head_hash, &Op::RevokeMember { target }, signer).unwrap()
        };
        let branch_a = sign_revoke(&founder, peer_a.public());
        let branch_b = sign_revoke(&admin2, peer_b.public());
        let entries = vec![e0, e1, e2, e3, branch_a.clone()];
        let s4 = s3.apply_entry(&branch_a).unwrap();
        let seen = BTreeSet::from([peer_a.public()]);

        assert!(matches!(
            apply_entries_pure(&entries, &s4, &seen, founder.public(), None, vec![branch_a]).unwrap(),
            ApplyOutcome::Unchanged
        ));
        assert!(
            apply_entries_pure(
                &entries,
                &s4,
                &seen,
                founder.public(),
                None,
                vec![sign_revoke(&peer_a, peer_b.public())]
            )
            .is_err()
        );

        match apply_entries_pure(&entries, &s4, &seen, founder.public(), None, vec![branch_b]).unwrap() {
            ApplyOutcome::Equivocated { proof, union_revoked } => {
                assert_eq!((proof.a.rev, proof.b.rev), (4, 4));
                assert!(union_revoked.contains(&peer_a.public()) && union_revoked.contains(&peer_b.public()));
            }
            _ => panic!("expected Equivocated outcome"),
        }
    }

    #[test]
    fn select_peer_relays_targets_saved_or_own_home_and_rejects_untrusted() {
        let eu = net::relay_url("https://relay-eu1.herdr.dev").unwrap();
        let us = net::relay_url("https://relay-us1.herdr.dev").unwrap();
        let urls = vec![eu.clone(), us.clone()];

        // Known allowlisted peer home relay is targeted exclusively.
        assert_eq!(select_peer_relays(&urls, Some(us.as_str()), Some(&eu), false), (vec![us.clone()], true));
        // Untrusted / removed saved relay falls back to our own home relay.
        assert_eq!(select_peer_relays(&urls, Some("https://evil.example"), Some(&eu), false), (vec![eu.clone()], true));
        // First contact without a saved relay targets our own home relay first.
        assert_eq!(select_peer_relays(&urls, None, Some(&eu), false), (vec![eu.clone()], true));
        // Explicit fallback returns the full allowlisted relay list.
        assert_eq!(select_peer_relays(&urls, Some(us.as_str()), Some(&eu), true), (urls.clone(), false));
        // Single-relay networks never mark a dial as targeted (no fallback needed).
        assert_eq!(
            select_peer_relays(std::slice::from_ref(&eu), Some(eu.as_str()), Some(&eu), false),
            (vec![eu], false)
        );
    }
}
