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

async fn loopback_endpoint_with_key(key: SecretKey, alpn: &'static [u8]) -> iroh::Endpoint {
    iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .secret_key(key)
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

async fn loopback_endpoint(alpn: &'static [u8]) -> iroh::Endpoint {
    loopback_endpoint_with_key(SecretKey::generate(), alpn).await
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
    let host_ep = loopback_endpoint_with_key(host_key.clone(), SHARED_CORE_ALPN).await;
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
        mode: NetworkMode::SelfHosted { mirror_url: "https://relay.example".into(), ca_sha256: Some("aa".repeat(32)) },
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
            tasks.spawn(serve_net.clone().serve_shared(serve_core.clone(), conn));
        }
        while tasks.join_next().await.is_some() {}
    });

    let host_addr = EndpointAddr::new(host_ep.id()).with_ip_addr(host_ep.bound_sockets()[0]);
    async fn open_rpc(
        ep: &iroh::Endpoint,
        host_addr: EndpointAddr,
    ) -> (iroh::endpoint::Connection, iroh::endpoint::SendStream, BufReader<iroh::endpoint::RecvStream>) {
        let conn = ep.connect(host_addr, SHARED_CORE_ALPN).await.unwrap();
        let hello = serde_json::json!({"jsonrpc":"2.0","id":0,"method":"hello","params":{"framed":true,"core":{"id":ep.id().to_string(),"name":"test"}}});
        let (mut late, mut old) = conn.open_bi().await.unwrap();
        late.write_all(hello.to_string().as_bytes()).await.unwrap();
        let (mut tx, rx) = conn.open_bi().await.unwrap();
        crate::stream::line(&mut tx, &hello).await.unwrap();
        let mut reader = BufReader::new(rx);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let hello: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(hello["result"]["framed"], true);
        assert_eq!(hello["result"]["stream_session"].as_str().unwrap().len(), 32);
        // Neither a late older hello nor a wrong session can evict this line.
        late.write_all(b"\n").await.unwrap();
        assert!(!matches!(old.read(&mut [0]).await, Ok(Some(_))));
        let (mut bad, denied) = conn.open_bi().await.unwrap();
        crate::stream::line(&mut bad, &serde_json::json!({"stream":1,"session":"stale","kind":"tcp","port":1}))
            .await
            .unwrap();
        let mut denied_reader = BufReader::new(denied);
        let mut denied_line = String::new();
        denied_reader.read_line(&mut denied_line).await.unwrap();
        let denied_json: serde_json::Value = serde_json::from_str(&denied_line).unwrap();
        assert_eq!(denied_json["error"]["data"]["kind"], "unavailable");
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
    let remote_list = rpc_call(&mut admin_tx, &mut admin_rx, 11, "network.invite.list", serde_json::json!({})).await;
    let remote_invites = remote_list["result"]["invites"].as_array().unwrap();
    assert_eq!(remote_invites.len(), 1);
    assert_eq!(remote_invites[0]["id"], created_id);
    assert!(remote_invites[0].get("joined").is_none());

    // Once the invite admits a member, remote invite list reports the exact joined key.
    network.invites.lock().unwrap().get_mut(created_id).unwrap().joined_by = Some(guest_id);
    let remote_list2 = rpc_call(&mut admin_tx, &mut admin_rx, 12, "network.invite.list", serde_json::json!({})).await;
    assert_eq!(remote_list2["result"]["invites"][0]["joined"], guest_id.to_string());

    // Remote cancel with no id only removes the caller's invites, never the host's own invite.
    let cancelled = rpc_call(&mut admin_tx, &mut admin_rx, 2, "network.invite.cancel", serde_json::json!({})).await;
    assert_eq!(cancelled["result"]["cancelled"], 1);
    assert_eq!(network.list_invites(None).len(), 1);
    assert_eq!(network.list_invites(None)[0].id, host_local.id);

    // Remote cancel targeting the host-local invite id is also a no-op.
    let cancel_host =
        rpc_call(&mut admin_tx, &mut admin_rx, 3, "network.invite.cancel", serde_json::json!({"id": host_local.id}))
            .await;
    assert_eq!(cancel_host["result"]["cancelled"], 0);
    assert_eq!(network.list_invites(None).len(), 1);

    // 2. Other network.* methods remain denied even for a live admin peer.
    let leave = rpc_call(&mut admin_tx, &mut admin_rx, 5, "network.leave", serde_json::json!({})).await;
    assert_eq!(leave["error"]["data"]["kind"], "denied");

    // 3. Non-admin peer (even with Everyone scope) is denied invite create/list/cancel.
    let guest_create = rpc_call(&mut guest_tx, &mut guest_rx, 6, "network.invite.create", serde_json::json!({})).await;
    assert_eq!(guest_create["error"]["data"]["kind"], "denied");
    let guest_list = rpc_call(&mut guest_tx, &mut guest_rx, 13, "network.invite.list", serde_json::json!({})).await;
    assert_eq!(guest_list["error"]["data"]["kind"], "denied");
    let guest_cancel = rpc_call(&mut guest_tx, &mut guest_rx, 7, "network.invite.cancel", serde_json::json!({})).await;
    assert_eq!(guest_cancel["error"]["data"]["kind"], "denied");

    // 4. Demoting the admin invalidates its previously-minted invite at redemption AND denies new creates.
    let created2 =
        rpc_call(&mut admin_tx, &mut admin_rx, 8, "network.invite.create", serde_json::json!({"admin": true})).await;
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

#[tokio::test]
async fn client_only_network_member_connects_and_keeps_line_after_stream_attempt() {
    use tokio::io::{AsyncBufReadExt, BufReader};

    // Shipped client hellos that must always remain accepted over a network line.
    const SHIPPED_CLIENT_HELLOS: &[&str] = &[
        r#"{"jsonrpc":"2.0","id":0,"method":"hello","params":{"framed":true,"generation":1}}"#,
        r#"{"jsonrpc":"2.0","id":0,"method":"hello","params":{"framed":true}}"#,
    ];

    let host_key = SecretKey::generate();
    let host_ep = loopback_endpoint_with_key(host_key.clone(), SHARED_CORE_ALPN).await;
    let phone_ep = loopback_endpoint(SHARED_CORE_ALPN).await;
    let core_ep = loopback_endpoint(SHARED_CORE_ALPN).await;
    let (phone_id, core_id) = (phone_ep.id(), core_ep.id());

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
            salt: [11u8; 32],
        },
        &host_key,
    )
    .unwrap();
    let mut state = NetworkState::from_genesis(&genesis).unwrap();
    let everyone = chain::Policy { inbound: Scope::Everyone, outbound: Scope::Everyone, expires_at: None };
    for id in [phone_id, core_id] {
        state.members.insert(id, chain::Member { key: id, core_id: None, admin: false, policy: everyone.clone() });
    }

    let local = LocalNetwork {
        version: LOCAL_NETWORK_VERSION,
        key: host_key.to_bytes(),
        network_id: state.network_id,
        mode: NetworkMode::SelfHosted { mirror_url: "https://relay.example".into(), ca_sha256: Some("aa".repeat(32)) },
        entries: vec![genesis],
        seen_removed: BTreeSet::new(),
        blocked: BTreeSet::new(),
        hidden: BTreeSet::new(),
        names: BTreeMap::from([(phone_id, "iphone".into()), (core_id, "laptop".into())]),
        ticket: None,
        relay_cut: false,
        equivocation: None,
        self_name: Some("desktop".into()),
    };

    let tmp = crate::test_tmp().join(format!("hc-client-only-{}", crate::platform::random_hex()));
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
            peer_cores: BTreeMap::from([(core_id, crate::api::CoreInfo { id: "2".repeat(32), name: "laptop".into() })]),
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
        instance: [8u8; 32],
    });
    *core.network.lock().unwrap() = Some(network.clone());

    // Client-only network connections have no peer_id and must not spoof callers.
    let client_conn = Arc::new(crate::wire::Conn::for_network());
    let scrubbed = crate::remote::from_peer(&core, Some(&client_conn), serde_json::json!({"caller": "t1"}));
    assert!(scrubbed["caller"].is_null());

    let serve_ep = host_ep.clone();
    let serve_core = core.clone();
    let serve_net = network.clone();
    let server_task = tokio::spawn(async move {
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..2 {
            let conn = serve_ep.accept().await.unwrap().await.unwrap();
            tasks.spawn(serve_net.clone().serve_shared(serve_core.clone(), conn));
        }
        while tasks.join_next().await.is_some() {}
    });

    let host_addr = EndpointAddr::new(host_ep.id()).with_ip_addr(host_ep.bound_sockets()[0]);

    // 1. Client-only member (like herdr-mobile) connects with each shipped hello, runs RPCs,
    // gets a structured error on stream attempts, and keeps its control line alive.
    let phone_conn = phone_ep.connect(host_addr.clone(), SHARED_CORE_ALPN).await.unwrap();
    for raw_hello in SHIPPED_CLIENT_HELLOS {
        let (mut tx, rx) = phone_conn.open_bi().await.unwrap();
        tx.write_all(format!("{raw_hello}\n").as_bytes()).await.unwrap();
        let mut reader = BufReader::new(rx);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let hello: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(hello["result"]["framed"], true);
        assert!(hello["result"]["stream_session"].is_null());

        let req = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"terminal.list","params":{}});
        tx.write_all(&crate::wire::encode(0, crate::wire::DATA, req.to_string().as_bytes())).await.unwrap();
        let (_, _, payload) = crate::wire::read_frame(&mut reader).await.unwrap().unwrap();
        let resp: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        assert!(resp["result"]["terminals"].is_array());

        let (mut bad, denied) = phone_conn.open_bi().await.unwrap();
        crate::stream::line(&mut bad, &serde_json::json!({"stream":1,"session":"none","kind":"tcp","port":1}))
            .await
            .unwrap();
        let mut denied_reader = BufReader::new(denied);
        let mut denied_line = String::new();
        denied_reader.read_line(&mut denied_line).await.unwrap();
        let denied_json: serde_json::Value = serde_json::from_str(&denied_line).unwrap();
        assert_eq!(denied_json["error"]["data"]["kind"], "unavailable");

        // Control line still works after the rejected stream attempt.
        let req2 = serde_json::json!({"jsonrpc":"2.0","id":2,"method":"terminal.list","params":{}});
        tx.write_all(&crate::wire::encode(0, crate::wire::DATA, req2.to_string().as_bytes())).await.unwrap();
        let (_, _, payload2) = crate::wire::read_frame(&mut reader).await.unwrap().unwrap();
        let resp2: serde_json::Value = serde_json::from_slice(&payload2).unwrap();
        assert!(resp2["result"]["terminals"].is_array());
    }

    // 2. A member whose core identity is already bound in memory cannot omit `core`.
    let core_conn = core_ep.connect(host_addr, SHARED_CORE_ALPN).await.unwrap();
    let (mut tx, mut rx) = core_conn.open_bi().await.unwrap();
    tx.write_all(format!("{}\n", SHIPPED_CLIENT_HELLOS[0]).as_bytes()).await.unwrap();
    assert!(!matches!(rx.read(&mut [0]).await, Ok(Some(_))));

    phone_conn.close(0u32.into(), b"done");
    core_conn.close(0u32.into(), b"done");
    let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
    phone_ep.close().await;
    core_ep.close().await;
    host_ep.close().await;
    let _ = std::fs::remove_dir_all(&tmp);
}
