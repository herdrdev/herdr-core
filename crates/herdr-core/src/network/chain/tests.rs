use super::*;

fn relay(url: &str) -> RelayEndpoint {
    RelayEndpoint { url: url.into(), qad_port: Some(7842), ca_sha256: None }
}

fn make_genesis(admin: &SecretKey) -> ChainEntry {
    let op = Op::Genesis {
        version: 1,
        created_at: 1_700_000_000,
        founding_admin: admin.public(),
        relays: vec![relay("https://relay.example:8443")],
        recovery_pubkey: None,
        salt: [7u8; 32],
    };
    ChainEntry::sign_genesis(&op, admin).unwrap()
}

fn sign(s: &NetworkState, signer: &SecretKey, op: &Op) -> ChainEntry {
    ChainEntry::sign_next(s.network_id, s.rev + 1, s.head_hash, op, signer).unwrap()
}

fn add_member_entry(
    s: &NetworkState,
    signer: &SecretKey,
    member: &SecretKey,
    admin: bool,
    inbound: Scope,
    outbound: Scope,
    expires_at: Option<u64>,
) -> ChainEntry {
    sign(
        s,
        signer,
        &Op::AddMember {
            key: member.public(),
            core_id: None,
            admin,
            inbound,
            outbound,
            expires_at,
            pop_signature: sign_join_pop(s.network_id, member),
        },
    )
}

#[test]
fn scope_roundtrip_and_unknown_variants_fail_closed() {
    let key = SecretKey::generate().public();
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
    let (founder, admin2, peer) = (SecretKey::generate(), SecretKey::generate(), SecretKey::generate());
    let e0 = make_genesis(&founder);
    let s0 = NetworkState::from_genesis(&e0).unwrap();
    let e1 = add_member_entry(&s0, &founder, &admin2, true, Scope::Everyone, Scope::Everyone, None);
    let s1 = s0.apply_entry(&e1).unwrap();
    let e2 = add_member_entry(
        &s1,
        &admin2,
        &peer,
        false,
        Scope::Selected(BTreeSet::from([founder.public()])),
        Scope::Nobody,
        Some(500),
    );
    let s2 = s1.apply_entry(&e2).unwrap();
    assert_eq!(s2.next_expiry(400), Some(500));
    assert_eq!(s2.next_expiry(500), None);
    assert!(s2.allows(founder.public(), peer.public(), 499));
    assert!(!s2.allows(admin2.public(), peer.public(), 499));
    assert!(!s2.allows(peer.public(), founder.public(), 499));
    assert!(!s2.allows(founder.public(), peer.public(), 500));

    let e3 = sign(
        &s2,
        &founder,
        &Op::SetPolicy {
            target: peer.public(),
            inbound: Scope::Everyone,
            outbound: Scope::Selected(BTreeSet::from([founder.public()])),
        },
    );
    let s3 = s2.apply_entry(&e3).unwrap();
    assert!(s3.allows(peer.public(), founder.public(), 499));

    let e4 = sign(&s3, &admin2, &Op::SetExpiry { target: peer.public(), expires_at: None });
    let s4 = s3.apply_entry(&e4).unwrap();
    assert!(s4.is_live_member(peer.public(), 9_999_999));

    let e5 = sign(&s4, &admin2, &Op::SetRelays { relays: vec![relay("https://r2.example")] });
    let s5 = s4.apply_entry(&e5).unwrap();
    assert_eq!(s5.relays[0].url, "https://r2.example");

    let e6 = sign(&s5, &admin2, &Op::SetAdmin { target: founder.public(), admin: false });
    let s6 = s5.apply_entry(&e6).unwrap();
    assert!(!s6.is_live_admin(founder.public(), 1));

    let e7 = sign(&s6, &admin2, &Op::RevokeMember { target: peer.public() });
    let applied7 = s6.apply_with_meta(&e7).unwrap();
    assert_eq!(applied7.revoked, Some(peer.public()));

    let chain = vec![e0, e1, e2, e3, e4, e5, e6, e7];
    assert_eq!(NetworkState::replay(&chain).unwrap(), applied7.state);
    assert_eq!(NetworkState::replay(&chain).unwrap(), NetworkState::replay(&chain).unwrap());
}

#[test]
fn last_admin_guards_and_unknown_op_version_mismatch() {
    let founder = SecretKey::generate();
    let s0 = NetworkState::from_genesis(&make_genesis(&founder)).unwrap();
    assert!(s0.apply_entry(&sign(&s0, &founder, &Op::RevokeMember { target: founder.public() })).is_err());
    assert!(s0.apply_entry(&sign(&s0, &founder, &Op::SetAdmin { target: founder.public(), admin: false })).is_err());

    let payload = r#"{"type":"rotate_root","key":"abc"}"#.to_string();
    let signature = founder.sign(&signing_bytes(s0.network_id, 1, s0.head_hash, founder.public(), &payload));
    let future = ChainEntry {
        network_id: s0.network_id,
        rev: 1,
        prev_hash: s0.head_hash,
        signer: founder.public(),
        payload,
        signature,
    };
    assert!(s0.apply_entry(&future).unwrap_err().to_string().contains(VERSION_MISMATCH));
}

#[test]
fn strict_equivocation_proof_and_revoked_union() {
    let (founder, admin2, p1, p2) =
        (SecretKey::generate(), SecretKey::generate(), SecretKey::generate(), SecretKey::generate());
    let s0 = NetworkState::from_genesis(&make_genesis(&founder)).unwrap();
    let s1 = s0
        .apply_entry(&add_member_entry(&s0, &founder, &admin2, true, Scope::Everyone, Scope::Everyone, None))
        .unwrap();
    let s2 =
        s1.apply_entry(&add_member_entry(&s1, &founder, &p1, false, Scope::Everyone, Scope::Everyone, None)).unwrap();
    let s3 =
        s2.apply_entry(&add_member_entry(&s2, &founder, &p2, false, Scope::Everyone, Scope::Everyone, None)).unwrap();

    let branch_a = sign(&s3, &founder, &Op::RevokeMember { target: p1.public() });
    let branch_b = sign(&s3, &admin2, &Op::RevokeMember { target: p2.public() });
    let proof = verify_equivocation(&s3, &branch_a, &branch_b).unwrap();
    let union = revoked_union(&s3, &proof);
    assert!(union.contains(&p1.public()) && union.contains(&p2.public()));

    assert!(verify_equivocation(&s3, &branch_a, &branch_a).is_err());
    let non_admin = sign(&s3, &p1, &Op::RevokeMember { target: p2.public() });
    assert!(verify_equivocation(&s3, &branch_a, &non_admin).is_err());
    let bad_target = sign(&s3, &admin2, &Op::RevokeMember { target: SecretKey::generate().public() });
    assert!(verify_equivocation(&s3, &branch_a, &bad_target).is_err());
    let mut wrong_prev = branch_b;
    wrong_prev.prev_hash = [0xee; 32];
    assert!(verify_equivocation(&s3, &branch_a, &wrong_prev).is_err());
}

#[test]
fn invite_roundtrip_and_invariants() {
    // Compact v2 default hosted invite: 129 binary bytes -> 187 chars total.
    let admin = SecretKey::generate();
    let hosted = Invite {
        v: 2,
        network_id: hex_encode(&[0x11; 32]),
        mode: InviteMode::Hosted,
        cloud_url: Some("https://cloud.herdr.dev".into()),
        relays: Vec::new(),
        admin_key: admin.public(),
        admin_hints: Vec::new(),
        join_token: hex_encode(&[0x22; 32]),
        bootstrap_secret: Some(hex_encode(&[0x33; 32])),
        admin_bootstrap: None,
    };
    let encoded = hosted.encode().unwrap();
    assert!(encoded.starts_with(INVITE_PREFIX), "{encoded}");
    assert!(encoded.len() <= 200, "hosted invite should stay compact for QR scanning: {}", encoded.len());
    let (head, tail) = encoded.split_at(encoded.len() / 2);
    assert_eq!(Invite::decode(&format!("{encoded}\nExpires in 10m")).unwrap(), hosted);
    assert_eq!(
        Invite::decode(&format!("Run 'hc join' on the other device:\n  {head}\n{tail}\n\nTerminal is too small"))
            .unwrap(),
        hosted
    );

    // Compact v2 custom cloud URL roundtrip.
    let mut custom_cloud = hosted.clone();
    custom_cloud.cloud_url = Some("http://127.0.0.1:8787".into());
    assert_eq!(Invite::decode(&custom_cloud.encode().unwrap()).unwrap(), custom_cloud);

    // Compact v2 self-hosted roundtrip preserves relay URL, CA pin, qad_port, and signed ticket.
    let ticket = AdminBootstrapTicket::sign([0x11; 32], &admin, 1_700_000_600, [0x44; 16]);
    let self_hosted = Invite {
        v: 2,
        network_id: hex_encode(&[0x11; 32]),
        mode: InviteMode::SelfHosted,
        cloud_url: None,
        relays: vec![RelayEndpoint {
            url: "https://relay.example:8443".into(),
            qad_port: Some(8443),
            ca_sha256: Some(hex_encode(&[0xaa; 32])),
        }],
        admin_key: admin.public(),
        admin_hints: Vec::new(),
        join_token: hex_encode(&[0x22; 32]),
        bootstrap_secret: None,
        admin_bootstrap: Some(ticket.encode().unwrap()),
    };
    let sh_encoded = self_hosted.encode().unwrap();
    assert!(sh_encoded.starts_with(INVITE_PREFIX));
    assert!(sh_encoded.len() < 400, "self-hosted invite should stay compact: {}", sh_encoded.len());
    assert_eq!(Invite::decode(&sh_encoded).unwrap(), self_hosted);

    // Legacy v1 JSON invites remain decodable for compatibility (frozen wire JSON, not re-serialized).
    let legacy_json = format!(
        r#"{{"v":1,"network_id":"{}","mode":"hosted","cloud_url":"https://cloud.herdr.dev","relays":[{{"url":"https://relay-eu1.herdr.dev","qad_port":7842}}],"admin_key":"{}","admin_hints":["10.0.0.5:41234"],"join_token":"{}","bootstrap_secret":"{}"}}"#,
        hosted.network_id,
        admin.public(),
        hosted.join_token,
        hosted.bootstrap_secret.as_deref().unwrap(),
    );
    let legacy_encoded = format!("herdr-invite/1:{}", URL_SAFE_NO_PAD.encode(legacy_json));
    let expected_v1 = Invite {
        v: 1,
        relays: vec![relay("https://relay-eu1.herdr.dev")],
        admin_hints: vec!["10.0.0.5:41234".parse().unwrap()],
        ..hosted.clone()
    };
    assert_eq!(Invite::decode(&legacy_encoded).unwrap(), expected_v1);

    let mut reused = hosted.clone();
    reused.bootstrap_secret = Some(reused.join_token.to_ascii_uppercase());
    assert!(reused.encode().is_err());

    let mut bad_tok = hosted;
    bad_tok.join_token = "abcd".into();
    assert!(bad_tok.encode().is_err());

    // Newer versions and unknown reserved flag bits fail closed with VERSION_MISMATCH.
    assert!(Invite::decode("herdr-invite/3:e30").unwrap_err().to_string().contains(VERSION_MISMATCH));
    let mut bad_flags = vec![0x10u8];
    bad_flags.extend_from_slice(&[0u8; 128]);
    let bad_flag_tok = format!("{INVITE_PREFIX}{}", URL_SAFE_NO_PAD.encode(&bad_flags));
    assert!(Invite::decode(&bad_flag_tok).unwrap_err().to_string().contains(VERSION_MISMATCH));

    // Trailing garbage in v2 payload is rejected.
    let mut raw_v2 = URL_SAFE_NO_PAD.decode(encoded.strip_prefix(INVITE_PREFIX).unwrap()).unwrap();
    raw_v2.push(0);
    assert!(Invite::decode(&format!("{INVITE_PREFIX}{}", URL_SAFE_NO_PAD.encode(&raw_v2))).is_err());
}

#[test]
fn canonical_json_matches_cloud_chain_ts() {
    let (k1, k2, k3) =
        (SecretKey::from_bytes(&[1; 32]), SecretKey::from_bytes(&[2; 32]), SecretKey::from_bytes(&[3; 32]));
    let sha = "aa".repeat(32);

    // 1. Genesis (minimal and with optional fields).
    let genesis = Op::Genesis {
        version: 1,
        created_at: 1_700_000_000,
        founding_admin: k1.public(),
        relays: vec![RelayEndpoint { url: "https://r.example".into(), qad_port: None, ca_sha256: None }],
        recovery_pubkey: None,
        salt: [0u8; 32],
    };
    assert_eq!(
        serde_json::to_string(&genesis).unwrap(),
        format!(
            r#"{{"type":"genesis","version":1,"created_at":1700000000,"founding_admin":"{}","relays":[{{"url":"https://r.example"}}],"salt":[{}]}}"#,
            k1.public(),
            vec!["0"; 32].join(","),
        )
    );
    let genesis_full = Op::Genesis {
        version: 1,
        created_at: 1_700_000_000,
        founding_admin: k1.public(),
        relays: vec![RelayEndpoint {
            url: "https://r.example".into(),
            qad_port: Some(7842),
            ca_sha256: Some(sha.clone()),
        }],
        recovery_pubkey: Some(k3.public()),
        salt: [1u8; 32],
    };
    assert_eq!(
        serde_json::to_string(&genesis_full).unwrap(),
        format!(
            r#"{{"type":"genesis","version":1,"created_at":1700000000,"founding_admin":"{}","relays":[{{"url":"https://r.example","qad_port":7842,"ca_sha256":"{sha}"}}],"recovery_pubkey":"{}","salt":[{}]}}"#,
            k1.public(),
            k3.public(),
            vec!["1"; 32].join(","),
        )
    );

    // 2. AddMember (minimal and with optional core_id + expires_at).
    let pop = sign_join_pop([0u8; 32], &k2);
    let mut expected_keys = [k1.public().to_string(), k3.public().to_string()];
    expected_keys.sort();
    let add = Op::AddMember {
        key: k2.public(),
        core_id: None,
        admin: false,
        inbound: Scope::Selected(BTreeSet::from([k3.public(), k1.public()])),
        outbound: Scope::Nobody,
        expires_at: None,
        pop_signature: pop,
    };
    let pop_nums: Vec<String> = pop.to_bytes().iter().map(u8::to_string).collect();
    let pop_csv = pop_nums.join(",");
    assert_eq!(
        serde_json::to_string(&add).unwrap(),
        format!(
            r#"{{"type":"add_member","key":"{}","admin":false,"inbound":{{"selected":["{}","{}"]}},"outbound":"nobody","pop_signature":[{pop_csv}]}}"#,
            k2.public(),
            expected_keys[0],
            expected_keys[1],
        )
    );
    let add_full = Op::AddMember {
        key: k2.public(),
        core_id: Some("core-1".into()),
        admin: false,
        inbound: Scope::Everyone,
        outbound: Scope::Everyone,
        expires_at: Some(1_800_000_000),
        pop_signature: pop,
    };
    assert_eq!(
        serde_json::to_string(&add_full).unwrap(),
        format!(
            r#"{{"type":"add_member","key":"{}","core_id":"core-1","admin":false,"inbound":"everyone","outbound":"everyone","expires_at":1800000000,"pop_signature":[{pop_csv}]}}"#,
            k2.public(),
        )
    );

    // 3. RevokeMember.
    let revoke = Op::RevokeMember { target: k2.public() };
    assert_eq!(
        serde_json::to_string(&revoke).unwrap(),
        format!(r#"{{"type":"revoke_member","target":"{}"}}"#, k2.public())
    );

    // 4. SetAdmin.
    let set_admin = Op::SetAdmin { target: k2.public(), admin: true };
    assert_eq!(
        serde_json::to_string(&set_admin).unwrap(),
        format!(r#"{{"type":"set_admin","target":"{}","admin":true}}"#, k2.public())
    );

    // 5. SetPolicy.
    let set_policy = Op::SetPolicy {
        target: k2.public(),
        inbound: Scope::Selected(BTreeSet::from([k3.public(), k1.public()])),
        outbound: Scope::Everyone,
    };
    assert_eq!(
        serde_json::to_string(&set_policy).unwrap(),
        format!(
            r#"{{"type":"set_policy","target":"{}","inbound":{{"selected":["{}","{}"]}},"outbound":"everyone"}}"#,
            k2.public(),
            expected_keys[0],
            expected_keys[1],
        )
    );

    // 6. SetExpiry (explicit null when None, integer when Some).
    let set_expiry_none = Op::SetExpiry { target: k2.public(), expires_at: None };
    assert_eq!(
        serde_json::to_string(&set_expiry_none).unwrap(),
        format!(r#"{{"type":"set_expiry","target":"{}","expires_at":null}}"#, k2.public())
    );
    let set_expiry_some = Op::SetExpiry { target: k2.public(), expires_at: Some(1_800_000_000) };
    assert_eq!(
        serde_json::to_string(&set_expiry_some).unwrap(),
        format!(r#"{{"type":"set_expiry","target":"{}","expires_at":1800000000}}"#, k2.public())
    );

    // 7. SetRelays.
    let set_relays = Op::SetRelays {
        relays: vec![
            RelayEndpoint { url: "https://r1.example".into(), qad_port: None, ca_sha256: None },
            RelayEndpoint { url: "https://r2.example".into(), qad_port: Some(7842), ca_sha256: Some(sha.clone()) },
        ],
    };
    assert_eq!(
        serde_json::to_string(&set_relays).unwrap(),
        format!(
            r#"{{"type":"set_relays","relays":[{{"url":"https://r1.example"}},{{"url":"https://r2.example","qad_port":7842,"ca_sha256":"{sha}"}}]}}"#
        )
    );
}

#[test]
fn helpers_names_durations_hex_and_fingerprint() {
    for good in ["laptop", "can-desktop", "box_1.2", "0host", "t0", "t3po"] {
        assert!(valid_member_name(good), "{good}");
    }
    for bad in ["", "Laptop", "-bad", ".bad", "t1", "t9z", "t1b", "a/b", &"a".repeat(33)] {
        assert!(!valid_member_name(bad), "{bad}");
    }
    assert_eq!(parse_duration("60s").unwrap(), 60);
    assert_eq!(parse_duration("30m").unwrap(), 1800);
    assert_eq!(parse_duration("2h").unwrap(), 7200);
    assert_eq!(parse_duration("7d").unwrap(), 604_800);
    assert_eq!(parse_duration("36525d").unwrap(), MAX_DURATION_SECS);
    let over_err = parse_duration("36526d").unwrap_err().to_string();
    assert!(over_err.contains("exceeds maximum"), "{over_err}");
    for bad in ["", "0s", "30", "-5m", "+5m", "10w", "30mm", "3155760001s", "999999999999999999d"] {
        assert!(parse_duration(bad).is_err(), "{bad}");
    }
    let key = SecretKey::generate().public();
    let fp = fingerprint(key);
    assert_eq!(fp.len(), 19);
    assert_eq!(fp.replace(' ', ""), &key.to_string()[..16]);
    let raw64 = [0xab; 64];
    assert_eq!(hex_decode_64(&hex_encode(&raw64)).unwrap(), raw64);
    assert!(hex_decode_64(&hex_encode(&[0u8; 32])).is_err());
}

#[test]
fn bootstrap_ticket_roundtrip_and_ttl() {
    let founder = SecretKey::generate();
    let s0 = NetworkState::from_genesis(&make_genesis(&founder)).unwrap();
    let now = 1_700_000_000;
    let ticket = AdminBootstrapTicket::sign(s0.network_id, &founder, now + BOOTSTRAP_MAX_TTL_SECS, [9u8; 16]);
    let decoded = AdminBootstrapTicket::decode(&ticket.encode().unwrap()).unwrap();
    assert_eq!(decoded, ticket);
    assert!(decoded.verify(&s0, now).is_ok());
    let over = AdminBootstrapTicket::sign(s0.network_id, &founder, now + BOOTSTRAP_MAX_TTL_SECS + 1, [9u8; 16]);
    assert!(over.verify(&s0, now).is_err());
}
