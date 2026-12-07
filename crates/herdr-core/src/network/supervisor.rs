use super::chain::{self, NetworkState, RelayEndpoint, clock, hex_encode};
use super::client::{ClientError, HeadPoll, HttpClient};
use super::join::fetch_full_chain;
use super::net::{self, NET_SYNC_ALPN, RelayConfigSpec, SHARED_CORE_ALPN, error};
use super::store::{self, CachedTicket, LocalNetwork, NetworkMode, Ports};
use super::sync::CHAIN_PAGE_LIMIT;
use super::{Network, SyncState, View, mirror_client_for, random_bytes, relay_endpoints_for, removed_error};
use crate::paths::Paths;
use crate::runtime::Core;
use iroh::{EndpointId, SecretKey};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MAX_INCOMING_HANDSHAKES: usize = 256;
const INCOMING_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const MIRROR_POLL_INTERVAL: Duration = Duration::from_secs(60);
const HELLO_SYNC_INTERVAL: Duration = Duration::from_secs(60);
const EXPIRED_RECHECK_INTERVAL: Duration = Duration::from_secs(60);
const TICKET_REFRESH_LEAD_SECS: u64 = 3600;
const TICKET_MIN_WAIT_SECS: u64 = 30;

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
            if store::has_legacy_home_state(&core.paths) {
                eprintln!(
                    "core: legacy home-member.json found; Home was replaced by networks — run `hc login` or `hc join` to re-enroll"
                );
            }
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
        let capped_and_valid =
            |ticket: &CachedTicket| member_exp.is_some_and(|m_exp| ticket.exp >= m_exp && now < ticket.exp);
        let needs_ticket = local.ticket.as_ref().is_none_or(|ticket| {
            !capped_and_valid(ticket) && now.saturating_add(TICKET_REFRESH_LEAD_SECS) >= ticket.exp
        });
        if needs_ticket {
            let client = HttpClient::cloud(&cloud_url).map_err(|e| RunError::Permanent(io::Error::from(e)))?;
            let net_hex = hex_encode(&local.network_id);
            match client.fetch_member_ticket(&key, &net_hex).await {
                Ok(resp) => {
                    let mut candidate = local.clone();
                    candidate.ticket = Some(CachedTicket { token: resp.ticket, exp: resp.exp });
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
                Err(ClientError::NotLiveMember(msg)) => {
                    eprintln!("core: network membership ended: {msg}");
                    return Err(RunError::Permanent(removed_error()));
                }
                Err(ClientError::Cut(msg)) => {
                    eprintln!("core: hosted relay access cut (starting endpoint for direct P2P): {msg}");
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
    let relay_specs = build_relay_specs(&local, &state).map_err(RunError::Permanent)?;
    let loopback_only = !relay_specs.is_empty() && relay_specs.iter().all(|r| net::is_loopback_url(&r.url));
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

    let initial_sync = if local.equivocation.is_some() { SyncState::Equivocated } else { SyncState::Offline };
    let hints = store::load_hints(&core.paths);
    let invites = core.network_enrollment.invites_for(local.network_id, me);
    let network = Arc::new(Network {
        network_id: local.network_id,
        secret_key: key,
        endpoint,
        view: Mutex::new(View {
            local,
            state,
            hints,
            peer_cores: BTreeMap::new(),
            lines: Vec::new(),
            shared: BTreeMap::new(),
            sync_conns: BTreeMap::new(),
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
        res = ticket_refresh_loop(&network, core) => res,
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
            let snapshot = {
                let mut view = network.lock_view();
                if let Some(primary) = view.state.relays.first().cloned() {
                    view.local.mode = NetworkMode::SelfHosted { mirror_url: primary.url, ca_sha256: primary.ca_sha256 };
                    Some(view.local.clone())
                } else {
                    None
                }
            };
            if let Some(snapshot) = snapshot {
                let _ = store::save_matching_network(&core.paths, &snapshot);
                return RunOutcome::Reload;
            }
        }
        changed.await;
    }
}

fn build_relay_specs(local: &LocalNetwork, state: &chain::NetworkState) -> io::Result<Vec<RelayConfigSpec>> {
    let endpoints = relay_endpoints_for(&local.mode, state);
    let auth_token = match &local.mode {
        NetworkMode::Hosted { .. } => local.ticket.as_ref().map(|t| t.token.clone()),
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

async fn mirror_poll_loop(network: &Arc<Network>, core: &Arc<Core>) -> Result<RunOutcome, RunError> {
    let mut last_etag: Option<String> = None;
    let mut poll_tick = tokio::time::interval(MIRROR_POLL_INTERVAL);
    poll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut hello_tick = tokio::time::interval(HELLO_SYNC_INTERVAL);
    hello_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Poll immediately on startup so revocations apply without waiting 60s.
    poll_tick.tick().await;
    hello_tick.tick().await;

    let mut first = true;
    loop {
        if !first {
            tokio::select! {
                _ = poll_tick.tick() => {}
                _ = network.poll_now.notified() => {}
                _ = hello_tick.tick() => {
                    sync_hello_peers(network, core).await;
                    continue;
                }
            }
        }
        first = false;

        match poll_mirror_once(network, core, &mut last_etag).await {
            Ok(Some(outcome)) => return Ok(outcome),
            Ok(None) => {
                sync_hello_peers(network, core).await;
            }
            Err(err) => return Err(err),
        }
    }
}

async fn sync_hello_peers(network: &Arc<Network>, core: &Arc<Core>) {
    let me = network.own_key();
    let peers: Vec<EndpointId> = {
        let view = network.lock_view();
        view.state.members.keys().copied().filter(|&k| k != me && view.can_sync_peer(me, k)).take(16).collect()
    };
    let mut tasks = tokio::task::JoinSet::new();
    for peer in peers {
        let (network, core) = (network.clone(), core.clone());
        tasks.spawn(async move { network.sync_peer(&core, peer).await });
    }
    while tasks.join_next().await.is_some() {}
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
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            set_sync_state(network, SyncState::Removed);
            Err(RunError::Permanent(removed_error()))
        }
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
) -> Result<Option<RunOutcome>, RunError> {
    let me = network.own_key();
    let net_hex = network.id_hex();
    let (mode, local_rev, local_head_hex, prev_relays, client) = {
        let view = network.lock_view();
        let client = match network.mirror_client(&view) {
            Ok(c) => c,
            Err(err) => {
                eprintln!("core: invalid mirror client config: {err}");
                set_sync_state(network, SyncState::Offline);
                return Ok(None);
            }
        };
        (view.local.mode.clone(), view.state.rev, hex_encode(&view.state.head_hash), view.state.relays.clone(), client)
    };

    match mode {
        NetworkMode::Hosted { .. } => {
            let head = match client.hosted_head(&net_hex, last_etag.as_deref()).await {
                Ok(head) => head,
                Err(ClientError::NotLiveMember(msg)) => {
                    eprintln!("core: network membership ended: {msg}");
                    set_sync_state(network, SyncState::Removed);
                    return Err(RunError::Permanent(removed_error()));
                }
                Err(err) => {
                    eprintln!("core: hosted head poll failed: {err}");
                    set_sync_state(network, SyncState::Offline);
                    return Ok(None);
                }
            };
            match head {
                HeadPoll::NotModified => {
                    set_sync_state(network, SyncState::Connected);
                }
                HeadPoll::Changed { rev, head_hash, etag } => {
                    if rev > local_rev {
                        if !pull_mirror_pages(network, &client, core, "hosted chain poll failed").await? {
                            return Ok(None);
                        }
                    } else if head_hash != local_head_hex {
                        // Head hash diverged at <= local_rev: fetch from rev 0 to verify equivocation.
                        match fetch_full_chain(&client, &network.secret_key, network.network_id).await {
                            Ok(entries) => {
                                if let Err(err) = network.apply_committed_entries(core, entries).await {
                                    eprintln!("core: hosted chain conflict: {err}");
                                }
                            }
                            Err(err) => {
                                eprintln!("core: hosted chain conflict fetch failed: {err}");
                                set_sync_state(network, SyncState::Offline);
                                return Ok(None);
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
                return Ok(None);
            }
            set_sync_state(network, SyncState::Connected);

            // If a self-hosted SetRelays entry landed, persist the new mirror origin and reload.
            if !network.relay_migrating.load(Ordering::Acquire) {
                let updated = {
                    let mut view = network.lock_view();
                    if view.state.relays != prev_relays
                        && let Some(primary) = view.state.relays.first().cloned()
                    {
                        view.local.mode =
                            NetworkMode::SelfHosted { mirror_url: primary.url, ca_sha256: primary.ca_sha256 };
                        Some(view.local.clone())
                    } else {
                        None
                    }
                };
                if let Some(snapshot) = updated {
                    let _ = store::save_matching_network(&core.paths, &snapshot);
                    return Ok(Some(RunOutcome::Reload));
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
    Ok(None)
}

async fn ticket_refresh_loop(network: &Arc<Network>, core: &Arc<Core>) -> Result<RunOutcome, RunError> {
    let mut err_backoff = Duration::from_secs(TICKET_MIN_WAIT_SECS);
    let mut retry_delay: Option<Duration> = None;
    loop {
        let changed = network.link_changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();

        let next_hosted = {
            let view = network.lock_view();
            let member_exp = view.state.members.get(&network.own_key()).and_then(|m| m.policy.expires_at);
            match &view.local.mode {
                NetworkMode::Hosted { cloud_url, .. } => {
                    let exp = view.local.ticket.as_ref().map(|t| t.exp).unwrap_or(0);
                    Some((cloud_url.clone(), exp, member_exp))
                }
                NetworkMode::SelfHosted { .. } => None,
            }
        };
        let Some((cloud_url, exp, member_exp)) = next_hosted else {
            return std::future::pending().await;
        };

        // If the ticket is already capped at our member expiry, cloud cannot extend it;
        // wait until an admin extends/clears our expiry (which fires `link_changed`).
        if retry_delay.is_none() && member_exp.is_some_and(|m_exp| exp >= m_exp && exp > clock()) {
            changed.await;
            continue;
        }

        let delay = retry_delay.take().unwrap_or_else(|| ticket_refresh_delay(clock(), exp));
        tokio::time::sleep(delay).await;

        let client = match HttpClient::cloud(&cloud_url) {
            Ok(c) => c,
            Err(err) => {
                eprintln!("core: invalid cloud URL during ticket refresh: {err}");
                retry_delay = Some(err_backoff);
                err_backoff = (err_backoff * 2).min(Duration::from_secs(300));
                continue;
            }
        };

        match client.fetch_member_ticket(&network.secret_key, &network.id_hex()).await {
            Ok(resp) => {
                if resp.exp <= exp && exp > clock() {
                    // Cloud returned a ticket capped at or before our current expiry; avoid reload churn.
                    changed.await;
                    continue;
                }
                let mut candidate = network.lock_view().local.clone();
                candidate.ticket = Some(CachedTicket { token: resp.ticket, exp: resp.exp });
                if let NetworkMode::Hosted { relays, .. } = &mut candidate.mode
                    && !resp.relays.is_empty()
                {
                    *relays = resp.relays;
                }
                match store::save_matching_network(&core.paths, &candidate) {
                    Ok(false) => return Ok(RunOutcome::Reload),
                    Ok(true) => {
                        let mut view = network.lock_view();
                        view.local.ticket = candidate.ticket;
                        view.local.mode = candidate.mode;
                        // Reload cleanly so iroh recreates ActiveRelayActors with the refreshed auth token.
                        return Ok(RunOutcome::Reload);
                    }
                    Err(err) => {
                        eprintln!("core: failed saving refreshed relay ticket: {err}");
                        retry_delay = Some(err_backoff);
                        err_backoff = (err_backoff * 2).min(Duration::from_secs(300));
                    }
                }
            }
            Err(ClientError::NotLiveMember(msg)) => {
                eprintln!("core: network membership ended during ticket refresh: {msg}");
                set_sync_state(network, SyncState::Removed);
                return Err(RunError::Permanent(removed_error()));
            }
            Err(ClientError::Cut(msg)) => {
                eprintln!("core: hosted relay access cut during ticket refresh: {msg}");
                retry_delay = Some(err_backoff);
                err_backoff = (err_backoff * 2).min(Duration::from_secs(300));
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
mod tests {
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
}
