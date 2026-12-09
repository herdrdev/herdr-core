use super::chain::{
    self, AdminBootstrapTicket, ChainEntry, Invite, InviteMode, MAX_CHAIN_ENTRIES, NetworkState, Op, Scope,
};
use super::client::{self, ClientError, HttpClient};
use super::net::{self, NET_SYNC_ALPN, RelayConfigSpec};
use super::store::{self, CachedTicket, LocalNetwork, NetworkMode, PendingJoin};
use super::sync::{
    CHAIN_PAGE_LIMIT, MAX_JOIN_FRAME, MAX_SYNC_FRAME, PendingInvite, SYNC_TIMEOUT, SyncMsg, bad_data, ct_eq_32, denied,
    hash_token, read_frame, timeout_err, write_frame,
};
use super::{Network, View};
use crate::api::CoreInfo;
use crate::paths::Paths;
use crate::runtime::Core;
use iroh::endpoint::Connection;
use iroh::{EndpointAddr, EndpointId, SecretKey, Signature};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct JoinResult {
    pub network_id: String,
    pub key: String,
    pub rev: u64,
    pub admin: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub mode: String,
}

/// Orders hosted join relays so the inviting admin's relays come first (reaching their active
/// home relay regardless of region) while keeping all cloud-authoritative `boot_relays`.
fn ordered_hosted_join_relays(invite: &Invite, boot_relays: &[String]) -> Vec<String> {
    let mut ordered = Vec::new();
    if !boot_relays.is_empty() {
        for ep in &invite.relays {
            if boot_relays.iter().any(|u| u == &ep.url) && !ordered.contains(&ep.url) {
                ordered.push(ep.url.clone());
            }
        }
        for url in boot_relays {
            if !ordered.contains(url) {
                ordered.push(url.clone());
            }
        }
    } else {
        for ep in &invite.relays {
            if !ordered.contains(&ep.url) {
                ordered.push(ep.url.clone());
            }
        }
        if ordered.is_empty() {
            ordered.extend(super::DEFAULT_PUBLIC_RELAYS.iter().map(|s| (*s).to_string()));
        }
    }
    ordered
}

fn map_self_hosted_bootstrap_err(err: io::Error, is_self_hosted: bool) -> io::Error {
    if is_self_hosted && err.to_string().to_ascii_lowercase().contains("already used") {
        return denied("self-hosted invite bootstrap ticket was already used; ask an admin for a fresh invite");
    }
    err
}

pub(super) fn verify_join_chain(
    entries: &[ChainEntry],
    expected_network_id: [u8; 32],
    admin_key: EndpointId,
    self_key: EndpointId,
    now: u64,
) -> io::Result<NetworkState> {
    let state = NetworkState::replay(entries)?;
    if state.network_id != expected_network_id {
        return Err(bad_data("returned chain network_id does not match invite"));
    }
    let added_by_admin = entries.iter().any(|e| {
        e.signer == admin_key && matches!(chain::parse_op(&e.payload), Ok(Op::AddMember { key, .. }) if key == self_key)
    });
    if !state.members.contains_key(&admin_key) && !added_by_admin {
        return Err(bad_data("invite admin_key is not trusted by returned chain"));
    }
    if !state.is_live_member(self_key, now) {
        return Err(bad_data("returned chain does not include this device as a live member"));
    }
    Ok(state)
}

pub(super) async fn fetch_full_chain(
    client: &HttpClient,
    key: &SecretKey,
    network_id: [u8; 32],
) -> Result<Vec<ChainEntry>, ClientError> {
    let mut entries = Vec::new();
    let mut since = 0u64;
    for _ in 0..(MAX_CHAIN_ENTRIES / CHAIN_PAGE_LIMIT + 2) {
        let page = client.chain_page(key, network_id, since, CHAIN_PAGE_LIMIT).await?;
        if page.entries.is_empty() {
            break;
        }
        let next = page.entries.last().map_or(since, |e| e.rev.saturating_add(1));
        entries.extend(page.entries);
        if !page.has_more || next <= since {
            break;
        }
        since = next;
    }
    Ok(entries)
}

#[allow(clippy::too_many_arguments)]
fn build_local_network(
    key: &SecretKey,
    network_id: [u8; 32],
    mode: NetworkMode,
    entries: Vec<ChainEntry>,
    state: &NetworkState,
    seed_names: BTreeMap<EndpointId, String>,
    self_name: Option<String>,
    ticket: Option<CachedTicket>,
) -> (LocalNetwork, JoinResult) {
    let pubkey = key.public();
    let mut seen_removed = state.revoked.clone();
    seen_removed.remove(&pubkey);
    let mode_label = match &mode {
        NetworkMode::Hosted { .. } => "hosted",
        NetworkMode::SelfHosted { .. } => "self_hosted",
    };
    let mut local = LocalNetwork::new(key.to_bytes(), network_id, mode, entries);
    local.seen_removed = seen_removed;
    local.ticket = ticket;
    local.self_name = self_name.clone();
    if let Some(ref own) = self_name {
        local.record_first_seen_name(pubkey, own);
    }
    for (k, n) in seed_names {
        local.record_first_seen_name(k, &n);
    }
    let result = JoinResult {
        network_id: chain::hex_encode(&network_id),
        key: pubkey.to_string(),
        rev: state.rev,
        admin: state.members.get(&pubkey).is_some_and(|m| m.admin),
        name: self_name,
        mode: mode_label.into(),
    };
    (local, result)
}

async fn finish_join_persist(paths: &Paths, lock: std::fs::File, local: &LocalNetwork) -> io::Result<()> {
    store::save_network(paths, local)?;
    let _ = store::remove_if_exists(&store::pending_join_path(paths));
    // Release file lock BEFORE notifying the running core so `network.reload` cannot deadlock.
    drop(lock);
    let socket = paths.socket.clone();
    let _ = tokio::task::spawn_blocking(move || super::supervisor::notify_core_socket(&socket)).await;
    Ok(())
}

async fn try_member_fallback(
    client: &HttpClient,
    key: &SecretKey,
    network_id: [u8; 32],
    invite: &Invite,
    cloud_url: Option<&str>,
    name: &Option<String>,
    reported_name: &str,
) -> io::Result<Option<(LocalNetwork, JoinResult)>> {
    let net_hex = chain::hex_encode(&network_id);
    if let Some(cloud_url) = cloud_url {
        let Ok(t) = client.fetch_member_ticket(key, &net_hex, reported_name).await else { return Ok(None) };
        if t.network_id != net_hex {
            return Err(bad_data("cloud ticket network_id mismatch"));
        }
        let Ok(entries) = fetch_full_chain(client, key, network_id).await else { return Ok(None) };
        let state = verify_join_chain(&entries, network_id, invite.admin_key, key.public(), chain::clock())?;
        let mode = NetworkMode::Hosted { cloud_url: cloud_url.to_string(), relays: t.relays };
        let ticket = Some(CachedTicket { token: t.ticket, exp: t.exp });
        Ok(Some(build_local_network(key, network_id, mode, entries, &state, BTreeMap::new(), name.clone(), ticket)))
    } else {
        let primary = &invite.relays[0];
        let Ok(entries) = fetch_full_chain(client, key, network_id).await else { return Ok(None) };
        let Ok(state) = verify_join_chain(&entries, network_id, invite.admin_key, key.public(), chain::clock()) else {
            return Ok(None);
        };
        let mode = NetworkMode::SelfHosted { mirror_url: primary.url.clone(), ca_sha256: primary.ca_sha256.clone() };
        Ok(Some(build_local_network(key, network_id, mode, entries, &state, BTreeMap::new(), name.clone(), None)))
    }
}

pub(crate) async fn join_network(
    paths: &Paths,
    invite_code: &str,
    name: Option<String>,
    core_info: Option<CoreInfo>,
) -> io::Result<JoinResult> {
    let invite = Invite::decode(invite_code)?;
    let network_id = invite.network_id_bytes()?;
    let net_hex = chain::hex_encode(&network_id);
    if let Some(ref n) = name
        && !chain::valid_member_name(n)
    {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("invalid member name {n:?}")));
    }

    let invite_hash = client::sha256_hex(format!("{}:{}", invite.network_id, invite.join_token).as_bytes());
    paths.create_dirs()?;
    let lock = store::acquire_lock(paths).await?;

    if let Some(existing) = store::load_network(paths)?
        && existing.replay().is_ok_and(|s| s.is_live_member(existing.public_key(), chain::clock()))
    {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "this session is already in a network; run `hc network leave` first",
        ));
    }

    let pending_join_path = store::pending_join_path(paths);
    let (mut pending, resumed) = match store::load_optional::<PendingJoin>(&pending_join_path)? {
        Some(p) if p.network_id == network_id && p.admin_key == invite.admin_key && p.invite_hash == invite_hash => {
            (p, true)
        }
        _ => {
            let fresh = PendingJoin {
                key: SecretKey::generate().to_bytes(),
                network_id,
                admin_key: invite.admin_key,
                invite_hash,
                bootstrap_ticket: None,
                relays: Vec::new(),
                created_at: chain::clock(),
            };
            store::save_secret_json(paths, &pending_join_path, &fresh)?;
            (fresh, false)
        }
    };
    let key = SecretKey::from_bytes(&pending.key);
    let is_self_hosted = matches!(invite.mode, InviteMode::SelfHosted);
    let reported_name =
        name.clone().or_else(|| core_info.as_ref().map(|c| c.name.clone())).unwrap_or_else(crate::server::hostname);

    let (join_relays, hosted_client) = match invite.mode {
        InviteMode::Hosted => {
            let cloud_url = invite.cloud_url.clone().unwrap_or_else(|| super::DEFAULT_CLOUD_URL.to_string());
            let secret =
                invite.bootstrap_secret.as_deref().ok_or_else(|| bad_data("hosted invite missing bootstrap_secret"))?;
            let cloud = HttpClient::cloud(&cloud_url)?;
            if resumed
                && let Some((local, res)) =
                    try_member_fallback(&cloud, &key, network_id, &invite, Some(&cloud_url), &name, &reported_name)
                        .await?
            {
                finish_join_persist(paths, lock, &local).await?;
                return Ok(res);
            }
            let (boot_ticket, boot_relays) = match &pending.bootstrap_ticket {
                Some(c) if c.exp > chain::clock().saturating_add(15) => {
                    let relays = if pending.relays.is_empty() {
                        invite.relays.iter().map(|r| r.url.clone()).collect()
                    } else {
                        pending.relays.clone()
                    };
                    (c.clone(), relays)
                }
                _ => match cloud.redeem_bootstrap_ticket(&key, secret).await {
                    Ok(resp) => {
                        if resp.network_id != net_hex {
                            return Err(bad_data("bootstrap ticket network_id does not match invite"));
                        }
                        let cached = CachedTicket { token: resp.ticket, exp: resp.exp };
                        pending.bootstrap_ticket = Some(cached.clone());
                        pending.relays = resp.relays.clone();
                        store::save_secret_json(paths, &pending_join_path, &pending)?;
                        (cached, resp.relays)
                    }
                    Err(boot_err) => {
                        if let Some((local, res)) = try_member_fallback(
                            &cloud,
                            &key,
                            network_id,
                            &invite,
                            Some(&cloud_url),
                            &name,
                            &reported_name,
                        )
                        .await?
                        {
                            finish_join_persist(paths, lock, &local).await?;
                            return Ok(res);
                        }
                        return Err(boot_err.into());
                    }
                },
            };
            let mut specs = Vec::new();
            for url in ordered_hosted_join_relays(&invite, &boot_relays) {
                let spec = match invite.relays.iter().find(|r| r.url == url) {
                    Some(ep) => RelayConfigSpec::from_endpoint(ep, Some(boot_ticket.token.clone()))?,
                    None => {
                        let qad_port = super::hosted_qad_port(&url);
                        RelayConfigSpec { url, qad_port, ca_sha256: None, auth_token: Some(boot_ticket.token.clone()) }
                    }
                };
                specs.push(spec);
            }
            (specs, Some((cloud, cloud_url)))
        }
        InviteMode::SelfHosted => {
            let primary = invite.relays.first().ok_or_else(|| bad_data("self-hosted invite missing relay"))?;
            let ca = primary.ca_sha256.as_deref().map(chain::hex_decode_32).transpose()?;
            let relay_client = HttpClient::relay(&primary.url, ca)?;
            if resumed
                && let Some((local, res)) =
                    try_member_fallback(&relay_client, &key, network_id, &invite, None, &name, &reported_name).await?
            {
                finish_join_persist(paths, lock, &local).await?;
                return Ok(res);
            }
            let boot_raw = invite
                .admin_bootstrap
                .as_deref()
                .ok_or_else(|| bad_data("self-hosted invite missing admin_bootstrap ticket"))?;
            let parsed = AdminBootstrapTicket::decode(boot_raw)?;
            if parsed.network_id != network_id || parsed.admin_key != invite.admin_key {
                return Err(bad_data("self-hosted bootstrap ticket does not match invite"));
            }
            if chain::clock() >= parsed.exp {
                return Err(bad_data("invite bootstrap ticket has expired"));
            }
            // Pin temporary endpoint to ONE relay so single-use AdminBootstrapTicket nonce cannot replay.
            (vec![RelayConfigSpec::from_endpoint(primary, Some(boot_raw.to_string()))?], None)
        }
    };

    let loopback_only = !join_relays.is_empty() && join_relays.iter().all(|r| net::is_loopback_url(&r.url));
    let ep = net::endpoint(key.clone(), &[NET_SYNC_ALPN], &join_relays, &net::binds(loopback_only, 0, 0))
        .await
        .map_err(|e| map_self_hosted_bootstrap_err(e, is_self_hosted))?;

    let mut admin_addr = EndpointAddr::new(invite.admin_key);
    for relay in &join_relays {
        admin_addr = admin_addr.with_relay_url(net::relay_url(&relay.url)?);
    }
    for &h in &invite.admin_hints {
        if h.port() != 0 && net::routable(h.ip()) && (loopback_only || !h.ip().is_loopback()) {
            admin_addr = admin_addr.with_ip_addr(h);
        }
    }

    let join_resp = async {
        let conn = match tokio::time::timeout(SYNC_TIMEOUT, ep.connect(admin_addr, NET_SYNC_ALPN)).await {
            Ok(Ok(conn)) => conn,
            Ok(Err(err)) => {
                let io_err = io::Error::other(err);
                return Err(if net::dial_kx_mismatch(&io_err) {
                    io::Error::other(net::KX_UPDATE)
                } else {
                    map_self_hosted_bootstrap_err(io_err, is_self_hosted)
                });
            }
            Err(_) => {
                return Err(timeout_err(if is_self_hosted && resumed {
                    "timed out connecting to inviting admin (if the self-hosted bootstrap ticket was already used, ask an admin for a fresh invite)"
                } else {
                    "timed out connecting to inviting admin"
                }));
            }
        };
        let req = SyncMsg::JoinRequest {
            join_token: invite.join_token.clone(),
            name: name.clone(),
            core_info,
            join_pop_sig: chain::sign_join_pop(network_id, &key),
        };
        let (mut tx, mut rx) = conn.open_bi().await.map_err(net::error)?;
        tokio::time::timeout(SYNC_TIMEOUT, write_frame(&mut tx, &req))
            .await
            .map_err(|_| timeout_err("timed out sending join request"))??;
        tx.finish().map_err(net::error)?;
        let resp = tokio::time::timeout(SYNC_TIMEOUT, read_frame::<SyncMsg, _>(&mut rx, MAX_SYNC_FRAME))
            .await
            .map_err(|_| timeout_err("timed out waiting for join response"))??;
        conn.close(0u32.into(), b"join complete");
        Ok(resp)
    }
    .await;
    ep.close().await;

    let (entries, seed_names) = match join_resp? {
        SyncMsg::JoinResponse { entries, names } => (entries, names),
        SyncMsg::Error { message } => return Err(map_self_hosted_bootstrap_err(denied(message), is_self_hosted)),
        _ => return Err(bad_data("unexpected join response from admin")),
    };

    let state = verify_join_chain(&entries, network_id, invite.admin_key, key.public(), chain::clock())?;
    let (mode, ticket) = match hosted_client {
        Some((cloud, cloud_url)) => {
            let t = cloud.fetch_member_ticket(&key, &net_hex, &reported_name).await?;
            if t.network_id != net_hex {
                return Err(bad_data("cloud ticket network_id mismatch"));
            }
            (NetworkMode::Hosted { cloud_url, relays: t.relays }, Some(CachedTicket { token: t.ticket, exp: t.exp }))
        }
        None => {
            let p = &invite.relays[0];
            (NetworkMode::SelfHosted { mirror_url: p.url.clone(), ca_sha256: p.ca_sha256.clone() }, None)
        }
    };

    let (local, result) = build_local_network(&key, network_id, mode, entries, &state, seed_names, name, ticket);
    finish_join_persist(paths, lock, &local).await?;
    Ok(result)
}

// --- Admin-side join admission -----------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct ReservedInvite {
    id: String,
    admin: bool,
    inbound: Scope,
    outbound: Scope,
    expires_at_policy: Option<u64>,
    hidden: bool,
    requested_by: Option<EndpointId>,
    retry: bool,
}

fn validate_join_request(
    network_id: [u8; 32],
    remote: EndpointId,
    join_token: &str,
    name: Option<&str>,
    pop_sig: &Signature,
) -> Result<(), &'static str> {
    if chain::hex_decode_32(join_token).is_err() {
        return Err("invalid join token");
    }
    if remote.verify(&chain::join_pop_message(network_id, remote), pop_sig).is_err() {
        return Err("invalid join proof-of-possession signature");
    }
    if name.is_some_and(|n| !chain::valid_member_name(n)) {
        return Err("invalid member name");
    }
    Ok(())
}

fn reserve_invite(
    invites: &mut BTreeMap<String, PendingInvite>,
    join_token: &str,
    remote: EndpointId,
    now: u64,
) -> Result<ReservedInvite, &'static str> {
    invites.retain(|_, inv| inv.invite_expires_at > now);
    if chain::hex_decode_32(join_token).is_err() {
        return Err("invalid or expired invite");
    }
    let hash = hash_token(join_token);
    let mut matched_id = None;
    // Scan every invite with constant-time compare to avoid timing leaks across slots.
    for (id, inv) in invites.iter() {
        if ct_eq_32(&inv.token_hash, &hash) {
            matched_id = Some(id.clone());
        }
    }
    let inv = matched_id.and_then(|id| invites.get_mut(&id)).ok_or("invalid or expired invite")?;
    let make = |inv: &PendingInvite, retry| ReservedInvite {
        id: inv.id.clone(),
        admin: inv.admin,
        inbound: inv.inbound.clone(),
        outbound: inv.outbound.clone(),
        expires_at_policy: inv.expires_at_policy,
        hidden: inv.hidden,
        requested_by: inv.requested_by,
        retry,
    };
    match inv.reserved_by {
        Some(h) if h == remote => Ok(make(inv, true)),
        Some(_) => Err("invite already used"),
        None => {
            inv.reserved_by = Some(remote);
            Ok(make(inv, false))
        }
    }
}

impl Network {
    pub(super) async fn handle_preauth_join_conn(&self, core: &Arc<Core>, conn: &Connection, remote: EndpointId) {
        let Ok(Ok((mut tx, mut rx))) = tokio::time::timeout(SYNC_TIMEOUT, conn.accept_bi()).await else {
            conn.close(1u32.into(), b"join stream timeout");
            return;
        };
        let Ok(Ok(msg)) = tokio::time::timeout(SYNC_TIMEOUT, read_frame::<SyncMsg, _>(&mut rx, MAX_JOIN_FRAME)).await
        else {
            conn.close(1u32.into(), b"invalid join request");
            return;
        };
        let reply = match msg {
            SyncMsg::JoinRequest { join_token, name, core_info, join_pop_sig } => {
                match self.handle_join_request(core, remote, join_token, name, core_info, join_pop_sig).await {
                    Ok(resp) => resp,
                    Err(message) => SyncMsg::Error { message },
                }
            }
            _ => SyncMsg::Error { message: "expected join request".into() },
        };
        let _ = tokio::time::timeout(SYNC_TIMEOUT, write_frame(&mut tx, &reply)).await;
        let _ = tx.finish();
        let _ = tokio::time::timeout(Duration::from_secs(2), tx.stopped()).await;
    }

    pub(super) async fn handle_join_request(
        &self,
        core: &Arc<Core>,
        remote: EndpointId,
        join_token: String,
        name: Option<String>,
        core_info: Option<CoreInfo>,
        join_pop_sig: Signature,
    ) -> Result<SyncMsg, String> {
        validate_join_request(self.network_id, remote, &join_token, name.as_deref(), &join_pop_sig)
            .map_err(str::to_string)?;
        self.check_join_admissible(&self.lock_view(), remote, chain::clock())?;
        let reserved = reserve_invite(&mut self.live_invites(chain::clock()), &join_token, remote, chain::clock())
            .map_err(str::to_string)?;
        drop(join_token);

        {
            let _writer = self.writer_lock.lock().await;
            let now = chain::clock();
            let still_valid = self
                .live_invites(now)
                .get(&reserved.id)
                .is_some_and(|inv| inv.invite_expires_at > now && inv.reserved_by == Some(remote));
            if !still_valid {
                return Err("invite was cancelled or expired".into());
            }
            if let Some(requester) = reserved.requested_by
                && !self.lock_view().active_admin(requester, now)
            {
                self.cancel_invite(Some(&reserved.id));
                return Err("inviting admin is no longer an active admin".into());
            }
            if !self.check_join_admissible(&self.lock_view(), remote, now)? {
                let op = Op::AddMember {
                    key: remote,
                    core_id: None, // Never write unverified core_id to the chain.
                    admin: reserved.admin,
                    inbound: reserved.inbound,
                    outbound: reserved.outbound,
                    expires_at: reserved.expires_at_policy,
                    pop_signature: join_pop_sig,
                };
                if let Err(err) = self.append_op_locked(core, op).await
                    && !self.lock_view().state.is_live_member(remote, chain::clock())
                {
                    return Err(err.to_string());
                }
                if let Some(inv) = self.invites.lock().unwrap_or_else(|p| p.into_inner()).get_mut(&reserved.id) {
                    inv.joined_by = Some(remote);
                }
            }
        }

        let live_ok = |view: &View| {
            view.state.is_live_member(remote, chain::clock())
                && !view.local.blocked.contains(&remote)
                && !view.local.seen_removed.contains(&remote)
        };
        if !live_ok(&self.lock_view()) {
            return Err("network access denied".into());
        }
        let (name_changed, core_changed) = self.record_peer_identity(core, remote, name.as_deref(), core_info.as_ref());
        let (entries, names, hidden_changed) = {
            let mut view = self.lock_view();
            if !live_ok(&view) {
                return Err("network access denied".into());
            }
            let hidden_changed =
                if reserved.hidden { view.local.hidden.insert(remote) } else { view.local.hidden.remove(&remote) };
            let mut names = view.local.names.clone();
            let own = self.own_name(core, &view);
            if chain::valid_member_name(&own) {
                names.entry(self.endpoint.id()).or_insert(own);
            }
            let entries = view.local.entries.clone();
            if name_changed || core_changed || hidden_changed {
                self.reconcile(core, view);
            }
            (entries, names, hidden_changed)
        };
        if name_changed || hidden_changed {
            let _ = self.persist_view(core).await;
        }
        Ok(SyncMsg::JoinResponse { entries, names })
    }
}

#[cfg(test)]
mod tests {
    use super::super::chain::RelayEndpoint;
    use super::*;

    fn make_genesis(founder: &SecretKey) -> (ChainEntry, NetworkState) {
        let op = Op::Genesis {
            version: 1,
            created_at: 1_700_000_000,
            founding_admin: founder.public(),
            relays: vec![RelayEndpoint { url: "https://relay.example".into(), qad_port: None, ca_sha256: None }],
            recovery_pubkey: None,
            salt: [4u8; 32],
        };
        let entry = ChainEntry::sign_genesis(&op, founder).unwrap();
        (entry.clone(), NetworkState::from_genesis(&entry).unwrap())
    }

    #[test]
    fn ordered_hosted_join_relays_prefers_invite_relays_and_keeps_all_boot_relays() {
        let invite = Invite {
            v: 1,
            network_id: "aa".repeat(32),
            mode: InviteMode::Hosted,
            cloud_url: Some("https://cloud.herdr.dev".into()),
            relays: vec![
                RelayEndpoint { url: "https://relay-us1.herdr.dev".into(), qad_port: None, ca_sha256: None },
                RelayEndpoint { url: "https://untrusted.example".into(), qad_port: None, ca_sha256: None },
            ],
            admin_key: SecretKey::from_bytes(&[1; 32]).public(),
            admin_hints: Vec::new(),
            join_token: "bb".repeat(32),
            bootstrap_secret: Some("cc".repeat(32)),
            admin_bootstrap: None,
        };
        let boot = vec!["https://relay-eu1.herdr.dev".into(), "https://relay-us1.herdr.dev".into()];
        assert_eq!(
            ordered_hosted_join_relays(&invite, &boot),
            vec!["https://relay-us1.herdr.dev", "https://relay-eu1.herdr.dev"]
        );

        let mapped = map_self_hosted_bootstrap_err(io::Error::other("bootstrap nonce already used"), true);
        assert_eq!(mapped.kind(), io::ErrorKind::PermissionDenied);
        assert!(mapped.to_string().contains("fresh invite"), "{mapped}");
    }

    #[test]
    fn invite_reservation_enforces_single_use_idempotent_retry_and_expiry() {
        let token = "ab".repeat(32);
        let (peer_a, peer_b) = (SecretKey::generate().public(), SecretKey::generate().public());
        let inv = PendingInvite {
            id: "deadbeef".into(),
            token_hash: hash_token(&token),
            join_token: String::new(),
            admin: false,
            inbound: Scope::Everyone,
            outbound: Scope::Nobody,
            expires_at_policy: Some(2_000),
            invite_expires_at: 1_000,
            reserved_by: None,
            joined_by: None,
            hidden: false,
            requested_by: None,
        };
        let mut invites = BTreeMap::from([("deadbeef".into(), inv)]);

        let first = reserve_invite(&mut invites, &token, peer_a, 500).unwrap();
        assert!(!first.retry && first.outbound == Scope::Nobody && first.id == "deadbeef");
        assert_eq!(reserve_invite(&mut invites, &token, peer_b, 500).unwrap_err(), "invite already used");
        assert!(reserve_invite(&mut invites, &token, peer_a, 600).unwrap().retry);
        assert_eq!(
            reserve_invite(&mut invites, &"cd".repeat(32), peer_a, 600).unwrap_err(),
            "invalid or expired invite"
        );
        assert_eq!(reserve_invite(&mut invites, &token, peer_a, 1_000).unwrap_err(), "invalid or expired invite");
        assert!(invites.is_empty());
    }

    #[test]
    fn join_request_validation_and_join_chain_verification() {
        let (founder, joiner, other) = (SecretKey::generate(), SecretKey::generate(), SecretKey::generate());
        let (e0, s0) = make_genesis(&founder);
        let token = "12".repeat(32);
        let valid_pop = chain::sign_join_pop(s0.network_id, &joiner);

        assert!(validate_join_request(s0.network_id, joiner.public(), &token, Some("laptop"), &valid_pop).is_ok());
        assert_eq!(
            validate_join_request(s0.network_id, joiner.public(), "not-hex", Some("laptop"), &valid_pop).unwrap_err(),
            "invalid join token"
        );
        let wrong_pop = chain::sign_join_pop(s0.network_id, &other);
        assert_eq!(
            validate_join_request(s0.network_id, joiner.public(), &token, Some("laptop"), &wrong_pop).unwrap_err(),
            "invalid join proof-of-possession signature"
        );
        assert_eq!(
            validate_join_request(s0.network_id, joiner.public(), &token, Some("t7"), &valid_pop).unwrap_err(),
            "invalid member name"
        );

        let e1 = ChainEntry::sign_next(
            s0.network_id,
            1,
            s0.head_hash,
            &Op::AddMember {
                key: joiner.public(),
                core_id: None,
                admin: false,
                inbound: Scope::Everyone,
                outbound: Scope::Everyone,
                expires_at: None,
                pop_signature: valid_pop,
            },
            &founder,
        )
        .unwrap();
        assert_eq!(
            verify_join_chain(&[e0.clone(), e1.clone()], s0.network_id, founder.public(), joiner.public(), 100)
                .unwrap()
                .rev,
            1
        );
        assert!(
            verify_join_chain(&[e0.clone(), e1.clone()], [0xee; 32], founder.public(), joiner.public(), 100).is_err()
        );
        assert!(verify_join_chain(&[e0.clone(), e1], s0.network_id, other.public(), joiner.public(), 100).is_err());
        assert!(verify_join_chain(&[e0], s0.network_id, founder.public(), joiner.public(), 100).is_err());
    }
}
