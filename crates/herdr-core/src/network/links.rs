use super::chain::{self, NetworkState};
use super::net::{self, SHARED_CORE_ALPN, error};
use super::{Network, View};
use crate::runtime::Core;
use iroh::endpoint::{Connection, WeakConnectionHandle};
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
    conn: WeakConnectionHandle,
    outgoing: bool,
    policy: PairPolicy,
    ended: Weak<watch::Sender<bool>>,
}

pub(super) struct Shared {
    id: u64,
    conn: WeakConnectionHandle,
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
    pub(super) conn: Connection,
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

fn shared_entry(view: &View, key: EndpointId) -> Option<(u64, Connection)> {
    let entry = view.shared.get(&key)?;
    Some((entry.id, entry.conn.upgrade().filter(|conn| conn.close_reason().is_none())?))
}

fn shared_conn(view: &View, key: EndpointId) -> Option<Connection> {
    shared_entry(view, key).map(|(_, conn)| conn)
}

fn insert_shared(view: &mut View, me: EndpointId, key: EndpointId, conn: &Connection, instance: [u8; 32]) {
    view.next_shared_id += 1;
    let policy = pair_policy(&view.state, &view.local.blocked, &view.local.seen_removed, me, key);
    view.shared.insert(key, Shared { id: view.next_shared_id, conn: conn.weak_handle(), instance, policy });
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

    pub(super) fn keep(self: &Arc<Self>, conn: Connection, outgoing: bool) -> io::Result<Peer> {
        let mut view = self.lock_view();
        let (me, key) = (self.endpoint.id(), conn.remote_id());
        if !view.trusts(me, key, outgoing) {
            return Err(error("network access denied"));
        }
        let policy = pair_policy(&view.state, &view.local.blocked, &view.local.seen_removed, me, key);
        let ended = Arc::new(watch::channel(false).0);
        view.lines.retain(|line| line.ended.strong_count() != 0);
        view.lines.push(Line { conn: conn.weak_handle(), outgoing, policy, ended: Arc::downgrade(&ended) });
        Ok(Peer {
            conn,
            network: self.clone(),
            outgoing,
            incoming_allowed_at_admission: policy.incoming_allowed,
            expires_at: policy.expires_at,
            ended,
        })
    }

    pub(super) async fn share(&self, core: &Core, conn: &Connection, outgoing: bool) -> io::Result<bool> {
        let denied = |msg: String| io::Error::new(io::ErrorKind::PermissionDenied, msg);
        let (me, key) = (self.endpoint.id(), conn.remote_id());
        if !self.lock_view().trusts(me, key, outgoing) {
            conn.close(2u32.into(), b"network access ended");
            return Err(denied("network access denied".into()));
        }
        let instance = match tokio::time::timeout(Duration::from_secs(5), self.exchange_instance(conn, outgoing)).await
        {
            Ok(Ok(instance)) => instance,
            _ => {
                if let Some(reason) = close_reason_text(conn) {
                    return Err(denied(reason));
                }
                conn.close(1u32.into(), b"network shared connection handshake failed");
                return Err(io::Error::new(io::ErrorKind::InvalidData, "network shared connection handshake failed"));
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
                return Ok(false);
            }
            previous.close(0u32.into(), b"network peer connected on its other line");
        }
        insert_shared(&mut view, me, key, conn, instance);
        self.link_changed.notify_waiters();
        net::log_paths(conn.clone(), key);
        Ok(true)
    }

    async fn exchange_instance(&self, conn: &Connection, outgoing: bool) -> io::Result<[u8; 32]> {
        let (mut tx, mut rx) = if outgoing { conn.open_bi().await } else { conn.accept_bi().await }.map_err(error)?;
        tx.write_all(&self.instance).await.map_err(error)?;
        tx.finish().map_err(error)?;
        let mut instance = [0; 32];
        rx.read_exact(&mut instance).await.map_err(error)?;
        Ok(instance)
    }

    pub(super) async fn wait_for_shared_conn(&self, key: EndpointId, skip_id: Option<u64>) -> io::Result<Connection> {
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
    ) -> io::Result<Connection> {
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
            if self.share(core, &conn, true).await? {
                tokio::spawn(self.clone().serve_shared(core.clone(), conn.clone()));
                if self.lock_view().can_sync_peer(me, key) {
                    let (net, c) = (self.clone(), core.clone());
                    tokio::spawn(async move { net.sync_peer(&c, key, true).await });
                }
                return Ok(conn);
            }
        }
    }

    pub(super) async fn serve_shared(self: Arc<Self>, core: Arc<Core>, conn: Connection) {
        let mut tasks = tokio::task::JoinSet::new();
        let mut previous: Option<Arc<watch::Sender<bool>>> = None;
        loop {
            tokio::select! {
                accepted = conn.accept_bi(), if tasks.len() < 2 => {
                    let Ok((tx, rx)) = accepted else { break };
                    if let Ok(peer) = self.keep(conn.clone(), false) {
                        if let Some(previous) = previous.replace(peer.ended.clone()) {
                            previous.send_replace(true);
                        }
                        let (network, core) = (self.clone(), core.clone());
                        tasks.spawn(async move { network.serve_stream(&core, &peer, rx, tx).await });
                    }
                }
                _ = tasks.join_next(), if !tasks.is_empty() => {}
            }
        }
        while tasks.join_next().await.is_some() {}
    }

    async fn serve_stream(
        &self,
        core: &Arc<Core>,
        peer: &Peer,
        rx: iroh::endpoint::RecvStream,
        tx: iroh::endpoint::SendStream,
    ) {
        let identity = self.lock_view().peer_cores.get(&peer.conn.remote_id()).cloned();
        let _ = crate::server::serve_network_peer(core.clone(), peer, identity.as_ref(), rx, tx).await;
    }
}

#[cfg(test)]
mod tests {
    use super::super::chain::{ChainEntry, Op, RelayEndpoint, Scope, sign_join_pop};
    use super::super::net::NET_SYNC_ALPN;
    use super::super::store::{LOCAL_NETWORK_VERSION, LocalNetwork, NetworkMode};
    use super::*;
    use iroh::SecretKey;
    use std::collections::BTreeMap;
    use std::net::{Ipv4Addr, SocketAddr};
    use std::sync::atomic::{AtomicU64, Ordering};

    fn test_state(
        founder: &SecretKey,
        peer: &SecretKey,
        inbound: Scope,
        outbound: Scope,
        expires_at: Option<u64>,
    ) -> (LocalNetwork, NetworkState) {
        let genesis = ChainEntry::sign_genesis(
            &Op::Genesis {
                version: 1,
                created_at: 1_700_000_000,
                founding_admin: founder.public(),
                relays: vec![RelayEndpoint { url: "https://relay.example".into(), qad_port: None, ca_sha256: None }],
                recovery_pubkey: None,
                salt: [9u8; 32],
            },
            founder,
        )
        .unwrap();
        let s0 = NetworkState::from_genesis(&genesis).unwrap();
        let add = ChainEntry::sign_next(
            s0.network_id,
            1,
            s0.head_hash,
            &Op::AddMember {
                key: peer.public(),
                core_id: None,
                admin: false,
                inbound,
                outbound,
                expires_at,
                pop_signature: sign_join_pop(s0.network_id, peer),
            },
            founder,
        )
        .unwrap();
        let s1 = s0.apply_entry(&add).unwrap();
        let local = LocalNetwork {
            version: LOCAL_NETWORK_VERSION,
            key: founder.to_bytes(),
            network_id: s1.network_id,
            mode: NetworkMode::SelfHosted { mirror_url: "https://relay.example".into(), ca_sha256: None },
            entries: vec![genesis, add],
            seen_removed: BTreeSet::new(),
            blocked: BTreeSet::new(),
            hidden: BTreeSet::new(),
            names: BTreeMap::new(),
            ticket: None,
            relay_cut: false,
            equivocation: None,
            self_name: Some("founder".into()),
        };
        (local, s1)
    }

    async fn loopback_endpoint(alpn: &'static [u8]) -> iroh::Endpoint {
        iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .secret_key(SecretKey::generate())
            .alpns(vec![alpn.to_vec()])
            .relay_mode(iroh::RelayMode::Disabled)
            .clear_address_lookup()
            .clear_ip_transports()
            .bind_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .unwrap()
            .bind()
            .await
            .unwrap()
    }

    #[test]
    fn pair_policy_requires_cut_on_narrowing_expiry_and_incoming_toggle() {
        let full = PairPolicy { outgoing_allowed: true, incoming_allowed: true, expires_at: None };
        let incoming_off = PairPolicy { outgoing_allowed: true, incoming_allowed: false, expires_at: None };
        let outgoing_off = PairPolicy { outgoing_allowed: false, incoming_allowed: true, expires_at: None };
        let denied = PairPolicy { outgoing_allowed: false, incoming_allowed: false, expires_at: None };
        let expiring = PairPolicy { expires_at: Some(2_000_000_000), ..full };
        let earlier = PairPolicy { expires_at: Some(1_900_000_000), ..full };
        let later = PairPolicy { expires_at: Some(2_100_000_000), ..full };

        assert!(full.requires_cut(incoming_off), "narrowing incoming cuts");
        assert!(incoming_off.requires_cut(full), "widening incoming cuts to refresh Peer::restricted");
        assert!(full.requires_cut(outgoing_off), "narrowing outgoing cuts");
        assert!(full.requires_cut(denied), "blocking or revoking cuts");
        assert!(full.requires_cut(expiring), "adding expiry cuts");
        assert!(expiring.requires_cut(earlier), "tightening expiry cuts");
        assert!(!outgoing_off.requires_cut(full), "widening outgoing alone keeps connection");
        assert!(!expiring.requires_cut(later), "extending expiry keeps connection");
        assert!(!expiring.requires_cut(full), "removing expiry keeps connection");
        assert!(!full.requires_cut(full), "unchanged policy keeps connection");
    }

    #[test]
    fn allowed_and_can_sync_enforce_scope_block_removed_and_expiry() {
        let founder = SecretKey::generate();
        let peer = SecretKey::generate();
        let (_, state) = test_state(&founder, &peer, Scope::Nobody, Scope::Nobody, None);
        let mut blocked = BTreeSet::new();
        let mut seen_removed = BTreeSet::new();

        // Scope::Nobody denies terminal access in both directions, while sync remains allowed.
        assert!(!allowed(&state, &blocked, &seen_removed, founder.public(), peer.public(), true));
        assert!(!allowed(&state, &blocked, &seen_removed, founder.public(), peer.public(), false));
        assert!(can_sync(&state, &blocked, &seen_removed, founder.public(), peer.public()));

        // Local block disables both terminal access and sync.
        let (_, open) = test_state(&founder, &peer, Scope::Everyone, Scope::Everyone, None);
        assert!(allowed(&open, &blocked, &seen_removed, founder.public(), peer.public(), true));
        blocked.insert(peer.public());
        assert!(!allowed(&open, &blocked, &seen_removed, founder.public(), peer.public(), true));
        assert!(!can_sync(&open, &blocked, &seen_removed, founder.public(), peer.public()));

        // Seen-removed disables both terminal access and sync.
        blocked.clear();
        seen_removed.insert(peer.public());
        assert!(!allowed(&open, &blocked, &seen_removed, founder.public(), peer.public(), true));
        assert!(!can_sync(&open, &blocked, &seen_removed, founder.public(), peer.public()));

        // Expired member fails both allowed and can_sync.
        seen_removed.clear();
        let (_, expired) = test_state(&founder, &peer, Scope::Everyone, Scope::Everyone, Some(1));
        assert!(!allowed(&expired, &blocked, &seen_removed, founder.public(), peer.public(), true));
        assert!(!can_sync(&expired, &blocked, &seen_removed, founder.public(), peer.public()));
    }

    #[tokio::test]
    async fn closed_future_fires_on_ended_conn_closed_and_expiry() {
        // 1. Fires when `ended` watch channel flips true.
        let (tx, rx) = watch::channel(false);
        let wait = tokio::spawn(closed_future(rx, std::future::pending(), None, || 100));
        tokio::task::yield_now().await;
        assert!(!wait.is_finished());
        tx.send_replace(true);
        tokio::time::timeout(Duration::from_secs(1), wait).await.unwrap().unwrap();

        // 2. Fires immediately when clock is already at or past expiry.
        let (_tx2, rx2) = watch::channel(false);
        let now = Arc::new(AtomicU64::new(500));
        let now_ref = now.clone();
        tokio::time::timeout(
            Duration::from_secs(1),
            closed_future(rx2, std::future::pending(), Some(500), move || now_ref.load(Ordering::Relaxed)),
        )
        .await
        .unwrap();

        // 3. Fires when `conn_closed` resolves.
        let (_tx3, rx3) = watch::channel(false);
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let wait3 = tokio::spawn(closed_future(
            rx3,
            async move {
                let _ = done_rx.await;
            },
            None,
            || 100,
        ));
        done_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(1), wait3).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn cut_lines_closes_lines_shared_and_sync_conns_on_policy_and_block() {
        let ep_a = loopback_endpoint(SHARED_CORE_ALPN).await;
        ep_a.set_alpns(vec![SHARED_CORE_ALPN.to_vec(), NET_SYNC_ALPN.to_vec()]);
        let ep_b = loopback_endpoint(SHARED_CORE_ALPN).await;
        ep_b.set_alpns(vec![SHARED_CORE_ALPN.to_vec(), NET_SYNC_ALPN.to_vec()]);

        let b_accept = ep_b.clone();
        let acceptor = tokio::spawn(async move {
            let mut conns = Vec::new();
            for _ in 0..3 {
                let Some(inc) = b_accept.accept().await else { break };
                conns.push(inc.await.unwrap());
            }
            conns
        });
        let b_addr = EndpointAddr::new(ep_b.id()).with_ip_addr(ep_b.bound_sockets()[0]);
        let shared = ep_a.connect(b_addr.clone(), SHARED_CORE_ALPN).await.unwrap();
        let sync1 = ep_a.connect(b_addr.clone(), NET_SYNC_ALPN).await.unwrap();
        let sync2 = ep_a.connect(b_addr, NET_SYNC_ALPN).await.unwrap();

        // Build state where both endpoints are live members with Everyone scopes.
        let founder = SecretKey::generate();
        let genesis = ChainEntry::sign_genesis(
            &Op::Genesis {
                version: 1,
                created_at: 1_700_000_000,
                founding_admin: founder.public(),
                relays: vec![RelayEndpoint { url: "https://relay.example".into(), qad_port: None, ca_sha256: None }],
                recovery_pubkey: None,
                salt: [3u8; 32],
            },
            &founder,
        )
        .unwrap();
        let mut state = NetworkState::from_genesis(&genesis).unwrap();
        for id in [ep_a.id(), ep_b.id()] {
            state.members.insert(
                id,
                chain::Member {
                    key: id,
                    core_id: None,
                    admin: false,
                    policy: chain::Policy { inbound: Scope::Everyone, outbound: Scope::Everyone, expires_at: None },
                },
            );
        }
        let local = LocalNetwork {
            version: LOCAL_NETWORK_VERSION,
            key: founder.to_bytes(),
            network_id: state.network_id,
            mode: NetworkMode::SelfHosted { mirror_url: "https://relay.example".into(), ca_sha256: None },
            entries: vec![genesis],
            seen_removed: BTreeSet::new(),
            blocked: BTreeSet::new(),
            hidden: BTreeSet::new(),
            names: BTreeMap::new(),
            ticket: None,
            relay_cut: false,
            equivocation: None,
            self_name: None,
        };
        let ended = Arc::new(watch::channel(false).0);
        let policy = pair_policy(&state, &local.blocked, &local.seen_removed, ep_a.id(), ep_b.id());
        let mut view = View {
            local,
            state,
            hints: BTreeMap::new(),
            peer_relays: BTreeMap::new(),
            peer_cores: BTreeMap::new(),
            lines: vec![Line { conn: shared.weak_handle(), outgoing: true, policy, ended: Arc::downgrade(&ended) }],
            shared: BTreeMap::new(),
            sync_conns: BTreeMap::from([(ep_b.id(), vec![sync1.weak_handle(), sync2.weak_handle()])]),
            peer_wake: BTreeMap::new(),
            next_shared_id: 0,
        };
        insert_shared(&mut view, ep_a.id(), ep_b.id(), &shared, [1u8; 32]);

        // Narrowing terminal scope cuts `lines` and `shared`, while keeping `sync_conns` alive.
        view.state.members.get_mut(&ep_b.id()).unwrap().policy.inbound = Scope::Nobody;
        view.cut_lines(ep_a.id());
        assert!(*ended.borrow());
        assert!(shared.close_reason().is_some());
        assert!(view.lines.is_empty());
        assert!(view.shared.is_empty());
        assert!(sync1.close_reason().is_none(), "sync connections must survive terminal scope narrowing");
        assert!(sync2.close_reason().is_none(), "sync connections must survive terminal scope narrowing");
        assert_eq!(view.sync_conns[&ep_b.id()].len(), 2);

        // Blocking the peer immediately cuts EVERY tracked sync connection.
        view.local.blocked.insert(ep_b.id());
        view.cut_lines(ep_a.id());
        assert!(sync1.close_reason().is_some(), "blocking must cut first sync connection");
        assert!(sync2.close_reason().is_some(), "blocking must cut second sync connection");
        assert!(view.sync_conns.is_empty());

        let _ = acceptor.await;
        ep_a.close().await;
        ep_b.close().await;
    }

    #[tokio::test]
    async fn remote_invite_rpc_allows_live_admin_and_denies_non_admin_and_demoted() {
        use tokio::io::{AsyncBufReadExt, BufReader};

        let host_key = SecretKey::generate();
        let host_ep = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .secret_key(host_key.clone())
            .clear_address_lookup()
            .alpns(vec![SHARED_CORE_ALPN.to_vec()])
            .bind_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .unwrap()
            .bind()
            .await
            .unwrap();
        let admin_ep = loopback_endpoint(SHARED_CORE_ALPN).await;
        let guest_ep = loopback_endpoint(SHARED_CORE_ALPN).await;
        let (admin_id, guest_id) = (admin_ep.id(), guest_ep.id());

        let genesis = ChainEntry::sign_genesis(
            &Op::Genesis {
                version: 1,
                created_at: 1_700_000_000,
                founding_admin: host_key.public(),
                relays: vec![RelayEndpoint {
                    url: "https://relay.example".into(),
                    qad_port: None,
                    ca_sha256: Some("aa".repeat(32)),
                }],
                recovery_pubkey: None,
                salt: [9u8; 32],
            },
            &host_key,
        )
        .unwrap();
        let mut state = NetworkState::from_genesis(&genesis).unwrap();
        for (id, admin) in [(admin_id, true), (guest_id, false)] {
            state.members.insert(
                id,
                chain::Member {
                    key: id,
                    core_id: None,
                    admin,
                    policy: chain::Policy { inbound: Scope::Everyone, outbound: Scope::Everyone, expires_at: None },
                },
            );
        }
        let local = LocalNetwork {
            version: LOCAL_NETWORK_VERSION,
            key: host_key.to_bytes(),
            network_id: state.network_id,
            mode: NetworkMode::SelfHosted {
                mirror_url: "https://relay.example".into(),
                ca_sha256: Some("aa".repeat(32)),
            },
            entries: vec![genesis],
            seen_removed: BTreeSet::new(),
            blocked: BTreeSet::new(),
            hidden: BTreeSet::new(),
            names: BTreeMap::new(),
            ticket: None,
            relay_cut: false,
            equivocation: None,
            self_name: Some("desktop".into()),
        };

        let tmp = crate::test_tmp().join(format!("hc-remote-invite-{}", crate::platform::random_hex()));
        std::fs::create_dir_all(&tmp).unwrap();
        let paths = crate::paths::Paths {
            socket: tmp.join("s.sock"),
            holder_socket: tmp.join("h.sock"),
            state: tmp.join("state"),
            config: tmp.join("config"),
        };
        let core = Core::start(paths, crate::api::CoreInfo { id: "1".repeat(32), name: "desktop".into() }).unwrap();
        let network = Arc::new(Network {
            network_id: local.network_id,
            secret_key: host_key,
            endpoint: host_ep.clone(),
            view: std::sync::Mutex::new(View {
                local,
                state,
                hints: BTreeMap::new(),
                peer_relays: BTreeMap::new(),
                peer_cores: BTreeMap::new(),
                lines: Vec::new(),
                shared: BTreeMap::new(),
                sync_conns: BTreeMap::new(),
                peer_wake: BTreeMap::new(),
                next_shared_id: 0,
            }),
            invites: Arc::new(std::sync::Mutex::new(BTreeMap::new())),
            writer_lock: tokio::sync::Mutex::new(()),
            link_changed: tokio::sync::Notify::new(),
            poll_now: tokio::sync::Notify::new(),
            sync_state: std::sync::Mutex::new(crate::network::SyncState::Connected),
            relay_migrating: std::sync::atomic::AtomicBool::new(false),
            instance: [7u8; 32],
        });
        *core.network.lock().unwrap() = Some(network.clone());

        let serve_ep = host_ep.clone();
        let serve_core = core.clone();
        let serve_net = network.clone();
        let server_task = tokio::spawn(async move {
            let mut tasks = tokio::task::JoinSet::new();
            for _ in 0..2 {
                let conn = serve_ep.accept().await.unwrap().await.unwrap();
                let (tx, rx) = conn.accept_bi().await.unwrap();
                let peer = Peer {
                    conn,
                    network: serve_net.clone(),
                    outgoing: false,
                    incoming_allowed_at_admission: true,
                    expires_at: None,
                    ended: Arc::new(watch::channel(false).0),
                };
                let c = serve_core.clone();
                tasks.spawn(async move {
                    let _ = crate::server::serve_network_peer(c, &peer, None, rx, tx).await;
                });
            }
            while tasks.join_next().await.is_some() {}
        });

        let host_addr = EndpointAddr::new(host_ep.id()).with_ip_addr(host_ep.bound_sockets()[0]);
        async fn open_rpc(
            ep: &iroh::Endpoint,
            host_addr: EndpointAddr,
        ) -> (iroh::endpoint::Connection, iroh::endpoint::SendStream, BufReader<iroh::endpoint::RecvStream>) {
            let conn = ep.connect(host_addr, SHARED_CORE_ALPN).await.unwrap();
            let (mut tx, rx) = conn.open_bi().await.unwrap();
            tx.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"hello\",\"params\":{\"framed\":true}}\n")
                .await
                .unwrap();
            let mut reader = BufReader::new(rx);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let hello: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(hello["result"]["framed"], true);
            (conn, tx, reader)
        }
        async fn rpc_call(
            tx: &mut iroh::endpoint::SendStream,
            reader: &mut BufReader<iroh::endpoint::RecvStream>,
            id: u64,
            method: &str,
            params: serde_json::Value,
        ) -> serde_json::Value {
            let req = serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
            tx.write_all(&crate::wire::encode(0, crate::wire::DATA, req.to_string().as_bytes())).await.unwrap();
            let (_, _, payload) = crate::wire::read_frame(reader).await.unwrap().unwrap();
            serde_json::from_slice::<serde_json::Value>(&payload).unwrap()
        }

        let (admin_conn, mut admin_tx, mut admin_rx) = open_rpc(&admin_ep, host_addr.clone()).await;
        let (guest_conn, mut guest_tx, mut guest_rx) = open_rpc(&guest_ep, host_addr).await;

        // 1. Live admin peer can create and cancel its own invites, but cannot cancel host-local invites.
        let host_local = network
            .create_invite_rpc(
                crate::api::NetworkInviteCreateParams {
                    admin: Some(false),
                    inbound: None,
                    outbound: None,
                    ttl: Some("1h".into()),
                    hidden: false,
                },
                None,
            )
            .await
            .unwrap();
        let created = rpc_call(
            &mut admin_tx,
            &mut admin_rx,
            1,
            "network.invite.create",
            serde_json::json!({"admin": false, "outbound": host_ep.id().to_string(), "ttl": "1h"}),
        )
        .await;
        assert!(created["result"]["token"].as_str().unwrap().starts_with("herdr-invite/2:"));
        let created_id = created["result"]["id"].as_str().unwrap();
        assert_eq!(network.list_invites(None).len(), 2);

        // Remote invite list is scoped to the calling admin's own invites and omits joined until admitted.
        let remote_list =
            rpc_call(&mut admin_tx, &mut admin_rx, 11, "network.invite.list", serde_json::json!({})).await;
        let remote_invites = remote_list["result"]["invites"].as_array().unwrap();
        assert_eq!(remote_invites.len(), 1);
        assert_eq!(remote_invites[0]["id"], created_id);
        assert!(remote_invites[0].get("joined").is_none());

        // Once the invite admits a member, remote invite list reports the exact joined key.
        network.invites.lock().unwrap().get_mut(created_id).unwrap().joined_by = Some(guest_id);
        let remote_list2 =
            rpc_call(&mut admin_tx, &mut admin_rx, 12, "network.invite.list", serde_json::json!({})).await;
        assert_eq!(remote_list2["result"]["invites"][0]["joined"], guest_id.to_string());

        // Remote cancel with no id only removes the caller's invites, never the host's own invite.
        let cancelled = rpc_call(&mut admin_tx, &mut admin_rx, 2, "network.invite.cancel", serde_json::json!({})).await;
        assert_eq!(cancelled["result"]["cancelled"], 1);
        assert_eq!(network.list_invites(None).len(), 1);
        assert_eq!(network.list_invites(None)[0].id, host_local.id);

        // Remote cancel targeting the host-local invite id is also a no-op.
        let cancel_host = rpc_call(
            &mut admin_tx,
            &mut admin_rx,
            3,
            "network.invite.cancel",
            serde_json::json!({"id": host_local.id}),
        )
        .await;
        assert_eq!(cancel_host["result"]["cancelled"], 0);
        assert_eq!(network.list_invites(None).len(), 1);

        // 2. Other network.* methods remain denied even for a live admin peer.
        let leave = rpc_call(&mut admin_tx, &mut admin_rx, 5, "network.leave", serde_json::json!({})).await;
        assert_eq!(leave["error"]["data"]["kind"], "denied");

        // 3. Non-admin peer (even with Everyone scope) is denied invite create/list/cancel.
        let guest_create =
            rpc_call(&mut guest_tx, &mut guest_rx, 6, "network.invite.create", serde_json::json!({})).await;
        assert_eq!(guest_create["error"]["data"]["kind"], "denied");
        let guest_list = rpc_call(&mut guest_tx, &mut guest_rx, 13, "network.invite.list", serde_json::json!({})).await;
        assert_eq!(guest_list["error"]["data"]["kind"], "denied");
        let guest_cancel =
            rpc_call(&mut guest_tx, &mut guest_rx, 7, "network.invite.cancel", serde_json::json!({})).await;
        assert_eq!(guest_cancel["error"]["data"]["kind"], "denied");

        // 4. Demoting the admin invalidates its previously-minted invite at redemption AND denies new creates.
        let created2 =
            rpc_call(&mut admin_tx, &mut admin_rx, 8, "network.invite.create", serde_json::json!({"admin": true}))
                .await;
        let invite2_id = created2["result"]["id"].as_str().unwrap();
        let decoded = chain::Invite::decode(created2["result"]["token"].as_str().unwrap()).unwrap();
        let joiner = SecretKey::generate();
        let pop = sign_join_pop(network.network_id, &joiner);

        network.lock_view().state.members.get_mut(&admin_id).unwrap().admin = false;
        let redeem_err = network
            .handle_join_request(&core, joiner.public(), decoded.join_token, None, None, pop)
            .await
            .err()
            .expect("demoted admin invite must be rejected");
        assert!(redeem_err.contains("no longer an active admin"), "unexpected err: {redeem_err}");
        assert!(!network.list_invites(None).iter().any(|i| i.id == invite2_id));

        let demoted = rpc_call(&mut admin_tx, &mut admin_rx, 9, "network.invite.create", serde_json::json!({})).await;
        assert_eq!(demoted["error"]["data"]["kind"], "denied");

        drop((admin_tx, admin_rx, guest_tx, guest_rx));
        admin_conn.close(0u32.into(), b"done");
        guest_conn.close(0u32.into(), b"done");
        let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
        admin_ep.close().await;
        guest_ep.close().await;
        host_ep.close().await;
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
