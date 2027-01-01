use super::super::chain::{Identity, Op, Scope};
use super::super::net::NET_SYNC_ALPN;
use super::super::testing::{self, Chain, TestCore, add_op, addr, endpoint, relay};
use super::*;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn test_state(founder: &Identity, peer: &Identity, scope: Scope, expires_at: Option<u64>) -> NetworkState {
    let mut chain = Chain::new(founder);
    chain.push(
        founder,
        &Op::AddMember {
            key: peer.key(),
            pq_key: peer.public().pq_key.clone(),
            core_id: None,
            admin: false,
            inbound: scope.clone(),
            outbound: scope,
            expires_at,
        },
    );
    chain.state
}

/// Accepts two peers the way the accept loop does.
fn serve_two(network: &Arc<Network>, core: &Arc<Core>) -> tokio::task::JoinHandle<()> {
    let (network, core) = (network.clone(), core.clone());
    tokio::spawn(async move {
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..2 {
            let conn = testing::accept(&network.endpoint).await;
            let conn = network.share(&core, &conn, false).await.unwrap().unwrap();
            tasks.spawn(network.clone().serve_shared(core.clone(), conn));
        }
        while tasks.join_next().await.is_some() {}
    })
}

/// `conn` as its owner sees it once `peer` has proved itself.
fn verified(conn: &Connection, other_end: &Connection, peer: &Identity) -> VerifiedConn {
    let purpose = Purpose::SharedCore;
    let proof = Handshake::new(other_end, peer.key(), [0; 32], purpose).unwrap().prove(peer);
    let own_key = other_end.remote_id();
    Handshake::new(conn, own_key, [0; 32], purpose).unwrap().verify(peer.public(), &proof).unwrap()
}

/// Dials and proves itself the way another implementation of the protocol would.
async fn dial_shared(from: &iroh::Endpoint, identity: &Identity, to: &Network) -> Connection {
    let conn = from.connect(addr(&to.endpoint), SHARED_CORE_ALPN).await.unwrap();
    let handshake = Handshake::new(&conn, identity.key(), to.network_id, Purpose::SharedCore).unwrap();
    let (mut tx, mut rx) = conn.open_bi().await.unwrap();
    tx.write_all(&[[1; 32].as_slice(), &handshake.prove(identity).to_bytes()].concat()).await.unwrap();
    tx.finish().unwrap();
    let reply = rx.read_to_end(32 + HybridSignature::LEN).await.unwrap();
    let proof = HybridSignature::from_bytes(reply[32..].try_into().unwrap());
    handshake.verify(to.identity.public(), &proof).unwrap();
    conn
}

/// An HTTP server that gives every request the same answer.
async fn http_stub(body: &str) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let reply = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut raw = Vec::new();
            let complete = |raw: &[u8]| {
                let text = String::from_utf8_lossy(raw).to_ascii_lowercase();
                let (head, body) = text.split_once("\r\n\r\n")?;
                let len = head.lines().find_map(|line| line.strip_prefix("content-length:"));
                (body.len() >= len.map_or(0, |len| len.trim().parse().unwrap())).then_some(())
            };
            while complete(&raw).is_none() {
                assert_ne!(socket.read_buf(&mut raw).await.unwrap(), 0);
            }
            socket.write_all(reply.as_bytes()).await.unwrap();
        }
    });
    url
}

/// A relay that takes any invite registration.
async fn bootstrap_relay() -> chain::RelayEndpoint {
    let answer = serde_json::json!({ "expires_at": chain::clock() + 600 });
    relay(http_stub(&answer.to_string()).await)
}

#[tokio::test]
async fn an_invite_waits_for_a_relay_move_and_then_uses_the_new_relay() {
    let host = Identity::generate();
    let mut chain = Chain::new(&host);
    let new_relay = bootstrap_relay().await;
    chain.push(&host, &Op::SetRelays { relays: vec![new_relay.clone()] });
    // `mode` still names the old relay, as it does until a move is finished.
    let network = chain.network(&host).await;
    let invite = || {
        let ttl = Some("1h".into());
        let params =
            crate::api::NetworkInviteCreateParams { ttl, admin: None, inbound: None, outbound: None, hidden: false };
        network.create_invite_rpc(params, None)
    };

    network.relay_migrating.store(true, Ordering::Release);
    let refused = invite().await.err().unwrap();
    assert_eq!((refused.kind.as_str(), refused.hint.as_str()), ("unavailable", "try again shortly"));
    assert!(network.list_invites(None).is_empty());

    network.relay_migrating.store(false, Ordering::Release);
    let created = chain::Invite::decode(&invite().await.unwrap().token).unwrap();
    assert_eq!(created.mode, chain::InviteMode::SelfHosted { relay: new_relay });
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
    let founder = Identity::generate();
    let peer = Identity::generate();
    let state = test_state(&founder, &peer, Scope::Nobody, None);
    let mut blocked = BTreeSet::new();
    let mut seen_removed = BTreeSet::new();

    // Scope::Nobody denies terminal access in both directions, while sync remains allowed.
    assert!(!allowed(&state, &blocked, &seen_removed, founder.key(), peer.key(), true));
    assert!(!allowed(&state, &blocked, &seen_removed, founder.key(), peer.key(), false));
    assert!(can_sync(&state, &blocked, &seen_removed, founder.key(), peer.key()));

    // Local block disables both terminal access and sync.
    let open = test_state(&founder, &peer, Scope::Everyone, None);
    assert!(allowed(&open, &blocked, &seen_removed, founder.key(), peer.key(), true));
    blocked.insert(peer.key());
    assert!(!allowed(&open, &blocked, &seen_removed, founder.key(), peer.key(), true));
    assert!(!can_sync(&open, &blocked, &seen_removed, founder.key(), peer.key()));

    // Seen-removed disables both terminal access and sync.
    blocked.clear();
    seen_removed.insert(peer.key());
    assert!(!allowed(&open, &blocked, &seen_removed, founder.key(), peer.key(), true));
    assert!(!can_sync(&open, &blocked, &seen_removed, founder.key(), peer.key()));

    // Expired member fails both allowed and can_sync.
    seen_removed.clear();
    let expired = test_state(&founder, &peer, Scope::Everyone, Some(1));
    assert!(!allowed(&expired, &blocked, &seen_removed, founder.key(), peer.key(), true));
    assert!(!can_sync(&expired, &blocked, &seen_removed, founder.key(), peer.key()));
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
    let (founder, a, b) = (Identity::generate(), Identity::generate(), Identity::generate());
    let mut chain = Chain::new(&founder);
    chain.push(&founder, &add_op(a.public(), false)).push(&founder, &add_op(b.public(), false));
    let (ep_a, ep_b) = (endpoint(&a).await, endpoint(&b).await);
    let mut other_ends = Vec::new();
    let mut conns = Vec::new();
    for alpn in [SHARED_CORE_ALPN, NET_SYNC_ALPN, NET_SYNC_ALPN] {
        let (conn, other_end) = testing::connect(&ep_a, &ep_b, alpn).await;
        conns.push(verified(&conn, &other_end, &b));
        other_ends.push(other_end);
    }
    let [shared, sync1, sync2] = conns.try_into().unwrap();

    let ended = Arc::new(watch::channel(false).0);
    let mut view = chain.view(&a);
    let policy = pair_policy(&view.state, &view.local.blocked, &view.local.seen_removed, ep_a.id(), ep_b.id());
    view.lines.push(Line { conn: shared.downgrade(), outgoing: true, policy, ended: Arc::downgrade(&ended) });
    view.sync_conns.insert(ep_b.id(), vec![sync1.downgrade(), sync2.downgrade()]);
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

    ep_a.close().await;
    ep_b.close().await;
}

#[tokio::test]
async fn remote_invite_rpc_allows_live_admin_and_denies_non_admin_and_demoted() {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let (host, admin, guest) = (Identity::generate(), Identity::generate(), Identity::generate());
    let (admin_id, guest_id) = (admin.key(), guest.key());
    let mut chain = Chain::new(&host);
    chain.push(&host, &add_op(admin.public(), true)).push(&host, &add_op(guest.public(), false));
    chain.push(&host, &Op::SetRelays { relays: vec![bootstrap_relay().await] });
    let core = TestCore::start("desktop");
    let network = chain.network(&host).await;
    *core.network.lock().unwrap() = Some(network.clone());
    let server_task = serve_two(&network, &core);
    let (admin_ep, guest_ep) = (endpoint(&admin).await, endpoint(&guest).await);
    let admin_conn = dial_shared(&admin_ep, &admin, &network).await;
    let guest_conn = dial_shared(&guest_ep, &guest, &network).await;

    async fn open_rpc(
        conn: &iroh::endpoint::Connection,
        own_key: EndpointId,
    ) -> (iroh::endpoint::SendStream, BufReader<iroh::endpoint::RecvStream>) {
        let hello = serde_json::json!({"jsonrpc":"2.0","id":0,"method":"hello","params":{"framed":true,"core":{"id":own_key.to_string(),"name":"test"}}});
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
        (tx, reader)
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

    let (mut admin_tx, mut admin_rx) = open_rpc(&admin_conn, admin_id).await;
    let (mut guest_tx, mut guest_rx) = open_rpc(&guest_conn, guest_id).await;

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
        serde_json::json!({"admin": false, "outbound": host.key().to_string(), "ttl": "1h"}),
    )
    .await;
    assert!(created["result"]["token"].as_str().unwrap().starts_with("herdr-invite/1:"));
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
    let joiner = Identity::generate();
    let joiner_ep = endpoint(&joiner).await;
    let (joiner_end, conn) = testing::connect(&joiner_ep, &guest_ep, SHARED_CORE_ALPN).await;
    let conn = verified(&conn, &joiner_end, &joiner);

    network.lock_view().state.members.get_mut(&admin_id).unwrap().admin = false;
    let redeem_err = network
        .admit_join(&core, &conn, decoded.join_token, None, None, false)
        .await
        .expect_err("demoted admin invite must be rejected");
    assert!(redeem_err.contains("no longer an active admin"), "unexpected err: {redeem_err}");
    assert!(!network.list_invites(None).iter().any(|i| i.id == invite2_id));

    let demoted = rpc_call(&mut admin_tx, &mut admin_rx, 9, "network.invite.create", serde_json::json!({})).await;
    assert_eq!(demoted["error"]["data"]["kind"], "denied");

    drop((admin_tx, admin_rx, guest_tx, guest_rx));
    admin_conn.close(0u32.into(), b"done");
    guest_conn.close(0u32.into(), b"done");
    let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
    for ep in [&admin_ep, &guest_ep, &joiner_ep, &network.endpoint] {
        ep.close().await;
    }
}

#[tokio::test]
async fn client_only_network_member_connects_and_keeps_line_after_stream_attempt() {
    use tokio::io::{AsyncBufReadExt, BufReader};

    // Shipped client hellos that must always remain accepted over a network line.
    const SHIPPED_CLIENT_HELLOS: &[&str] = &[
        r#"{"jsonrpc":"2.0","id":0,"method":"hello","params":{"framed":true,"generation":1}}"#,
        r#"{"jsonrpc":"2.0","id":0,"method":"hello","params":{"framed":true}}"#,
    ];

    let (host, phone, laptop) = (Identity::generate(), Identity::generate(), Identity::generate());
    let mut chain = Chain::new(&host);
    chain.push(&host, &add_op(phone.public(), false)).push(&host, &add_op(laptop.public(), false));
    let core = TestCore::start("desktop");
    let network = chain.network(&host).await;
    let laptop_core = crate::api::CoreInfo { id: "2".repeat(32), name: "laptop".into() };
    network.lock_view().peer_cores.insert(laptop.key(), laptop_core);
    *core.network.lock().unwrap() = Some(network.clone());

    // Client-only network connections have no peer_id and must not spoof callers.
    let client_conn = Arc::new(crate::wire::Conn::for_network());
    let scrubbed = crate::remote::from_peer(&core, Some(&client_conn), serde_json::json!({"caller": "t1"}));
    assert!(scrubbed["caller"].is_null());

    let server_task = serve_two(&network, &core);
    let (phone_ep, laptop_ep) = (endpoint(&phone).await, endpoint(&laptop).await);

    // 1. Client-only member (like herdr-mobile) connects with each shipped hello, runs RPCs,
    // gets a structured error on stream attempts, and keeps its control line alive.
    let phone_conn = dial_shared(&phone_ep, &phone, &network).await;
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
    let core_conn = dial_shared(&laptop_ep, &laptop, &network).await;
    let (mut tx, mut rx) = core_conn.open_bi().await.unwrap();
    tx.write_all(format!("{}\n", SHIPPED_CLIENT_HELLOS[0]).as_bytes()).await.unwrap();
    assert!(!matches!(rx.read(&mut [0]).await, Ok(Some(_))));

    phone_conn.close(0u32.into(), b"done");
    core_conn.close(0u32.into(), b"done");
    let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
    for ep in [&phone_ep, &laptop_ep, &network.endpoint] {
        ep.close().await;
    }
}
