use super::chain::{self, HybridSignature, NetworkState, Purpose};
use super::net::{self, SHARED_CORE_ALPN, error};
use super::verified::{Handshake, VerifiedConn, WeakVerifiedConn};
use super::{Network, View};
use crate::runtime::Core;
use iroh::endpoint::Connection;
use iroh::{EndpointAddr, EndpointId};
use std::collections::BTreeSet;
use std::io;
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::watch;

/// Effective terminal-access policy for one local/remote member pair at connection admission.
/// Any narrowing, expiry tightening, or flip in `incoming_allowed` closes the shared connection
/// so in-flight calls cancel and any still-allowed direction reconnects under the updated policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PairPolicy {
    pub(super) outgoing_allowed: bool,
    pub(super) incoming_allowed: bool,
    pub(super) expires_at: Option<u64>,
}

impl PairPolicy {
    pub(super) fn requires_cut(self, next: Self) -> bool {
        let expiry_tightened = match (self.expires_at, next.expires_at) {
            (None, Some(_)) => true,
            (Some(a), Some(b)) => b < a,
            _ => false,
        };
        // Toggling `incoming_allowed` in either direction cuts so `Peer::restricted` refreshes.
        (self.outgoing_allowed && !next.outgoing_allowed)
            || (self.incoming_allowed != next.incoming_allowed)
            || expiry_tightened
    }
}

pub(super) fn allowed(
    state: &NetworkState,
    blocked: &BTreeSet<EndpointId>,
    seen_removed: &BTreeSet<EndpointId>,
    me: EndpointId,
    peer: EndpointId,
    outgoing: bool,
) -> bool {
    if blocked.contains(&peer) || seen_removed.contains(&peer) || seen_removed.contains(&me) {
        return false;
    }
    let (from, to) = if outgoing { (me, peer) } else { (peer, me) };
    state.allows(from, to, chain::clock())
}

/// Control/sync permission: live membership and not locally blocked or seen removed,
/// independent of terminal `inbound`/`outbound` scopes so revocations always propagate.
pub(super) fn can_sync(
    state: &NetworkState,
    blocked: &BTreeSet<EndpointId>,
    seen_removed: &BTreeSet<EndpointId>,
    me: EndpointId,
    peer: EndpointId,
) -> bool {
    if me == peer || blocked.contains(&peer) || seen_removed.contains(&peer) || seen_removed.contains(&me) {
        return false;
    }
    let now = chain::clock();
    state.is_live_member(me, now) && state.is_live_member(peer, now)
}

pub(super) fn pair_policy(
    state: &NetworkState,
    blocked: &BTreeSet<EndpointId>,
    seen_removed: &BTreeSet<EndpointId>,
    me: EndpointId,
    key: EndpointId,
) -> PairPolicy {
    let pair_expiry =
        [me, key].into_iter().filter_map(|id| state.members.get(&id).and_then(|m| m.policy.expires_at)).min();
    PairPolicy {
        outgoing_allowed: allowed(state, blocked, seen_removed, me, key, true),
        incoming_allowed: allowed(state, blocked, seen_removed, me, key, false),
        expires_at: pair_expiry,
    }
}

pub(super) struct Line {
    conn: WeakVerifiedConn,
    outgoing: bool,
    policy: PairPolicy,
    ended: Weak<watch::Sender<bool>>,
}

pub(super) struct Shared {
    id: u64,
    conn: WeakVerifiedConn,
    instance: [u8; 32],
    policy: PairPolicy,
}

impl Shared {
    pub(super) fn is_live(&self) -> bool {
        self.conn.upgrade().is_some_and(|conn| conn.close_reason().is_none())
    }
}

#[derive(Clone)]
pub(crate) struct Peer {
    pub(crate) conn: VerifiedConn,
    pub(crate) session: Option<String>,
    network: Arc<Network>,
    outgoing: bool,
    incoming_allowed_at_admission: bool,
    expires_at: Option<u64>,
    ended: Arc<watch::Sender<bool>>,
}

impl Peer {
    pub fn is_ended(&self) -> bool {
        *self.ended.borrow()
            || self.conn.close_reason().is_some()
            || self.expires_at.is_some_and(|exp| chain::clock() >= exp)
    }

    pub fn trusted(&self) -> bool {
        let view = self.network.lock_view();
        !self.is_ended() && view.trusts(self.network.endpoint.id(), self.conn.remote_id(), self.outgoing)
    }

    pub fn is_live_admin(&self) -> bool {
        let view = self.network.lock_view();
        let me = self.network.endpoint.id();
        let peer = self.conn.remote_id();
        !self.is_ended()
            && !self.restricted()
            && view.trusts(me, peer, false)
            && view.state.is_live_admin(peer, chain::clock())
    }

    pub fn remote_id(&self) -> EndpointId {
        self.conn.remote_id()
    }

    pub fn same_network(&self, net: &Arc<Network>) -> bool {
        Arc::ptr_eq(&self.network, net)
    }

    /// True when the reverse direction (`peer -> me`) was not allowed at admission.
    /// Callbacks from the peer on this connection are limited to explicit parent notes/send exceptions.
    pub fn restricted(&self) -> bool {
        !self.incoming_allowed_at_admission
    }

    pub fn grant_key(&self) -> String {
        format!("net:{}:{}", chain::hex_encode(&self.network.network_id), self.conn.remote_id())
    }

    pub fn while_trusted<T>(&self, work: impl FnOnce() -> T) -> Option<T> {
        let view = self.network.lock_view();
        (!self.is_ended() && view.trusts(self.network.endpoint.id(), self.conn.remote_id(), self.outgoing)).then(work)
    }

    pub fn closed(&self) -> impl Future<Output = ()> + use<> {
        let ended = self.ended.subscribe();
        let conn = self.conn.clone();
        let expires_at = self.expires_at;
        async move {
            closed_future(
                ended,
                async move {
                    let _ = conn.closed().await;
                },
                expires_at,
                chain::clock,
            )
            .await;
        }
    }

    pub fn finish(&self) {
        self.ended.send_replace(true);
    }

    pub(crate) fn verify_incoming_core(
        &self,
        core: &Arc<Core>,
        peer_info: &crate::api::CoreInfo,
    ) -> Result<(), String> {
        self.network.bind_peer_core(core, self.conn.remote_id(), peer_info).map(|_| ())
    }
}

pub(super) async fn closed_future(
    mut ended: watch::Receiver<bool>,
    conn_closed: impl Future<Output = ()>,
    expires_at: Option<u64>,
    clock: impl Fn() -> u64,
) {
    let expiry = async {
        if let Some(exp) = expires_at {
            while clock() < exp {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        } else {
            std::future::pending().await
        }
    };
    let mut closed = std::pin::pin!(async {
        tokio::select! {
            biased;
            _ = ended.wait_for(|ended| *ended) => {},
            () = conn_closed => {},
            () = expiry => {},
        }
    });
    std::future::poll_fn(|cx| {
        // Ready terminal work can wake the outer select before the idle timer fires.
        if expires_at.is_some_and(|exp| clock() >= exp) { std::task::Poll::Ready(()) } else { closed.as_mut().poll(cx) }
    })
    .await;
}

fn shared_entry(view: &View, key: EndpointId) -> Option<(u64, VerifiedConn)> {
    let entry = view.shared.get(&key)?;
    Some((entry.id, entry.conn.upgrade().filter(|conn| conn.close_reason().is_none())?))
}

fn shared_conn(view: &View, key: EndpointId) -> Option<VerifiedConn> {
    shared_entry(view, key).map(|(_, conn)| conn)
}

fn insert_shared(view: &mut View, me: EndpointId, key: EndpointId, conn: &VerifiedConn, instance: [u8; 32]) {
    view.next_shared_id += 1;
    let policy = pair_policy(&view.state, &view.local.blocked, &view.local.seen_removed, me, key);
    view.shared.insert(key, Shared { id: view.next_shared_id, conn: conn.downgrade(), instance, policy });
}

impl View {
    pub(super) fn cut_lines(&mut self, me: EndpointId) {
        let (state, blocked, seen_removed) = (&self.state, &self.local.blocked, &self.local.seen_removed);
        let pair = |key| pair_policy(state, blocked, seen_removed, me, key);
        self.lines.retain_mut(|line| {
            let (Some(conn), Some(ended)) = (line.conn.upgrade(), line.ended.upgrade()) else { return false };
            let now = pair(conn.remote_id());
            let dir_ok = if line.outgoing { now.outgoing_allowed } else { now.incoming_allowed };
            if !dir_ok || line.policy.requires_cut(now) {
                ended.send_replace(true);
                conn.close(2u32.into(), b"network access changed");
                return false;
            }
            line.policy = now;
            conn.close_reason().is_none()
        });
        self.shared.retain(|key, shared| {
            let Some(conn) = shared.conn.upgrade() else { return false };
            let now = pair(*key);
            if (!now.outgoing_allowed && !now.incoming_allowed) || shared.policy.requires_cut(now) {
                conn.close(2u32.into(), b"network access changed");
                return false;
            }
            shared.policy = now;
            conn.close_reason().is_none()
        });
        self.sync_conns.retain(|key, conns| {
            let allowed = can_sync(state, blocked, seen_removed, me, *key);
            conns.retain(|weak| {
                let Some(conn) = weak.upgrade() else { return false };
                if !allowed {
                    conn.close(2u32.into(), b"network access changed");
                    return false;
                }
                conn.close_reason().is_none()
            });
            allowed && !conns.is_empty()
        });
    }
}

pub(super) fn close_reason_text(conn: &Connection) -> Option<String> {
    match conn.close_reason()? {
        iroh::endpoint::ConnectionError::ApplicationClosed(close) => {
            let text = String::from_utf8_lossy(&close.reason).trim().to_owned();
            (!text.is_empty()).then_some(text)
        }
        _ => None,
    }
}

impl Network {
    pub(super) fn bind_peer_core(
        &self,
        core: &Arc<Core>,
        peer_key: EndpointId,
        info: &crate::api::CoreInfo,
    ) -> Result<bool, String> {
        if info.id.is_empty() || info.id.len() > 128 || info.name.is_empty() || info.name.len() > 128 {
            return Err("invalid network peer core identity".into());
        }
        if info.id == core.info.id {
            return Err("network peer core identity matches this core".into());
        }
        let me = self.endpoint.id();
        let mut view = self.lock_view();
        if !view.trusts(me, peer_key, true) && !view.trusts(me, peer_key, false) {
            return Err("network access denied".into());
        }
        if view.peer_cores.get(&peer_key).is_some_and(|prev| prev.id != info.id) {
            return Err("network peer core identity changed".into());
        }
        if view.peer_cores.iter().any(|(&k, existing)| k != peer_key && existing.id == info.id) {
            return Err("network core identity already claimed by another member".into());
        }
        let changed = view.peer_cores.get(&peer_key) != Some(info);
        let mut st = core.lock();
        if let Some(ssh) = st.machines.iter().find(|m| !super::is_network_machine(m) && m.id == info.id) {
            let member_name = view.local.display_name_for(&view.state, peer_key);
            let reason = format!(
                "network member {member_name} shares a core with SSH machine {}; run `hc machine rm --ssh {}` to switch",
                ssh.name, ssh.name
            );
            if changed {
                // Keep the verified identity so reconciliation can hide the herd row while SSH owns the route.
                view.peer_cores.insert(peer_key, info.clone());
                drop(st);
                self.reconcile(core, view);
            }
            return Err(reason);
        }
        if crate::remote::ssh_peer_claims(&st, &info.id) {
            return Err("network core identity collides with an SSH peer".into());
        }
        let target = format!("{}{peer_key}", super::TARGET);
        if st.machines.iter().any(|m| m.target != target && m.id == info.id) {
            return Err("network core identity already claimed by another machine".into());
        }
        if changed {
            view.peer_cores.insert(peer_key, info.clone());
        }
        let mut machine_changed = false;
        if let Some(saved) = st.machines.iter_mut().find(|saved| saved.target == target) {
            if saved.host != info.name {
                saved.host.clone_from(&info.name);
                machine_changed = true;
            }
            if saved.id != info.id {
                let old_id = saved.id.clone();
                saved.id = info.id.clone();
                super::migrate_machine_id(&mut st, &old_id, &info.id);
                machine_changed = true;
            }
        }
        drop(st);
        drop(view);
        if changed || machine_changed {
            core.changed.notify_waiters();
        }
        Ok(changed)
    }

    pub(crate) fn match_member(&self, query: &str) -> Result<Option<EndpointId>, String> {
        let view = self.lock_view();
        match view.local.resolve_member(&view.state, query) {
            Ok(key) => Ok(Some(key)),
            Err(msg) if msg.starts_with("unknown member ") => Ok(None),
            Err(msg) => Err(msg),
        }
    }

    pub(super) fn keep(self: &Arc<Self>, conn: VerifiedConn, outgoing: bool) -> io::Result<Peer> {
        let mut view = self.lock_view();
        let (me, key) = (self.endpoint.id(), conn.remote_id());
        if !view.trusts(me, key, outgoing) {
            return Err(error("network access denied"));
        }
        let policy = pair_policy(&view.state, &view.local.blocked, &view.local.seen_removed, me, key);
        let ended = Arc::new(watch::channel(false).0);
        view.lines.retain(|line| line.ended.strong_count() != 0);
        view.lines.push(Line { conn: conn.downgrade(), outgoing, policy, ended: Arc::downgrade(&ended) });
        Ok(Peer {
            session: None,
            conn,
            network: self.clone(),
            outgoing,
            incoming_allowed_at_admission: policy.incoming_allowed,
            expires_at: policy.expires_at,
            ended,
        })
    }

    /// Returns `None` when the peer already has a better connection to this core.
    pub(super) async fn share(
        &self,
        core: &Core,
        conn: &Connection,
        outgoing: bool,
    ) -> io::Result<Option<VerifiedConn>> {
        let denied = |msg: String| io::Error::new(io::ErrorKind::PermissionDenied, msg);
        let (me, key) = (self.endpoint.id(), conn.remote_id());
        if !self.lock_view().trusts(me, key, outgoing) {
            conn.close(2u32.into(), b"network access ended");
            return Err(denied("network access denied".into()));
        }
        let (conn, instance) =
            match tokio::time::timeout(Duration::from_secs(5), self.exchange_instance(conn, outgoing)).await {
                Ok(Ok(verified)) => verified,
                _ => {
                    if let Some(reason) = close_reason_text(conn) {
                        return Err(denied(reason));
                    }
                    conn.close(1u32.into(), b"network shared connection handshake failed");
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "network shared connection handshake failed",
                    ));
                }
            };
        let mut view = self.lock_view();
        if !view.trusts(me, key, outgoing) {
            conn.close(2u32.into(), b"network access ended");
            return Err(denied("network access denied".into()));
        }
        if let Some(identity) = view.peer_cores.get(&key) {
            if identity.id == core.info.id {
                conn.close(2u32.into(), b"network core identity matches this core");
                return Err(denied("network core identity matches this core".into()));
            }
            let st = core.lock();
            if let Some(ssh_name) =
                st.machines.iter().find(|m| (m.via || !m.target.starts_with(super::TARGET)) && m.id == identity.id)
            {
                let member_name = view.local.display_name_for(&view.state, key);
                let reason = format!(
                    "network member {member_name} shares a core with SSH machine {} on {}; run `hc machine rm --ssh {}` on {} to switch",
                    ssh_name.name, core.info.name, ssh_name.name, core.info.name
                );
                conn.close(2u32.into(), reason.as_bytes());
                return Err(denied(reason));
            }
            if crate::remote::ssh_peer_claims(&st, &identity.id) {
                conn.close(2u32.into(), b"network core identity collides with an SSH peer");
                return Err(denied("network core identity collides with an SSH peer".into()));
            }
        }
        if let Some(previous) = shared_conn(&view, key) {
            // Both sides use the same tie-break if simultaneous dials cross.
            if view.shared[&key].instance == instance && previous.side() != conn.side() && (me < key) != outgoing {
                conn.close(0u32.into(), b"network peer already connected");
                return Ok(None);
            }
            previous.close(0u32.into(), b"network peer connected on its other line");
        }
        insert_shared(&mut view, me, key, &conn, instance);
        self.link_changed.notify_waiters();
        net::log_paths(Connection::clone(&conn), key);
        Ok(Some(conn))
    }

    /// Each side sends its instance and identity proof, the dialer first.
    async fn exchange_instance(&self, conn: &Connection, outgoing: bool) -> io::Result<(VerifiedConn, [u8; 32])> {
        let key = conn.remote_id();
        let peer = self.lock_view().state.identity(key).ok_or_else(|| error("unknown network peer"))?;
        let handshake = Handshake::new(conn, self.endpoint.id(), self.network_id, Purpose::SharedCore)?;
        let hello = [self.instance.as_slice(), &handshake.prove(&self.identity).to_bytes()].concat();
        let (mut tx, mut rx) = if outgoing { conn.open_bi().await } else { conn.accept_bi().await }.map_err(error)?;
        if outgoing {
            tx.write_all(&hello).await.map_err(error)?;
        }
        let (mut instance, mut proof) = ([0; 32], [0; HybridSignature::LEN]);
        rx.read_exact(&mut instance).await.map_err(error)?;
        rx.read_exact(&mut proof).await.map_err(error)?;
        let conn = handshake.verify(&peer, &HybridSignature::from_bytes(&proof))?;
        if !outgoing {
            tx.write_all(&hello).await.map_err(error)?;
        }
        tx.finish().map_err(error)?;
        Ok((conn, instance))
    }

    pub(super) async fn wait_for_shared_conn(&self, key: EndpointId, skip_id: Option<u64>) -> io::Result<VerifiedConn> {
        let me = self.endpoint.id();
        loop {
            let changed = self.link_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let view = self.lock_view();
                if !view.trusts(me, key, true) {
                    return Err(io::Error::new(io::ErrorKind::PermissionDenied, "network access denied"));
                }
                if let Some((id, conn)) = shared_entry(&view, key)
                    && Some(id) != skip_id
                {
                    return Ok(conn);
                }
            }
            changed.await;
        }
    }

    pub(crate) fn peer_link_token(&self, target: &str) -> (Option<u64>, u64) {
        let Some(key) = super::peer_key(target) else {
            return (None, 0);
        };
        let view = self.lock_view();
        (shared_entry(&view, key).map(|(id, _)| id), view.peer_wake.get(&key).copied().unwrap_or(0))
    }

    pub async fn wait_for_peer_link(&self, target: &str, since: (Option<u64>, u64)) {
        let Some(key) = super::peer_key(target) else {
            std::future::pending::<()>().await;
            return;
        };
        let me = self.endpoint.id();
        let (current_shared, current_wake) = since;
        loop {
            let changed = self.link_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let ready = {
                let view = self.lock_view();
                if !view.trusts(me, key, true) {
                    None
                } else {
                    Some(
                        shared_entry(&view, key).is_some_and(|(id, _)| Some(id) != current_shared)
                            || view.peer_wake.get(&key).copied().unwrap_or(0) != current_wake,
                    )
                }
            };
            match ready {
                None => {
                    std::future::pending::<()>().await;
                    return;
                }
                Some(true) => return,
                Some(false) => changed.await,
            }
        }
    }

    pub(super) async fn connect_peer(
        self: &Arc<Self>,
        core: &Arc<Core>,
        address: EndpointAddr,
    ) -> io::Result<VerifiedConn> {
        let (me, key) = (self.endpoint.id(), address.id);
        let prefer_until = tokio::time::Instant::now() + Duration::from_millis(500);
        loop {
            // Register the waiter before reading the view so notify_waiters covers changes before its first poll.
            let changed = self.link_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let wait = {
                let view = self.lock_view();
                if !view.trusts(me, key, true) {
                    return Err(io::Error::new(io::ErrorKind::PermissionDenied, "network access denied"));
                }
                if let Some(conn) = shared_conn(&view, key) {
                    return Ok(conn);
                }
                me > key && view.trusts(me, key, false)
            };
            if wait && tokio::time::Instant::now() < prefer_until {
                // Give the other core the first dial when both sides can do it.
                let _ = tokio::time::timeout_at(prefer_until, changed).await;
                continue;
            }
            let conn = tokio::select! {
                res = self.wait_for_shared_conn(key, None) => return res,
                res = self.endpoint.connect(address.clone(), SHARED_CORE_ALPN) => res.map_err(io::Error::other)?,
            };
            if let Some(conn) = self.share(core, &conn, true).await? {
                tokio::spawn(self.clone().serve_shared(core.clone(), conn.clone()));
                if self.lock_view().can_sync_peer(me, key) {
                    let (net, c) = (self.clone(), core.clone());
                    tokio::spawn(async move { net.sync_peer(&c, key, true).await });
                }
                return Ok(conn);
            }
        }
    }
}

#[cfg(test)]
mod tests;
