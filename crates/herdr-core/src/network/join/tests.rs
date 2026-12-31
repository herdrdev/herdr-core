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

    let first = reserve_invite(&mut invites, &token, &peer_a, 500).unwrap();
    assert!(!first.retry && first.outbound == Scope::Nobody && first.id == "deadbeef");
    for other in [&peer_b, &same_ed_key] {
        assert_eq!(reserve_invite(&mut invites, &token, other, 500).unwrap_err(), "invite already used");
    }
    assert!(reserve_invite(&mut invites, &token, &peer_a, 600).unwrap().retry);
    let wrong_token = reserve_invite(&mut invites, &"cd".repeat(32), &peer_a, 600);
    assert_eq!(wrong_token.unwrap_err(), "invalid or expired invite");
    assert_eq!(reserve_invite(&mut invites, &token, &peer_a, 1_000).unwrap_err(), "invalid or expired invite");
    assert!(invites.is_empty());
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
