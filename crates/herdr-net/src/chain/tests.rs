use super::*;

fn relay(url: impl Into<String>) -> RelayEndpoint {
    RelayEndpoint { url: url.into(), qad_port: Some(7842), ca_sha256: None }
}

fn genesis(admin: &Identity) -> ChainEntry {
    let op = Op::Genesis {
        version: 1,
        created_at: 1_700_000_000,
        founding_admin: admin.key(),
        founding_pq_key: admin.public().pq_key.clone(),
        relays: vec![relay("https://relay.example:8443")],
        salt: [7u8; 32],
    };
    ChainEntry::sign_genesis(&op, admin).unwrap()
}

fn sign(s: &NetworkState, signer: &Identity, op: &Op) -> ChainEntry {
    ChainEntry::sign_next(s, op, signer).unwrap()
}

fn add_op(member: &PublicIdentity, admin: bool) -> Op {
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

fn add(s: &NetworkState, signer: &Identity, member: &Identity, admin: bool) -> NetworkState {
    s.apply_entry(&sign(s, signer, &add_op(member.public(), admin))).unwrap()
}

fn error(result: io::Result<impl Sized>) -> String {
    result.err().expect("must be refused").to_string()
}

#[test]
fn scope_roundtrip_and_unknown_variants_fail_closed() {
    let key = Identity::generate().key();
    for scope in [Scope::Everyone, Scope::Nobody, Scope::Selected(BTreeSet::from([key]))] {
        let json = serde_json::to_string(&scope).unwrap();
        assert_eq!(serde_json::from_str::<Scope>(&json).unwrap(), scope);
    }
    assert_eq!(serde_json::from_str::<Scope>("\"future_scope\"").unwrap(), Scope::Nobody);
    assert_eq!(serde_json::from_str::<Scope>("{\"group\":[\"ops\"]}").unwrap(), Scope::Nobody);
    assert!(serde_json::from_str::<Scope>("123").is_err());
}

#[test]
fn replay_determinism_and_full_op_lifecycle() {
    let (founder, admin2, peer) = (Identity::generate(), Identity::generate(), Identity::generate());
    let mut chain = vec![genesis(&founder)];
    let mut state = NetworkState::from_genesis(&chain[0]).unwrap();
    let mut apply = |state: &mut NetworkState, signer: &Identity, op: &Op| {
        let entry = sign(state, signer, op);
        let applied = state.apply_with_meta(&entry).unwrap();
        *state = applied.state;
        chain.push(entry);
        applied.revoked
    };
    apply(&mut state, &founder, &add_op(admin2.public(), true));
    let only_founder = Scope::Selected(BTreeSet::from([founder.key()]));
    apply(
        &mut state,
        &admin2,
        &Op::AddMember {
            key: peer.key(),
            pq_key: peer.public().pq_key.clone(),
            core_id: None,
            admin: false,
            inbound: only_founder.clone(),
            outbound: Scope::Nobody,
            expires_at: Some(500),
        },
    );
    assert_eq!(state.next_expiry(400), Some(500));
    assert_eq!(state.next_expiry(500), None);
    assert!(state.allows(founder.key(), peer.key(), 499));
    assert!(!state.allows(admin2.key(), peer.key(), 499));
    assert!(!state.allows(peer.key(), founder.key(), 499));
    assert!(!state.allows(founder.key(), peer.key(), 500));

    apply(
        &mut state,
        &founder,
        &Op::SetPolicy { target: peer.key(), inbound: Scope::Everyone, outbound: only_founder },
    );
    assert!(state.allows(peer.key(), founder.key(), 499));

    apply(&mut state, &admin2, &Op::SetExpiry { target: peer.key(), expires_at: None });
    assert!(state.is_live_member(peer.key(), 9_999_999));

    apply(&mut state, &admin2, &Op::SetRelays { relays: vec![relay("https://r2.example")] });
    assert_eq!(state.relays[0].url, "https://r2.example");

    apply(&mut state, &admin2, &Op::SetAdmin { target: founder.key(), admin: false });
    assert!(!state.is_live_admin(founder.key(), 1));

    assert_eq!(apply(&mut state, &admin2, &Op::RevokeMember { target: peer.key() }), Some(peer.key()));
    assert_eq!(NetworkState::replay(&chain).unwrap(), state);
    assert_eq!(state.chain_bytes, chain.iter().map(ChainEntry::wire_len).sum::<usize>());
}

#[test]
fn last_admin_guards_and_unknown_op_version_mismatch() {
    let founder = Identity::generate();
    let s0 = NetworkState::from_genesis(&genesis(&founder)).unwrap();
    assert!(s0.apply_entry(&sign(&s0, &founder, &Op::RevokeMember { target: founder.key() })).is_err());
    assert!(s0.apply_entry(&sign(&s0, &founder, &Op::SetAdmin { target: founder.key(), admin: false })).is_err());

    let payload = r#"{"type":"rotate_root","key":"abc"}"#.to_string();
    let future = ChainEntry::sign(s0.network_id, 1, s0.head_hash, payload, &founder);
    assert!(error(s0.apply_entry(&future)).contains(VERSION_MISMATCH));
}

/// Neither half of a machine's identity can move to another machine, also not after removal.
#[test]
fn a_key_stays_bound_to_one_machine_forever() {
    let (founder, peer) = (Identity::from_seeds(&[1; 32], &[1; 32]), Identity::from_seeds(&[2; 32], &[2; 32]));
    let (same_pq, same_ed) = (Identity::from_seeds(&[3; 32], &[2; 32]), Identity::from_seeds(&[2; 32], &[3; 32]));
    let live = add(&NetworkState::from_genesis(&genesis(&founder)).unwrap(), &founder, &peer, false);
    let removed = live.apply_entry(&sign(&live, &founder, &Op::RevokeMember { target: peer.key() })).unwrap();
    for state in [&live, &removed] {
        assert_eq!(state.identity(peer.key()).as_ref(), Some(peer.public()));
        for reuse in [&same_pq, &same_ed, &peer] {
            assert!(state.apply_entry(&sign(state, &founder, &add_op(reuse.public(), false))).is_err());
        }
    }
}

/// The signer's ML-DSA key comes from the chain: an attacker holding only an admin's Ed25519 key
/// can't sign entries.
#[test]
fn an_admins_ed25519_key_alone_cannot_sign() {
    let founder = Identity::from_seeds(&[1; 32], &[1; 32]);
    let stolen = Identity::from_seeds(&[1; 32], &[9; 32]);
    let state = NetworkState::from_genesis(&genesis(&founder)).unwrap();
    let forged = sign(&state, &stolen, &add_op(stolen.public(), true));
    assert!(error(state.apply_entry(&forged)).contains("signature"));
}

#[test]
fn equivocation_needs_two_different_validly_signed_entries() {
    let founder = Identity::generate();
    let [admin2, p1, p2] = [Identity::generate(), Identity::generate(), Identity::generate()];
    let mut state = NetworkState::from_genesis(&genesis(&founder)).unwrap();
    for (member, admin) in [(&admin2, true), (&p1, false), (&p2, false)] {
        state = add(&state, &founder, member, admin);
    }

    let branch_a = sign(&state, &founder, &Op::RevokeMember { target: p1.key() });
    let branch_b = sign(&state, &admin2, &Op::RevokeMember { target: p2.key() });
    let proof = verify_equivocation(&state, &branch_a, &branch_b).unwrap();
    assert_eq!(revoked_union(&state, &proof), BTreeSet::from([p1.key(), p2.key()]));

    let resigned = sign(&state, &founder, &Op::RevokeMember { target: p1.key() });
    assert_ne!(resigned.signature, branch_a.signature, "ML-DSA signing is randomized");
    assert_eq!(resigned.entry_hash(), branch_a.entry_hash());
    assert!(verify_equivocation(&state, &branch_a, &resigned).is_err());

    // One forged half is enough to make an entry worthless as proof.
    let mut half_forged = branch_b.clone();
    half_forged.signature.ed = branch_a.signature.ed;
    assert!(verify_equivocation(&state, &branch_a, &half_forged).is_err());
    half_forged.signature = HybridSignature { ed: branch_b.signature.ed, pq: branch_a.signature.pq.clone() };
    assert!(verify_equivocation(&state, &branch_a, &half_forged).is_err());

    let non_admin = sign(&state, &p1, &Op::RevokeMember { target: p2.key() });
    assert!(verify_equivocation(&state, &branch_a, &non_admin).is_err());
    let unknown_target = sign(&state, &admin2, &Op::RevokeMember { target: Identity::generate().key() });
    assert!(verify_equivocation(&state, &branch_a, &unknown_target).is_err());
    let mut wrong_prev = branch_b;
    wrong_prev.prev_hash = [0xee; 32];
    assert!(verify_equivocation(&state, &branch_a, &wrong_prev).is_err());
}

#[test]
fn an_entry_too_big_for_one_page_is_refused() {
    let founder = Identity::generate();
    let state = NetworkState::from_genesis(&genesis(&founder)).unwrap();
    let relays = |len| Op::SetRelays { relays: vec![relay("x".repeat(len))] };
    let overhead = sign(&state, &founder, &relays(1)).wire_len() - 1;
    let largest = MAX_ENTRY_BYTES - overhead;
    assert!(state.apply_entry(&sign(&state, &founder, &relays(largest))).is_ok());
    assert!(error(state.apply_entry(&sign(&state, &founder, &relays(largest + 1)))).contains("max size"));

    let op = Op::Genesis {
        version: 1,
        created_at: 1_700_000_000,
        founding_admin: founder.key(),
        founding_pq_key: founder.public().pq_key.clone(),
        relays: vec![relay("x".repeat(MAX_ENTRY_BYTES))],
        salt: [7; 32],
    };
    let genesis = ChainEntry::sign_genesis(&op, &founder).unwrap();
    assert!(error(NetworkState::from_genesis(&genesis)).contains("max size"));
}

#[test]
fn a_full_chain_takes_revocations_and_nothing_else() {
    let (founder, peer) = (Identity::generate(), Identity::generate());
    let state = add(&NetworkState::from_genesis(&genesis(&founder)).unwrap(), &founder, &peer, false);
    let extra = sign(&state, &founder, &add_op(Identity::generate().public(), false));
    let revoke = sign(&state, &founder, &Op::RevokeMember { target: peer.key() });
    // The state right before `next` ends the chain at exactly `end` bytes.
    let before = |next: &ChainEntry, end: usize| NetworkState { chain_bytes: end - next.wire_len(), ..state.clone() };

    assert!(before(&extra, MAX_SERVER_CHAIN_BYTES).apply_on_server(&extra).is_ok());
    let full = NetworkState { chain_bytes: MAX_SERVER_CHAIN_BYTES, ..state.clone() };
    assert!(error(full.apply_on_server(&extra)).contains("max size"));
    assert_eq!(full.apply_on_server(&revoke).unwrap().revoked, Some(peer.key()));

    assert!((MAX_MEMBERS - 1) * revoke.wire_len() < REVOCATION_BYTE_HEADROOM, "every removal must fit");
    let headroom_end = MAX_SERVER_CHAIN_BYTES + REVOCATION_BYTE_HEADROOM;
    assert!(before(&revoke, headroom_end).apply_on_server(&revoke).is_ok());
    assert!(error(before(&revoke, headroom_end + 1).apply_on_server(&revoke)).contains("max size"));
    // Members load more than a server takes, up to their own limit.
    assert!(before(&revoke, MAX_CLIENT_CHAIN_BYTES).apply_entry(&revoke).is_ok());
    assert!(error(before(&revoke, MAX_CLIENT_CHAIN_BYTES + 1).apply_entry(&revoke)).contains("max size"));
}
