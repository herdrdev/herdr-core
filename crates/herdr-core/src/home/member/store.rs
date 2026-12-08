use crate::home::book::{self, Book, Enroll, Hints, HomeAddr, Invite, Member, Snapshot, clock};
use crate::home::net::error;
use crate::home::removed_error;
use crate::home::service::{self, Join};
use crate::paths::{Paths, read_state, write_secret, write_secret_nosync};
use iroh::{EndpointId, SecretKey};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::time::Duration;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Local {
    pub home: HomeAddr,
    pub key: [u8; 32],
    pub request_id: [u8; 32],
    pub snapshot: Option<Snapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked: Option<book::Revocation>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub seen_removed: BTreeSet<EndpointId>,
    #[serde(skip)]
    pub dirty: bool,
}

impl Local {
    fn fresh(home: &HomeAddr, request_id: [u8; 32]) -> Self {
        Self {
            home: home.clone(),
            key: SecretKey::generate().to_bytes(),
            request_id,
            snapshot: None,
            revoked: None,
            seen_removed: BTreeSet::new(),
            dirty: false,
        }
    }
}

#[derive(Default, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(super) struct Ports {
    #[serde(default)]
    pub v4: u16,
    #[serde(default)]
    pub v6: u16,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_ip: BTreeMap<IpAddr, u16>,
}

impl Ports {
    pub(super) fn apply(&self, mut addr: SocketAddr) -> SocketAddr {
        if let Some(&port) = self.by_ip.get(&addr.ip().to_canonical()).filter(|&&port| port != 0) {
            addr.set_port(port);
        }
        addr
    }

    pub(super) fn from_bound(binds: &[SocketAddr], sockets: &[SocketAddr]) -> Self {
        let mut by_ip = BTreeMap::new();
        for addr in sockets {
            by_ip.insert(addr.ip().to_canonical(), addr.port());
        }
        let family_port = |v4: bool| {
            binds
                .iter()
                .map(|addr| addr.ip().to_canonical())
                .filter(|ip| ip.is_ipv4() == v4)
                .find_map(|ip| by_ip.get(&ip).copied())
                .or_else(|| by_ip.iter().find(|(ip, _)| ip.is_ipv4() == v4).map(|(_, &port)| port))
                .unwrap_or(0)
        };
        Self { v4: family_port(true), v6: family_port(false), by_ip }
    }
}

pub(super) fn record_removed_keys(seen: &mut BTreeSet<EndpointId>, previous: &Book, next: &Book, self_key: EndpointId) {
    for &key in previous.members.keys() {
        if key != self_key && !next.members.contains_key(&key) {
            seen.insert(key);
        }
    }
}

/// Returns the highest authenticated revision cached for `addr` on this device
/// (across both the signed member book and any signed removal receipt).
/// Returns `Ok(None)` only when no witness for this Home exists; read, JSON, or
/// signature verification errors are propagated so Home startup fails closed.
pub(in crate::home) fn cached_revision(paths: &Paths, addr: &HomeAddr) -> io::Result<Option<u64>> {
    let file = paths.state.join("home-member.json");
    let Some(local) = read_state::<Option<Local>>(&file)? else { return Ok(None) };
    if !local.home.identity_matches(addr) {
        return Ok(None);
    }
    let key = SecretKey::from_bytes(&local.key).public();
    let mut best = None;
    if let Some(snapshot) = &local.snapshot {
        best = Some(snapshot.book.verify(addr.key)?.revision);
    }
    if let Some(receipt) = &local.revoked {
        receipt.verify(addr.key, key, best.unwrap_or(0))?;
        best = Some(best.unwrap_or(0).max(receipt.revision()));
    }
    Ok(best)
}

/// Verified details of the Home's designated host core from this device's signed enrollment.
pub(in crate::home) struct HomeHost {
    pub addr: HomeAddr,
    pub host_key: EndpointId,
    pub host_core_id: String,
}

pub(in crate::home) fn home_host_info(paths: &Paths) -> io::Result<Option<HomeHost>> {
    let file = paths.state.join("home-member.json");
    let Some(local) = read_state::<Option<Local>>(&file)? else { return Ok(None) };
    if local.revoked.is_some() {
        return Ok(None);
    }
    let Some(snapshot) = &local.snapshot else { return Ok(None) };
    let book = snapshot.book.verify(local.home.key)?;
    let Some(host_key) = book.host else { return Ok(None) };
    let Some(host_core_id) = book.members.get(&host_key).and_then(|m| m.core.as_ref()).map(|c| c.id.clone()) else {
        return Ok(None);
    };
    let addr = book.home.filter(|h| h.identity_matches(&local.home)).unwrap_or(local.home);
    Ok(Some(HomeHost { addr, host_key, host_core_id }))
}

pub(in crate::home) fn notify_core(paths: &Paths) -> io::Result<()> {
    if let Ok(stream) = crate::platform::connect(&paths.socket) {
        crate::client::call(&stream, "home.reload", json!({})).map_err(|e| error(e.message))?;
    }
    Ok(())
}

pub(super) fn save_local(path: &Path, data: &Local) -> io::Result<()> {
    write_secret(path, &serde_json::to_vec(data)?)
}

pub(super) fn load_hints(paths: &Paths) -> Hints {
    read_state(&paths.state.join("home-hints.json")).unwrap_or_default()
}

pub(super) fn save_hints(paths: &Paths, hints: &Hints) {
    if let Ok(bytes) = serde_json::to_vec(hints)
        && let Err(err) = write_secret_nosync(&paths.state.join("home-hints.json"), &bytes)
    {
        eprintln!("core: cannot cache Home hints: {err}");
    }
}

pub(super) async fn try_persist_local(paths: &Paths, local: &mut Local) -> bool {
    match save_current(paths, local).await {
        Ok(()) => {
            local.dirty = false;
            true
        }
        Err(err) => {
            eprintln!("core: cannot save Home member list (will retry): {err}");
            false
        }
    }
}

pub(super) async fn save_current(paths: &Paths, data: &Local) -> io::Result<()> {
    let _lock = loop {
        if let Some(lock) = join_lock(paths)? {
            break lock;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    let path = paths.state.join("home-member.json");
    let current: Option<Local> = read_state(&path)?;
    let Some(current) = current.filter(|current| current.key == data.key && current.request_id == data.request_id)
    else {
        return Err(error("Home enrollment changed on this core"));
    };
    if let (Some(next), Some(previous)) = (&data.snapshot, &current.snapshot) {
        next.book.verify_update(data.home.key, &previous.book)?;
    }
    save_local(&path, data)
}

pub(super) fn join_lock(paths: &Paths) -> io::Result<Option<std::fs::File>> {
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(paths.state.join("home-join.lock"))?;
    Ok(crate::platform::try_lock(&lock).then_some(lock))
}

pub(in crate::home) fn core_info(paths: &Paths) -> io::Result<crate::api::CoreInfo> {
    let stream = crate::client::connect_or_start(paths).map_err(|e| error(e.message))?;
    let hello = crate::client::call(&stream, "hello", json!({})).map_err(|e| error(e.message))?;
    if !hello["features"]
        .as_array()
        .is_some_and(|features| features.iter().any(|feature| feature == crate::home::FEATURE))
    {
        return Err(error("this running core does not support Home; run `hc server restart` or `hc update`"));
    }
    Ok(serde_json::from_value(hello["core"].clone())?)
}

fn is_live_local(local: &Local) -> bool {
    if local.revoked.is_some() {
        return false;
    }
    let Some(snapshot) = &local.snapshot else {
        return false;
    };
    let Ok(book) = snapshot.book.verify(local.home.key) else {
        return false;
    };
    let key = SecretKey::from_bytes(&local.key).public();
    book.members.get(&key).is_some_and(|member| member.policy.live(clock()))
}

pub(in crate::home) fn has_key(paths: &Paths, addr: &HomeAddr, key: EndpointId) -> io::Result<bool> {
    let file = paths.state.join("home-member.json");
    Ok(matches!(
        read_state::<Option<Local>>(&file)?,
        Some(local)
            if local.home.identity_matches(addr)
                && local.revoked.is_none()
                && SecretKey::from_bytes(&local.key).public() == key
    ))
}

pub(in crate::home) fn designate(
    paths: &Paths,
    addr: &HomeAddr,
    info: crate::api::CoreInfo,
    record: impl FnOnce(Member) -> io::Result<Snapshot>,
) -> io::Result<()> {
    paths.create_dirs()?;
    let _lock = join_lock(paths)?.ok_or_else(|| error("another join is running"))?;
    let file = paths.state.join("home-member.json");
    let mut local = match read_state::<Option<Local>>(&file)? {
        Some(local) if local.home.identity_matches(addr) && local.revoked.is_none() => local,
        Some(local) if is_live_local(&local) => {
            return Err(error("this session already joined another Home; run `hc home leave` first"));
        }
        _ => Local::fresh(addr, book::hash(addr.key.as_bytes())),
    };
    let key = SecretKey::from_bytes(&local.key).public();
    let member = Member { key, name: info.name.clone(), core: Some(info), policy: Default::default() };
    let mut snapshot = record(member)?;
    let cached_hints = load_hints(paths);
    if let Some(previous) = local.snapshot {
        let prev_book = previous.book.verify(addr.key)?;
        let book = snapshot.book.verify_after(addr.key, &previous.book, prev_book.revision)?;
        record_removed_keys(&mut local.seen_removed, &prev_book, &book, key);
        let active_addr = book.home.as_ref().unwrap_or(addr);
        merge_hints(&mut snapshot.hints, &cached_hints, &book, active_addr, key);
    }
    save_hints(paths, &snapshot.hints);
    snapshot.hints.clear();
    local.home = addr.clone();
    local.snapshot = Some(snapshot);
    save_local(&file, &local)
}

pub(in crate::home) fn join(paths: &Paths, args: Join, invite: Invite) -> io::Result<Value> {
    join_inner(paths, args.name, false, invite)
}

pub(in crate::home) fn join_client(paths: &Paths, name: Option<String>, invite: Invite) -> io::Result<Value> {
    join_inner(paths, name, true, invite)
}

fn join_inner(paths: &Paths, name: Option<String>, client: bool, invite: Invite) -> io::Result<Value> {
    paths.create_dirs()?;
    let _lock = join_lock(paths)?.ok_or_else(|| error("another join is running"))?;
    let file = paths.state.join("home-member.json");
    let previous: Option<Local> = read_state(&file)?;
    let request_id = book::hash(invite.token.as_bytes());
    let mut enrolled = None;
    let mut local = match previous {
        Some(local) if local.request_id == request_id && local.home.identity_matches(&invite.home) => local,
        Some(local) if local.snapshot.is_some() && local.revoked.is_none() => {
            let book = local.snapshot.as_ref().unwrap().book.verify(local.home.key)?;
            let old_key = SecretKey::from_bytes(&local.key);
            if let Some(member) = book.members.get(&old_key.public()).filter(|m| m.policy.live(clock())) {
                if local.home.identity_matches(&invite.home) {
                    let removed_on_home = service::runtime()?
                        .block_on(service::removed(&invite.home, &old_key))
                        .ok()
                        .flatten()
                        .is_some_and(|receipt| receipt.verify(local.home.key, old_key.public(), book.revision).is_ok());
                    if removed_on_home {
                        Local::fresh(&invite.home, request_id)
                    } else if local.home.same_transport(&invite.home) {
                        return Err(error(
                            "this session already joined this Home; run `hc home leave` first to replace it",
                        ));
                    } else {
                        enrolled = Some(member.clone());
                        local
                    }
                } else {
                    return Err(error("this session already joined another Home; run `hc home leave` first"));
                }
            } else {
                Local::fresh(&invite.home, request_id)
            }
        }
        _ => Local::fresh(&invite.home, request_id),
    };
    let key = SecretKey::from_bytes(&local.key);
    let core = if client { None } else { Some(core_info(paths)?) };
    let name = name.or_else(|| core.as_ref().map(|info| info.name.clone())).unwrap_or_else(|| "client".into());
    crate::addr::check_name(&name).map_err(|e| error(e.message))?;
    if let Some(snapshot) = &local.snapshot
        && enrolled.is_none()
    {
        if local.revoked.is_some() {
            return Err(removed_error());
        }
        let book = snapshot.book.verify(local.home.key)?;
        let member =
            book.members.get(&key.public()).filter(|member| member.policy.live(clock())).ok_or_else(removed_error)?;
        let restored = !client && service::restore_host(&local.home, key.public())?;
        drop(_lock);
        if restored {
            notify_core(paths)?;
        }
        return Ok(json!({"joined": member.name, "key": member.key}));
    }
    let addr = invite.home.clone();
    if local.snapshot.is_none() {
        save_local(&file, &local)?;
    }
    if enrolled
        .as_ref()
        .is_some_and(|member| member.core.as_ref().map(|info| &info.id) != core.as_ref().map(|info| &info.id))
    {
        return Err(error("Home enrollment does not belong to this session"));
    }
    let member = enrolled.unwrap_or(Member { key: key.public(), name, core, policy: Default::default() });
    let request = Enroll::new(invite, member, &key)?;
    let mut snapshot = service::runtime()?.block_on(service::enroll(&addr, request))?;
    let cached_hints = load_hints(paths);
    let book = if let Some(previous) = &local.snapshot {
        let prev_book = previous.book.verify(addr.key)?;
        let book = snapshot.book.verify_after(addr.key, &previous.book, prev_book.revision)?;
        record_removed_keys(&mut local.seen_removed, &prev_book, &book, key.public());
        let active_addr = book.home.as_ref().unwrap_or(&addr);
        merge_hints(&mut snapshot.hints, &cached_hints, &book, active_addr, key.public());
        book
    } else {
        let book = snapshot.book.verify(addr.key)?;
        let active_addr = book.home.as_ref().unwrap_or(&addr);
        merge_hints(&mut snapshot.hints, &Hints::default(), &book, active_addr, key.public());
        book
    };
    let member = book.members.get(&key.public()).ok_or_else(|| error("Home did not enroll this key"))?;
    save_hints(paths, &snapshot.hints);
    snapshot.hints.clear();
    local.home = book.home.filter(|home| home.identity_matches(&addr)).unwrap_or(addr);
    local.request_id = request_id;
    local.snapshot = Some(snapshot);
    save_local(&file, &local)?;
    if !client {
        service::restore_host(&local.home, key.public())?;
    }
    drop(_lock);
    if !client {
        notify_core(paths)?;
    }
    Ok(json!({"joined": member.name, "key": member.key}))
}

pub(super) fn merge_hints(hints: &mut Hints, previous: &Hints, book: &Book, home: &HomeAddr, me: EndpointId) {
    let now = clock();
    let can_dial = |key: &EndpointId| book.allows(me, *key, now);
    hints.retain(|key, addrs| {
        if !can_dial(key) {
            return false;
        }
        addrs.retain(|addr| home.valid_hint(*addr));
        !addrs.is_empty()
    });
    for (key, addresses) in previous {
        if can_dial(key) {
            let valid: Vec<SocketAddr> = addresses.iter().copied().filter(|addr| home.valid_hint(*addr)).collect();
            if !valid.is_empty() {
                hints.entry(*key).or_insert(valid);
            }
        }
    }
}
