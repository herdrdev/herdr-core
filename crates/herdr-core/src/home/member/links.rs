use super::{Home, View, allowed};
use crate::home::net::{self, CORE_ALPN, SHARED_CORE_ALPN, error};
use crate::runtime::Core;
use iroh::endpoint::{Connection, WeakConnectionHandle};
use iroh::{EndpointAddr, EndpointId};
use std::io;
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::watch;

/// Effective permissions for one local/remote member pair at connection admission.
/// Any narrowing (or outbound-restriction flip) closes the pair's shared connection so
/// in-flight calls cancel and any still-allowed direction reconnects under the new policy.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct PairPolicy {
    outgoing_allowed: bool,
    incoming_allowed: bool,
    remote_outbound_off: bool,
    expires_at: Option<u64>,
}

impl PairPolicy {
    fn requires_cut(self, next: Self) -> bool {
        let expiry_tightened = match (self.expires_at, next.expires_at) {
            (None, Some(_)) => true,
            (Some(a), Some(b)) => b < a,
            _ => false,
        };
        (self.outgoing_allowed && !next.outgoing_allowed)
            || (self.incoming_allowed && !next.incoming_allowed)
            || (self.remote_outbound_off != next.remote_outbound_off)
            || expiry_tightened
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

#[derive(Clone)]
pub(crate) struct Peer {
    pub(super) conn: Connection,
    home: Arc<Home>,
    outgoing: bool,
    remote_outbound_off: bool,
    expires_at: Option<u64>,
    ended: Arc<watch::Sender<bool>>,
}

impl Peer {
    pub fn is_ended(&self) -> bool {
        *self.ended.borrow()
            || self.conn.close_reason().is_some()
            || self.expires_at.is_some_and(|exp| crate::home::book::clock() >= exp)
    }

    pub fn trusted(&self) -> bool {
        let view = self.home.lock_view();
        !self.is_ended() && view.trusts(self.home.endpoint.id(), self.conn.remote_id(), self.outgoing)
    }

    /// Outbound restriction recorded when this peer line was admitted. Toggling
    /// `outbound_off` in either direction closes the connection and reconnects
    /// under the updated value.
    pub fn remote_outbound_off(&self) -> bool {
        self.remote_outbound_off
    }

    pub fn grant_key(&self) -> String {
        format!("home:{}:{}", self.home.addr.key, self.conn.remote_id())
    }

    pub fn while_trusted<T>(&self, work: impl FnOnce() -> T) -> Option<T> {
        let view = self.home.lock_view();
        (!self.is_ended() && view.trusts(self.home.endpoint.id(), self.conn.remote_id(), self.outgoing)).then(work)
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
                crate::home::book::clock,
            )
            .await;
        }
    }

    pub fn finish(&self) {
        self.ended.send_replace(true);
        if self.conn.alpn() == CORE_ALPN {
            self.conn.close(0u32.into(), b"Home line closed");
        }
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

fn pair_policy(
    book: &super::Book,
    blocked: &std::collections::BTreeSet<EndpointId>,
    seen_removed: &std::collections::BTreeSet<EndpointId>,
    me: EndpointId,
    key: EndpointId,
) -> PairPolicy {
    let pair_expiry =
        [me, key].into_iter().filter_map(|id| book.members.get(&id).and_then(|m| m.policy.expires_at)).min();
    PairPolicy {
        outgoing_allowed: allowed(book, blocked, seen_removed, me, key, true),
        incoming_allowed: allowed(book, blocked, seen_removed, me, key, false),
        remote_outbound_off: book.members.get(&key).is_none_or(|m| m.policy.outbound_off),
        expires_at: pair_expiry,
    }
}

impl View {
    fn shared_peer(&self, me: EndpointId, key: EndpointId) -> bool {
        [me, key].into_iter().all(|key| self.book.members.get(&key).is_some_and(|m| m.core.is_some()))
    }

    fn shared_conn(&self, key: EndpointId) -> Option<Connection> {
        self.shared_entry(key).map(|(_, conn)| conn)
    }

    fn shared_entry(&self, key: EndpointId) -> Option<(u64, Connection)> {
        let entry = self.shared.get(&key)?;
        Some((entry.id, entry.conn.upgrade().filter(|conn| conn.close_reason().is_none())?))
    }

    fn insert_shared(&mut self, me: EndpointId, key: EndpointId, conn: &Connection, instance: [u8; 32]) {
        self.next_shared_id += 1;
        let policy = pair_policy(&self.book, &self.blocked, &self.seen_removed, me, key);
        self.shared.insert(key, Shared { id: self.next_shared_id, conn: conn.weak_handle(), instance, policy });
    }

    pub(super) fn cut_lines(&mut self, me: EndpointId) {
        let (book, blocked, seen_removed) = (&self.book, &self.blocked, &self.seen_removed);
        let pair = |key| pair_policy(book, blocked, seen_removed, me, key);
        self.lines.retain_mut(|line| {
            let (Some(conn), Some(ended)) = (line.conn.upgrade(), line.ended.upgrade()) else { return false };
            let now = pair(conn.remote_id());
            let dir_ok = if line.outgoing { now.outgoing_allowed } else { now.incoming_allowed };
            if !dir_ok || line.policy.requires_cut(now) {
                ended.send_replace(true);
                conn.close(2u32.into(), b"Home access changed");
                return false;
            }
            line.policy = now;
            conn.close_reason().is_none()
        });
        self.shared.retain(|key, shared| {
            let Some(conn) = shared.conn.upgrade() else { return false };
            let now = pair(*key);
            if (!now.outgoing_allowed && !now.incoming_allowed) || shared.policy.requires_cut(now) {
                conn.close(2u32.into(), b"Home access changed");
                return false;
            }
            shared.policy = now;
            conn.close_reason().is_none()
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

impl Home {
    pub(super) fn keep(self: &Arc<Self>, conn: Connection, outgoing: bool) -> io::Result<Peer> {
        let mut view = self.lock_view();
        if conn.alpn() == CORE_ALPN && view.shared_peer(self.endpoint.id(), conn.remote_id()) {
            conn.close(1u32.into(), b"Home cores use the shared protocol");
            return Err(error("Home cores use the shared protocol"));
        }
        if !view.trusts(self.endpoint.id(), conn.remote_id(), outgoing) {
            if conn.alpn() == CORE_ALPN {
                conn.close(2u32.into(), b"Home access ended");
            }
            return Err(error("Home access denied"));
        }
        let policy = pair_policy(&view.book, &view.blocked, &view.seen_removed, self.endpoint.id(), conn.remote_id());
        let ended = Arc::new(watch::channel(false).0);
        view.lines.retain(|line| line.ended.strong_count() != 0);
        view.lines.push(Line { conn: conn.weak_handle(), outgoing, policy, ended: Arc::downgrade(&ended) });
        Ok(Peer {
            conn,
            home: self.clone(),
            outgoing,
            remote_outbound_off: policy.remote_outbound_off,
            expires_at: policy.expires_at,
            ended,
        })
    }

    pub(super) async fn share(&self, core: &Core, conn: &Connection, outgoing: bool) -> io::Result<bool> {
        let denied = |msg: String| io::Error::new(io::ErrorKind::PermissionDenied, msg);
        let (me, key) = (self.endpoint.id(), conn.remote_id());
        let allowed = |view: &View| view.shared_peer(me, key) && view.trusts(me, key, outgoing);
        if !allowed(&self.lock_view()) {
            conn.close(2u32.into(), b"Home access ended");
            return Err(denied("Home access denied".into()));
        }
        let instance = match tokio::time::timeout(Duration::from_secs(5), self.exchange_instance(conn, outgoing)).await
        {
            Ok(Ok(instance)) => instance,
            _ => {
                if let Some(reason) = close_reason_text(conn) {
                    return Err(denied(reason));
                }
                conn.close(1u32.into(), b"Home shared connection handshake failed");
                return Err(io::Error::new(io::ErrorKind::InvalidData, "Home shared connection handshake failed"));
            }
        };
        let mut view = self.lock_view();
        if !allowed(&view) {
            conn.close(2u32.into(), b"Home access ended");
            return Err(denied("Home access denied".into()));
        }
        let member = &view.book.members[&key];
        let identity = member.core.as_ref().expect("shared peer has a core");
        if let Some(ssh_name) = super::colliding_ssh_machine(core, &identity.id) {
            let reason = format!(
                "Home member {} shares a core with SSH machine {ssh_name} on {}; run `hc machine rm {ssh_name}` on {} to switch to Home",
                member.name, core.info.name, core.info.name
            );
            conn.close(2u32.into(), reason.as_bytes());
            return Err(denied(reason));
        }
        if identity.id == core.info.id {
            conn.close(2u32.into(), b"Home core identity matches this core");
            return Err(denied("Home core identity matches this core".into()));
        }
        let st = core.lock();
        if crate::remote::ssh_peer_claims(&st, &identity.id) {
            conn.close(2u32.into(), b"Home core identity collides with an SSH peer");
            return Err(denied("Home core identity collides with an SSH peer".into()));
        }
        drop(st);
        if let Some(previous) = view.shared_conn(key) {
            // Both sides use the same tie-break if their permission updates cross.
            if view.shared[&key].instance == instance && previous.side() != conn.side() && (me < key) != outgoing {
                conn.close(0u32.into(), b"Home peer already connected");
                return Ok(false);
            }
            previous.close(0u32.into(), b"Home peer connected on its other line");
        }
        view.insert_shared(me, key, conn, instance);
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
                    return Err(io::Error::new(io::ErrorKind::PermissionDenied, "Home access denied"));
                }
                if let Some((id, conn)) = view.shared_entry(key)
                    && Some(id) != skip_id
                {
                    return Ok(conn);
                }
            }
            changed.await;
        }
    }

    pub async fn wait_for_peer_link(&self, target: &str) {
        let Ok(key) = target.strip_prefix(super::TARGET).unwrap_or_default().parse::<EndpointId>() else {
            std::future::pending::<()>().await;
            return;
        };
        let current = self.lock_view().shared_entry(key).map(|(id, _)| id);
        if self.wait_for_shared_conn(key, current).await.is_err() {
            std::future::pending::<()>().await;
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
                    return Err(io::Error::new(io::ErrorKind::PermissionDenied, "Home access denied"));
                }
                if let Some(conn) = view.shared_conn(key) {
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
                return Ok(conn);
            }
        }
    }

    pub(super) async fn serve_legacy(self: Arc<Self>, core: Arc<Core>, peer: Peer) {
        if let Ok(Ok((tx, rx))) = tokio::time::timeout(Duration::from_secs(5), peer.conn.accept_bi()).await {
            self.serve_stream(&core, &peer, rx, tx).await;
        }
        peer.finish();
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
                        let (home, core) = (self.clone(), core.clone());
                        tasks.spawn(async move { home.serve_stream(&core, &peer, rx, tx).await });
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
        let member = self.lock_view().book.members.get(&peer.conn.remote_id()).cloned();
        if let Some(member) = member {
            let _ = crate::server::serve_home_peer(core.clone(), peer, member.core.as_ref(), rx, tx).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::CoreInfo;
    use crate::home::book::{Book, HomeAddr, Member, Policy, Server};
    use iroh::SecretKey;
    use std::collections::BTreeMap;
    use std::net::{Ipv4Addr, SocketAddr};
    use std::sync::Mutex;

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

    #[tokio::test]
    async fn member_accept_capacity_is_released_after_admission() {
        let server = loopback_endpoint(CORE_ALPN).await;
        server.set_alpns(vec![CORE_ALPN.to_vec(), SHARED_CORE_ALPN.to_vec()]);
        let client = loopback_endpoint(CORE_ALPN).await;
        let member = loopback_endpoint(SHARED_CORE_ALPN).await;
        let address = EndpointAddr::new(server.id()).with_ip_addr(server.bound_sockets()[0]);
        let core_info = |name: &str| CoreInfo { id: format!("{name:0<32}"), name: name.into() };
        let members = [
            (server.id(), "server", Some(core_info("server"))),
            (client.id(), "client", None),
            (member.id(), "member", Some(core_info("member"))),
        ]
        .into_iter()
        .map(|(key, name, core)| (key, Member { key, name: name.into(), core, policy: Policy::default() }))
        .collect();
        let home = Arc::new(Home {
            addr: HomeAddr {
                key: server.id(),
                server: Server { host: "127.0.0.1".into(), port: 1 },
                known: Vec::new(),
                qad: None,
                ca_sha256: [0; 32],
                relay_off: true,
            },
            endpoint: server.clone(),
            view: Mutex::new(View { book: Book { members, ..Book::default() }, ..View::default() }),
            link_changed: Default::default(),
            control: Default::default(),
            instance: [1; 32],
        });
        let dir = crate::test_tmp().join(format!("hc-member-accept-{}", crate::platform::random_hex()));
        let paths = crate::paths::Paths {
            socket: dir.join("core.sock"),
            holder_socket: dir.join("holder.sock"),
            state: dir.join("state"),
            config: dir.join("config.toml"),
        };
        paths.create_dirs().unwrap();
        let core = Core::start(paths, core_info("server")).unwrap();
        let accept = tokio::spawn(home.accept(core, 1));
        let result = tokio::time::timeout(Duration::from_secs(10), async {
            use iroh::endpoint::{ConnectingError, ConnectionError, TransportErrorCode};
            use tokio::io::AsyncBufReadExt;

            let established = client.connect(address.clone(), CORE_ALPN).await.unwrap();
            let (mut tx, rx) = established.open_bi().await.unwrap();
            tx.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"hello\",\"params\":{\"framed\":true}}\n")
                .await
                .unwrap();
            let mut reply = String::new();
            tokio::io::BufReader::new(rx).read_line(&mut reply).await.unwrap();
            assert!(serde_json::from_str::<serde_json::Value>(&reply).unwrap()["result"].is_object());

            let pending = member
                .connect(address.clone(), SHARED_CORE_ALPN)
                .await
                .expect("an established client must leave a slot for another member");
            let (mut instance, mut received) = pending.open_bi().await.unwrap();
            instance.write_all(&[2]).await.unwrap();
            let mut server_instance = [0; 32];
            received.read_exact(&mut server_instance).await.unwrap();
            assert_eq!(server_instance, [1; 32]);
            let refused =
                client.connect_with_opts(address, CORE_ALPN, Default::default()).await.unwrap().await.unwrap_err();
            assert!(matches!(refused, ConnectingError::ConnectionError {
                source: ConnectionError::ConnectionClosed(close),
                ..
            } if close.error_code == TransportErrorCode::CONNECTION_REFUSED));

            instance.write_all(&[2; 31]).await.unwrap();
            instance.finish().unwrap();
            assert!(established.close_reason().is_none());
        })
        .await;
        server.close().await;
        accept.await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        result.expect("member admission must finish within the test deadline");
    }

    #[tokio::test]
    async fn wait_for_peer_link_ignores_existing_shared_conn_and_wakes_on_new_one() {
        let a = loopback_endpoint(SHARED_CORE_ALPN).await;
        let b = loopback_endpoint(SHARED_CORE_ALPN).await;
        let b_accept = b.clone();
        let acceptor = tokio::spawn(async move {
            let mut conns = Vec::new();
            for _ in 0..2 {
                let Some(inc) = b_accept.accept().await else { break };
                conns.push(inc.await.unwrap());
            }
            conns
        });
        let mut b_addr = EndpointAddr::new(b.id());
        for addr in b.bound_sockets() {
            b_addr = b_addr.with_ip_addr(addr);
        }
        let conn1 = a.connect(b_addr.clone(), SHARED_CORE_ALPN).await.unwrap();
        let mut members = BTreeMap::new();
        members.insert(
            a.id(),
            Member {
                key: a.id(),
                name: "a".into(),
                core: Some(CoreInfo { id: "core-a".into(), name: "a".into() }),
                policy: Policy::default(),
            },
        );
        members.insert(
            b.id(),
            Member {
                key: b.id(),
                name: "b".into(),
                core: Some(CoreInfo { id: "core-b".into(), name: "b".into() }),
                policy: Policy::default(),
            },
        );
        let mut view = View { book: Book { revision: 1, members, ..Book::default() }, ..View::default() };
        view.insert_shared(a.id(), b.id(), &conn1, [1; 32]);
        let home = Arc::new(Home {
            addr: HomeAddr {
                key: a.id(),
                server: Server { host: "127.0.0.1".into(), port: 1 },
                known: Vec::new(),
                qad: None,
                ca_sha256: [0; 32],
                relay_off: true,
            },
            endpoint: a.clone(),
            view: Mutex::new(view),
            link_changed: tokio::sync::Notify::new(),
            control: Default::default(),
            instance: [0; 32],
        });
        let target = format!("{}{}", super::super::TARGET, b.id());

        // With conn1 already open, wait_for_peer_link must NOT resolve immediately (would spin supervise).
        let waiter = {
            let home = home.clone();
            let target = target.clone();
            tokio::spawn(async move { home.wait_for_peer_link(&target).await })
        };
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(!waiter.is_finished(), "must wait for a NEW shared connection, not reuse the same open one");

        // Replacing with a new shared connection wakes wait_for_peer_link immediately.
        let conn2 = a.connect(b_addr, SHARED_CORE_ALPN).await.unwrap();
        home.view.lock().unwrap().insert_shared(a.id(), b.id(), &conn2, [2; 32]);
        home.link_changed.notify_waiters();
        tokio::time::timeout(Duration::from_secs(1), waiter).await.expect("must wake on new shared conn").unwrap();

        drop(conn1);
        drop(conn2);
        let _ = acceptor.await;
        a.close().await;
        b.close().await;
    }

    #[cfg(debug_assertions)]
    #[tokio::test]
    #[should_panic(expected = "lock-order inversion")]
    async fn debug_assertion_catches_acquiring_home_view_while_holding_core_state() {
        let dir = crate::test_tmp().join(format!("hc-lock-order-{}", crate::platform::random_hex()));
        let paths = crate::paths::Paths {
            socket: dir.join("core.sock"),
            holder_socket: dir.join("holder.sock"),
            state: dir.join("state"),
            config: dir.join("config.toml"),
        };
        paths.create_dirs().unwrap();
        let core = crate::runtime::Core::start(paths, crate::api::CoreInfo { id: "0".repeat(32), name: "test".into() })
            .unwrap();
        let ep = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .secret_key(iroh::SecretKey::generate())
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        let home = Home {
            addr: crate::home::book::HomeAddr {
                key: ep.id(),
                server: crate::home::book::Server { host: "127.0.0.1".into(), port: 1 },
                known: Vec::new(),
                qad: None,
                ca_sha256: [0; 32],
                relay_off: true,
            },
            endpoint: ep,
            view: std::sync::Mutex::new(View::default()),
            link_changed: tokio::sync::Notify::new(),
            control: Default::default(),
            instance: [0; 32],
        };
        let _state_guard = core.lock();
        let _ = std::fs::remove_dir_all(&dir);
        let _view_guard = home.lock_view(); // MUST panic in debug builds!
    }

    #[test]
    fn pair_policy_cut_triggers_on_narrowing_expiry_and_outbound_toggle() {
        let full =
            PairPolicy { outgoing_allowed: true, incoming_allowed: true, remote_outbound_off: false, expires_at: None };
        let remote_out_off =
            PairPolicy { outgoing_allowed: true, incoming_allowed: false, remote_outbound_off: true, expires_at: None };
        let local_out_off = PairPolicy {
            outgoing_allowed: false,
            incoming_allowed: true,
            remote_outbound_off: false,
            expires_at: None,
        };
        let blocked = PairPolicy {
            outgoing_allowed: false,
            incoming_allowed: false,
            remote_outbound_off: true,
            expires_at: None,
        };
        let expiring = PairPolicy { expires_at: Some(1_900_000_000), ..full };
        let earlier = PairPolicy { expires_at: Some(1_800_000_000), ..full };

        assert!(full.requires_cut(remote_out_off), "remote outbound off cuts the pair");
        assert!(remote_out_off.requires_cut(full), "widening outbound back on refreshes the connection");
        assert!(full.requires_cut(local_out_off), "local outbound / remote inbound off cuts the pair");
        assert!(full.requires_cut(blocked), "blocking/expiry cuts the pair");
        assert!(full.requires_cut(expiring), "adding expiry cuts the pair");
        assert!(expiring.requires_cut(earlier), "tightening expiry cuts the pair");
        assert!(!local_out_off.requires_cut(full), "widening inbound without outbound toggle keeps connection");
        assert!(!full.requires_cut(full), "unchanged permissions keep connection");
    }
}
