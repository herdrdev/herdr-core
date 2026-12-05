use super::*;
use iroh_relay::server::{Access, AccessControl, ClientRequest};
use std::sync::atomic::Ordering;

pub(in crate::home::service) const HINT_FLUSH_INTERVAL: Duration = Duration::from_secs(1);
pub(in crate::home::service) const HINT_MIN_INTERVAL: Duration = Duration::from_secs(5);
pub(in crate::home::service) const MAX_RELAY_CONNS_PER_MEMBER: usize = 3;

struct ControlSlot<'a> {
    conns: &'a Mutex<BTreeMap<EndpointId, (u64, iroh::endpoint::Connection)>>,
    id: EndpointId,
    slot_id: u64,
}

impl<'a> ControlSlot<'a> {
    fn register(
        conns: &'a Mutex<BTreeMap<EndpointId, (u64, iroh::endpoint::Connection)>>,
        next_id: &AtomicU64,
        id: EndpointId,
        conn: &iroh::endpoint::Connection,
    ) -> Self {
        let slot_id = next_id.fetch_add(1, Ordering::Relaxed);
        let prev = conns.lock().unwrap_or_else(|p| p.into_inner()).insert(id, (slot_id, conn.clone()));
        if let Some((_, old)) = prev {
            old.close(0u32.into(), b"replaced by newer control connection");
        }
        Self { conns, id, slot_id }
    }
}

impl Drop for ControlSlot<'_> {
    fn drop(&mut self) {
        let mut map = self.conns.lock().unwrap_or_else(|p| p.into_inner());
        if map.get(&self.id).is_some_and(|(sid, _)| *sid == self.slot_id) {
            map.remove(&self.id);
        }
    }
}

struct OnlineGuard<'a> {
    online: &'a Mutex<BTreeMap<EndpointId, usize>>,
    id: EndpointId,
}

impl<'a> OnlineGuard<'a> {
    fn enter(online: &'a Mutex<BTreeMap<EndpointId, usize>>, id: EndpointId) -> Self {
        *online.lock().unwrap_or_else(|p| p.into_inner()).entry(id).or_insert(0) += 1;
        Self { online, id }
    }
}

impl Drop for OnlineGuard<'_> {
    fn drop(&mut self) {
        let mut map = self.online.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(count) = map.get_mut(&self.id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                map.remove(&self.id);
            }
        }
    }
}

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Home").field("path", &self.path).finish()
    }
}

impl AccessControl for Shared {
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        let id = request.endpoint_id();
        let snap = self.read_snapshot();
        if id == snap.addr.key || snap.book.members.get(&id).is_some_and(|m| m.policy.live(clock())) {
            let peer_ip = request
                .headers()
                .get(https::PEER_IP_HEADER)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<IpAddr>().ok())
                .map(|ip| ip.to_canonical());
            // Reserve a slot before allowing and release ONLY in on_disconnect so concurrent
            // handshakes before Clients::register can never bypass MAX_RELAY_CONNS_PER_MEMBER.
            let at_limit = {
                let mut conns = self.relay_conns.lock().unwrap_or_else(|p| p.into_inner());
                let queue = conns.entry(id).or_default();
                if queue.len() >= MAX_RELAY_CONNS_PER_MEMBER {
                    Some(queue.front().map(|(cid, _)| *cid))
                } else {
                    queue.push_back((request.connection_id(), peer_ip));
                    None
                }
            };
            if let Some(oldest) = at_limit {
                if let Some(old) = oldest
                    && let Some(relay) = self.relay.get()
                {
                    relay.clients().disconnect(id, Some(old));
                }
                return Access::Deny { reason: Some("too many relay connections".into()) };
            }
            Access::Allow
        } else {
            let reason = snap.revoked.contains(&id).then(|| "Home membership removed".into());
            Access::Deny { reason }
        }
    }

    fn on_disconnect(&self, endpoint_id: EndpointId, connection_id: ConnectionId) {
        let mut conns = self.relay_conns.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(queue) = conns.get_mut(&endpoint_id) {
            queue.retain(|(cid, _)| *cid != connection_id);
            if queue.is_empty() {
                conns.remove(&endpoint_id);
            }
        }
    }
}

impl Shared {
    pub(in crate::home::service) fn flush_hints(&self) {
        self.flush_hints_at(tokio::time::Instant::now());
    }

    pub(in crate::home::service) fn flush_hints_at(&self, now: tokio::time::Instant) {
        let mut pending = self.pending_hints.lock().unwrap_or_else(|p| p.into_inner());
        if pending.is_empty() {
            return;
        }
        let mut published_at = self.hint_published_at.lock().unwrap_or_else(|p| p.into_inner());
        let mut hints = self.hints.lock().unwrap_or_else(|p| p.into_inner());
        let ready: Vec<EndpointId> = pending
            .keys()
            .copied()
            .filter(|id| {
                published_at.get(id).is_none_or(|last| now.saturating_duration_since(*last) >= HINT_MIN_INTERVAL)
            })
            .collect();
        let mut changed = false;
        for id in ready {
            if let Some(addresses) = pending.remove(&id)
                && hints.get(&id) != Some(&addresses)
            {
                hints.insert(id, addresses);
                published_at.insert(id, now);
                changed = true;
            }
        }
        drop(hints);
        drop(published_at);
        drop(pending);
        if changed {
            self.updates.send_replace(());
        }
    }

    fn observed_ips(&self, id: EndpointId, control_ips: &[IpAddr]) -> BTreeSet<IpAddr> {
        let mut ips: BTreeSet<IpAddr> = control_ips.iter().map(|ip| ip.to_canonical()).collect();
        let conns = self.relay_conns.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(queue) = conns.get(&id) {
            for (_, ip) in queue {
                if let Some(ip) = ip {
                    ips.insert(ip.to_canonical());
                }
            }
        }
        ips
    }

    pub(in crate::home::service) async fn announce_hints(
        &self,
        id: EndpointId,
        is_core: bool,
        conn: Option<&iroh::endpoint::Connection>,
        rx: &mut (impl tokio::io::AsyncRead + Unpin),
    ) -> io::Result<()> {
        loop {
            let mut addresses = book::read::<Vec<SocketAddr>>(rx, book::MAX_JOIN).await?;
            let snap = self.read_snapshot();
            if !is_core || !snap.book.members.contains_key(&id) {
                continue;
            }
            let loopback = snap.addr.loopback();
            let observed = if !loopback {
                let mut direct = Vec::new();
                if let Some(conn) = conn {
                    for path in conn.paths().iter() {
                        if let iroh::TransportAddr::Ip(sa) = path.remote_addr() {
                            direct.push(sa.ip().to_canonical());
                        }
                    }
                }
                self.observed_ips(id, &direct)
            } else {
                BTreeSet::new()
            };
            addresses = addresses
                .into_iter()
                .map(|addr| SocketAddr::new(addr.ip().to_canonical(), addr.port()))
                .filter(|addr| {
                    snap.addr.valid_hint(*addr)
                        && (loopback || net::is_private_ip(addr.ip()) || observed.contains(&addr.ip()))
                })
                .collect();
            addresses.sort_unstable_by_key(|addr| (!observed.contains(&addr.ip()), !net::tailnet(addr.ip()), *addr));
            addresses.dedup();
            addresses.truncate(16);
            self.pending_hints.lock().unwrap_or_else(|p| p.into_inner()).insert(id, addresses);
        }
    }

    pub(in crate::home::service) async fn control(&self, conn: &iroh::endpoint::Connection) -> io::Result<()> {
        let id = conn.remote_id();
        let is_core = {
            let snap = self.read_snapshot();
            if !snap.revoked.contains(&id) && !snap.book.members.contains_key(&id) {
                return Err(error("unknown member"));
            }
            snap.book.members.get(&id).is_some_and(|member| member.core.is_some())
        };
        let _slot = ControlSlot::register(&self.control_conns, &self.next_control_id, id, conn);
        let (mut tx, mut rx) =
            tokio::time::timeout(Duration::from_secs(5), conn.accept_bi()).await.map_err(error)?.map_err(error)?;
        let _online = OnlineGuard::enter(&self.online, id);
        let announce = self.announce_hints(id, is_core, Some(conn), &mut rx);
        let push = async {
            let mut updates = self.updates.subscribe();
            let mut last_sent: Option<(u64, Hints)> = None;
            loop {
                let (message, revision) = {
                    let snap = self.read_snapshot();
                    if snap.revoked.contains(&id) {
                        (Control::Revoked { revoked: snap.removal_receipt(id) }, None)
                    } else {
                        (Control::Book(self.snapshot_from_read(&snap, id)), Some(snap.book.revision))
                    }
                };
                match &message {
                    Control::Book(snapshot)
                        if revision.is_some()
                            && last_sent.as_ref() == Some(&(revision.unwrap(), snapshot.hints.clone())) => {}
                    Control::Book(snapshot) => {
                        book::write(&mut tx, &message).await?;
                        last_sent = revision.map(|rev| (rev, snapshot.hints.clone()));
                    }
                    Control::Revoked { .. } => {
                        book::write(&mut tx, &message).await?;
                        let _ = tx.finish();
                        let _ = tokio::time::timeout(Duration::from_millis(400), tx.stopped()).await;
                        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "Home membership removed"));
                    }
                }
                updates.changed().await.map_err(error)?;
            }
        };
        tokio::select! { result = announce => result, result = push => result }
    }
}

pub(in crate::home::service) fn kick_removed(relay: &iroh_relay::server::http_server::RelayService, key: EndpointId) {
    let relay = relay.clone();
    tokio::spawn(async move {
        // Give the already-authenticated control stream a chance to deliver
        // the signed receipt. New relay handshakes are denied immediately.
        tokio::time::sleep(Duration::from_millis(500)).await;
        relay.clients().disconnect(key, None);
    });
}
