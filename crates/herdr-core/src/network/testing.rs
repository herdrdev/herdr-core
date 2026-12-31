//! Small networks for unit tests.

use super::chain::{ChainEntry, Identity, NetworkState, Op, PublicIdentity, RelayEndpoint, Scope};
use super::store::{LocalNetwork, NetworkMode};
use super::{Network, SyncState, View, net};
use crate::api::CoreInfo;
use crate::runtime::Core;
use iroh::endpoint::Connection;
use iroh::{Endpoint, EndpointAddr};
use std::collections::BTreeMap;
use std::ops::Deref;
use std::sync::{Arc, Mutex};

pub(super) fn relay(url: impl Into<String>) -> RelayEndpoint {
    RelayEndpoint { url: url.into(), qad_port: None, ca_sha256: None }
}

pub(super) fn add_op(member: &PublicIdentity, admin: bool) -> Op {
    Op::AddMember {
        key: member.key,
        pq_key: member.pq_key.clone(),
        core_id: None,
        admin,
        inbound: Scope::Everyone,
        outbound: Scope::Everyone,
        expires_at: None,
    }
}

/// A chain that grows by signing real entries.
pub(super) struct Chain {
    pub(super) entries: Vec<ChainEntry>,
    pub(super) state: NetworkState,
}

impl Chain {
    pub(super) fn new(founder: &Identity) -> Self {
        let op = Op::Genesis {
            version: 1,
            created_at: 1_700_000_000,
            founding_admin: founder.key(),
            founding_pq_key: founder.public().pq_key.clone(),
            relays: vec![relay("https://relay.example")],
            salt: [4; 32],
        };
        let genesis = ChainEntry::sign_genesis(&op, founder).unwrap();
        Self { state: NetworkState::from_genesis(&genesis).unwrap(), entries: vec![genesis] }
    }

    pub(super) fn push(&mut self, signer: &Identity, op: &Op) -> &mut Self {
        let entry = ChainEntry::sign_next(&self.state, op, signer).unwrap();
        self.state = self.state.apply_entry(&entry).unwrap();
        self.entries.push(entry);
        self
    }

    pub(super) fn local(&self, identity: &Identity) -> LocalNetwork {
        let mode = NetworkMode::SelfHosted { mirror_url: "https://relay.example".into(), ca_sha256: None };
        LocalNetwork::new(identity.clone(), self.state.network_id, mode, self.entries.clone())
    }

    pub(super) fn view(&self, identity: &Identity) -> View {
        View {
            local: self.local(identity),
            state: self.state.clone(),
            hints: BTreeMap::new(),
            peer_relays: BTreeMap::new(),
            peer_cores: BTreeMap::new(),
            lines: Vec::new(),
            shared: BTreeMap::new(),
            sync_conns: BTreeMap::new(),
            peer_wake: BTreeMap::new(),
            next_shared_id: 0,
        }
    }

    pub(super) async fn network(&self, identity: &Identity) -> Arc<Network> {
        Arc::new(Network {
            network_id: self.state.network_id,
            identity: identity.clone(),
            endpoint: endpoint(identity).await,
            view: Mutex::new(self.view(identity)),
            invites: Arc::default(),
            writer_lock: tokio::sync::Mutex::new(()),
            link_changed: tokio::sync::Notify::new(),
            poll_now: tokio::sync::Notify::new(),
            sync_state: Mutex::new(SyncState::Connected),
            relay_migrating: false.into(),
            instance: super::chain::random_bytes(),
        })
    }
}

/// The endpoint core runs, post-quantum key exchange included, on loopback.
pub(super) async fn endpoint(identity: &Identity) -> Endpoint {
    let bind = "127.0.0.1:0".parse().unwrap();
    let alpns = [net::SHARED_CORE_ALPN, net::NET_SYNC_ALPN];
    net::endpoint(identity.endpoint_key().clone(), &alpns, &[], &[bind]).await.unwrap()
}

pub(super) fn addr(endpoint: &Endpoint) -> EndpointAddr {
    EndpointAddr::new(endpoint.id()).with_ip_addr(endpoint.bound_sockets()[0])
}

pub(super) async fn accept(endpoint: &Endpoint) -> Connection {
    endpoint.accept().await.unwrap().await.unwrap()
}

/// Both ends of one connection.
pub(super) async fn connect(from: &Endpoint, to: &Endpoint, alpn: &[u8]) -> (Connection, Connection) {
    let (dialed, accepted) = tokio::join!(from.connect(addr(to), alpn), accept(to));
    (dialed.unwrap(), accepted)
}

pub(super) struct TestCore {
    core: Arc<Core>,
    dir: std::path::PathBuf,
}

impl TestCore {
    pub(super) fn start(name: &str) -> Self {
        let id = crate::platform::random_hex();
        let dir = crate::test_tmp().join(format!("hc-net-{id}"));
        std::fs::create_dir_all(&dir).unwrap();
        let paths = crate::paths::Paths {
            socket: dir.join("s.sock"),
            holder_socket: dir.join("h.sock"),
            state: dir.join("state"),
            config: dir.join("config"),
        };
        Self { core: Core::start(paths, CoreInfo { id, name: name.into() }).unwrap(), dir }
    }
}

impl Deref for TestCore {
    type Target = Arc<Core>;

    fn deref(&self) -> &Arc<Core> {
        &self.core
    }
}

impl Drop for TestCore {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
