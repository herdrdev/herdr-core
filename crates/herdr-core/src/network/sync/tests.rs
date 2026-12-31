use super::super::chain::Identity;
use super::super::testing::{Chain, add_op};
use super::*;
use tokio::io::AsyncWriteExt;

#[tokio::test]
async fn framed_read_write_roundtrip_and_enforces_size_bounds() {
    let (mut a, mut b) = tokio::io::duplex(4096);
    write_frame(&mut a, &SyncMsg::Ack { rev: 42 }).await.unwrap();
    assert!(matches!(read_frame::<SyncMsg, _>(&mut b, MAX_JOIN_FRAME).await.unwrap(), SyncMsg::Ack { rev: 42 }));
    for bad_len in [MAX_JOIN_FRAME + 1, 0] {
        let (mut c, mut d) = tokio::io::duplex(64);
        c.write_all(&(bad_len as u32).to_be_bytes()).await.unwrap();
        assert_eq!(
            read_frame::<SyncMsg, _>(&mut d, MAX_JOIN_FRAME).await.err().unwrap().kind(),
            io::ErrorKind::InvalidData
        );
    }
}

#[test]
fn only_a_second_validly_signed_entry_quarantines_the_network() {
    let founder = Identity::generate();
    let [admin2, peer_a, peer_b] = [Identity::generate(), Identity::generate(), Identity::generate()];
    let mut chain = Chain::new(&founder);
    chain.push(&founder, &add_op(admin2.public(), true));
    chain.push(&founder, &add_op(peer_a.public(), false));
    chain.push(&founder, &add_op(peer_b.public(), false));

    let parent = chain.state.clone();
    let revoke = |signer: &Identity, target: &Identity| {
        ChainEntry::sign_next(&parent, &Op::RevokeMember { target: target.key() }, signer).unwrap()
    };
    let conflicting = revoke(&admin2, &peer_b);
    chain.push(&founder, &Op::RevokeMember { target: peer_a.key() });
    let stored = chain.entries.last().unwrap().clone();
    let seen = BTreeSet::from([peer_a.key()]);
    let receive =
        |entry: ChainEntry| apply_entries_pure(&chain.entries, &chain.state, &seen, founder.key(), None, vec![entry]);

    // The same entry again, freshly signed or with a forged half: still one entry, and the stored
    // copy stays.
    let resigned = revoke(&founder, &peer_a);
    assert_ne!(resigned.signature, stored.signature);
    let forged = ChainEntry { signature: conflicting.signature.clone(), ..stored.clone() };
    for same_entry in [stored.clone(), resigned, forged] {
        assert!(matches!(receive(same_entry).unwrap(), ApplyOutcome::Unchanged));
    }

    // A different entry whose signature isn't valid proves nothing about the admin.
    let unsigned = ChainEntry { signature: stored.signature, ..conflicting.clone() };
    for forgery in [unsigned, revoke(&peer_a, &peer_b)] {
        assert!(receive(forgery).is_err());
    }

    match receive(conflicting).unwrap() {
        ApplyOutcome::Equivocated { proof, union_revoked } => {
            assert_eq!((proof.a.rev, proof.b.rev), (4, 4));
            assert_eq!(union_revoked, BTreeSet::from([peer_a.key(), peer_b.key()]));
        }
        _ => panic!("expected Equivocated outcome"),
    }
}

#[test]
fn select_peer_relays_targets_saved_or_own_home_and_rejects_untrusted() {
    let eu = net::relay_url("https://relay-eu1.herdr.dev").unwrap();
    let us = net::relay_url("https://relay-us1.herdr.dev").unwrap();
    let urls = vec![eu.clone(), us.clone()];

    // Known allowlisted peer home relay is targeted exclusively.
    assert_eq!(select_peer_relays(&urls, Some(us.as_str()), Some(&eu), false), (vec![us.clone()], true));
    // Untrusted / removed saved relay falls back to our own home relay.
    assert_eq!(select_peer_relays(&urls, Some("https://evil.example"), Some(&eu), false), (vec![eu.clone()], true));
    // First contact without a saved relay targets our own home relay first.
    assert_eq!(select_peer_relays(&urls, None, Some(&eu), false), (vec![eu.clone()], true));
    // Explicit fallback returns the full allowlisted relay list.
    assert_eq!(select_peer_relays(&urls, Some(us.as_str()), Some(&eu), true), (urls.clone(), false));
    // Single-relay networks never mark a dial as targeted (no fallback needed).
    assert_eq!(select_peer_relays(std::slice::from_ref(&eu), Some(eu.as_str()), Some(&eu), false), (vec![eu], false));
}
