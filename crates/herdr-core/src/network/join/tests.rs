use super::super::testing::{Chain, TestCore, accept, add_op, connect, endpoint, relay};
use super::*;

fn invite_from(admin: &Identity, network_id: [u8; 32], join_token: &str) -> Invite {
    Invite {
        network_id,
        mode: InviteMode::SelfHosted { relay: relay("https://relay.example") },
        admin_key: admin.key(),
        admin_pair_id: admin.public().pair_id(),
        join_token: join_token.into(),
        bootstrap_secret: "33".repeat(32),
    }
}

fn joining<'a>(invite: &'a Invite, identity: &'a Identity) -> Joining<'a> {
    let client = HttpClient::cloud("http://127.0.0.1:1").unwrap();
    Joining { client, invite, identity, name: None, reported_name: "laptop".into() }
}

fn pending_invite(token: &str, invite_expires_at: u64) -> PendingInvite {
    PendingInvite {
        id: "deadbeef".into(),
        token_hash: hash_token(token),
        join_token: String::new(),
        admin: false,
        inbound: Scope::Everyone,
        outbound: Scope::Nobody,
        expires_at_policy: Some(2_000),
        invite_expires_at,
        reserved_by: None,
        joined_by: None,
        hidden: false,
        requested_by: None,
    }
}

#[test]
fn invite_reservation_enforces_single_use_idempotent_retry_and_expiry() {
    let token = "ab".repeat(32);
    let peer = |ed, pq| Identity::from_seeds(&[ed; 32], &[pq; 32]).public().clone();
    let (peer_a, peer_b, same_ed_key) = (peer(1, 1), peer(2, 2), peer(1, 9));
    let mut invites = BTreeMap::from([("deadbeef".into(), pending_invite(&token, 1_000))]);

    let first = reserve_invite(&mut invites, &token, &peer_a, false, 500).unwrap();
    assert!(!first.retry && first.outbound == Scope::Nobody && first.id == "deadbeef");
    for other in [&peer_b, &same_ed_key] {
        assert_eq!(reserve_invite(&mut invites, &token, other, false, 500).unwrap_err(), "invite already used");
    }
    assert!(reserve_invite(&mut invites, &token, &peer_a, false, 600).unwrap().retry);
    let wrong_token = reserve_invite(&mut invites, &"cd".repeat(32), &peer_a, false, 600);
    assert_eq!(wrong_token.unwrap_err(), "invalid or expired invite");
    assert_eq!(reserve_invite(&mut invites, &token, &peer_a, false, 1_000).unwrap_err(), "invalid or expired invite");
    assert!(invites.is_empty());
}

async fn join_over_wire(
    network: &Arc<Network>,
    core: &Arc<Core>,
    joiner: &Identity,
    token: &str,
    client_only: bool,
) -> Result<(), String> {
    let ep = endpoint(joiner).await;
    let (conn, incoming) = connect(&ep, &network.endpoint, NET_SYNC_ALPN).await;
    let serve = network.clone().handle_sync_conn(core.clone(), incoming);
    let request = async {
        let (mut tx, mut rx) = conn.open_bi().await.unwrap();
        send(&mut tx, &SyncMsg::JoinHello { identity: joiner.public().clone() }).await.unwrap();
        assert!(matches!(receive(&mut rx, MAX_JOIN_FRAME).await.unwrap(), SyncMsg::JoinProof { .. }));
        let handshake = Handshake::new(&conn, joiner.key(), network.network_id, Purpose::Join).unwrap();
        let mut request = serde_json::json!({
            "type": "join_request", "join_token": token, "proof": handshake.prove(joiner),
        });
        if client_only {
            request["client_only"] = true.into();
        }
        write_frame(&mut tx, &request).await.unwrap();
        tx.finish().unwrap();
        match receive(&mut rx, MAX_SYNC_FRAME).await.unwrap() {
            SyncMsg::JoinResponse { .. } => Ok(()),
            SyncMsg::Error { message } => Err(message),
            _ => panic!("unexpected join response"),
        }
    };
    tokio::join!(serve, request).1
}

async fn with_mirror(admin: &Identity) -> Arc<Network> {
    use http_body_util::{BodyExt, Full};
    use hyper::{Request, Response, body::Incoming, service::service_fn};
    use hyper_util::rt::TokioIo;

    let network = Chain::new(admin).network(admin).await;
    let mirror = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    network.lock_view().local.mode =
        NetworkMode::Hosted { cloud_url: format!("http://{}", mirror.local_addr().unwrap()), relays: vec![] };
    // Acknowledge each append with the submitted entry's head.
    tokio::spawn(async move {
        while let Ok((socket, _)) = mirror.accept().await {
            let append = service_fn(|req: Request<Incoming>| async move {
                let body = req.into_body().collect().await?.to_bytes();
                let mut data: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let entry: ChainEntry = serde_json::from_value(data["entry"].take()).unwrap();
                let head = serde_json::json!({"rev": entry.rev, "head_hash": hex_encode(&entry.entry_hash())});
                Ok::<_, hyper::Error>(Response::new(Full::new(hyper::body::Bytes::from(head.to_string()))))
            });
            hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(socket), append).await.unwrap();
        }
    });
    network
}

#[tokio::test]
async fn client_only_join_preserves_invited_access_and_later_policy_changes() {
    let (admin, phone, guest) = (Identity::generate(), Identity::generate(), Identity::generate());
    let core = TestCore::start("admin");
    let network = with_mirror(&admin).await;
    let full = super::super::invites::InviteRequest {
        admin: true,
        inbound: Scope::Everyone,
        outbound: Scope::Everyone,
        expires_at: None,
        ttl_secs: None,
        hidden: false,
        requested_by: None,
    };
    let token = network.create_invite(full.clone()).unwrap().join_token;
    join_over_wire(&network, &core, &phone, &token, true).await.unwrap();
    let mut machines = vec![];
    network.merge_machine_views(&mut machines);
    let [device] = machines.as_slice() else { panic!("expected one device") };
    assert_eq!(device.admin, Some(true));
    assert_eq!(device.inbound.as_deref(), Some("nobody"));
    assert_eq!(device.outbound.as_deref(), Some("everyone"));
    assert!(device.machine.temporary);
    assert_eq!(device.state, "inbound_only");

    let change = Op::SetPolicy { target: phone.key(), inbound: Scope::Everyone, outbound: Scope::Everyone };
    network.append_op(&core, change).await.unwrap();
    join_over_wire(&network, &core, &phone, &token, true).await.unwrap();
    assert_eq!(network.lock_view().state.members[&phone.key()].policy.inbound, Scope::Everyone);

    let delegated = super::super::invites::InviteRequest {
        admin: false,
        requested_by: Some(phone.key()),
        hidden: true,
        expires_at: Some(chain::clock() + 600),
        ..full
    };
    let invite = network.create_invite(delegated).unwrap();
    join_over_wire(&network, &core, &guest, &invite.join_token, true).await.unwrap();
    let view = network.lock_view();
    let member = &view.state.members[&guest.key()];
    assert!(!member.admin);
    assert_eq!(member.policy.inbound, Scope::Nobody);
    assert_eq!(member.policy.expires_at, invite.expires_at_policy);
    assert!(view.local.hidden.contains(&guest.key()));
}

#[tokio::test]
async fn client_only_refusal_leaves_invite_usable_by_a_legacy_joiner() {
    let (admin, phone, host) = (Identity::generate(), Identity::generate(), Identity::generate());
    let core = TestCore::start("admin");
    let network = with_mirror(&admin).await;
    let token = "ab".repeat(32);
    let mut invite = pending_invite(&token, chain::clock() + 60);
    invite.expires_at_policy = None;
    network.invites.lock().unwrap().insert(invite.id.clone(), invite);

    let error = join_over_wire(&network, &core, &phone, &token, true).await.unwrap_err();
    assert!(error.contains("outbound"), "{error}");
    join_over_wire(&network, &core, &host, &token, false).await.unwrap();
    let view = network.lock_view();
    let policy = &view.state.members[&host.key()].policy;
    assert_eq!(policy.inbound, Scope::Everyone);
    assert_eq!(policy.outbound, Scope::Nobody);
}

#[test]
fn a_joined_chain_must_match_the_invite_and_this_device() {
    let (founder, joiner, other) = (Identity::generate(), Identity::generate(), Identity::generate());
    let mut chain = Chain::new(&founder);
    let before = chain.entries.clone();
    chain.push(&founder, &add_op(joiner.public(), false));
    let network_id = chain.state.network_id;
    let token = "12".repeat(32);
    let good = invite_from(&founder, network_id, &token);
    let verify = |entries: &[ChainEntry], invite: &Invite, own: &PublicIdentity| {
        verify_join_chain(entries, invite, own, 100).map(|state| state.rev)
    };

    assert_eq!(verify(&chain.entries, &good, joiner.public()).unwrap(), 1);
    assert!(verify(&before, &good, joiner.public()).is_err(), "not added yet");
    assert!(verify(&chain.entries, &invite_from(&founder, [0xee; 32], &token), joiner.public()).is_err());
    assert!(verify(&chain.entries, &invite_from(&other, network_id, &token), joiner.public()).is_err());
    let other_pair = Invite { admin_pair_id: other.public().pair_id(), ..good.clone() };
    assert!(verify(&chain.entries, &other_pair, joiner.public()).is_err(), "another ML-DSA key for the admin");
    let swapped = PublicIdentity { key: joiner.key(), pq_key: other.public().pq_key.clone() };
    assert!(verify(&chain.entries, &good, &swapped).is_err(), "another ML-DSA key for this device");
}

/// Whoever stole the admin's Ed25519 key can answer the joining device, but never gets its token.
#[tokio::test]
async fn an_impostor_with_the_admins_ed25519_key_never_receives_the_join_token() {
    let (admin, joiner) = (Identity::generate(), Identity::generate());
    let token = "ab".repeat(32);
    let chain = Chain::new(&admin);
    let invite = invite_from(&admin, chain.state.network_id, &token);
    let impostor = Identity::from_seeds(&admin.endpoint_key().to_bytes(), &chain::random_bytes());
    let (joiner_ep, impostor_ep) = (endpoint(&joiner).await, endpoint(&impostor).await);

    // It can show its own ML-DSA key, or the real one it learned from the chain.
    for shown in [impostor.public(), admin.public()] {
        let (to_admin, from_joiner) = connect(&joiner_ep, &impostor_ep, NET_SYNC_ALPN).await;
        let answer = async {
            let (mut tx, mut rx) = from_joiner.accept_bi().await.unwrap();
            assert!(matches!(receive(&mut rx, MAX_JOIN_FRAME).await.unwrap(), SyncMsg::JoinHello { .. }));
            let handshake =
                Handshake::new(&from_joiner, impostor.key(), chain.state.network_id, Purpose::Join).unwrap();
            let proof = SyncMsg::JoinProof { pq_key: shown.pq_key.clone(), proof: handshake.prove(&impostor) };
            send(&mut tx, &proof).await.unwrap();
            let mut received = Vec::new();
            while let Ok(Some(n)) = rx.read_chunk(1024).await {
                received.extend_from_slice(&n);
            }
            received
        };
        let request = async {
            let result = joining(&invite, &joiner).request(&to_admin, None).await;
            to_admin.close(0u32.into(), b"done");
            result
        };
        let (result, received) = tokio::join!(request, answer);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert!(received.is_empty(), "the joining device must say nothing more");
    }
}

/// A chain bigger than one message arrives whole. The device was already added, as when the first
/// answer got lost, so this needs no mirror.
#[tokio::test]
async fn a_join_retry_receives_a_chain_of_several_pages() {
    let (admin, joiner) = (Identity::generate(), Identity::generate());
    let token = "ab".repeat(32);
    let mut chain = Chain::new(&admin);
    chain.push(&admin, &add_op(joiner.public(), false));
    for _ in 0..18 {
        chain.push(&admin, &Op::SetRelays { relays: vec![relay("x".repeat(250 * 1024))] });
    }
    let rest = &chain.entries[first_page(&chain.entries).len()..];
    assert!(first_page(rest).len() < rest.len(), "needs more than two pages");
    let network = chain.network(&admin).await;
    let mut pending = pending_invite(&token, chain::clock() + 60);
    pending.reserved_by = Some(joiner.public().clone());
    network.invites.lock().unwrap().insert(pending.id.clone(), pending);
    let core = TestCore::start("admin");
    let invite = invite_from(&admin, network.network_id, &token);

    let joiner_ep = endpoint(&joiner).await;
    let serve = async { network.clone().handle_sync_conn(core.clone(), accept(&network.endpoint).await).await };
    let request = async {
        let conn = joiner_ep.connect(super::super::testing::addr(&network.endpoint), NET_SYNC_ALPN).await.unwrap();
        joining(&invite, &joiner).request(&conn, None).await
    };
    let (_, joined) = tokio::join!(serve, request);
    let (entries, names) = joined.unwrap();
    assert_eq!(entries, chain.entries);
    assert_eq!(names[&admin.key()], "admin");
}
