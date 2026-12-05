use super::{InviteArgs, Outbound, https};
use crate::home::book::{
    self, Book, Control, Enroll, Hints, HomeAddr, Inbound, Invite, LeaveRequest, Policy, RemovalProbe, Revocation,
    Server, SignedBook, Snapshot, clock,
};
use crate::home::net::{self, error};
use crate::paths::{Paths, write_secret};
use crate::platform;
use iroh::{EndpointId, SecretKey};
use iroh_relay::server::ConnectionId;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock};
use std::time::Duration;

mod control;
pub(super) use control::{HINT_FLUSH_INTERVAL, kick_removed};
#[cfg(test)]
pub(super) use control::{HINT_MIN_INTERVAL, MAX_RELAY_CONNS_PER_MEMBER};

pub(super) const EXPIRED_TOMBSTONE_GRACE: u64 = 86_400;
const MAX_RECENT_JOINS: usize = 20;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct RecentJoin {
    pub(super) name: String,
    pub(super) key: EndpointId,
    pub(super) kind: String,
    pub(super) joined_at: u64,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct State {
    pub(super) addr: HomeAddr,
    pub(super) key: [u8; 32],
    pub(super) cert: Vec<u8>,
    pub(super) ca: Vec<u8>,
    pub(super) leaf_key: Vec<u8>,
    pub(super) ca_key: Vec<u8>,
    pub(super) leaf_expires_at: u64,
    pub(super) book: Book,
    pub(super) invites: BTreeMap<String, Redemption>,
    #[serde(default)]
    pub(super) revoked: BTreeSet<EndpointId>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) expired_revoked: BTreeMap<EndpointId, u64>,
    #[serde(default)]
    pub(super) designated: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) recent_joins: Vec<RecentJoin>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Redemption {
    pub(super) deadline: u64,
    pub(super) used_by: Option<EndpointId>,
    #[serde(default)]
    pub(super) inbound: Inbound,
    #[serde(default)]
    pub(super) outbound_off: bool,
    #[serde(default)]
    pub(super) ttl: Option<u64>,
}

/// Immutable read snapshot published after every durable state update so async
/// admission, control streams, hint checks, and status/ls never stall behind fsync.
pub(super) struct ReadSnapshot {
    pub(super) addr: HomeAddr,
    pub(super) book: Book,
    pub(super) signed_book: SignedBook,
    pub(super) signed_book_wire_len: usize,
    pub(super) revoked: BTreeSet<EndpointId>,
    pub(super) key: [u8; 32],
    pub(super) recent_joins: Vec<RecentJoin>,
}

impl ReadSnapshot {
    fn from_state(state: &State, signed_book: SignedBook) -> Self {
        let signed_book_wire_len =
            serde_json::to_vec(&Control::Book(Snapshot { book: signed_book.clone(), hints: Hints::new() }))
                .map_or(book::MAX_BOOK, |v| v.len());
        Self {
            addr: state.addr.clone(),
            book: state.book.clone(),
            signed_book,
            signed_book_wire_len,
            revoked: state.revoked.clone(),
            key: state.key,
            recent_joins: state.recent_joins.clone(),
        }
    }

    pub(super) fn removal_receipt(&self, key: EndpointId) -> Revocation {
        Revocation::new(&SecretKey::from_bytes(&self.key), key, self.book.revision)
    }
}

type RelayConns = BTreeMap<EndpointId, VecDeque<(ConnectionId, Option<IpAddr>)>>;

pub(super) struct Shared {
    pub(super) path: PathBuf,
    pub(super) home_key: EndpointId,
    pub(super) state: Mutex<State>,
    pub(super) read: RwLock<Arc<ReadSnapshot>>,
    pub(super) hints: Mutex<Hints>,
    pub(super) pending_hints: Mutex<Hints>,
    pub(super) hint_published_at: Mutex<BTreeMap<EndpointId, tokio::time::Instant>>,
    pub(super) online: Mutex<BTreeMap<EndpointId, usize>>,
    pub(super) control_conns: Mutex<BTreeMap<EndpointId, (u64, iroh::endpoint::Connection)>>,
    pub(super) relay_conns: Mutex<RelayConns>,
    pub(super) next_control_id: AtomicU64,
    pub(super) waiting: Mutex<Option<String>>,
    pub(super) relay: OnceLock<iroh_relay::server::http_server::RelayService>,
    pub(super) updates: tokio::sync::watch::Sender<()>,
    pub(super) join_limit: Arc<tokio::sync::Semaphore>,
}

impl Shared {
    pub(super) fn new(path: PathBuf, state: State) -> Self {
        let home_key = state.addr.key;
        let signed = SignedBook::new(&state.book, &SecretKey::from_bytes(&state.key)).expect("book serializes");
        let read = Arc::new(ReadSnapshot::from_state(&state, signed));
        Self {
            path,
            home_key,
            state: Mutex::new(state),
            read: RwLock::new(read),
            hints: Default::default(),
            pending_hints: Default::default(),
            hint_published_at: Default::default(),
            online: Default::default(),
            control_conns: Default::default(),
            relay_conns: Default::default(),
            next_control_id: AtomicU64::new(1),
            waiting: Mutex::new(None),
            relay: OnceLock::new(),
            updates: tokio::sync::watch::channel(()).0,
            join_limit: Arc::new(tokio::sync::Semaphore::new(https::MAX_JOIN_INFLIGHT)),
        }
    }

    pub(super) fn read_snapshot(&self) -> Arc<ReadSnapshot> {
        self.read.read().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

pub(super) fn inbound_names(book: &Book, policy: &Policy) -> Option<Vec<String>> {
    match &policy.inbound {
        Inbound::Selected(keys) => Some(
            keys.iter()
                .map(|key| book.members.get(key).map_or_else(|| key.to_string(), |member| member.name.clone()))
                .collect(),
        ),
        _ => None,
    }
}

fn token_hash(token: &str) -> String {
    book::hash(token).iter().map(|byte| format!("{byte:02x}")).collect()
}

impl Shared {
    pub(super) fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(test)]
    pub(super) fn filtered_hints(&self, book: &Book, recipient: EndpointId, now: u64) -> Hints {
        self.filtered_hints_capped(book, recipient, now, book::MAX_SNAPSHOT_HINTS)
    }

    fn filtered_hints_capped(&self, book: &Book, recipient: EndpointId, now: u64, max_bytes: usize) -> Hints {
        let cap = max_bytes.min(book::MAX_SNAPSHOT_HINTS);
        let raw = self.hints.lock().unwrap_or_else(|p| p.into_inner());
        let mut out = Hints::new();
        let mut budget = 2usize; // `{}`
        for (&peer, addrs) in raw.iter() {
            if !book.allows(recipient, peer, now) {
                continue;
            }
            let est = 80 + addrs.len() * 56;
            if budget + est > cap {
                let room = cap.saturating_sub(budget + 80) / 56;
                if room == 0 {
                    break;
                }
                let trimmed = addrs.iter().take(room).copied().collect::<Vec<_>>();
                budget += 80 + trimmed.len() * 56;
                out.insert(peer, trimmed);
                continue;
            }
            budget += est;
            out.insert(peer, addrs.clone());
        }
        out
    }

    fn snapshot_from_read(&self, snap: &ReadSnapshot, recipient: EndpointId) -> Snapshot {
        let hint_budget = book::MAX_BOOK.saturating_sub(snap.signed_book_wire_len.saturating_add(64));
        Snapshot {
            book: snap.signed_book.clone(),
            hints: self.filtered_hints_capped(&snap.book, recipient, clock(), hint_budget),
        }
    }

    fn snapshot(&self, recipient: EndpointId) -> Snapshot {
        self.snapshot_from_read(&self.read_snapshot(), recipient)
    }

    pub(super) fn invite(&self, args: InviteArgs) -> io::Result<Value> {
        if args.policy.temp != args.policy.ttl.is_some() || args.policy.ttl == Some(0) {
            return Err(error("give --temp and --ttl together"));
        }
        let outbound_off = args.policy.outbound_off();
        let token = format!("{}{}", platform::random_hex(), platform::random_hex());
        let hash = token_hash(&token);
        let mut state = self.lock();
        let now = clock();
        let mut next = state.clone();
        next.invites.retain(|_, value| value.deadline > now);
        next.prune_expired_tombstones(now, EXPIRED_TOMBSTONE_GRACE);
        let inbound = inbound(&state.book, &args.policy.inbound)?.unwrap_or_default();
        next.invites.insert(
            hash.clone(),
            Redemption { deadline: now + 600, used_by: None, ttl: args.policy.ttl, inbound, outbound_off },
        );
        self.persist(&mut state, next)?;
        let payload = Invite { home: state.addr.clone(), token }.encode()?;
        Ok(json!({
            "token": payload,
            "id": &hash[..hash.len().min(16)],
            "expires_in_secs": 600,
            "outbound_off": outbound_off,
        }))
    }

    pub(super) fn list_invites(&self) -> Value {
        let state = self.lock();
        let now = clock();
        let invites: Vec<Value> = state
            .invites
            .iter()
            .filter(|(_, r)| r.used_by.is_none() && r.deadline > now)
            .map(|(hash, r)| {
                let mut entry = json!({
                    "id": &hash[..hash.len().min(8)],
                    "expires_in_secs": r.deadline.saturating_sub(now),
                    "temp": r.ttl.is_some(),
                    "outbound_off": r.outbound_off,
                    "inbound": r.inbound,
                });
                if let Some(ttl) = r.ttl {
                    entry["ttl"] = ttl.into();
                }
                if let Some(names) =
                    inbound_names(&state.book, &Policy { inbound: r.inbound.clone(), ..Policy::default() })
                {
                    entry["inbound_names"] = json!(names);
                }
                entry
            })
            .collect();
        json!({"invites": invites})
    }

    pub(super) fn cancel_invites(&self, prefix: &str) -> io::Result<Value> {
        let mut state = self.lock();
        let now = clock();
        let mut next = state.clone();
        let prefix = prefix.trim();
        let targets: Vec<String> = next
            .invites
            .iter()
            .filter(|(hash, r)| {
                r.used_by.is_none() && r.deadline > now && (prefix.is_empty() || hash.starts_with(prefix))
            })
            .map(|(hash, _)| hash.clone())
            .collect();
        if !prefix.is_empty() {
            if targets.is_empty() {
                return Err(error(format!("no pending invitation matches {prefix:?}")));
            }
            if targets.len() > 1 {
                return Err(error(format!("invitation id {prefix:?} is ambiguous; give more characters")));
            }
        }
        let cancelled = targets.len();
        for hash in targets {
            next.invites.remove(&hash);
        }
        next.invites.retain(|_, r| r.deadline > now);
        if cancelled > 0 || next.invites.len() != state.invites.len() {
            self.persist(&mut state, next)?;
        }
        Ok(json!({"cancelled": cancelled}))
    }

    /// Reports whether an invitation identified by hash prefix was redeemed and which
    /// member record was admitted (used by `hc home add` to verify enrollment on Home).
    pub(super) fn invite_status(&self, prefix: &str) -> io::Result<Value> {
        let prefix = prefix.trim();
        if prefix.is_empty() {
            return Err(error("missing invitation id"));
        }
        let state = self.lock();
        let matches: Vec<(&String, &Redemption)> =
            state.invites.iter().filter(|(hash, _)| hash.starts_with(prefix)).collect();
        if matches.len() > 1 {
            return Err(error(format!("invitation id {prefix:?} is ambiguous")));
        }
        let Some((_, redemption)) = matches.first() else {
            return Ok(json!({"used": false, "missing": true}));
        };
        if let Some(key) = redemption.used_by {
            let member = state.book.members.get(&key);
            Ok(json!({
                "used": true,
                "key": key,
                "member": member,
            }))
        } else {
            Ok(json!({"used": false, "expired": redemption.deadline <= clock()}))
        }
    }

    pub(super) fn enroll(&self, enroll: Enroll) -> io::Result<Snapshot> {
        let mut state = self.lock();
        let token = token_hash(&enroll.token);
        let redemption = state
            .invites
            .get(&token)
            .filter(|invite| invite.deadline > clock())
            .ok_or_else(|| error("invitation is invalid or expired"))?;
        let mut member = enroll.verify(state.addr.key)?;
        if state.revoked.contains(&member.key) {
            return Err(crate::home::removed_error());
        }
        if let Some(key) = redemption.used_by {
            return if key == member.key && state.book.members.get(&key).is_some_and(|m| m.policy.live(clock())) {
                Ok(self.snapshot(member.key))
            } else {
                Err(error("invitation has already been used"))
            };
        }
        crate::addr::check_name(&member.name).map_err(|e| error(e.message))?;
        if member.key == state.addr.key {
            return Err(error("the Home key cannot join as a member"));
        }
        if let Some(existing) = state.book.members.get(&member.key) {
            if existing.core.as_ref().map(|core| &core.id) != member.core.as_ref().map(|core| &core.id)
                || !existing.policy.live(clock())
            {
                return Err(error("this key already belongs to the Home"));
            }
            if redemption.ttl.is_some() || redemption.outbound_off || redemption.inbound != Inbound::Everyone {
                return Err(error(
                    "this key already belongs to the Home; remove it first (`hc home rm`) or enroll a fresh device for a restricted invitation",
                ));
            }
            let mut next = state.clone();
            next.invites.get_mut(&token).unwrap().used_by = Some(member.key);
            self.persist(&mut state, next)?;
            return Ok(self.snapshot(member.key));
        }
        if let Some(core) = &member.core {
            crate::addr::check_name(&core.name).map_err(|e| error(e.message))?;
            if core.id.len() != 32 || !core.id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(error("invalid core id"));
            }
        }
        if let Some(existing) = state.book.members.values().find(|m| {
            m.name == member.name
                || (member.core.is_some()
                    && m.core.as_ref().map(|core| &core.id) == member.core.as_ref().map(|core| &core.id))
        }) {
            return Err(error(format!(
                "a Home member already uses that name or core id ({}); remove the old entry with `hc home rm {}` on a device that manages the Home, then join again",
                existing.name, existing.name
            )));
        }
        if state.book.members.len() >= 128 {
            return Err(error("Home has reached its member limit"));
        }
        if redemption.ttl.is_some() && member.core.is_none() {
            return Err(error("a sandbox invitation requires a core"));
        }
        let now = clock();
        member.policy = Policy {
            expires_at: redemption.ttl.map(|ttl| now.saturating_add(ttl)),
            outbound_off: redemption.outbound_off,
            inbound: redemption.inbound.clone(),
        };
        let member_key = member.key;
        let member_name = member.name.clone();
        let kind = if redemption.ttl.is_some() {
            "sandbox"
        } else if member.core.is_some() {
            "core"
        } else {
            "client"
        };
        let mut next = state.clone();
        next.prune_expired_tombstones(now, EXPIRED_TOMBSTONE_GRACE);
        next.invites.get_mut(&token).unwrap().used_by = Some(member_key);
        next.book.members.insert(member_key, member);
        next.book.revision += 1;
        next.recent_joins.push(RecentJoin {
            name: member_name.clone(),
            key: member_key,
            kind: kind.into(),
            joined_at: now,
        });
        if next.recent_joins.len() > MAX_RECENT_JOINS {
            let excess = next.recent_joins.len() - MAX_RECENT_JOINS;
            next.recent_joins.drain(..excess);
        }
        next.check_book_size()?;
        self.persist(&mut state, next)?;
        let short_key = member_key.to_string();
        eprintln!("Home: enrolled {member_name} ({kind}, key {})", &short_key[..short_key.len().min(8)]);
        Ok(self.snapshot(member_key))
    }

    pub(super) fn remove(&self, member: &str) -> io::Result<EndpointId> {
        let mut state = self.lock();
        let key = state.book.key(member).ok_or_else(|| error("no such Home member"))?;
        self.revoke(&mut state, &[key])?;
        Ok(key)
    }

    pub(super) fn restore_host(&self, paths: &Paths, home: EndpointId, key: EndpointId) -> io::Result<bool> {
        if home != self.home_key {
            return Ok(false);
        }
        let mut state = self.lock();
        if state.book.host == Some(key) {
            return Ok(false);
        }
        let Some(owner) = state.designated.as_ref() else { return Ok(false) };
        let local = crate::paths::read_state::<Option<crate::api::CoreInfo>>(&paths.state.join("core.json"))?;
        if local.as_ref().is_some_and(|info| &info.id != owner) {
            return Ok(false);
        }
        if local.is_none()
            || !state.book.members.get(&key).is_some_and(|member| {
                member.policy.live(clock()) && member.core.as_ref().is_some_and(|info| &info.id == owner)
            })
            || !crate::home::member::has_key(paths, &state.addr, key)?
        {
            return Err(error("cannot restore Home management without this core's local enrollment"));
        }
        let mut next = state.clone();
        next.book.host = Some(key);
        next.book.revision += 1;
        self.persist(&mut state, next)?;
        Ok(true)
    }

    pub(super) fn leave(&self, request: LeaveRequest) -> io::Result<Option<EndpointId>> {
        if !request.proves_key(self.home_key) {
            return Err(error("invalid leave signature"));
        }
        let mut state = self.lock();
        if state.book.members.contains_key(&request.key) {
            self.revoke(&mut state, &[request.key])?;
            return Ok(Some(request.key));
        }
        Ok(None)
    }

    pub(super) fn removed(&self, probe: RemovalProbe) -> Option<Revocation> {
        let snap = self.read_snapshot();
        if !snap.revoked.contains(&probe.key) || !probe.proves_key(snap.addr.key) {
            return None;
        }
        Some(snap.removal_receipt(probe.key))
    }

    pub(super) fn expire_at(&self, now: u64) -> io::Result<Vec<EndpointId>> {
        let mut state = self.lock();
        let expired: Vec<_> = state.book.members.values().filter(|m| !m.policy.live(now)).map(|m| m.key).collect();
        if !expired.is_empty() {
            self.revoke(&mut state, &expired)?;
        }
        Ok(expired)
    }

    pub(super) async fn expire_members(
        self: &Arc<Self>,
        relay: Option<&iroh_relay::server::http_server::RelayService>,
    ) -> ! {
        let mut changes = self.updates.subscribe();
        loop {
            changes.borrow_and_update();
            let now = clock();
            let deadline = {
                let snap = self.read_snapshot();
                snap.book.members.values().filter_map(|member| member.policy.expires_at).min()
            };
            tokio::select! {
                _ = changes.changed() => {},
                _ = book::until_expiry(deadline, now) => {
                    let shared = self.clone();
                    match tokio::task::spawn_blocking(move || shared.expire_at(clock())).await {
                        Ok(Ok(keys)) => {
                            if let Some(relay) = relay {
                                keys.into_iter().for_each(|key| kick_removed(relay, key));
                            }
                        }
                        Ok(Err(e)) => {
                            eprintln!("Home: cannot remove expired memberships: {e}");
                            tokio::time::sleep(Duration::from_secs(1)).await;
                        }
                        Err(e) => {
                            eprintln!("Home: expiry task failed: {e}");
                            tokio::time::sleep(Duration::from_secs(1)).await;
                        }
                    }
                }
            }
        }
    }

    pub(super) fn revoke(&self, state: &mut State, keys: &[EndpointId]) -> io::Result<()> {
        let now = clock();
        let mut next = state.clone();
        for key in keys {
            if let Some(exp) = next.book.members.get(key).and_then(|member| member.policy.expires_at) {
                next.expired_revoked.insert(*key, now.max(exp));
            }
            if next.book.host == Some(*key) {
                next.book.host = None;
            }
            next.revoked.insert(*key);
        }
        next.book.members.retain(|key, _| !keys.contains(key));
        next.prune_expired_tombstones(now, EXPIRED_TOMBSTONE_GRACE);
        next.book.revision += 1;
        self.persist(state, next)?;
        self.hints.lock().unwrap_or_else(|p| p.into_inner()).retain(|key, _| !keys.contains(key));
        self.pending_hints.lock().unwrap_or_else(|p| p.into_inner()).retain(|key, _| !keys.contains(key));
        self.hint_published_at.lock().unwrap_or_else(|p| p.into_inner()).retain(|key, _| !keys.contains(key));
        Ok(())
    }

    pub(super) fn access(&self, member: &str, selectors: &[String], outbound: Option<Outbound>) -> io::Result<Value> {
        let mut state = self.lock();
        let key = state.book.key(member).ok_or_else(|| error("no such Home member"))?;
        let inbound = inbound(&state.book, selectors)?;
        let mut next = state.clone();
        let policy = &mut next.book.members.get_mut(&key).unwrap().policy;
        if let Some(inbound) = inbound {
            policy.inbound = inbound;
        }
        if let Some(outbound) = outbound {
            policy.outbound_off = matches!(outbound, Outbound::Off);
        }
        let mut warning = None;
        if state.book.members[&key].policy != *policy {
            let restriction = policy_narrows(&state.book.members[&key].policy, policy);
            next.book.revision += 1;
            warning = next.check_book_growth(Some(&state), restriction)?;
            self.persist(&mut state, next)?;
        }
        let member = &state.book.members[&key];
        let mut out = json!({"member": member, "policy": member.policy});
        if let Some(names) = inbound_names(&state.book, &member.policy) {
            out["inbound_names"] = json!(names);
        }
        if let Some(warn) = warning {
            eprintln!("Home: {warn}");
            out["warning"] = warn.into();
        }
        Ok(out)
    }

    pub(super) fn persist(&self, state: &mut State, next: State) -> io::Result<()> {
        let updated = next.book.revision != state.book.revision;
        // Sign into a local value and publish to ReadSnapshot ONLY after durable save succeeds.
        let signed = if updated {
            SignedBook::new(&next.book, &SecretKey::from_bytes(&next.key))?
        } else {
            self.read_snapshot().signed_book.clone()
        };
        save(&self.path, &next)?;
        let snapshot = Arc::new(ReadSnapshot::from_state(&next, signed));
        *self.read.write().unwrap_or_else(|p| p.into_inner()) = snapshot;
        *state = next;
        if updated {
            self.updates.send_replace(());
        }
        Ok(())
    }

    pub(super) async fn refresh_leaf(
        self: &Arc<Self>,
        leaf: &Arc<https::Leaf>,
        bound: &[SocketAddr],
    ) -> io::Result<()> {
        let primary = self.read_snapshot().addr.server.clone();
        let known = net::known_servers(&primary, bound).await;
        let shared = self.clone();
        let leaf = leaf.clone();
        tokio::task::spawn_blocking(move || {
            let mut state = shared.lock();
            let mut next = state.clone();
            let pruned = next.prune_expired_tombstones(clock(), EXPIRED_TOMBSTONE_GRACE);
            let known_changed = next.set_known(known);
            let public_home = !next.addr.relay_off && !next.addr.loopback();
            let renew = (known_changed && !public_home) || next.renewal_due();
            if renew {
                https::issue_leaf(&mut next)?;
            }
            if known_changed || renew || pruned {
                shared.persist(&mut state, next)?;
                if renew {
                    leaf.reload(&state)?;
                }
            }
            Ok(())
        })
        .await
        .map_err(error)?
    }
}

fn policy_narrows(prev: &Policy, next: &Policy) -> bool {
    let outbound_ok = next.outbound_off || !prev.outbound_off;
    let inbound_ok = match (&prev.inbound, &next.inbound) {
        (_, Inbound::Nobody) | (Inbound::Everyone, _) => true,
        (Inbound::Selected(before), Inbound::Selected(after)) => after.is_subset(before),
        (Inbound::Selected(_), Inbound::Everyone) => false,
        (Inbound::Nobody, Inbound::Selected(_) | Inbound::Everyone) => false,
    };
    outbound_ok && inbound_ok
}

fn inbound(book: &Book, selectors: &[String]) -> io::Result<Option<Inbound>> {
    Ok(match selectors {
        [] => None,
        [one] if one == "everyone" => Some(Inbound::Everyone),
        [one] if one == "nobody" => Some(Inbound::Nobody),
        select => Some(Inbound::Selected(
            select
                .iter()
                .map(|name| book.key(name).ok_or_else(|| error(format!("no Home member named {name}"))))
                .collect::<io::Result<_>>()?,
        )),
    })
}

pub(super) fn save(path: &Path, state: &State) -> io::Result<()> {
    write_secret(path, &serde_json::to_vec(state)?)
}

impl State {
    #[cfg(test)]
    pub(super) fn with_leaf(server: Server, qad: Option<u16>, relay_off: bool) -> io::Result<Self> {
        let mut state = Self::new(server, qad, relay_off)?;
        https::issue_leaf(&mut state)?;
        Ok(state)
    }

    pub(super) fn new(server: Server, qad: Option<u16>, relay_off: bool) -> io::Result<Self> {
        let (ca, ca_key) = https::authority()?;
        let key = SecretKey::generate();
        let addr =
            HomeAddr { server, qad, ca_sha256: book::hash(&ca), key: key.public(), known: Vec::new(), relay_off };
        Ok(Self {
            addr,
            key: key.to_bytes(),
            cert: Vec::new(),
            ca,
            leaf_key: Vec::new(),
            ca_key,
            leaf_expires_at: 0,
            book: Book::default(),
            invites: BTreeMap::new(),
            revoked: BTreeSet::new(),
            expired_revoked: BTreeMap::new(),
            designated: None,
            recent_joins: Vec::new(),
        })
    }

    pub(super) fn prune_expired_tombstones(&mut self, now: u64, grace: u64) -> bool {
        let mut pruned = false;
        self.expired_revoked.retain(|key, &mut expired_at| {
            let keep = now.saturating_sub(expired_at) < grace;
            if !keep {
                self.revoked.remove(key);
                pruned = true;
            }
            keep
        });
        pruned
    }

    pub(super) fn renewal_due(&self) -> bool {
        self.leaf_expires_at <= clock() + 7 * 86_400
    }

    pub(super) fn check_book_size(&self) -> io::Result<()> {
        self.check_book_growth(None, false).map(|_| ())
    }

    pub(super) fn check_book_growth(&self, previous: Option<&Self>, restriction: bool) -> io::Result<Option<String>> {
        let key = SecretKey::from_bytes(&self.key);
        let signed = SignedBook::new(&self.book, &key)?;
        let next_len = serde_json::to_vec(&signed)?.len();
        let frame_len = serde_json::to_vec(&Control::Book(Snapshot { book: signed, hints: Hints::new() }))?.len();
        // Permission withdrawals/narrowings are permitted all the way up to the 512 KiB wire limit;
        // growth (enrollments & widening edits) stays under MAX_SIGNED_BOOK to preserve headroom.
        if (next_len <= book::MAX_SIGNED_BOOK || restriction) && frame_len <= book::MAX_BOOK {
            return Ok(None);
        }
        if let Some(prev) = previous {
            let prev_len = serde_json::to_vec(&SignedBook::new(&prev.book, &key)?)?.len();
            if next_len < prev_len {
                let warning = (frame_len > book::MAX_BOOK).then(|| {
                    "Home member list was reduced but still exceeds the 512 KiB wire limit; remove more members or shorten selected access lists before members can receive updates".into()
                });
                return Ok(warning);
            }
        }
        if restriction {
            return Err(error(
                "Home member list would exceed the 512 KiB wire limit with this selected list; use `--inbound nobody` or `hc home rm <member>` instead",
            ));
        }
        Err(error(
            "Home member list has reached its size limit; shorten selected access lists or remove unused members",
        ))
    }

    pub(super) fn set_known(&mut self, known: Vec<Server>) -> bool {
        self.addr.known = known;
        if self.book.home.as_ref() == Some(&self.addr) {
            return false;
        }
        self.book.home = Some(self.addr.clone());
        self.book.revision += 1;
        true
    }

    pub(super) fn include_owner(&mut self, path: &Path, paths: &Paths, fresh: bool) -> io::Result<()> {
        let info = if let (Some(id), Some(key)) = (&self.designated, self.book.host) {
            match crate::paths::read_state::<Option<crate::api::CoreInfo>>(&paths.state.join("core.json"))? {
                Some(info) if &info.id == id && crate::home::member::has_key(paths, &self.addr, key)? => info,
                _ => {
                    self.book.host = None;
                    self.book.revision += 1;
                    return save(path, self);
                }
            }
        } else if fresh {
            crate::home::member::core_info(paths)?
        } else {
            return save(path, self);
        };
        let addr = self.addr.clone();
        crate::home::member::designate(paths, &addr, info, |member| {
            if let Some(existing) = self.book.host {
                if existing != member.key {
                    return Err(error("the designated core's Home key is missing"));
                }
            } else {
                if self.book.key(&member.name).is_some() {
                    return Err(error("the designated core's name is already used"));
                }
                self.designated = member.core.as_ref().map(|info| info.id.clone());
                self.book.host = Some(member.key);
                self.book.members.insert(member.key, member);
                self.book.revision += 1;
            }
            save(path, self)?;
            let book = SignedBook::new(&self.book, &SecretKey::from_bytes(&self.key))?;
            Ok(Snapshot { book, hints: Hints::default() })
        })
    }
}
