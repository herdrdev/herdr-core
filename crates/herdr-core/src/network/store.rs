use super::chain::{ChainEntry, EquivocationProof, NetworkState, VERSION_MISMATCH, valid_member_name};
use crate::paths::{Paths, read_state, write_atomic, write_secret, write_secret_nosync};
use iroh::{EndpointId, SecretKey};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const LOCAL_NETWORK_VERSION: u8 = 1;

pub type Hints = BTreeMap<EndpointId, Vec<SocketAddr>>;
pub type PeerRelays = BTreeMap<EndpointId, String>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NetworkMode {
    Hosted {
        cloud_url: String,
        #[serde(default)]
        relays: Vec<String>,
    },
    SelfHosted {
        mirror_url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ca_sha256: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedTicket {
    pub token: String,
    pub exp: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingJoin {
    pub key: [u8; 32],
    pub network_id: [u8; 32],
    pub admin_key: EndpointId,
    pub invite_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bootstrap_ticket: Option<CachedTicket>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relays: Vec<String>,
    pub created_at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingLogin {
    pub key: [u8; 32],
    pub cloud_url: String,
    pub genesis: ChainEntry,
    pub created_at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingClaim {
    pub key: [u8; 32],
    pub mirror_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_sha256: Option<String>,
    pub genesis: ChainEntry,
    pub created_at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalNetwork {
    pub version: u8,
    pub key: [u8; 32],
    pub network_id: [u8; 32],
    pub mode: NetworkMode,
    pub entries: Vec<ChainEntry>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub seen_removed: BTreeSet<EndpointId>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub blocked: BTreeSet<EndpointId>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub hidden: BTreeSet<EndpointId>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub names: BTreeMap<EndpointId, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticket: Option<CachedTicket>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub relay_cut: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub equivocation: Option<EquivocationProof>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_name: Option<String>,
}

impl LocalNetwork {
    pub fn new(key: [u8; 32], network_id: [u8; 32], mode: NetworkMode, entries: Vec<ChainEntry>) -> Self {
        Self {
            version: LOCAL_NETWORK_VERSION,
            key,
            network_id,
            mode,
            entries,
            seen_removed: BTreeSet::new(),
            blocked: BTreeSet::new(),
            hidden: BTreeSet::new(),
            names: BTreeMap::new(),
            ticket: None,
            relay_cut: false,
            equivocation: None,
            self_name: None,
        }
    }

    pub(super) fn hosted_relay_state(&self, now: u64) -> Option<&'static str> {
        matches!(self.mode, NetworkMode::Hosted { .. }).then(|| {
            if self.relay_cut {
                "cut"
            } else {
                match &self.ticket {
                    Some(ticket) if ticket.exp > now => "ok",
                    Some(_) => "expired",
                    None => "unreachable",
                }
            }
        })
    }

    pub fn secret_key(&self) -> SecretKey {
        SecretKey::from_bytes(&self.key)
    }

    pub fn public_key(&self) -> EndpointId {
        self.secret_key().public()
    }

    pub fn replay(&self) -> io::Result<NetworkState> {
        let state = NetworkState::replay(&self.entries)?;
        if state.network_id != self.network_id {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "stored network_id does not match chain genesis"));
        }
        Ok(state)
    }

    /// Binds `candidate` to `key` only on first sighting; gossip never renames an already-named key.
    pub fn record_first_seen_name(&mut self, key: EndpointId, candidate: &str) -> bool {
        if !valid_member_name(candidate) || self.names.contains_key(&key) {
            return false;
        }
        self.names.insert(key, candidate.to_string());
        true
    }

    pub fn display_name_for(&self, state: &NetworkState, key: EndpointId) -> String {
        let hex = key.to_string();
        let Some(name) = self.names.get(&key) else {
            return hex[..8].to_string();
        };
        let collides = state
            .members
            .keys()
            .any(|&other| other != key && self.names.get(&other).is_some_and(|other_name| other_name == name));
        if collides { format!("{name}~{}", &hex[..4]) } else { name.clone() }
    }

    pub fn resolve_member(&self, state: &NetworkState, query: &str) -> Result<EndpointId, String> {
        let q = query.trim();
        if q.is_empty() {
            return Err("member name or key cannot be empty".into());
        }

        if q.len() == 64
            && let Ok(key) = q.to_ascii_lowercase().parse::<EndpointId>()
        {
            return state.members.contains_key(&key).then_some(key).ok_or_else(|| format!("unknown member {q:?}"));
        }

        if let Some((name_part, hex_prefix)) = q.split_once('~') {
            if !name_part.is_empty() && hex_prefix.len() >= 4 && hex_prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
                let prefix = hex_prefix.to_ascii_lowercase();
                let matches: Vec<EndpointId> = state
                    .members
                    .keys()
                    .copied()
                    .filter(|k| self.names.get(k).is_some_and(|n| n == name_part) && k.to_string().starts_with(&prefix))
                    .collect();
                return finish_resolve(q, matches);
            }
            return Err(format!("unknown member {q:?}"));
        }

        let name_matches: Vec<EndpointId> =
            state.members.keys().copied().filter(|k| self.names.get(k).is_some_and(|n| n == q)).collect();
        if !name_matches.is_empty() {
            return finish_resolve(q, name_matches);
        }

        if q.len() >= 4 && q.bytes().all(|b| b.is_ascii_hexdigit()) {
            let prefix = q.to_ascii_lowercase();
            let hex_matches: Vec<EndpointId> =
                state.members.keys().copied().filter(|k| k.to_string().starts_with(&prefix)).collect();
            return finish_resolve(q, hex_matches);
        }

        Err(format!("unknown member {q:?}"))
    }
}

fn finish_resolve(query: &str, matches: Vec<EndpointId>) -> Result<EndpointId, String> {
    match matches.as_slice() {
        [only] => Ok(*only),
        [] => Err(format!("unknown member {query:?}")),
        many => {
            let shorts: Vec<String> = many.iter().map(|k| k.to_string()[..8].to_string()).collect();
            Err(format!("ambiguous member {query:?}: matches {} (specify a longer key prefix)", shorts.join(", ")))
        }
    }
}

#[derive(Clone, Default, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Ports {
    #[serde(default)]
    pub v4: u16,
    #[serde(default)]
    pub v6: u16,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_ip: BTreeMap<IpAddr, u16>,
}

impl Ports {
    pub fn apply(&self, mut addr: SocketAddr) -> SocketAddr {
        if let Some(&port) = self.by_ip.get(&addr.ip().to_canonical()).filter(|&&port| port != 0) {
            addr.set_port(port);
        }
        addr
    }

    pub fn from_bound(binds: &[SocketAddr], sockets: &[SocketAddr]) -> Self {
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

pub fn network_path(paths: &Paths) -> PathBuf {
    paths.state.join("network.json")
}

pub fn pending_join_path(paths: &Paths) -> PathBuf {
    paths.state.join("network-pending-join.json")
}

pub fn pending_login_path(paths: &Paths) -> PathBuf {
    paths.state.join("network-pending-login.json")
}

pub fn pending_claim_path(paths: &Paths) -> PathBuf {
    paths.state.join("network-pending-claim.json")
}

pub fn lock_path(paths: &Paths) -> PathBuf {
    paths.state.join("network.lock")
}

pub fn hints_path(paths: &Paths) -> PathBuf {
    paths.state.join("network-hints.json")
}

pub fn peer_relays_path(paths: &Paths) -> PathBuf {
    paths.state.join("network-peer-relays.json")
}

pub fn udp_path(paths: &Paths) -> PathBuf {
    paths.state.join("network-udp.json")
}

pub fn try_lock(paths: &Paths) -> io::Result<Option<std::fs::File>> {
    crate::platform::private_dir(&paths.state)?;
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(lock_path(paths))?;
    Ok(crate::platform::try_lock(&lock).then_some(lock))
}

pub fn lock_now(paths: &Paths) -> io::Result<std::fs::File> {
    try_lock(paths)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "another network operation is in progress"))
}

pub async fn acquire_lock(paths: &Paths) -> io::Result<std::fs::File> {
    loop {
        if let Some(lock) = try_lock(paths)? {
            return Ok(lock);
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

pub fn load_optional<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    read_state(path)
}

pub fn save_secret_json<T: Serialize>(paths: &Paths, path: &Path, data: &T) -> io::Result<()> {
    crate::platform::private_dir(&paths.state)?;
    write_secret(path, &serde_json::to_vec(data)?)
}

pub fn remove_if_exists(path: &Path) -> io::Result<bool> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

pub fn load_network(paths: &Paths) -> io::Result<Option<LocalNetwork>> {
    let Some(local) = load_optional::<LocalNetwork>(&network_path(paths))? else {
        return Ok(None);
    };
    if local.version > LOCAL_NETWORK_VERSION {
        return Err(io::Error::new(io::ErrorKind::InvalidData, VERSION_MISMATCH));
    }
    if local.version != LOCAL_NETWORK_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unsupported local network version {}", local.version),
        ));
    }
    Ok(Some(local))
}

fn acquire_lock_blocking(paths: &Paths) -> io::Result<std::fs::File> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(lock) = try_lock(paths)? {
            return Ok(lock);
        }
        if std::time::Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::WouldBlock, "another network operation is in progress"));
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

pub fn save_network(paths: &Paths, data: &LocalNetwork) -> io::Result<()> {
    save_secret_json(paths, &network_path(paths), data)
}

/// Atomically updates `network.json` under the state lock only if the on-disk enrollment still
/// matches `data.network_id` and `data.key`. Prevents background tasks from resurrecting a left
/// enrollment or overwriting a replaced one.
pub fn save_matching_network(paths: &Paths, data: &LocalNetwork) -> io::Result<bool> {
    let _lock = acquire_lock_blocking(paths)?;
    let Some(current) = load_network(paths)? else {
        return Ok(false);
    };
    if current.network_id != data.network_id || current.key != data.key {
        return Ok(false);
    }
    save_network(paths, data)?;
    Ok(true)
}

pub fn delete_network(paths: &Paths) -> io::Result<bool> {
    remove_if_exists(&network_path(paths))
}

pub fn load_hints(paths: &Paths) -> Hints {
    read_state(&hints_path(paths)).unwrap_or_default()
}

pub fn save_hints(paths: &Paths, hints: &Hints) -> io::Result<()> {
    crate::platform::private_dir(&paths.state)?;
    write_secret_nosync(&hints_path(paths), &serde_json::to_vec(hints)?)
}

pub fn load_peer_relays(paths: &Paths) -> PeerRelays {
    read_state(&peer_relays_path(paths)).unwrap_or_default()
}

pub fn save_peer_relays(paths: &Paths, relays: &PeerRelays) -> io::Result<()> {
    crate::platform::private_dir(&paths.state)?;
    write_secret_nosync(&peer_relays_path(paths), &serde_json::to_vec(relays)?)
}

pub fn load_ports(paths: &Paths) -> Ports {
    read_state(&udp_path(paths)).unwrap_or_default()
}

pub fn save_ports(paths: &Paths, ports: &Ports) -> io::Result<()> {
    crate::platform::private_dir(&paths.state)?;
    write_atomic(&udp_path(paths), &serde_json::to_vec(ports)?)
}

pub fn record_removed_keys(
    seen: &mut BTreeSet<EndpointId>,
    prev_state: &NetworkState,
    next_state: &NetworkState,
    self_key: EndpointId,
) {
    for &key in prev_state.members.keys() {
        if key != self_key && !next_state.members.contains_key(&key) {
            seen.insert(key);
        }
    }
    for &key in &next_state.revoked {
        if key != self_key {
            seen.insert(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::chain::{Op, RelayEndpoint, Scope, sign_join_pop};
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempPaths {
        root: PathBuf,
        paths: Paths,
    }

    impl TempPaths {
        fn new(label: &str) -> Self {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let root = crate::test_tmp().join(format!("hc-net-store-{label}-{}-{n}", std::process::id()));
            let state = root.join("state");
            std::fs::create_dir_all(&state).unwrap();
            let paths = Paths {
                socket: root.join("core.sock"),
                holder_socket: root.join("core.holder.sock"),
                config: root.join("config.toml"),
                state,
            };
            Self { root, paths }
        }
    }

    impl Drop for TempPaths {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn make_local(founder: &SecretKey) -> (LocalNetwork, NetworkState) {
        let genesis = ChainEntry::sign_genesis(
            &Op::Genesis {
                version: 1,
                created_at: 1_700_000_000,
                founding_admin: founder.public(),
                relays: vec![RelayEndpoint {
                    url: "https://relay-eu1.herdr.dev".into(),
                    qad_port: None,
                    ca_sha256: None,
                }],
                recovery_pubkey: None,
                salt: [5u8; 32],
            },
            founder,
        )
        .unwrap();
        let state = NetworkState::from_genesis(&genesis).unwrap();
        let local = LocalNetwork {
            version: LOCAL_NETWORK_VERSION,
            key: founder.to_bytes(),
            network_id: state.network_id,
            mode: NetworkMode::Hosted {
                cloud_url: "https://cloud.herdr.dev".into(),
                relays: vec!["https://relay-eu1.herdr.dev".into()],
            },
            entries: vec![genesis],
            seen_removed: BTreeSet::new(),
            blocked: BTreeSet::new(),
            hidden: BTreeSet::new(),
            names: BTreeMap::new(),
            ticket: Some(CachedTicket { token: "tok.sig".into(), exp: 1_700_086_400 }),
            relay_cut: false,
            equivocation: None,
            self_name: Some("laptop".into()),
        };
        (local, state)
    }

    #[test]
    fn store_roundtrip_pending_files_hints_and_ports() {
        let tmp = TempPaths::new("roundtrip");
        let founder = SecretKey::generate();
        let (local, _) = make_local(&founder);

        assert_eq!(load_network(&tmp.paths).unwrap(), None);
        save_network(&tmp.paths, &local).unwrap();
        assert_eq!(load_network(&tmp.paths).unwrap(), Some(local.clone()));
        assert!(local.replay().is_ok());
        assert!(delete_network(&tmp.paths).unwrap());
        assert!(!delete_network(&tmp.paths).unwrap());

        let pending_join = PendingJoin {
            key: SecretKey::generate().to_bytes(),
            network_id: local.network_id,
            admin_key: founder.public(),
            invite_hash: "aa".repeat(32),
            bootstrap_ticket: Some(CachedTicket { token: "boot".into(), exp: 999 }),
            relays: vec!["https://relay-eu1.herdr.dev".into(), "https://relay-us1.herdr.dev".into()],
            created_at: 100,
        };
        let join_path = pending_join_path(&tmp.paths);
        save_secret_json(&tmp.paths, &join_path, &pending_join).unwrap();
        assert_eq!(load_optional::<PendingJoin>(&join_path).unwrap(), Some(pending_join));
        assert!(remove_if_exists(&join_path).unwrap());

        let pending_login = PendingLogin {
            key: founder.to_bytes(),
            cloud_url: "https://cloud.herdr.dev".into(),
            genesis: local.entries[0].clone(),
            created_at: 100,
        };
        let login_path = pending_login_path(&tmp.paths);
        save_secret_json(&tmp.paths, &login_path, &pending_login).unwrap();
        assert_eq!(load_optional::<PendingLogin>(&login_path).unwrap(), Some(pending_login));
        assert!(remove_if_exists(&login_path).unwrap());

        let pending_claim = PendingClaim {
            key: founder.to_bytes(),
            mirror_url: "https://relay.example:8443".into(),
            ca_sha256: Some("bb".repeat(32)),
            genesis: local.entries[0].clone(),
            created_at: 100,
        };
        let claim_path = pending_claim_path(&tmp.paths);
        save_secret_json(&tmp.paths, &claim_path, &pending_claim).unwrap();
        assert_eq!(load_optional::<PendingClaim>(&claim_path).unwrap(), Some(pending_claim));
        assert!(remove_if_exists(&claim_path).unwrap());

        let hints = Hints::from([(founder.public(), vec!["10.0.0.2:41234".parse().unwrap()])]);
        save_hints(&tmp.paths, &hints).unwrap();
        assert_eq!(load_hints(&tmp.paths), hints);

        let binds = vec!["0.0.0.0:0".parse().unwrap()];
        let bound = vec!["0.0.0.0:51234".parse().unwrap()];
        let ports = Ports::from_bound(&binds, &bound);
        save_ports(&tmp.paths, &ports).unwrap();
        assert_eq!(load_ports(&tmp.paths), ports);
        assert_eq!(ports.apply("0.0.0.0:0".parse().unwrap()), "0.0.0.0:51234".parse().unwrap());
    }

    #[test]
    fn lock_contention_blocks_second_holder_until_drop() {
        let tmp = TempPaths::new("lock");
        let first = try_lock(&tmp.paths).unwrap().expect("first lock succeeds");
        assert!(try_lock(&tmp.paths).unwrap().is_none(), "second lock must contend");
        drop(first);
        assert!(try_lock(&tmp.paths).unwrap().is_some(), "lock available after drop");
    }

    #[test]
    fn spoof_proof_first_seen_names_collisions_and_resolution() {
        let founder = SecretKey::generate();
        let peer_a = SecretKey::generate();
        let peer_b = SecretKey::generate();
        let (mut local, s0) = make_local(&founder);

        let add = |state: &NetworkState, peer: &SecretKey| {
            let entry = ChainEntry::sign_next(
                state.network_id,
                state.rev + 1,
                state.head_hash,
                &Op::AddMember {
                    key: peer.public(),
                    core_id: None,
                    admin: false,
                    inbound: Scope::Everyone,
                    outbound: Scope::Everyone,
                    expires_at: None,
                    pop_signature: sign_join_pop(state.network_id, peer),
                },
                &founder,
            )
            .unwrap();
            state.apply_entry(&entry).unwrap()
        };
        let s1 = add(&s0, &peer_a);
        let s2 = add(&s1, &peer_b);

        // Invalid names (uppercase or terminal-id) are rejected.
        assert!(!local.record_first_seen_name(peer_a.public(), "BadName"));
        assert!(!local.record_first_seen_name(peer_a.public(), "t7"));

        // First-seen binds once; subsequent gossip cannot rename the key.
        assert!(local.record_first_seen_name(peer_a.public(), "dev"));
        assert!(!local.record_first_seen_name(peer_a.public(), "renamed"));
        assert_eq!(local.names.get(&peer_a.public()).map(String::as_str), Some("dev"));
        assert_eq!(local.display_name_for(&s2, peer_a.public()), "dev");

        // Unnamed peer falls back to 8-hex key prefix.
        assert_eq!(local.display_name_for(&s2, peer_b.public()), peer_b.public().to_string()[..8]);

        // Collision disambiguates both live members with `name~<4hex>`.
        assert!(local.record_first_seen_name(peer_b.public(), "dev"));
        let a_disp = local.display_name_for(&s2, peer_a.public());
        let b_disp = local.display_name_for(&s2, peer_b.public());
        assert_eq!(a_disp, format!("dev~{}", &peer_a.public().to_string()[..4]));
        assert_eq!(b_disp, format!("dev~{}", &peer_b.public().to_string()[..4]));

        // Ambiguous name returns error listing matching short keys.
        let err = local.resolve_member(&s2, "dev").unwrap_err();
        assert!(err.contains(&peer_a.public().to_string()[..8]), "{err}");
        assert!(err.contains(&peer_b.public().to_string()[..8]), "{err}");

        // Disambiguated `name~<4hex>`, unique name, exact 64-hex key, and hex prefix all resolve.
        assert_eq!(local.resolve_member(&s2, &a_disp).unwrap(), peer_a.public());
        assert_eq!(local.resolve_member(&s2, &b_disp).unwrap(), peer_b.public());
        assert!(local.record_first_seen_name(founder.public(), "laptop"));
        assert_eq!(local.resolve_member(&s2, "laptop").unwrap(), founder.public());
        assert_eq!(local.resolve_member(&s2, &founder.public().to_string()).unwrap(), founder.public());
        assert_eq!(local.resolve_member(&s2, &peer_a.public().to_string()[..8]).unwrap(), peer_a.public());

        // Revoking peer_b records it in seen_removed and clears the name collision.
        let revoke_b = ChainEntry::sign_next(
            s2.network_id,
            s2.rev + 1,
            s2.head_hash,
            &Op::RevokeMember { target: peer_b.public() },
            &founder,
        )
        .unwrap();
        let s3 = s2.apply_entry(&revoke_b).unwrap();
        record_removed_keys(&mut local.seen_removed, &s2, &s3, founder.public());
        assert!(local.seen_removed.contains(&peer_b.public()));
        assert_eq!(local.display_name_for(&s3, peer_a.public()), "dev");
        assert_eq!(local.resolve_member(&s3, "dev").unwrap(), peer_a.public());
    }

    #[test]
    fn save_matching_network_guards_against_leave_resurrection_and_replacement() {
        let tmp = TempPaths::new("matching");
        let founder_a = SecretKey::generate();
        let founder_b = SecretKey::generate();
        let (mut local_a, _) = make_local(&founder_a);
        let (local_b, _) = make_local(&founder_b);

        // Missing file (left enrollment): must return Ok(false) and not recreate network.json.
        assert!(!save_matching_network(&tmp.paths, &local_a).unwrap());
        assert_eq!(load_network(&tmp.paths).unwrap(), None);

        // Matching enrollment: saves and returns Ok(true).
        save_network(&tmp.paths, &local_a).unwrap();
        local_a.self_name = Some("updated".into());
        assert!(save_matching_network(&tmp.paths, &local_a).unwrap());
        assert_eq!(load_network(&tmp.paths).unwrap().unwrap().self_name.as_deref(), Some("updated"));

        // Replaced enrollment (different network_id / key): returns Ok(false) and preserves replacement.
        save_network(&tmp.paths, &local_b).unwrap();
        assert!(!save_matching_network(&tmp.paths, &local_a).unwrap());
        assert_eq!(load_network(&tmp.paths).unwrap(), Some(local_b.clone()));

        // Same network_id but different key: also rejected.
        let mut wrong_key = local_b.clone();
        wrong_key.key = founder_a.to_bytes();
        assert!(!save_matching_network(&tmp.paths, &wrong_key).unwrap());
        assert_eq!(load_network(&tmp.paths).unwrap(), Some(local_b));
    }

    #[test]
    fn resolve_member_precedence_prevents_hex_prefix_shadowing_exact_name() {
        let founder = SecretKey::from_bytes(&[1; 32]);
        let peer_a = SecretKey::from_bytes(&[2; 32]);
        let peer_b = SecretKey::from_bytes(&[3; 32]);
        let (mut local, s0) = make_local(&founder);

        let add = |state: &NetworkState, peer: &SecretKey| {
            let entry = ChainEntry::sign_next(
                state.network_id,
                state.rev + 1,
                state.head_hash,
                &Op::AddMember {
                    key: peer.public(),
                    core_id: None,
                    admin: false,
                    inbound: Scope::Everyone,
                    outbound: Scope::Everyone,
                    expires_at: None,
                    pop_signature: sign_join_pop(state.network_id, peer),
                },
                &founder,
            )
            .unwrap();
            state.apply_entry(&entry).unwrap()
        };
        let s1 = add(&s0, &peer_a);
        let s2 = add(&s1, &peer_b);

        // Name peer_b with the exact 4-hex prefix of peer_a's key.
        let a_prefix4 = peer_a.public().to_string()[..4].to_string();
        assert!(local.record_first_seen_name(peer_b.public(), &a_prefix4));

        // Exact name wins cleanly over hex prefix of peer_a.
        assert_eq!(local.resolve_member(&s2, &a_prefix4).unwrap(), peer_b.public());
        // Full 64-hex key still resolves peer_a directly.
        assert_eq!(local.resolve_member(&s2, &peer_a.public().to_string()).unwrap(), peer_a.public());
        // Longer unique hex prefix still resolves peer_a directly.
        assert_eq!(local.resolve_member(&s2, &peer_a.public().to_string()[..6]).unwrap(), peer_a.public());
        // Disambiguated `name~<4hex>` resolves peer_b directly.
        let b_disambig = format!("{a_prefix4}~{}", &peer_b.public().to_string()[..4]);
        assert_eq!(local.resolve_member(&s2, &b_disambig).unwrap(), peer_b.public());
        // <4-char hex prefix is never matched as a key prefix.
        assert!(local.resolve_member(&s2, &peer_a.public().to_string()[..3]).is_err());

        // Ambiguous exact name refuses even though it also matches peer_a's hex prefix.
        assert!(local.record_first_seen_name(founder.public(), &a_prefix4));
        assert!(local.resolve_member(&s2, &a_prefix4).unwrap_err().contains("ambiguous member"));
    }
}
