use super::chain::{self, ChainEntry, EquivocationProof, NetworkState, Op, PublicIdentity, Purpose, RelayEndpoint};
use super::client::{AppendOutcome, ClientError, HttpClient};
pub use super::invites::PendingInviteSummary;
pub(crate) use super::invites::{InviteRequest, PendingInvite};
use super::net;
use super::store;
use super::verified::{Handshake, VerifiedConn, WeakVerifiedConn};
use super::{Network, SyncState, View};
use crate::api::CoreInfo;
use crate::runtime::Core;
use iroh::endpoint::Connection;
use iroh::{EndpointAddr, EndpointId};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use wire::{
    MAX_JOIN_FRAME, MAX_SYNC_FRAME, PUSH_TIMEOUT, SyncMsg, connect_sync, exchange_frame, first_page, read_frame,
    send_push, write_frame,
};

pub(super) mod wire;

pub(super) const SYNC_TIMEOUT: Duration = Duration::from_secs(15);
pub(super) const INVITE_TTL_SECS: u64 = 600;
pub(super) const CHAIN_PAGE_LIMIT: usize = 256;

pub(super) const MAX_CAS_RETRIES: usize = 5;
const MAX_HINTS: usize = 32;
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

enum ApplyOutcome {
    Unchanged,
    Applied {
        new_entries: Vec<ChainEntry>,
        next_state: NetworkState,
        seen_removed: BTreeSet<EndpointId>,
        own_removed: bool,
    },
    Equivocated {
        proof: Box<EquivocationProof>,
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
            union_revoked.extend(scratch_state.revoked.keys().copied());
            return Ok(ApplyOutcome::Equivocated { proof: Box::new(proof), union_revoked });
        }
        if equivocated.is_some() {
            return Err(bad_data("network is quarantined due to equivocation"));
        }
        if entry.rev > scratch_state.rev.saturating_add(1) {
            return Ok(ApplyOutcome::Gap);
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

fn prune_sync_conns(conns: &mut Vec<WeakVerifiedConn>) {
    conns.retain(|w| w.upgrade().is_some_and(|c| c.close_reason().is_none()));
}

fn live_client_sync(conns: &[WeakVerifiedConn]) -> Option<VerifiedConn> {
    conns.iter().filter_map(|w| w.upgrade()).find(|c| c.close_reason().is_none() && c.side().is_client())
}

fn track_sync_conn(view: &mut View, peer: EndpointId, conn: &VerifiedConn, replace_client: bool) -> bool {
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
    slot.push(conn.downgrade());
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
        if view.state.revoked.contains_key(&remote) || view.local.seen_removed.contains(&remote) {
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

    fn build_hello(&self, core: &Core, peer: EndpointId, entries: Vec<ChainEntry>) -> SyncMsg {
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
            entries,
        }
    }

    fn catchup_entries_for(&self, peer_rev: u64, peer_head_hash: [u8; 32]) -> Vec<ChainEntry> {
        let view = self.lock_view();
        let start_rev = if view.state.rev > peer_rev {
            peer_rev.saturating_add(1)
        } else if view.state.rev == peer_rev && view.state.head_hash != peer_head_hash {
            peer_rev
        } else {
            return Vec::new();
        };
        let missing = view.local.entries.get(start_rev as usize..).unwrap_or_default();
        first_page(missing).to_vec()
    }

    pub(super) async fn append_op(&self, core: &Arc<Core>, op: Op) -> io::Result<ChainEntry> {
        let _writer = self.writer_lock.lock().await;
        self.append_op_locked(core, op).await
    }

    pub(super) async fn append_op_locked(&self, core: &Arc<Core>, op: Op) -> io::Result<ChainEntry> {
        for _ in 0..=MAX_CAS_RETRIES {
            let (client, entry) = self.prepare_append(&self.lock_view(), &op)?;

            match client.append(&self.identity, &entry).await {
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
                    if self.resolve_conflict(core, &client, head_rev, missing, has_more).await? {
                        return Err(denied("this device is no longer a live network member"));
                    }
                }
                Err(ClientError::NotLiveMember(msg) | ClientError::Cut(msg)) => {
                    super::supervisor::mirror_refused(self, core);
                    return Err(denied(msg));
                }
                Err(err) => return Err(err.into()),
            }
        }
        Err(io::Error::other("network chain append conflicted repeatedly; please retry"))
    }

    pub(super) fn prepare_append(&self, view: &View, op: &Op) -> io::Result<(HttpClient, ChainEntry)> {
        if view.local.equivocation.is_some() {
            return Err(denied("network is quarantined due to equivocation"));
        }
        if !view.state.is_live_admin(self.endpoint.id(), chain::clock()) {
            return Err(denied("this device is not a live network admin"));
        }
        let entry = ChainEntry::sign_next(&view.state, op, &self.identity)?;
        view.state.apply_entry(&entry)?;
        Ok((self.mirror_client(view)?, entry))
    }

    pub(super) async fn resolve_conflict(
        &self,
        core: &Arc<Core>,
        client: &HttpClient,
        head_rev: u64,
        missing: Vec<ChainEntry>,
        has_more: bool,
    ) -> io::Result<bool> {
        let missing_len = missing.len();
        let diverged = page_diverged(&self.lock_view(), &missing);
        if !diverged && self.apply_committed_entries(core, missing).await? {
            return Ok(true);
        }
        if diverged
            || missing_len >= CHAIN_PAGE_LIMIT
            || head_rev > self.lock_view().state.rev
            || has_more
            || missing_len == 0
        {
            return self.pull_chain_pages(client, core).await;
        }
        Ok(false)
    }

    pub(super) async fn pull_chain_pages(&self, client: &HttpClient, core: &Arc<Core>) -> io::Result<bool> {
        let mut since = self.lock_view().state.rev.saturating_add(1);
        let mut restarted_from_zero = false;
        // Ends because every page moves `since` forward and applying stops at the chain size limit.
        loop {
            let page = match client.chain_page(&self.identity, self.network_id, since, CHAIN_PAGE_LIMIT).await {
                Ok(page) => page,
                Err(ClientError::NotLiveMember(msg) | ClientError::Cut(msg)) => {
                    super::supervisor::mirror_refused(self, core);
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
                    view.local.equivocation.get_or_insert(*proof);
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

    /// Proves identities both ways on a member's sync connection, or hands a joining device over to
    /// the join flow.
    async fn admit_sync_conn(&self, core: &Arc<Core>, conn: Connection) -> io::Result<Option<VerifiedConn>> {
        let (me, remote) = (self.endpoint.id(), conn.remote_id());
        let can_join = {
            let view = self.lock_view();
            let can_join = self.check_join_admissible(&view, remote, chain::clock()).is_ok();
            let can_join = can_join && self.has_active_invites();
            // Strangers are refused before anything they send is read.
            if remote == me || !(can_join || view.can_sync_peer(me, remote)) {
                return Err(denied("network access denied"));
            }
            can_join
        };
        let opening = tokio::time::timeout(SYNC_TIMEOUT, async {
            let (tx, mut rx) = conn.accept_bi().await.map_err(net::error)?;
            Ok::<_, io::Error>((tx, read_frame(&mut rx, MAX_JOIN_FRAME).await?, rx))
        });
        let (mut tx, msg, rx) = opening.await.map_err(|_| timeout_err("sync opening timed out"))??;
        let proof = match msg {
            SyncMsg::Auth { proof } => proof,
            SyncMsg::JoinHello { identity } if can_join => {
                self.handle_join_conn(core, &conn, identity, tx, rx).await;
                return Ok(None);
            }
            _ => return Err(bad_data("unexpected sync opening")),
        };
        let peer = {
            let view = self.lock_view();
            view.state.identity(remote).filter(|_| view.can_sync_peer(me, remote))
        };
        let peer = peer.ok_or_else(|| denied("network access denied"))?;
        let handshake = Handshake::new(&conn, me, self.network_id, Purpose::Sync)?;
        let verified = handshake.verify(&peer, &proof)?;
        let reply = SyncMsg::Auth { proof: handshake.prove(&self.identity) };
        tokio::time::timeout(SYNC_TIMEOUT, write_frame(&mut tx, &reply))
            .await
            .map_err(|_| timeout_err("sync opening timed out"))??;
        tx.finish().map_err(net::error)?;
        let mut view = self.lock_view();
        if !view.can_sync_peer(me, remote) {
            return Err(denied("network access denied"));
        }
        if !track_sync_conn(&mut view, remote, &verified, false) {
            return Err(denied("too many sync connections"));
        }
        Ok(Some(verified))
    }

    pub(super) async fn handle_sync_conn(self: Arc<Self>, core: Arc<Core>, conn: Connection) {
        let conn = match self.admit_sync_conn(&core, conn.clone()).await {
            Ok(Some(conn)) => conn,
            Ok(None) => return,
            Err(err) => return conn.close(2u32.into(), err.to_string().as_bytes()),
        };
        let (remote, stable_id) = (conn.remote_id(), conn.stable_id());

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
                SyncMsg::Hello { network_id, rev, head_hash, name, core_info, hints, home_relay, entries } => {
                    if network_id == self.network_id && !entries.is_empty() {
                        let _ = self.apply_committed_entries_from(&core, Some(remote), entries).await;
                    }
                    match self
                        .process_peer_hello(
                            &core, remote, network_id, rev, head_hash, name, core_info, hints, home_relay,
                        )
                        .await
                    {
                        Ok(()) => {
                            let catchup = self.catchup_entries_for(rev, head_hash);
                            self.build_hello(&core, remote, catchup)
                        }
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
        let (existing_conn, peer) = {
            let view = self.lock_view();
            let Some(peer) = view.state.identity(peer_key).filter(|_| view.can_sync_peer(me, peer_key)) else {
                return;
            };
            (view.sync_conns.get(&peer_key).and_then(|c| live_client_sync(c)), peer)
        };

        let conn = match existing_conn {
            Some(conn) => conn,
            None => {
                let dial = self
                    .connect_with_fallback(peer_key, allow_fallback, SYNC_TIMEOUT, |addr| {
                        connect_sync(&self.endpoint, &self.identity, self.network_id, &peer, addr)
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

        let hello = self.build_hello(core, peer_key, Vec::new());
        if let Ok(SyncMsg::Hello { network_id, rev, head_hash, name, core_info, hints, home_relay, entries }) =
            exchange_frame(&conn, &hello, SYNC_TIMEOUT, MAX_SYNC_FRAME).await
        {
            if network_id == self.network_id && !entries.is_empty() {
                let _ = self.apply_committed_entries_from(core, Some(peer_key), entries).await;
            }
            if self
                .process_peer_hello(core, peer_key, network_id, rev, head_hash, name, core_info, hints, home_relay)
                .await
                .is_ok()
            {
                let catchup = self.catchup_entries_for(rev, head_hash);
                if !catchup.is_empty() {
                    let msg = SyncMsg::PushEntries { network_id: self.network_id, entries: catchup };
                    let _ = send_push(&conn, &msg).await;
                }
            }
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
            // A removed member still has an identity here, so it can prove itself and learn it was removed.
            let with_identity = |addr: EndpointAddr| Some((view.state.identity(addr.id)?, addr));
            for (&p, conns) in &view.sync_conns {
                if view.can_sync_peer(me, p)
                    && let Some(c) = live_client_sync(conns)
                {
                    active.insert(p, c);
                }
            }
            for (&p, s) in &view.shared {
                if !active.contains_key(&p) && s.is_live() && view.can_sync_peer(me, p) {
                    dial.extend(with_identity(self.peer_endpoint_addr(&view, p, false).0).map(|to| (p, to)));
                }
            }
            if let Some((target, addr, was_live)) = extra_target
                && !active.contains_key(&target)
                && !dial.contains_key(&target)
            {
                if was_live {
                    dial.extend(with_identity(addr).map(|to| (target, to)));
                } else if !view.state.members.contains_key(&target) && bg.len() < MAX_BACKGROUND_PUSHES {
                    bg.extend(with_identity(addr));
                }
            }
            for &p in view.state.members.keys() {
                if p != me
                    && !active.contains_key(&p)
                    && !dial.contains_key(&p)
                    && view.can_sync_peer(me, p)
                    && bg.len() < MAX_BACKGROUND_PUSHES
                {
                    bg.extend(with_identity(self.peer_endpoint_addr(&view, p, false).0));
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
        let dial_and_push = |(peer, addr): (PublicIdentity, EndpointAddr)| {
            let (endpoint, identity, msg) = (self.endpoint.clone(), self.identity.clone(), msg.clone());
            let network_id = self.network_id;
            async move {
                let connect = connect_sync(&endpoint, &identity, network_id, &peer, addr);
                if let Ok(Ok(conn)) = tokio::time::timeout(PUSH_TIMEOUT, connect).await {
                    let _ = send_push(&conn, &msg).await;
                    conn.close(0u32.into(), b"push complete");
                }
            }
        };
        for target in dial_targets.into_values() {
            tasks.spawn(dial_and_push(target));
        }
        for target in background_targets {
            tokio::spawn(dial_and_push(target));
        }
        while tasks.join_next().await.is_some() {}
    }
}

#[cfg(test)]
mod tests;
