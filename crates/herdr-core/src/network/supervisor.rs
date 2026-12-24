use super::chain::{self, NetworkState, RelayEndpoint, clock, hex_encode};
use super::client::{ClientError, HeadPoll, HttpClient};
use super::join::fetch_full_chain;
use super::net::{self, NET_SYNC_ALPN, RelayConfigSpec, SHARED_CORE_ALPN, error};
use super::store::{self, CachedTicket, LocalNetwork, NetworkMode, Ports};
use super::sync::CHAIN_PAGE_LIMIT;
use super::{Network, SyncState, View, mirror_client_for, random_bytes, relay_endpoints_for, removed_error};
use crate::paths::Paths;
use crate::runtime::Core;
use iroh::{EndpointId, SecretKey, Watcher};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MAX_INCOMING_HANDSHAKES: usize = 256;
const INCOMING_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const MIRROR_POLL_ISOLATED: Duration = Duration::from_secs(60);
const MIRROR_POLL_CONNECTED: Duration = Duration::from_secs(300);
const RATE_LIMIT_DEFAULT_WAIT: Duration = Duration::from_secs(60);
const RATE_LIMIT_MAX_WAIT: Duration = Duration::from_secs(3600);
const HELLO_SYNC_INTERVAL: Duration = Duration::from_secs(60);
const EXPIRED_RECHECK_INTERVAL: Duration = Duration::from_secs(60);
const TICKET_REFRESH_LEAD_SECS: u64 = 3600;
const TICKET_MIN_WAIT_SECS: u64 = 30;

enum PollOutcome {
    Continue { retry_after: Option<Duration> },
    Reload,
}

fn rate_limit_wait(retry_after: Option<u64>, min: Duration) -> Duration {
    retry_after.map(Duration::from_secs).unwrap_or(RATE_LIMIT_DEFAULT_WAIT).clamp(min, RATE_LIMIT_MAX_WAIT)
}

fn mirror_poll_delay(hosted: bool, has_live_peer: bool, retry_after: Option<Duration>, jitter_u16: u16) -> Duration {
    if let Some(ra) = retry_after {
        let clamped = ra.clamp(Duration::from_secs(1), RATE_LIMIT_MAX_WAIT);
        let extra_ms = u64::from(jitter_u16) % 5_001;
        return clamped + Duration::from_millis(extra_ms);
    }
    let base_ms = if hosted && has_live_peer {
        MIRROR_POLL_CONNECTED.as_millis() as u64
    } else {
        MIRROR_POLL_ISOLATED.as_millis() as u64
    };
    // Spread polls across +-15% (850..=1150 per mille) to prevent fleet-wide bursts.
    let factor = 850 + (u64::from(jitter_u16) * 301 / 65_536);
    Duration::from_millis(base_ms * factor / 1000)
}

enum RunOutcome {
    Stop,
    Reload,
}

enum RunError {
    Permanent(io::Error),
    Transient(io::Error),
    Expired,
}

fn startup_error(err: io::Error) -> RunError {
    if err.kind() == io::ErrorKind::PermissionDenied { RunError::Permanent(err) } else { RunError::Transient(err) }
}

pub(crate) fn notify_core(paths: &Paths) -> io::Result<()> {
    notify_core_socket(&paths.socket)
}

pub(super) fn notify_core_socket(socket: &std::path::Path) -> io::Result<()> {
    if let Ok(stream) = crate::platform::connect(socket) {
        crate::client::call(&stream, "network.reload", json!({})).map_err(|e| error(e.message))?;
    }
    Ok(())
}

pub(super) fn ticket_refresh_delay(now: u64, exp: u64) -> Duration {
    let remaining = exp.saturating_sub(now);
    let secs = if remaining > TICKET_REFRESH_LEAD_SECS * 2 {
        remaining - TICKET_REFRESH_LEAD_SECS
    } else {
        (remaining / 2).max(TICKET_MIN_WAIT_SECS)
    };
    Duration::from_secs(secs)
}

pub(crate) fn reload(core: &Arc<Core>) -> io::Result<()> {
    let mut enrollment = core.network_enrollment.0.lock().unwrap_or_else(|p| p.into_inner());
    enrollment.removed_network = None;
    if let Some(sender) = enrollment.sender.as_ref() {
        sender.send_replace(());
        return Ok(());
    }
    let local = match store::load_network(&core.paths)? {
        Some(local) => local,
        None => {
            crate::remote::forget_network_peers(core, &mut core.lock(), &BTreeSet::new());
            return Ok(());
        }
    };
    let (tx, mut changes) = tokio::sync::watch::channel(());
    enrollment.sender = Some(tx);
    drop(enrollment);
    let core = core.clone();
    tokio::spawn(async move {
        let mut next = Some(local);
        let mut backoff = Duration::from_secs(1);
        loop {
            if let Some(local) = next.take() {
                let net_id = local.network_id;
                match run(&core, local, &mut changes, &mut backoff).await {
                    Ok(RunOutcome::Reload) => {
                        core.network_enrollment.0.lock().unwrap_or_else(|p| p.into_inner()).removed_network = None;
                        backoff = Duration::from_secs(1);
                    }
                    Ok(RunOutcome::Stop) => return,
                    Err(err) => {
                        if let RunError::Permanent(ref io_err) = err
                            && super::was_removed(io_err)
                        {
                            core.network_enrollment.0.lock().unwrap_or_else(|p| p.into_inner()).removed_network =
                                Some(net_id);
                        }
                        if !wait_after_error(err, &mut backoff, &mut changes).await {
                            return;
                        }
                        core.network_enrollment.0.lock().unwrap_or_else(|p| p.into_inner()).removed_network = None;
                    }
                }
            }
            next = match store::load_network(&core.paths) {
                Ok(local) => local,
                Err(err) => {
                    eprintln!("core: network unavailable: {err}");
                    None
                }
            };
            if next.is_none() && changes.changed().await.is_err() {
                return;
            }
        }
    });
    Ok(())
}

async fn wait_after_error(
    err: RunError,
    backoff: &mut Duration,
    changes: &mut tokio::sync::watch::Receiver<()>,
) -> bool {
    match err {
        RunError::Permanent(err) => {
            eprintln!("core: network unavailable: {err}");
            *backoff = Duration::from_secs(1);
            changes.changed().await.is_ok()
        }
        RunError::Expired => {
            eprintln!("core: network membership expired; checking again in {}s", EXPIRED_RECHECK_INTERVAL.as_secs());
            *backoff = Duration::from_secs(1);
            tokio::select! {
                result = changes.changed() => result.is_ok(),
                _ = tokio::time::sleep(EXPIRED_RECHECK_INTERVAL) => true,
            }
        }
        RunError::Transient(err) => {
            eprintln!("core: network startup failed (retrying in {}s): {err}", backoff.as_secs());
            tokio::select! {
                result = changes.changed() => {
                    *backoff = Duration::from_secs(1);
                    result.is_ok()
                }
                _ = tokio::time::sleep(*backoff) => {
                    *backoff = (*backoff * 2).min(Duration::from_secs(30));
                    true
                }
                _ = async {
                    net::wait_network_change().await;
                    tokio::time::sleep(Duration::from_millis(250)).await;
                } => {
                    *backoff = Duration::from_secs(1);
                    true
                }
            }
        }
    }
}

fn is_permanently_removed(state: &NetworkState, me: EndpointId) -> bool {
    state.revoked.contains(&me) || !state.members.contains_key(&me)
}

async fn poll_mirror_for_recovery(
    paths: &Paths,
    local: &mut LocalNetwork,
    current_state: &NetworkState,
    key: &SecretKey,
) -> Option<NetworkState> {
    let client = mirror_client_for(&local.mode).ok()?;
    let mut state = current_state.clone();
    let mut added = false;

    for _ in 0..(chain::MAX_CHAIN_ENTRIES / CHAIN_PAGE_LIMIT + 2) {
        let since = state.rev.saturating_add(1);
        let page = client.chain_page(key, local.network_id, since, CHAIN_PAGE_LIMIT).await.ok()?;
        if page.entries.is_empty() {
            break;
        }
        for entry in page.entries {
            if entry.rev <= state.rev {
                continue;
            }
            let applied = state.apply_with_meta(&entry).ok()?;
            store::record_removed_keys(&mut local.seen_removed, &state, &applied.state, key.public());
            state = applied.state;
            local.entries.push(entry);
            added = true;
        }
        if !page.has_more || state.rev.saturating_add(1) <= since {
            break;
        }
    }

    if added {
        if let NetworkMode::SelfHosted { mirror_url, ca_sha256 } = &mut local.mode
            && let Some(primary) = state.relays.first()
            && (*mirror_url != primary.url || *ca_sha256 != primary.ca_sha256)
        {
            *mirror_url = primary.url.clone();
            *ca_sha256 = primary.ca_sha256.clone();
        }
        let _ = store::save_matching_network(paths, local);
        Some(state)
    } else {
        None
    }
}

fn needs_startup_ticket(local: &LocalNetwork, member_exp: Option<u64>, now: u64) -> bool {
    // A relay can deny a grant that cloud still issues. Retry only from the parked endpoint's refresh loop.
    !local.relay_cut
        && local.ticket.as_ref().is_none_or(|ticket| {
            let capped = member_exp.is_some_and(|exp| ticket.exp >= exp && now < ticket.exp);
            !capped && now.saturating_add(TICKET_REFRESH_LEAD_SECS) >= ticket.exp
        })
}

async fn run(
    core: &Arc<Core>,
    mut local: LocalNetwork,
    changes: &mut tokio::sync::watch::Receiver<()>,
    retry_backoff: &mut Duration,
) -> Result<RunOutcome, RunError> {
    let key = local.secret_key();
    let me = key.public();
    let mut state = local.replay().map_err(RunError::Permanent)?;

    if let Some(proof) = &local.equivocation {
        let prev_len = proof.a.rev as usize;
        if let Some(prefix) = local.entries.get(..prev_len)
            && let Ok(state_at_prev) = chain::NetworkState::replay(prefix)
        {
            for revoked_key in chain::revoked_union(&state_at_prev, proof) {
                state.members.remove(&revoked_key);
                state.revoked.insert(revoked_key);
                if revoked_key != me {
                    local.seen_removed.insert(revoked_key);
                }
            }
        }
    }

    // Keep self-hosted mirror origin synced with the latest committed SetRelays entry.
    if let NetworkMode::SelfHosted { mirror_url, ca_sha256 } = &mut local.mode
        && let Some(primary) = state.relays.first()
        && (*mirror_url != primary.url || *ca_sha256 != primary.ca_sha256)
    {
        *mirror_url = primary.url.clone();
        *ca_sha256 = primary.ca_sha256.clone();
        let _ = store::save_matching_network(&core.paths, &local);
    }

    if !state.is_live_member(me, clock()) {
        if is_permanently_removed(&state, me) {
            return Err(RunError::Permanent(removed_error()));
        }
        if let Some(recovered) = poll_mirror_for_recovery(&core.paths, &mut local, &state, &key).await {
            state = recovered;
        }
        if !state.is_live_member(me, clock()) {
            return if is_permanently_removed(&state, me) {
                Err(RunError::Permanent(removed_error()))
            } else {
                Err(RunError::Expired)
            };
        }
    }

    // Hosted mode: refresh a missing or near-expiry relay ticket before building Endpoint,
    // unless the ticket is already still valid and capped at our own membership expiry
    // (cloud cannot extend it, so blocking startup would only add delay).
    if let NetworkMode::Hosted { cloud_url, .. } = &local.mode {
        let cloud_url = cloud_url.clone();
        let now = clock();
        let member_exp = state.members.get(&me).and_then(|m| m.policy.expires_at);
        if needs_startup_ticket(&local, member_exp, now) {
            let client = HttpClient::cloud(&cloud_url).map_err(|e| RunError::Permanent(io::Error::from(e)))?;
            let net_hex = hex_encode(&local.network_id);
            let device_name = local.self_name.as_deref().unwrap_or(&core.info.name);
            match client.fetch_member_ticket(&key, &net_hex, device_name).await {
                Ok(resp) => {
                    let mut candidate = local.clone();
                    candidate.ticket = Some(CachedTicket { token: resp.ticket, exp: resp.exp });
                    candidate.relay_cut = false;
                    if let NetworkMode::Hosted { relays, .. } = &mut candidate.mode
                        && !resp.relays.is_empty()
                    {
                        *relays = resp.relays;
                    }
                    match store::save_matching_network(&core.paths, &candidate) {
                        Ok(false) => return Ok(RunOutcome::Reload),
                        Ok(true) => local = candidate,
                        Err(err) => eprintln!("core: failed to cache refreshed relay ticket: {err}"),
                    }
                }
                Err(ClientError::NotLiveMember(msg) | ClientError::Cut(msg)) => {
                    eprintln!("core: hosted relay access cut (starting endpoint for direct P2P): {msg}");
                    mark_relay_cut(&mut local);
                    let _ = store::save_matching_network(&core.paths, &local);
                }
                Err(err) => {
                    eprintln!(
                        "core: relay ticket fetch failed (starting endpoint for direct P2P; retrying cloud): {err}"
                    );
                }
            }
        }
    }

    let endpoint_relays = state.relays.clone();
    let configured_endpoints = relay_endpoints_for(&local.mode, &state);
    let relay_specs = build_relay_specs(&local, &state).map_err(RunError::Permanent)?;
    let loopback_only =
        !configured_endpoints.is_empty() && configured_endpoints.iter().all(|r| net::is_loopback_url(&r.url));
    let saved_ports = store::load_ports(&core.paths);
    let binds: Vec<_> = net::binds(loopback_only, saved_ports.v4, saved_ports.v6)
        .into_iter()
        .map(|addr| net::free_port(saved_ports.apply(addr)))
        .collect();
    let alpns = &[SHARED_CORE_ALPN, NET_SYNC_ALPN];
    let endpoint = match net::endpoint(key.clone(), alpns, &relay_specs, &binds).await {
        Ok(ep) => ep,
        Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
            let fallback = net::binds(loopback_only, 0, 0);
            net::endpoint(key.clone(), alpns, &relay_specs, &fallback).await.map_err(startup_error)?
        }
        Err(err) => return Err(startup_error(err)),
    };
    let next_ports = Ports::from_bound(&binds, &endpoint.bound_sockets());
    if saved_ports != next_ports
        && let Err(err) = store::save_ports(&core.paths, &next_ports)
    {
        eprintln!("core: failed to save network UDP ports: {err}");
    }

    let ticket_deadline = match &local.mode {
        NetworkMode::Hosted { .. } if !relay_specs.is_empty() => local.ticket.as_ref().map(|t| t.exp),
        _ => None,
    };
    let initial_sync = if local.equivocation.is_some() { SyncState::Equivocated } else { SyncState::Offline };
    let hints = store::load_hints(&core.paths);
    let peer_relays = store::load_peer_relays(&core.paths);
    let invites = core.network_enrollment.invites_for(local.network_id, me);
    let network = Arc::new(Network {
        network_id: local.network_id,
        secret_key: key,
        endpoint,
        view: Mutex::new(View {
            local,
            state,
            hints,
            peer_relays,
            peer_cores: BTreeMap::new(),
            lines: Vec::new(),
            shared: BTreeMap::new(),
            sync_conns: BTreeMap::new(),
            peer_wake: BTreeMap::new(),
            next_shared_id: 0,
        }),
        invites,
        writer_lock: tokio::sync::Mutex::new(()),
        link_changed: tokio::sync::Notify::new(),
        poll_now: tokio::sync::Notify::new(),
        sync_state: Mutex::new(initial_sync),
        relay_migrating: AtomicBool::new(false),
        instance: random_bytes::<32>(),
    });

    *core.network.lock().unwrap_or_else(|p| p.into_inner()) = Some(network.clone());
    core.lock().network_id = Some(network.id());
    *retry_backoff = Duration::from_secs(1);
    network.sync_machines(core);

    let net_watch_trigger = async {
        loop {
            net::wait_network_change().await;
            tokio::time::sleep(Duration::from_millis(250)).await;
            network.poll_now.notify_one();
        }
    };

    let result = tokio::select! {
        res = mirror_poll_loop(&network, core) => res,
        res = refresh_until_reload(ticket_deadline, |active| {
            ticket_refresh_cycle(&network, core, active, &configured_endpoints)
        }) => res,
        outcome = watch_self_hosted_relay_change(&network, core, endpoint_relays) => Ok(outcome),
        res = changes.changed() => Ok(if res.is_ok() { RunOutcome::Reload } else { RunOutcome::Stop }),
        _ = expiry_loop(&network, core) => {
            let (snapshot, revoked) = {
                let view = network.lock_view();
                (view.local.clone(), is_permanently_removed(&view.state, me))
            };
            let _ = store::save_matching_network(&core.paths, &snapshot);
            set_sync_state(&network, SyncState::Removed);
            if revoked {
                Err(RunError::Permanent(removed_error()))
            } else {
                Err(RunError::Expired)
            }
        }
        _ = net::watch_network(&network.endpoint) => unreachable!(),
        _ = net_watch_trigger => unreachable!(),
        _ = accept_loop(network.clone(), core.clone(), MAX_INCOMING_HANDSHAKES) => {
            Err(RunError::Transient(error("network endpoint stopped accepting")))
        }
    };

    *core.network.lock().unwrap_or_else(|p| p.into_inner()) = None;
    core.lock().network_id = None;
    network.teardown_machines(core);
    network.endpoint.close().await;
    result
}

async fn watch_self_hosted_relay_change(
    network: &Network,
    core: &Core,
    endpoint_relays: Vec<RelayEndpoint>,
) -> RunOutcome {
    if !matches!(network.lock_view().local.mode, NetworkMode::SelfHosted { .. }) {
        return std::future::pending().await;
    }
    loop {
        let changed = network.link_changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();

        let relays_changed = {
            let view = network.lock_view();
            view.state.relays != endpoint_relays
        };
        if relays_changed && !network.relay_migrating.load(Ordering::Acquire) {
            // Wait for any in-flight local append_op (and its P2P push) to finish before reloading.
            let _writer = network.writer_lock.lock().await;
            let candidate = {
                let view = network.lock_view();
                view.state.relays.first().cloned().map(|primary| {
                    let mut candidate = view.local.clone();
                    candidate.mode = NetworkMode::SelfHosted { mirror_url: primary.url, ca_sha256: primary.ca_sha256 };
                    candidate
                })
            };
            if let Some(candidate) = candidate
                && save_relay_state(network, core, candidate)
            {
                return RunOutcome::Reload;
            }
        }
        changed.await;
    }
}

fn build_relay_specs(local: &LocalNetwork, state: &chain::NetworkState) -> io::Result<Vec<RelayConfigSpec>> {
    build_relay_specs_at(local, state, clock())
}

fn build_relay_specs_at(
    local: &LocalNetwork,
    state: &chain::NetworkState,
    now: u64,
) -> io::Result<Vec<RelayConfigSpec>> {
    if local.relay_cut {
        return Ok(Vec::new());
    }
    let endpoints = relay_endpoints_for(&local.mode, state);
    let auth_token = match &local.mode {
        NetworkMode::Hosted { .. } => {
            // Do not hand iroh missing or expired hosted tickets; reload into RelayMode::Disabled so
            // direct P2P stays alive with zero zombie relay dials.
            let Some(ticket) = local.ticket.as_ref().filter(|t| t.exp > now) else {
                return Ok(Vec::new());
            };
            Some(ticket.token.clone())
        }
        NetworkMode::SelfHosted { .. } => None,
    };
    endpoints.iter().map(|ep| RelayConfigSpec::from_endpoint(ep, auth_token.clone())).collect()
}

fn set_sync_state(network: &Network, next: SyncState) {
    let mut state = network.sync_state.lock().unwrap_or_else(|p| p.into_inner());
    if *state == SyncState::Equivocated && next != SyncState::Removed {
        return;
    }
    *state = next;
}

async fn accept_loop(network: Arc<Network>, core: Arc<Core>, max_handshakes: usize) {
    enum Admitted {
        Shared(iroh::endpoint::Connection),
        Sync(iroh::endpoint::Connection),
    }

    let mut handshakes = tokio::task::JoinSet::new();
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            biased;
            result = handshakes.join_next(), if !handshakes.is_empty() => {
                if let Some(Ok(Some(admitted))) = result {
                    let (network, core) = (network.clone(), core.clone());
                    match admitted {
                        Admitted::Shared(conn) => { connections.spawn(network.serve_shared(core, conn)); }
                        Admitted::Sync(conn) => { connections.spawn(network.handle_sync_conn(core, conn)); }
                    }
                }
            }
            _ = connections.join_next(), if !connections.is_empty() => {}
            incoming = network.endpoint.accept() => {
                let Some(incoming) = incoming else { break };
                if handshakes.len() >= max_handshakes {
                    incoming.refuse();
                    continue;
                }
                let (network, core) = (network.clone(), core.clone());
                handshakes.spawn(async move {
                    let result = tokio::time::timeout(INCOMING_HANDSHAKE_TIMEOUT, incoming).await.ok()?;
                    let conn = result.inspect_err(net::log_incoming_kx_mismatch).ok()?;
                    if conn.alpn() == SHARED_CORE_ALPN {
                        network.share(&core, &conn, false).await.unwrap_or(false).then_some(Admitted::Shared(conn))
                    } else if conn.alpn() == NET_SYNC_ALPN {
                        Some(Admitted::Sync(conn))
                    } else {
                        conn.close(1u32.into(), b"unknown ALPN");
                        None
                    }
                });
            }
        }
    }
}

async fn expiry_loop(network: &Network, core: &Arc<Core>) {
    let mut checked = 0;
    let me = network.own_key();
    loop {
        let changed = network.link_changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        let now = clock();
        let (own_expired, deadline) = {
            let view = network.lock_view();
            (!view.state.is_live_member(me, now), view.state.next_expiry(checked))
        };
        if own_expired {
            return;
        }
        tokio::select! {
            _ = changed => {}
            _ = chain::until_expiry(deadline, now) => {
                let fired_at = clock();
                if deadline.is_some_and(|d| fired_at >= d) {
                    checked = fired_at;
                    network.reconcile(core, network.lock_view());
                }
            }
        }
    }
}

const MAX_HELLO_PEERS_PER_TICK: usize = 16;
const MAX_HELLO_CONCURRENCY: usize = 8;
const RELAY_FAILOVER_GRACE: Duration = Duration::from_secs(2);

async fn mirror_poll_loop(network: &Arc<Network>, core: &Arc<Core>) -> Result<RunOutcome, RunError> {
    let mut last_etag: Option<String> = None;
    let mut next_poll_at = tokio::time::Instant::now();
    let mut rate_limited = false;
    let mut hello_tick = tokio::time::interval(HELLO_SYNC_INTERVAL);
    hello_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    hello_tick.tick().await;

    let mut addr_watch = network.endpoint.watch_addr();
    let mut addr_watch_closed = false;
    let mut last_home_relay: Option<iroh::RelayUrl> = addr_watch.get().relay_urls().next().cloned();
    let mut relay_status = network.endpoint.home_relay_status();
    let mut relay_status_closed = false;
    let mut was_relay_connected = relay_status.get().iter().any(|s| s.is_connected());
    let mut relay_failover_at: Option<tokio::time::Instant> = None;
    let mut pending_announce = false;
    // JoinSet aborts any in-flight hello batch automatically if mirror_poll_loop is cancelled.
    let mut hello_tasks: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();
    let mut hello_cursor = 0usize;
    let mut first = true;
    loop {
        if pending_announce && hello_tasks.is_empty() {
            pending_announce = false;
            spawn_hello_peers(network, core, true, &mut hello_tasks, &mut hello_cursor);
        }
        if !first {
            tokio::select! {
                _ = tokio::time::sleep_until(next_poll_at) => {}
                _ = network.poll_now.notified(), if !rate_limited => {}
                _ = hello_tick.tick() => {
                    spawn_hello_peers(network, core, false, &mut hello_tasks, &mut hello_cursor);
                    continue;
                }
                updated = addr_watch.updated(), if !addr_watch_closed => {
                    match updated {
                        Ok(addr) => {
                            let next_home = addr.relay_urls().next().cloned();
                            if next_home != last_home_relay {
                                last_home_relay = next_home.clone();
                                if next_home.is_some() {
                                    pending_announce = true;
                                }
                            }
                        }
                        Err(_) => addr_watch_closed = true,
                    }
                    continue;
                }
                updated = relay_status.updated(), if !relay_status_closed => {
                    match updated {
                        Ok(statuses) => {
                            if statuses.iter().any(|s| s.is_connected()) {
                                if !was_relay_connected {
                                    pending_announce = true;
                                }
                                was_relay_connected = true;
                                relay_failover_at = None;
                            } else if was_relay_connected
                                && relay_failover_at.is_none()
                                && network.relay_urls(&network.lock_view()).len() > 1
                            {
                                relay_failover_at = Some(tokio::time::Instant::now() + RELAY_FAILOVER_GRACE);
                            }
                        }
                        Err(_) => relay_status_closed = true,
                    }
                    continue;
                }
                _ = async {
                    match relay_failover_at {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    relay_failover_at = None;
                    was_relay_connected = false;
                    // Re-inserting an existing relay triggers iroh's RelayMapChange re-probe immediately
                    // (endpoint.network_change() is a no-op when local NICs have not changed).
                    let probe_entry = {
                        let view = network.lock_view();
                        build_relay_specs(&view.local, &view.state)
                            .ok()
                            .and_then(|specs| specs.first().and_then(|s| net::relay_config(s).ok()))
                            .map(|cfg| (cfg.url.clone(), Arc::new(cfg)))
                    };
                    if let Some((url, cfg)) = probe_entry {
                        let _ = network.endpoint.insert_relay(url, cfg).await;
                    }
                    continue;
                }
                _ = hello_tasks.join_next(), if !hello_tasks.is_empty() => continue,
            }
        }
        let startup = first;
        first = false;

        match poll_mirror_once(network, core, &mut last_etag).await {
            Ok(PollOutcome::Reload) => return Ok(RunOutcome::Reload),
            Ok(PollOutcome::Continue { retry_after }) => {
                if startup {
                    pending_announce = true;
                }
                let (hosted, has_live_peer) = {
                    let view = network.lock_view();
                    let me = network.own_key();
                    (
                        matches!(view.local.mode, NetworkMode::Hosted { .. }),
                        view.state.members.keys().any(|&k| k != me && view.peer_live(k)),
                    )
                };
                let jitter = u16::from_le_bytes(random_bytes::<2>());
                let delay = mirror_poll_delay(hosted, has_live_peer, retry_after, jitter);
                next_poll_at = tokio::time::Instant::now() + delay;
                rate_limited = retry_after.is_some();
            }
            Err(err) => return Err(err),
        }
    }
}

fn spawn_hello_peers(
    network: &Arc<Network>,
    core: &Arc<Core>,
    announce: bool,
    tasks: &mut tokio::task::JoinSet<()>,
    cursor: &mut usize,
) {
    if !tasks.is_empty() {
        return;
    }
    let me = network.own_key();
    let sync_state = *network.sync_state.lock().unwrap_or_else(|p| p.into_inner());
    let peers = {
        let view = network.lock_view();
        let (picked, next) = select_hello_peers(&view, sync_state, me, announce, *cursor);
        *cursor = next;
        picked
    };
    if peers.is_empty() {
        return;
    }
    let (network, core) = (network.clone(), core.clone());
    tasks.spawn(async move {
        let mut batch = tokio::task::JoinSet::new();
        for peer in peers {
            if batch.len() >= MAX_HELLO_CONCURRENCY {
                let _ = batch.join_next().await;
            }
            let (network, core) = (network.clone(), core.clone());
            batch.spawn(async move { network.sync_peer(&core, peer, true).await });
        }
        while batch.join_next().await.is_some() {}
    });
}

fn select_hello_peers(
    view: &View,
    sync_state: SyncState,
    me: EndpointId,
    announce: bool,
    cursor: usize,
) -> (Vec<EndpointId>, usize) {
    let syncable: Vec<EndpointId> =
        view.state.members.keys().copied().filter(|&k| k != me && view.can_sync_peer(me, k)).collect();
    if syncable.is_empty() {
        return (Vec::new(), 0);
    }
    if matches!(view.local.mode, NetworkMode::Hosted { .. }) && sync_state == SyncState::Connected {
        let mut picked = Vec::new();
        let mut announced_inbound = 0usize;
        for k in syncable {
            if view.peer_live(k) {
                picked.push(k);
            } else if announce
                && announced_inbound < MAX_HELLO_PEERS_PER_TICK
                && !view.trusts(me, k, true)
                && view.trusts(me, k, false)
            {
                // Inbound-only devices never dial via remote::supervise; announce on startup, reconnect, or re-home.
                picked.push(k);
                announced_inbound += 1;
            }
        }
        return (picked, 0);
    }
    // Self-hosted mode or offline hosted mirror: rotate through all syncable peers for P2P gossip.
    let len = syncable.len();
    let start = cursor % len;
    let count = len.min(MAX_HELLO_PEERS_PER_TICK);
    let mut picked = Vec::with_capacity(count);
    for offset in 0..count {
        picked.push(syncable[(start + offset) % len]);
    }
    (picked, (start + count) % len)
}

async fn pull_mirror_pages(
    network: &Network,
    client: &HttpClient,
    core: &Arc<Core>,
    err_label: &str,
) -> Result<bool, RunError> {
    match network.pull_chain_pages(client, core).await {
        Ok(true) => {
            let revoked = is_permanently_removed(&network.lock_view().state, network.own_key());
            set_sync_state(network, SyncState::Removed);
            Err(if revoked { RunError::Permanent(removed_error()) } else { RunError::Expired })
        }
        Ok(false) => Ok(true),
        Err(err) => {
            eprintln!("core: {err_label}: {err}");
            set_sync_state(network, SyncState::Offline);
            Ok(false)
        }
    }
}

async fn poll_mirror_once(
    network: &Arc<Network>,
    core: &Arc<Core>,
    last_etag: &mut Option<String>,
) -> Result<PollOutcome, RunError> {
    let me = network.own_key();
    let net_hex = network.id_hex();
    let (mode, local_rev, local_head_hex, prev_relays, client) = {
        let view = network.lock_view();
        let client = match network.mirror_client(&view) {
            Ok(c) => c,
            Err(err) => {
                eprintln!("core: invalid mirror client config: {err}");
                set_sync_state(network, SyncState::Offline);
                return Ok(PollOutcome::Continue { retry_after: None });
            }
        };
        (view.local.mode.clone(), view.state.rev, hex_encode(&view.state.head_hash), view.state.relays.clone(), client)
    };

    match mode {
        NetworkMode::Hosted { .. } => {
            let head = match client.hosted_head(&net_hex, last_etag.as_deref()).await {
                Ok(head) => head,
                Err(ClientError::NotLiveMember(msg) | ClientError::Cut(msg)) => {
                    eprintln!("core: hosted head poll denied: {msg}");
                    mirror_refused(network, core);
                    return Ok(PollOutcome::Continue { retry_after: None });
                }
                Err(ClientError::RateLimited { retry_after, message }) => {
                    eprintln!("core: hosted head poll rate-limited: {message}");
                    return Ok(PollOutcome::Continue {
                        retry_after: Some(rate_limit_wait(retry_after, Duration::from_secs(1))),
                    });
                }
                Err(err) => {
                    eprintln!("core: hosted head poll failed: {err}");
                    set_sync_state(network, SyncState::Offline);
                    return Ok(PollOutcome::Continue { retry_after: None });
                }
            };
            match head {
                HeadPoll::NotModified => {
                    set_sync_state(network, SyncState::Connected);
                }
                HeadPoll::Changed { rev, head_hash, etag } => {
                    if rev > local_rev {
                        if !pull_mirror_pages(network, &client, core, "hosted chain poll failed").await? {
                            return Ok(PollOutcome::Continue { retry_after: None });
                        }
                    } else if head_hash != local_head_hex {
                        // Head hash diverged at <= local_rev: fetch from rev 0 to verify equivocation.
                        match fetch_full_chain(&client, &network.secret_key, network.network_id).await {
                            Ok(entries) => {
                                if let Err(err) = network.apply_committed_entries(core, entries).await {
                                    eprintln!("core: hosted chain conflict: {err}");
                                }
                            }
                            Err(err @ (ClientError::NotLiveMember(_) | ClientError::Cut(_))) => {
                                eprintln!("core: hosted chain conflict fetch denied: {err}");
                                mirror_refused(network, core);
                                return Ok(PollOutcome::Continue { retry_after: None });
                            }
                            Err(err) => {
                                eprintln!("core: hosted chain conflict fetch failed: {err}");
                                set_sync_state(network, SyncState::Offline);
                                return Ok(PollOutcome::Continue { retry_after: None });
                            }
                        }
                    }
                    *last_etag = Some(etag);
                    set_sync_state(network, SyncState::Connected);
                }
            }
        }
        NetworkMode::SelfHosted { .. } => {
            if !pull_mirror_pages(network, &client, core, "self-hosted mirror poll failed").await? {
                return Ok(PollOutcome::Continue { retry_after: None });
            }
            set_sync_state(network, SyncState::Connected);

            // If a self-hosted SetRelays entry landed, persist the new mirror origin and reload.
            if !network.relay_migrating.load(Ordering::Acquire) {
                let updated = {
                    let view = network.lock_view();
                    if (view.local.relay_cut || view.state.relays != prev_relays)
                        && let Some(primary) = view.state.relays.first().cloned()
                    {
                        let mut candidate = view.local.clone();
                        candidate.relay_cut = false;
                        candidate.mode =
                            NetworkMode::SelfHosted { mirror_url: primary.url, ca_sha256: primary.ca_sha256 };
                        Some(candidate)
                    } else {
                        None
                    }
                };
                if let Some(candidate) = updated
                    && save_relay_state(network, core, candidate)
                {
                    return Ok(PollOutcome::Reload);
                }
            }
        }
    }

    let (still_live, revoked, equivocated) = {
        let view = network.lock_view();
        (
            view.state.is_live_member(me, clock()),
            is_permanently_removed(&view.state, me),
            view.local.equivocation.is_some(),
        )
    };
    if equivocated {
        set_sync_state(network, SyncState::Equivocated);
    }
    if !still_live {
        set_sync_state(network, SyncState::Removed);
        return Err(if revoked { RunError::Permanent(removed_error()) } else { RunError::Expired });
    }
    Ok(PollOutcome::Continue { retry_after: None })
}

async fn sleep_until_wall_clock(deadline: u64) {
    loop {
        let now = clock();
        if now >= deadline {
            return;
        }
        // Short sleep slices bound wall-clock drift across host suspend/resume (where CLOCK_MONOTONIC pauses).
        tokio::time::sleep(Duration::from_secs(deadline.saturating_sub(now).min(30))).await;
    }
}

mod renewal;

async fn refresh_until_reload<F: Future<Output = Result<Option<u64>, RunError>>>(
    mut deadline: Option<u64>,
    mut cycle: impl FnMut(bool) -> F,
) -> Result<RunOutcome, RunError> {
    loop {
        let expiry = async {
            match deadline {
                Some(exp) => sleep_until_wall_clock(exp).await,
                None => std::future::pending().await,
            }
        };
        // Keep the old deadline armed through fetch, persistence and relay acknowledgements.
        let next = tokio::select! {
            biased;
            _ = expiry => None,
            result = cycle(deadline.is_some()) => result?,
        };
        let Some(exp) = next else { return Ok(RunOutcome::Reload) };
        deadline = Some(exp);
    }
}

fn mark_relay_cut(local: &mut LocalNetwork) {
    local.relay_cut = true;
    local.ticket = None;
}

// Only the signed chain can remove us. Rebind once without relays and keep polling.
pub(super) fn mirror_refused(network: &Network, core: &Arc<Core>) {
    set_sync_state(network, SyncState::Offline);
    if park_relays(network, core) {
        let _ = reload(core);
    }
}

fn park_relays(network: &Network, core: &Core) -> bool {
    let mut candidate = {
        let view = network.lock_view();
        if view.local.relay_cut && view.local.ticket.is_none() {
            return false;
        }
        view.local.clone()
    };
    mark_relay_cut(&mut candidate);
    save_relay_state(network, core, candidate)
}

fn save_relay_state(network: &Network, core: &Core, candidate: LocalNetwork) -> bool {
    match store::save_matching_network(&core.paths, &candidate) {
        Ok(true) => {
            let mut view = network.lock_view();
            view.local.relay_cut = candidate.relay_cut;
            view.local.ticket = candidate.ticket;
            view.local.mode = candidate.mode;
            true
        }
        Ok(false) => false,
        Err(err) => {
            eprintln!("core: failed to save relay state: {err}");
            false
        }
    }
}

async fn ticket_refresh_cycle(
    network: &Arc<Network>,
    core: &Arc<Core>,
    relays_active: bool,
    configured: &[RelayEndpoint],
) -> Result<Option<u64>, RunError> {
    let mut err_backoff = Duration::from_secs(TICKET_MIN_WAIT_SECS);
    let mut retry_delay: Option<Duration> = None;
    loop {
        let changed = network.link_changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();

        let next_hosted = {
            let view = network.lock_view();
            let member_exp = view.state.members.get(&network.own_key()).and_then(|m| m.policy.expires_at);
            let device_name = network.own_name(core, &view);
            match &view.local.mode {
                NetworkMode::Hosted { cloud_url, .. } => {
                    let exp = view.local.ticket.as_ref().map(|t| t.exp).unwrap_or(0);
                    Some((cloud_url.clone(), exp, member_exp, device_name))
                }
                NetworkMode::SelfHosted { .. } => None,
            }
        };
        let Some((cloud_url, exp, member_exp, device_name)) = next_hosted else {
            return std::future::pending().await;
        };

        // If the ticket is already capped at our member expiry, cloud cannot extend it;
        // wait until an admin extends/clears our expiry (which fires `link_changed`).
        if retry_delay.is_none() && member_exp.is_some_and(|m_exp| exp >= m_exp && exp > clock()) {
            changed.await;
            continue;
        }

        if let Some(delay) = retry_delay.take() {
            tokio::time::sleep(delay).await;
        } else {
            let now = clock();
            let target = now.saturating_add(ticket_refresh_delay(now, exp).as_secs());
            sleep_until_wall_clock(target).await;
        }

        let client = match HttpClient::cloud(&cloud_url) {
            Ok(c) => c,
            Err(err) => {
                eprintln!("core: invalid cloud URL during ticket refresh: {err}");
                retry_delay = Some(err_backoff);
                err_backoff = (err_backoff * 2).min(Duration::from_secs(300));
                continue;
            }
        };

        match client.fetch_member_ticket(&network.secret_key, &network.id_hex(), &device_name).await {
            Ok(resp) => {
                if resp.exp <= exp && exp > clock() {
                    // Cloud returned a ticket capped at or before our current expiry; avoid reload churn.
                    changed.await;
                    continue;
                }
                let mut candidate = network.lock_view().local.clone();
                candidate.ticket = Some(CachedTicket { token: resp.ticket.clone(), exp: resp.exp });
                candidate.relay_cut = false;
                if let NetworkMode::Hosted { relays, .. } = &mut candidate.mode
                    && !resp.relays.is_empty()
                {
                    *relays = resp.relays;
                }
                if save_relay_state(network, core, candidate) {
                    let specs = {
                        let view = network.lock_view();
                        if !relays_active || relay_endpoints_for(&view.local.mode, &view.state) != configured {
                            return Ok(None);
                        }
                        build_relay_specs(&view.local, &view.state).map_err(RunError::Permanent)?
                    };
                    match renewal::extend(network, specs, &resp.ticket).await {
                        renewal::Decision::Covered => return Ok(Some(resp.exp)),
                        renewal::Decision::Cut if !park_relays(network, core) => {}
                        _ => return Ok(None),
                    }
                }
                retry_delay = Some(err_backoff);
                err_backoff = (err_backoff * 2).min(Duration::from_secs(300));
            }
            Err(ClientError::NotLiveMember(msg) | ClientError::Cut(msg)) => {
                eprintln!("core: hosted relay access cut during ticket refresh (parking relays): {msg}");
                if park_relays(network, core) && relays_active {
                    return Ok(None);
                }
                retry_delay = Some(err_backoff);
                err_backoff = (err_backoff * 2).min(Duration::from_secs(300));
            }
            Err(ClientError::RateLimited { retry_after, message }) => {
                eprintln!("core: hosted relay ticket refresh rate-limited: {message}");
                retry_delay = Some(rate_limit_wait(retry_after, Duration::from_secs(TICKET_MIN_WAIT_SECS)));
            }
            Err(err) => {
                eprintln!("core: hosted relay ticket refresh failed (keeping current endpoint alive): {err}");
                retry_delay = Some(err_backoff);
                err_backoff = (err_backoff * 2).min(Duration::from_secs(300));
            }
        }
    }
}

#[cfg(test)]
mod tests;
