use super::book::{self, Book, Hints, HomeAddr, Snapshot, clock};
use super::net::{self, HOME_ALPN, SHARED_CORE_ALPN, error};
use super::removed_error;
use super::service;
use crate::machines::{Dialed, Machine};
use crate::paths::write_atomic;
use crate::rpc::RpcError;
use crate::runtime::Core;
use iroh::endpoint::Connection;
use iroh::{Endpoint, EndpointAddr, EndpointId, SecretKey, Watcher};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

mod links;
mod store;
mod supervisor;
pub(crate) use supervisor::{leave, reload, status};
pub(crate) use supervisor::{leave_offline, status_offline};
#[cfg(test)]
mod tests;
pub(crate) use links::Peer;
pub(super) use store::{
    HomeHost, cached_revision, core_info, designate, has_key, home_host_info, join, join_client, notify_core,
};
use store::{Local, load_hints, merge_hints, record_removed_keys, save_hints, try_persist_local};

const TARGET: &str = "home:";
const MAX_INCOMING_HANDSHAKES: usize = 256;
const INCOMING_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) fn is_target(target: &str) -> bool {
    target.strip_prefix(TARGET).is_some_and(|key| key.parse::<EndpointId>().is_ok())
}

pub(crate) fn colliding_ssh_machine(core: &Core, id: &str) -> Option<String> {
    core.lock().machines.iter().find(|m| !m.is_home() && m.id == id).map(|m| m.name.clone())
}

pub(crate) fn identity_available(core: &Core, identity: &crate::api::CoreInfo) -> bool {
    let st = core.lock();
    identity.id != core.info.id
        && !st.machines.iter().any(|m| !m.is_home() && m.id == identity.id)
        && !crate::remote::ssh_peer_claims(&st, &identity.id)
}

#[derive(Default)]
pub(crate) struct Enrollment(Mutex<Option<tokio::sync::watch::Sender<()>>>);

pub(crate) struct Home {
    addr: HomeAddr,
    endpoint: Endpoint,
    view: Mutex<View>,
    link_changed: tokio::sync::Notify,
    control: Mutex<ControlState>,
    instance: [u8; 32],
}

#[derive(Clone, Copy, Default)]
enum ControlState {
    #[default]
    Offline,
    Connected,
    KxMismatch,
}

struct ControlGuard<'a>(&'a Mutex<ControlState>);

impl Drop for ControlGuard<'_> {
    fn drop(&mut self) {
        *self.0.lock().unwrap() = ControlState::Offline;
    }
}

#[derive(Default)]
struct View {
    book: Book,
    hints: Hints,
    blocked: BTreeSet<EndpointId>,
    seen_removed: BTreeSet<EndpointId>,
    lines: Vec<links::Line>,
    shared: BTreeMap<EndpointId, links::Shared>,
    next_shared_id: u64,
}

impl View {
    fn trusts(&self, me: EndpointId, peer: EndpointId, outgoing: bool) -> bool {
        allowed(&self.book, &self.blocked, &self.seen_removed, me, peer, outgoing)
    }
}

fn allowed(
    book: &Book,
    blocked: &BTreeSet<EndpointId>,
    seen_removed: &BTreeSet<EndpointId>,
    me: EndpointId,
    peer: EndpointId,
    outgoing: bool,
) -> bool {
    if blocked.contains(&peer) || seen_removed.contains(&peer) {
        return false;
    }
    let (from, to) = if outgoing { (me, peer) } else { (peer, me) };
    book.allows(from, to, clock())
}

impl Home {
    /// Global lock order: `home.view` MUST always be acquired before `core.state`.
    fn lock_view(&self) -> std::sync::MutexGuard<'_, View> {
        debug_assert!(
            !crate::runtime::holding_state_lock(),
            "lock-order inversion: acquiring home.view while holding core.state"
        );
        self.view.lock().unwrap()
    }

    pub(crate) fn id(&self) -> EndpointId {
        self.addr.key
    }

    pub(crate) fn has_core(&self, id: &str) -> bool {
        let view = self.lock_view();
        let now = clock();
        view.book
            .members
            .values()
            .any(|member| member.core.as_ref().is_some_and(|core| core.id == id) && member.policy.live(now))
    }

    pub(crate) fn block(
        &self,
        core: &Arc<Core>,
        member: &str,
        off: bool,
    ) -> Result<crate::api::HomeBlockResult, RpcError> {
        let mut view = self.lock_view();
        let key = view
            .book
            .key(member)
            .or_else(|| member.parse().ok())
            .ok_or_else(|| RpcError::invalid_params("unknown Home member").with_hint("see `hc home ls`"))?;
        if key == self.endpoint.id() {
            return Err(RpcError::invalid_params("this is your own Home key").with_hint("see `hc home ls`"));
        }
        let mut blocked = view.blocked.clone();
        if off {
            blocked.remove(&key);
        } else {
            blocked.insert(key);
        }
        let bytes = serde_json::to_vec(&blocked).expect("Home keys serialize");
        write_atomic(&core.paths.state.join("home-blocked.json"), &bytes)
            .map_err(|err| RpcError::internal(err.to_string()))?;
        view.blocked = blocked;
        self.reconcile(core, view);
        Ok(crate::api::HomeBlockResult { key: key.to_string(), blocked: !off })
    }

    fn trusts(&self, key: EndpointId, outgoing: bool) -> bool {
        self.lock_view().trusts(self.endpoint.id(), key, outgoing)
    }

    pub fn sync_machines(&self, core: &Arc<Core>) {
        self.reconcile(core, self.lock_view());
    }

    pub fn shadowed_name(&self, core_id: &str) -> Option<String> {
        let view = self.lock_view();
        let me = self.endpoint.id();
        view.book
            .members
            .values()
            .find(|m| {
                m.core.as_ref().is_some_and(|c| c.id == core_id)
                    && (view.trusts(me, m.key, true) || view.trusts(me, m.key, false))
            })
            .map(|m| m.name.clone())
    }

    fn apply(&self, core: &Arc<Core>, book: Book, hints: Hints, seen_removed: &BTreeSet<EndpointId>) {
        let mut view = self.lock_view();
        view.book = book;
        view.hints = hints;
        view.seen_removed.extend(seen_removed.iter().copied());
        self.reconcile(core, view);
    }

    fn reconcile(&self, core: &Arc<Core>, mut view: std::sync::MutexGuard<'_, View>) {
        let me = self.endpoint.id();
        view.cut_lines(me);
        let book = &view.book;
        let mut st = core.lock();
        let ssh_ids: BTreeSet<String> = st.machines.iter().filter(|m| !m.is_home()).map(|m| m.id.clone()).collect();
        let mut removed = Vec::new();
        st.machines.retain(|m| {
            let keep = !m.is_home()
                || (!ssh_ids.contains(&m.id)
                    && m.target[TARGET.len()..]
                        .parse::<EndpointId>()
                        .ok()
                        .is_some_and(|key| view.trusts(me, key, true)));
            if !keep {
                removed.push(m.id.clone());
            }
            keep
        });
        for id in removed {
            crate::remote::forget(core, &mut st, &id);
        }
        let mut added = Vec::new();
        {
            for member in book.members.values().filter(|member| view.trusts(me, member.key, true)) {
                let Some(info) = &member.core else { continue };
                if info.id == core.info.id {
                    continue;
                }
                if let Some(existing) = st.machines.iter_mut().find(|m| m.id == info.id) {
                    if existing.is_home() {
                        existing.host.clone_from(&info.name);
                    }
                    continue;
                }
                let name = if member.name == core.info.name || st.machines.iter().any(|m| m.name == member.name) {
                    info.id.clone()
                } else {
                    member.name.clone()
                };
                st.machines.push(Machine {
                    name,
                    target: format!("{TARGET}{}", member.key),
                    via: false,
                    temporary: member.policy.expires_at.is_some(),
                    session: None,
                    id: info.id.clone(),
                    host: info.name.clone(),
                    version: String::new(),
                    keeps_running_after_logout: None,
                    logout_linger_user: None,
                });
                added.push(info.id.clone());
            }
        }
        let inbound: BTreeSet<&str> = book
            .members
            .values()
            .filter(|m| view.trusts(me, m.key, false))
            .filter_map(|m| m.core.as_ref().map(|info| info.id.as_str()))
            .collect();
        crate::remote::forget_home_peers(core, &mut st, &inbound);
        drop(st);
        drop(view);
        for id in added {
            crate::remote::keep_up(core, id);
        }
        core.changed.notify_waiters();
        self.link_changed.notify_waiters();
    }

    async fn accept(self: Arc<Self>, core: Arc<Core>, max_handshakes: usize) {
        enum Admitted {
            Shared(Connection),
            Legacy(Peer),
        }

        let mut handshakes = tokio::task::JoinSet::new();
        let mut connections = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                biased;
                result = handshakes.join_next(), if !handshakes.is_empty() => {
                    if let Some(Ok(Some(admitted))) = result {
                        let (home, core) = (self.clone(), core.clone());
                        match admitted {
                            Admitted::Shared(conn) => connections.spawn(home.serve_shared(core, conn)),
                            Admitted::Legacy(peer) => connections.spawn(home.serve_legacy(core, peer)),
                        };
                    }
                }
                _ = connections.join_next(), if !connections.is_empty() => {}
                incoming = self.endpoint.accept() => {
                    let Some(incoming) = incoming else { break };
                    if !net::allows_incoming(&self.addr, &incoming.remote_addr()) {
                        incoming.ignore();
                        continue;
                    }
                    if handshakes.len() >= max_handshakes {
                        incoming.refuse();
                        continue;
                    }
                    let (home, core) = (self.clone(), core.clone());
                    handshakes.spawn(async move {
                        let result = tokio::time::timeout(INCOMING_HANDSHAKE_TIMEOUT, incoming).await.ok()?;
                        let conn = result.inspect_err(net::log_incoming_kx_mismatch).ok()?;
                        if conn.alpn() == SHARED_CORE_ALPN {
                            home.share(&core, &conn, false).await.unwrap_or(false).then_some(Admitted::Shared(conn))
                        } else {
                            home.keep(conn, false).ok().map(Admitted::Legacy)
                        }
                    });
                }
            }
        }
    }

    async fn control(&self, core: &Arc<Core>, local: &mut Local, backoff: &mut Duration) -> io::Result<()> {
        let dialed = async {
            let addr = net::control_addr(&local.home).await?;
            tokio::time::timeout(Duration::from_secs(15), self.endpoint.connect(addr, HOME_ALPN))
                .await
                .map_err(error)?
                .map_err(io::Error::other)
        }
        .await;
        *self.control.lock().unwrap() = if dialed.as_ref().is_err_and(net::dial_kx_mismatch) {
            net::log_kx_mismatch();
            ControlState::KxMismatch
        } else {
            ControlState::Offline
        };
        let conn = dialed?;
        let (mut tx, mut rx) = conn.open_bi().await.map_err(error)?;
        let announce = async {
            let mut addresses = self.endpoint.watch_addr();
            let mut first = true;
            loop {
                let address = if first {
                    first = false;
                    addresses.get()
                } else {
                    addresses.updated().await.map_err(error)?
                };
                let mut hints: Vec<SocketAddr> = address.ip_addrs().copied().collect();
                hints.sort_unstable_by_key(|addr| (!net::tailnet(addr.ip()), *addr));
                hints.truncate(32);
                for address in self.endpoint.bound_sockets() {
                    if address.ip().is_loopback() && !hints.contains(&address) {
                        hints.push(address);
                    }
                }
                book::write(&mut tx, &hints).await?;
            }
        };
        let _connected_guard = ControlGuard(&self.control);
        let follow = async {
            let mut first = true;
            let mut persist_retry = tokio::time::interval(Duration::from_secs(2));
            persist_retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                // Pin the framed read across dirty-cache retry ticks so partial reads are never cancelled mid-frame.
                let message = {
                    let read = book::read(&mut rx, book::MAX_BOOK);
                    tokio::pin!(read);
                    loop {
                        tokio::select! {
                            msg = &mut read => break msg?,
                            _ = persist_retry.tick(), if local.dirty => {
                                try_persist_local(&core.paths, local).await;
                            }
                        }
                    }
                };
                match message {
                    book::Control::Book(snapshot) => {
                        if self.receive(core, local, snapshot).await? {
                            return Err(removed_error());
                        }
                    }
                    book::Control::Revoked { revoked } => {
                        self.record_removal(core, local, revoked).await?;
                        return Err(removed_error());
                    }
                }
                *backoff = Duration::from_secs(1);
                *self.control.lock().unwrap() = ControlState::Connected;
                if !local.home.same_transport(&self.addr) {
                    return Ok(());
                }
                if first {
                    eprintln!("core: Home control connected");
                    first = false;
                }
            }
        };
        let result = tokio::select! { biased; result = follow => result, result = announce => result };
        conn.close(0u32.into(), b"Home control closed");
        result
    }

    async fn receive(&self, core: &Arc<Core>, local: &mut Local, mut snapshot: Snapshot) -> io::Result<bool> {
        let (book, book_changed, hints_changed) = {
            let current = self.lock_view();
            let previous = &local.snapshot.as_ref().expect("control has its enrollment book").book;
            let book = snapshot.book.verify_after(self.addr.key, previous, current.book.revision)?;
            let active_addr = book.home.as_ref().unwrap_or(&local.home);
            merge_hints(&mut snapshot.hints, &current.hints, &book, active_addr, self.endpoint.id());
            let book_changed = book.revision != current.book.revision;
            let hints_changed = snapshot.hints != current.hints;
            if book_changed {
                record_removed_keys(&mut local.seen_removed, &current.book, &book, self.endpoint.id());
            }
            (book, book_changed, hints_changed)
        };
        let removed = !book.members.contains_key(&self.endpoint.id());
        if book_changed || hints_changed {
            if let Some(addr) = &book.home {
                if !local.home.identity_matches(addr) {
                    return Err(error("the signed Home address has a different identity"));
                }
                if self.addr.same_transport(addr) && addr.known != local.home.known {
                    net::add_relay_aliases(&self.endpoint, &local.home, addr).await?;
                }
                local.home = addr.clone();
            }
            // Apply withdrawals in memory first so lines close immediately even if disk writes fail.
            self.apply(core, book, snapshot.hints.clone(), &local.seen_removed);
            save_hints(&core.paths, &snapshot.hints);
            if book_changed {
                snapshot.hints.clear();
                local.snapshot = Some(snapshot);
                local.dirty = true;
            }
        }
        if local.dirty {
            try_persist_local(&core.paths, local).await;
        }
        Ok(removed)
    }

    async fn record_removal(&self, core: &Arc<Core>, local: &mut Local, receipt: book::Revocation) -> io::Result<()> {
        let revision = local.snapshot.as_ref().unwrap().book.verify(local.home.key)?.revision;
        receipt.verify(local.home.key, self.endpoint.id(), revision)?;
        self.apply(core, Book::default(), Hints::default(), &local.seen_removed);
        local.revoked = Some(receipt);
        local.dirty = true;
        try_persist_local(&core.paths, local).await;
        Ok(())
    }

    async fn expiry(&self, core: &Arc<Core>) {
        let mut checked = 0;
        let me = self.endpoint.id();
        loop {
            // Register the waiter before reading the view so notify_waiters covers changes before its first poll.
            let changed = self.link_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let now = clock();
            let (own_expired, deadline) = {
                let view = self.lock_view();
                let own_expired = view.book.members.get(&me).is_some_and(|member| !member.policy.live(now));
                (own_expired, view.book.next_expiry(checked))
            };
            if own_expired {
                return;
            }
            tokio::select! {
                _ = changed => {},
                _ = book::until_expiry(deadline, now) => {
                    checked = clock();
                    self.reconcile(core, self.lock_view());
                }
            }
        }
    }

    pub async fn dial(self: &Arc<Self>, core: &Arc<Core>, m: &Machine, hello: Value) -> Result<Dialed, RpcError> {
        let unavailable =
            |why: String| RpcError::new("unreachable", format!("cannot reach {}: {why}", m.name), "hc machine ls");
        let key: EndpointId = m
            .target
            .strip_prefix(TARGET)
            .unwrap_or_default()
            .parse()
            .map_err(|_| RpcError::invalid_params("invalid Home key"))?;
        if !self.trusts(key, true) {
            return Err(unavailable("Home membership removed".into()));
        }
        let mut addr = EndpointAddr::new(key);
        let (relay_off, hints) = {
            let view = self.lock_view();
            let home = view.book.home.as_ref().filter(|home| home.same_transport(&self.addr)).unwrap_or(&self.addr);
            if !home.relay_off {
                for server in home.servers() {
                    addr = addr.with_relay_url(server.relay_url().map_err(|e| unavailable(e.to_string()))?);
                }
            }
            let mut hints = Vec::new();
            if let Some(peer_hints) = view.hints.get(&key) {
                for hint in peer_hints.iter().filter(|hint| home.valid_hint(**hint)) {
                    addr = addr.with_ip_addr(*hint);
                    hints.push(*hint);
                }
            }
            (home.relay_off, hints)
        };
        let conn = match tokio::time::timeout(Duration::from_secs(10), self.connect_peer(core, addr)).await {
            Ok(Ok(conn)) => conn,
            Ok(Err(e)) if net::dial_kx_mismatch(&e) => {
                net::log_kx_mismatch();
                return Err(unavailable(net::KX_UPDATE.into()));
            }
            Ok(Err(e)) if e.kind() == io::ErrorKind::PermissionDenied => {
                return Err(RpcError::new("unreachable", e.to_string(), "hc machine ls"));
            }
            Ok(Err(e)) if e.kind() == io::ErrorKind::InvalidData || !relay_off => {
                return Err(unavailable(e.to_string()));
            }
            Err(_) if !relay_off => return Err(unavailable("no answer within 10 s".into())),
            _ => return Err(RpcError::new("unreachable", private_unreachable(&m.name, &hints), "hc machine ls")),
        };
        let peer = self.keep(conn, true).map_err(|e| unavailable(e.to_string()))?;
        let peer_err = |e: &dyn std::fmt::Display| {
            if let Some(reason) = links::close_reason_text(&peer.conn) {
                RpcError::new("unreachable", reason, "hc machine ls")
            } else {
                unavailable(e.to_string())
            }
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
            if reply["result"]["core"]["id"] != m.id || reply["result"]["framed"] != true || !peer.trusted() {
                return Err(unavailable("Home peer identity or protocol changed".into()));
            }
            Ok((tx, output, reply["result"].clone()))
        };
        match tokio::time::timeout(Duration::from_secs(5), result).await {
            Ok(Ok((tx, output, hello))) => {
                Ok(Dialed { child: None, stdin: Box::new(tx), stdout: output, stderr: None, hello, home: Some(peer) })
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

fn private_unreachable(name: &str, hints: &[SocketAddr]) -> String {
    if let Some(addr) = hints.iter().find(|h| h.is_ipv4()).or_else(|| hints.first()) {
        if net::tailnet(addr.ip()) {
            format!(
                "{name} doesn't answer over Tailscale ({addr}). If this machine can't ping it either, your tailnet's access rules probably block this direction; {name} connecting here still works both ways."
            )
        } else {
            format!(
                "{name} doesn't answer over the private network ({addr}). Check that both machines are on the same network or tailnet; {name} connecting here still works both ways."
            )
        }
    } else {
        format!(
            "{name} has no private-network address yet. Once it connects to the Home or connects here, it works both ways."
        )
    }
}
