use super::chain::{
    self, ChainEntry, Identity, Invite, InviteMode, MAX_CLIENT_CHAIN_BYTES, NetworkState, Op, PublicIdentity, Purpose,
    RelayEndpoint, Scope, hex_encode, sha256_hex,
};
use super::client::{ClientError, HttpClient};
use super::net::{self, NET_SYNC_ALPN, RelayConfigSpec};
use super::store::{self, CachedTicket, LocalNetwork, NetworkMode, PendingJoin};
use super::sync::wire::{MAX_JOIN_FRAME, MAX_SYNC_FRAME, SyncMsg, first_page, read_frame, write_frame};
use super::sync::{CHAIN_PAGE_LIMIT, PendingInvite, SYNC_TIMEOUT, bad_data, ct_eq_32, denied, hash_token, timeout_err};
use super::verified::{Handshake, VerifiedConn};
use super::{Network, View};
use crate::api::CoreInfo;
use crate::paths::Paths;
use crate::runtime::Core;
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::{EndpointAddr, EndpointId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;
use std::time::Duration;

type Names = BTreeMap<EndpointId, String>;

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

fn verify_join_chain(
    entries: &[ChainEntry],
    invite: &Invite,
    own: &PublicIdentity,
    now: u64,
) -> io::Result<NetworkState> {
    let state = NetworkState::replay(entries)?;
    if state.network_id != invite.network_id {
        return Err(bad_data("returned chain network_id does not match invite"));
    }
    let admin_key = invite.admin_key;
    let added_by_admin = entries.iter().any(|e| {
        e.signer == admin_key && matches!(chain::parse_op(&e.payload), Ok(Op::AddMember { key, .. }) if key == own.key)
    });
    let is_invited_admin = state.identity(admin_key).is_some_and(|admin| admin.pair_id() == invite.admin_pair_id);
    if !is_invited_admin || !(state.members.contains_key(&admin_key) || added_by_admin) {
        return Err(bad_data("invite admin is not trusted by returned chain"));
    }
    if !state.is_live_member(own.key, now) || state.identity(own.key).as_ref() != Some(own) {
        return Err(bad_data("returned chain does not include this device as a live member"));
    }
    Ok(state)
}

/// Adds a page, holding no more than a valid chain can have.
fn extend_chain(entries: &mut Vec<ChainEntry>, bytes: &mut usize, page: Vec<ChainEntry>) -> io::Result<()> {
    *bytes += page.iter().map(ChainEntry::wire_len).sum::<usize>();
    if *bytes > MAX_CLIENT_CHAIN_BYTES {
        return Err(bad_data("network chain exceeds maximum size"));
    }
    entries.extend(page);
    Ok(())
}

pub(super) async fn fetch_full_chain(
    client: &HttpClient,
    identity: &Identity,
    network_id: [u8; 32],
) -> Result<Vec<ChainEntry>, ClientError> {
    let (mut entries, mut bytes) = (Vec::new(), 0);
    let mut since = 0u64;
    loop {
        let page = client.chain_page(identity, network_id, since, CHAIN_PAGE_LIMIT).await?;
        let next = page.entries.last().map_or(since, |e| e.rev.saturating_add(1));
        extend_chain(&mut entries, &mut bytes, page.entries).map_err(|e| ClientError::Transport(e.to_string()))?;
        if !page.has_more || next <= since {
            return Ok(entries);
        }
        since = next;
    }
}

struct Joining<'a> {
    client: HttpClient,
    invite: &'a Invite,
    identity: &'a Identity,
    name: Option<String>,
    /// What the cloud lists this device as.
    reported_name: String,
}

impl Joining<'_> {
    async fn enrolled_mode(&self) -> io::Result<(NetworkMode, Option<CachedTicket>)> {
        match &self.invite.mode {
            InviteMode::Hosted { cloud_url } => {
                let network_id = self.invite.network_id;
                let t = self.client.fetch_member_ticket(self.identity, network_id, &self.reported_name).await?;
                if t.network_id != hex_encode(&network_id) {
                    return Err(bad_data("cloud ticket network_id mismatch"));
                }
                let mode = NetworkMode::Hosted { cloud_url: cloud_url.clone(), relays: t.relays };
                Ok((mode, Some(CachedTicket { token: t.ticket, exp: t.exp })))
            }
            InviteMode::SelfHosted { relay } => {
                let (mirror_url, ca_sha256) = (relay.url.clone(), relay.ca_sha256.clone());
                Ok((NetworkMode::SelfHosted { mirror_url, ca_sha256 }, None))
            }
        }
    }

    async fn finish(
        &self,
        paths: &Paths,
        lock: std::fs::File,
        entries: Vec<ChainEntry>,
        names: Names,
    ) -> io::Result<JoinResult> {
        let own = self.identity.public();
        let state = verify_join_chain(&entries, self.invite, own, chain::clock())?;
        let (mode, ticket) = self.enrolled_mode().await?;
        let mode_label = match &mode {
            NetworkMode::Hosted { .. } => "hosted",
            NetworkMode::SelfHosted { .. } => "self_hosted",
        };
        let mut local = LocalNetwork::new(self.identity.clone(), state.network_id, mode, entries);
        local.seen_removed = state.revoked.keys().copied().collect();
        local.ticket = ticket;
        local.self_name = self.name.clone();
        if let Some(name) = &self.name {
            local.record_first_seen_name(own.key, name);
        }
        for (key, name) in names {
            local.record_first_seen_name(key, &name);
        }
        store::save_network(paths, &local)?;
        let _ = store::remove_if_exists(&store::pending_join_path(paths));
        // Release file lock BEFORE notifying the running core so `network.reload` cannot deadlock.
        drop(lock);
        let socket = paths.socket.clone();
        let _ = tokio::task::spawn_blocking(move || super::supervisor::notify_core_socket(&socket)).await;
        Ok(JoinResult {
            network_id: hex_encode(&state.network_id),
            key: own.key.to_string(),
            rev: state.rev,
            admin: state.members.get(&own.key).is_some_and(|m| m.admin),
            name: self.name.clone(),
            mode: mode_label.into(),
        })
    }

    /// The chain, if an earlier attempt already got this device added.
    async fn existing_membership(&self) -> Option<Vec<ChainEntry>> {
        let entries = fetch_full_chain(&self.client, self.identity, self.invite.network_id).await.ok()?;
        verify_join_chain(&entries, self.invite, self.identity.public(), chain::clock()).ok()?;
        Some(entries)
    }

    /// Asks the inviting admin to add this device. The join token goes out only after the peer
    /// proved both keys the invite pins, so whoever answers in the admin's place never sees it.
    async fn request(&self, conn: &Connection, core_info: Option<CoreInfo>) -> io::Result<(Vec<ChainEntry>, Names)> {
        let handshake = Handshake::new(conn, self.identity.key(), self.invite.network_id, Purpose::Join)?;
        let (mut tx, mut rx) = conn.open_bi().await.map_err(net::error)?;
        send(&mut tx, &SyncMsg::JoinHello { identity: self.identity.public().clone() }).await?;
        let (pq_key, proof) = match receive(&mut rx, MAX_JOIN_FRAME).await? {
            SyncMsg::JoinProof { pq_key, proof } => (pq_key, proof),
            SyncMsg::Error { message } => return Err(denied(message)),
            _ => return Err(bad_data("unexpected join response from admin")),
        };
        let admin = PublicIdentity { key: self.invite.admin_key, pq_key };
        if admin.pair_id() != self.invite.admin_pair_id {
            return Err(denied("the device that answered is not the admin who made this invite"));
        }
        handshake.verify(&admin, &proof)?;
        let request = SyncMsg::JoinRequest {
            join_token: self.invite.join_token.clone(),
            client_only: false,
            name: self.name.clone(),
            core_info,
            proof: handshake.prove(self.identity),
        };
        send(&mut tx, &request).await?;
        tx.finish().map_err(net::error)?;

        let (mut chain, mut bytes, mut all_names) = (Vec::new(), 0, Names::new());
        loop {
            match receive(&mut rx, MAX_SYNC_FRAME).await? {
                SyncMsg::JoinResponse { entries, names, has_more } => {
                    let empty = entries.is_empty();
                    extend_chain(&mut chain, &mut bytes, entries)?;
                    all_names.extend(names);
                    if !has_more {
                        return Ok((chain, all_names));
                    }
                    if empty {
                        return Err(bad_data("empty join response page from admin"));
                    }
                }
                SyncMsg::Error { message } => return Err(denied(message)),
                _ => return Err(bad_data("unexpected join response from admin")),
            }
        }
    }
}

async fn send(tx: &mut SendStream, msg: &SyncMsg) -> io::Result<()> {
    tokio::time::timeout(SYNC_TIMEOUT, write_frame(tx, msg))
        .await
        .map_err(|_| timeout_err("timed out sending join message"))?
}

async fn receive(rx: &mut RecvStream, max_len: usize) -> io::Result<SyncMsg> {
    tokio::time::timeout(SYNC_TIMEOUT, read_frame(rx, max_len))
        .await
        .map_err(|_| timeout_err("timed out waiting for join message"))?
}

pub(crate) async fn join_network(
    paths: &Paths,
    invite_code: &str,
    name: Option<String>,
    core_info: Option<CoreInfo>,
) -> io::Result<JoinResult> {
    let invite = Invite::decode(invite_code)?;
    let network_id = invite.network_id;
    if let Some(ref n) = name
        && !chain::valid_member_name(n)
    {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("invalid member name {n:?}")));
    }

    let invite_hash = sha256_hex(format!("{}:{}", hex_encode(&network_id), invite.join_token).as_bytes());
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
                identity: Identity::generate(),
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
    let identity = pending.identity.clone();
    let client = HttpClient::for_invite(&invite.mode)?;
    let reported_name =
        name.clone().or_else(|| core_info.as_ref().map(|c| c.name.clone())).unwrap_or_else(crate::server::hostname);
    let joining = Joining { client, invite: &invite, identity: &identity, name, reported_name };

    if resumed && let Some(entries) = joining.existing_membership().await {
        return joining.finish(paths, lock, entries, Names::new()).await;
    }
    let usable = |ticket: &CachedTicket| ticket.exp > chain::clock().saturating_add(15);
    let ticket = match pending.bootstrap_ticket.clone().filter(usable) {
        Some(ticket) => ticket,
        None => match joining.client.redeem_bootstrap_ticket(&identity, &invite.bootstrap_secret).await {
            Ok(resp) => {
                if resp.network_id != hex_encode(&network_id) {
                    return Err(bad_data("bootstrap ticket network_id does not match invite"));
                }
                let ticket = CachedTicket { token: resp.ticket, exp: resp.exp };
                pending.bootstrap_ticket = Some(ticket.clone());
                pending.relays = resp.relays;
                store::save_secret_json(paths, &pending_join_path, &pending)?;
                ticket
            }
            Err(err) => match joining.existing_membership().await {
                Some(entries) => return joining.finish(paths, lock, entries, Names::new()).await,
                None => return Err(err.into()),
            },
        },
    };
    let relays: Vec<RelayEndpoint> = match &invite.mode {
        InviteMode::Hosted { .. } => super::hosted_relay_endpoints(&pending.relays),
        InviteMode::SelfHosted { relay } => vec![relay.clone()],
    };
    let relays = relays
        .iter()
        .map(|relay| RelayConfigSpec::from_endpoint(relay, Some(ticket.token.clone())))
        .collect::<io::Result<Vec<_>>>()?;

    let loopback_only = relays.iter().all(|r| net::is_loopback_url(&r.url));
    let binds = net::binds(loopback_only, 0, 0);
    let ep = net::endpoint(identity.endpoint_key().clone(), &[NET_SYNC_ALPN], &relays, &binds).await?;
    let mut admin_addr = EndpointAddr::new(invite.admin_key);
    for relay in &relays {
        admin_addr = admin_addr.with_relay_url(net::relay_url(&relay.url)?);
    }

    let joined = async {
        let conn = tokio::time::timeout(SYNC_TIMEOUT, ep.connect(admin_addr, NET_SYNC_ALPN))
            .await
            .map_err(|_| timeout_err("timed out connecting to inviting admin"))?
            .map_err(io::Error::other)
            .map_err(|e| if net::dial_kx_mismatch(&e) { io::Error::other(net::KX_UPDATE) } else { e })?;
        let joined = joining.request(&conn, core_info).await;
        conn.close(0u32.into(), b"join complete");
        joined
    }
    .await;
    ep.close().await;
    let (entries, names) = joined?;
    joining.finish(paths, lock, entries, names).await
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

fn reserve_invite(
    invites: &mut BTreeMap<String, PendingInvite>,
    join_token: &str,
    joiner: &PublicIdentity,
    client_only: bool,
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
    if client_only && inv.outbound == Scope::Nobody {
        return Err("client-only devices need an invite that allows outbound connections");
    }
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
    match &inv.reserved_by {
        Some(holder) if holder == joiner => Ok(make(inv, true)),
        Some(_) => Err("invite already used"),
        None => {
            inv.reserved_by = Some(joiner.clone());
            Ok(make(inv, false))
        }
    }
}

impl Network {
    pub(super) async fn handle_join_conn(
        &self,
        core: &Arc<Core>,
        conn: &Connection,
        joiner: PublicIdentity,
        mut tx: SendStream,
        mut rx: RecvStream,
    ) {
        if let Err(message) = self.answer_join(core, conn, &joiner, &mut tx, &mut rx).await {
            let _ = send(&mut tx, &SyncMsg::Error { message }).await;
        }
        let _ = tx.finish();
        let _ = tokio::time::timeout(Duration::from_secs(2), tx.stopped()).await;
    }

    async fn answer_join(
        &self,
        core: &Arc<Core>,
        conn: &Connection,
        joiner: &PublicIdentity,
        tx: &mut SendStream,
        rx: &mut RecvStream,
    ) -> Result<(), String> {
        let text = |err: io::Error| err.to_string();
        let handshake = Handshake::new(conn, self.endpoint.id(), self.network_id, Purpose::Join).map_err(text)?;
        let pq_key = self.identity.public().pq_key.clone();
        send(tx, &SyncMsg::JoinProof { pq_key, proof: handshake.prove(&self.identity) }).await.map_err(text)?;
        let SyncMsg::JoinRequest { join_token, client_only, name, core_info, proof } =
            receive(rx, MAX_JOIN_FRAME).await.map_err(text)?
        else {
            return Err("expected join request".into());
        };
        let conn = handshake.verify(joiner, &proof).map_err(text)?;
        let (entries, mut names) = self.admit_join(core, &conn, join_token, name, core_info, client_only).await?;
        let mut rest = entries.as_slice();
        loop {
            let page = first_page(rest);
            rest = &rest[page.len()..];
            let has_more = !rest.is_empty();
            let page = SyncMsg::JoinResponse { entries: page.to_vec(), names: std::mem::take(&mut names), has_more };
            send(tx, &page).await.map_err(text)?;
            if !has_more {
                return Ok(());
            }
        }
    }

    /// Adds the proven device on `conn` if its token is good, and returns the chain and names for it.
    pub(super) async fn admit_join(
        &self,
        core: &Arc<Core>,
        conn: &VerifiedConn,
        join_token: String,
        name: Option<String>,
        core_info: Option<CoreInfo>,
        client_only: bool,
    ) -> Result<(Vec<ChainEntry>, Names), String> {
        let joiner = conn.peer();
        let remote = joiner.key;
        if name.as_deref().is_some_and(|n| !chain::valid_member_name(n)) {
            return Err("invalid member name".into());
        }
        let is_member = |view: &View, now| {
            if view.state.identity(remote).is_some_and(|known| known != *joiner) {
                return Err("this device key belongs to another identity".into());
            }
            self.check_join_admissible(view, remote, now)
        };
        let already_member = is_member(&self.lock_view(), chain::clock())?;
        let reserved = reserve_invite(
            &mut self.live_invites(chain::clock()),
            &join_token,
            joiner,
            client_only && !already_member,
            chain::clock(),
        )
        .map_err(str::to_string)?;
        drop(join_token);

        {
            let _writer = self.writer_lock.lock().await;
            let now = chain::clock();
            let still_valid = self
                .live_invites(now)
                .get(&reserved.id)
                .is_some_and(|inv| inv.invite_expires_at > now && inv.reserved_by.as_ref() == Some(joiner));
            if !still_valid {
                return Err("invite was cancelled or expired".into());
            }
            if let Some(requester) = reserved.requested_by
                && !self.lock_view().active_admin(requester, now)
            {
                self.cancel_invite(Some(&reserved.id));
                return Err("inviting admin is no longer an active admin".into());
            }
            if !is_member(&self.lock_view(), now)? {
                let op = Op::AddMember {
                    key: remote,
                    pq_key: joiner.pq_key.clone(),
                    core_id: None, // Never write unverified core_id to the chain.
                    admin: reserved.admin,
                    inbound: if client_only { Scope::Nobody } else { reserved.inbound },
                    outbound: reserved.outbound,
                    expires_at: reserved.expires_at_policy,
                };
                if let Err(err) = self.append_op_locked(core, op).await
                    && !is_member(&self.lock_view(), chain::clock())?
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
        Ok((entries, names))
    }
}

#[cfg(test)]
mod tests;
