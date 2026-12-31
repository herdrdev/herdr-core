//! The attacker in these tests holds both machines' Ed25519 keys, so every TLS session looks right
//! to the machine at its end.

use super::super::net::{NET_SYNC_ALPN, SHARED_CORE_ALPN};
use super::super::testing::{Chain, TestCore, accept, add_op, connect, endpoint};
use super::*;

/// Passes streams on between the two sessions the attacker holds.
async fn forward(from: Connection, to: Connection) {
    while let Ok((mut from_tx, mut from_rx)) = from.accept_bi().await {
        let Ok((mut to_tx, mut to_rx)) = to.open_bi().await else { return };
        tokio::spawn(async move { tokio::io::copy(&mut from_rx, &mut to_tx).await });
        tokio::spawn(async move { tokio::io::copy(&mut to_rx, &mut from_tx).await });
    }
}

#[tokio::test]
async fn a_proof_from_another_session_is_refused_on_both_ends() {
    let (alice, bob) = (Identity::generate(), Identity::generate());
    for (alpn, purpose) in
        [(SHARED_CORE_ALPN, Purpose::SharedCore), (NET_SYNC_ALPN, Purpose::Sync), (NET_SYNC_ALPN, Purpose::Join)]
    {
        // An endpoint remembers every address of a key, so each session gets endpoints of its own.
        let (alice_ep, bob_ep) = (endpoint(&alice).await, endpoint(&bob).await);
        let (to_bob, from_alice) = connect(&alice_ep, &bob_ep, alpn).await;
        let alice_side = Handshake::new(&to_bob, alice.key(), [7; 32], purpose).unwrap();
        let bob_side = Handshake::new(&from_alice, bob.key(), [7; 32], purpose).unwrap();
        assert_eq!(alice_side.verify(bob.public(), &bob_side.prove(&bob)).unwrap().peer(), bob.public());
        assert_eq!(bob_side.verify(alice.public(), &alice_side.prove(&alice)).unwrap().peer(), alice.public());

        let (alice_ep, bob_ep) = (endpoint(&alice).await, endpoint(&bob).await);
        let (fake_alice, fake_bob) = (endpoint(&alice).await, endpoint(&bob).await);
        let (to_bob, _from_alice) = connect(&alice_ep, &fake_bob, alpn).await;
        let (_to_bob, from_alice) = connect(&fake_alice, &bob_ep, alpn).await;
        assert_eq!((to_bob.remote_id(), from_alice.remote_id()), (bob.key(), alice.key()));
        let alice_side = Handshake::new(&to_bob, alice.key(), [7; 32], purpose).unwrap();
        let bob_side = Handshake::new(&from_alice, bob.key(), [7; 32], purpose).unwrap();
        assert!(alice_side.verify(bob.public(), &bob_side.prove(&bob)).is_err());
        assert!(bob_side.verify(alice.public(), &alice_side.prove(&alice)).is_err());
    }
}

#[tokio::test]
async fn cores_refuse_a_machine_in_the_middle_on_shared_and_sync_connections() {
    let (alice, bob) = (Identity::generate(), Identity::generate());
    let mut chain = Chain::new(&alice);
    chain.push(&alice, &add_op(bob.public(), false));
    let (alice_net, bob_net) = (chain.network(&alice).await, chain.network(&bob).await);
    let (alice_core, bob_core) = (TestCore::start("alice"), TestCore::start("bob"));
    let (fake_alice, fake_bob) = (endpoint(&alice).await, endpoint(&bob).await);

    let (to_bob, attacker_in) = connect(&alice_net.endpoint, &fake_bob, SHARED_CORE_ALPN).await;
    let (attacker_out, from_alice) = connect(&fake_alice, &bob_net.endpoint, SHARED_CORE_ALPN).await;
    let attacker = tokio::spawn(forward(attacker_in, attacker_out));
    let (alice_result, bob_result) =
        tokio::join!(alice_net.share(&alice_core, &to_bob, true), bob_net.share(&bob_core, &from_alice, false));
    assert!(alice_result.is_err() && bob_result.is_err());
    assert!(alice_net.lock_view().shared.is_empty() && bob_net.lock_view().shared.is_empty());
    attacker.abort();

    alice_net.lock_view().hints.insert(bob.key(), fake_bob.bound_sockets());
    let sync = alice_net.sync_peer(&alice_core, bob.key(), false);
    let answer = async {
        let attacker_in = accept(&fake_bob).await;
        let (attacker_out, from_alice) = connect(&fake_alice, &bob_net.endpoint, NET_SYNC_ALPN).await;
        let attacker = tokio::spawn(forward(attacker_in, attacker_out));
        bob_net.clone().handle_sync_conn(bob_core.clone(), from_alice.clone()).await;
        assert!(from_alice.close_reason().is_some());
        attacker.abort();
    };
    tokio::join!(sync, answer);
    assert!(alice_net.lock_view().sync_conns.is_empty() && bob_net.lock_view().sync_conns.is_empty());
}
