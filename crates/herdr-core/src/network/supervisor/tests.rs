use super::*;

#[test]
fn ticket_refresh_delay_bounds_refresh_window() {
    let now = 1_700_000_000;
    // 24h ticket refreshes 1h before expiry (23h).
    assert_eq!(ticket_refresh_delay(now, now + 86_400), Duration::from_secs(82_800));
    // 2h exactly uses half-life (1h).
    assert_eq!(ticket_refresh_delay(now, now + 7_200), Duration::from_secs(3_600));
    // 1h remaining uses half-life (30m).
    assert_eq!(ticket_refresh_delay(now, now + 3_600), Duration::from_secs(1_800));
    // Near/past expiry clamps to minimum 30s to prevent tight loops.
    assert_eq!(ticket_refresh_delay(now, now + 20), Duration::from_secs(30));
    assert_eq!(ticket_refresh_delay(now, now.saturating_sub(100)), Duration::from_secs(30));
}

#[test]
fn select_hello_peers_skips_offline_in_hosted_connected_and_rotates_when_offline() {
    use crate::network::chain::{ChainEntry, NetworkState, Op, Scope};
    use crate::network::store::{LOCAL_NETWORK_VERSION, LocalNetwork};
    use std::collections::{BTreeMap, BTreeSet};

    let founder = SecretKey::generate();
    let g = ChainEntry::sign_genesis(
        &Op::Genesis {
            version: 1,
            created_at: 1_700_000_000,
            founding_admin: founder.public(),
            relays: vec![crate::network::chain::RelayEndpoint {
                url: "https://relay-eu1.herdr.dev".into(),
                qad_port: None,
                ca_sha256: None,
            }],
            recovery_pubkey: None,
            salt: [9u8; 32],
        },
        &founder,
    )
    .unwrap();
    let mut state = NetworkState::from_genesis(&g).unwrap();
    let net_id = state.network_id;
    let mut entries = vec![g];

    // 19 regular members (outbound=everyone, inbound=everyone) + 1 outbound-off admin-reachable member.
    let mut peer_keys = Vec::new();
    for i in 0..20 {
        let k = SecretKey::generate();
        let op = Op::AddMember {
            key: k.public(),
            core_id: None,
            admin: false,
            inbound: Scope::Everyone,
            outbound: if i == 19 { Scope::Nobody } else { Scope::Everyone },
            expires_at: None,
            pop_signature: chain::sign_join_pop(net_id, &k),
        };
        let e = ChainEntry::sign_next(net_id, state.rev + 1, state.head_hash, &op, &founder).unwrap();
        state = state.apply_entry(&e).unwrap();
        entries.push(e);
        peer_keys.push(k.public());
    }

    let local = LocalNetwork {
        version: LOCAL_NETWORK_VERSION,
        key: founder.to_bytes(),
        network_id: net_id,
        mode: NetworkMode::Hosted {
            cloud_url: "https://cloud.herdr.dev".into(),
            relays: vec!["https://relay-eu1.herdr.dev".into()],
        },
        entries,
        seen_removed: BTreeSet::new(),
        blocked: BTreeSet::new(),
        hidden: BTreeSet::new(),
        names: BTreeMap::new(),
        ticket: None,
        relay_cut: false,
        equivocation: None,
        self_name: None,
    };
    let view = View {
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
    };

    // Hosted + Connected: never dials offline outbound peers when none are live.
    let (picked, _) = select_hello_peers(&view, SyncState::Connected, founder.public(), false, 0);
    assert!(picked.is_empty(), "hosted connected must not dial offline peers: {picked:?}");

    // From the outbound=off peer's perspective: on startup it announces once to members that can dial it.
    let inbound_only = peer_keys[19];
    let (startup_picked, _) = select_hello_peers(&view, SyncState::Connected, inbound_only, true, 0);
    assert_eq!(startup_picked.len(), MAX_HELLO_PEERS_PER_TICK);
    let (steady_picked, _) = select_hello_peers(&view, SyncState::Connected, inbound_only, false, 0);
    assert!(steady_picked.is_empty(), "steady-state hosted connected must not dial offline peers");

    // Hosted + Offline: rotates across all 20 peers without starving peers 17..20.
    let (batch1, cursor1) = select_hello_peers(&view, SyncState::Offline, founder.public(), false, 0);
    assert_eq!(batch1.len(), MAX_HELLO_PEERS_PER_TICK);
    assert_eq!(cursor1, MAX_HELLO_PEERS_PER_TICK);
    let (batch2, cursor2) = select_hello_peers(&view, SyncState::Offline, founder.public(), false, cursor1);
    assert_eq!(batch2.len(), MAX_HELLO_PEERS_PER_TICK);
    assert_eq!(cursor2, (MAX_HELLO_PEERS_PER_TICK * 2) % 20);
    let mut seen: BTreeSet<EndpointId> = batch1.into_iter().collect();
    seen.extend(batch2);
    assert_eq!(seen.len(), 20, "rotation across ticks must reach every member");
}

#[test]
fn mirror_poll_delay_adapts_by_peer_liveness_and_retry_after() {
    // Hosted isolated: 60s +-15% (51s..=69s).
    for j in [0u16, 32_768, u16::MAX] {
        let d = mirror_poll_delay(true, false, None, j);
        assert!(d >= Duration::from_secs(51) && d <= Duration::from_secs(69), "isolated={d:?}");
    }
    // Hosted connected to live peer: 300s +-15% (255s..=345s).
    for j in [0u16, 32_768, u16::MAX] {
        let d = mirror_poll_delay(true, true, None, j);
        assert!(d >= Duration::from_secs(255) && d <= Duration::from_secs(345), "connected={d:?}");
    }
    // Self-hosted stays at 60s +-15% even with live peers.
    let sh = mirror_poll_delay(false, true, None, 32_768);
    assert!(sh >= Duration::from_secs(51) && sh <= Duration::from_secs(69), "self_hosted={sh:?}");

    // Retry-After overrides base, clamps 1..=3600s, and adds 0..=5s jitter.
    let ra = mirror_poll_delay(true, false, Some(Duration::from_secs(120)), 2_500);
    assert_eq!(ra, Duration::from_millis(122_500));
    let ra_min = mirror_poll_delay(true, false, Some(Duration::ZERO), 0);
    assert_eq!(ra_min, Duration::from_secs(1));
    let ra_max = mirror_poll_delay(true, false, Some(Duration::from_secs(99_999)), 0);
    assert_eq!(ra_max, Duration::from_secs(3600));
}

#[test]
fn build_relay_specs_parks_hosted_without_valid_ticket() {
    use crate::network::chain::{ChainEntry, NetworkState, Op};
    use crate::network::store::{LOCAL_NETWORK_VERSION, LocalNetwork};
    use std::collections::{BTreeMap, BTreeSet};

    let founder = SecretKey::generate();
    let g = ChainEntry::sign_genesis(
        &Op::Genesis {
            version: 1,
            created_at: 1_700_000_000,
            founding_admin: founder.public(),
            relays: vec![crate::network::chain::RelayEndpoint {
                url: "https://relay-eu1.herdr.dev".into(),
                qad_port: None,
                ca_sha256: None,
            }],
            recovery_pubkey: None,
            salt: [7u8; 32],
        },
        &founder,
    )
    .unwrap();
    let state = NetworkState::from_genesis(&g).unwrap();
    let mut local = LocalNetwork {
        version: LOCAL_NETWORK_VERSION,
        key: founder.to_bytes(),
        network_id: state.network_id,
        mode: NetworkMode::Hosted {
            cloud_url: "https://cloud.herdr.dev".into(),
            relays: vec!["https://relay-eu1.herdr.dev".into()],
        },
        entries: vec![g],
        seen_removed: BTreeSet::new(),
        blocked: BTreeSet::new(),
        hidden: BTreeSet::new(),
        names: BTreeMap::new(),
        ticket: None,
        relay_cut: false,
        equivocation: None,
        self_name: None,
    };
    let now = 1_700_000_500;
    assert!(build_relay_specs_at(&local, &state, now).unwrap().is_empty(), "missing ticket parks hosted relays");

    local.ticket = Some(CachedTicket { token: "expired".into(), exp: now });
    assert!(build_relay_specs_at(&local, &state, now).unwrap().is_empty(), "expired ticket parks hosted relays");

    local.ticket = Some(CachedTicket { token: "fresh".into(), exp: now + 60 });
    let specs = build_relay_specs_at(&local, &state, now).unwrap();
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].auth_token.as_deref(), Some("fresh"));

    // Self-hosted never requires a cloud ticket.
    local.mode = NetworkMode::SelfHosted { mirror_url: "https://relay-eu1.herdr.dev".into(), ca_sha256: None };
    local.ticket = None;
    assert_eq!(build_relay_specs_at(&local, &state, now).unwrap().len(), 1);
}
