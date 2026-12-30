use super::chain::{self, clock, fingerprint, hex_encode};
use super::client;
use super::net;
use super::store::{self, LocalNetwork, NetworkMode};
use super::supervisor::reload;
use super::sync;
use super::{
    Network, NetworkAccessResult, NetworkBlockResult, NetworkBlockedMember, NetworkInviteCancelResult,
    NetworkInviteCreateParams, NetworkInviteResult, NetworkLeaveResult, NetworkRelaysResult, NetworkRevokeResult,
    NetworkShadowedMember, NetworkStatusResult, SyncState, View, format_scope, is_network_machine, member_views,
    parse_scope, random_bytes, relay_endpoints_for,
};
use crate::machines::Machine;
use crate::paths::{Paths, read_state};
use crate::rpc::RpcError;
use crate::runtime::Core;
use iroh::{EndpointId, SecretKey};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

const DEAD_END_SCOPE_ERR: &str =
    "cannot combine --inbound nobody and --outbound off: no device could connect in either direction";

struct MigrationGuard<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for MigrationGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct PendingInviteGuard<'a> {
    net: &'a Network,
    id: Option<String>,
}

impl Drop for PendingInviteGuard<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.net.cancel_invite(Some(&id));
        }
    }
}

/// Put the admin's currently active home relay(s) first while preserving full endpoint metadata.
fn prioritize_active_relays(
    mut relays: Vec<chain::RelayEndpoint>,
    active_urls: &[iroh::RelayUrl],
) -> Vec<chain::RelayEndpoint> {
    if active_urls.is_empty() {
        return relays;
    }
    let mut prioritized = Vec::with_capacity(relays.len());
    for active in active_urls {
        if let Some(pos) = relays.iter().position(|ep| net::relay_url(&ep.url).ok().as_ref() == Some(active)) {
            prioritized.push(relays.remove(pos));
        }
    }
    prioritized.extend(relays);
    prioritized
}

async fn replay_entries_to_mirror(
    client: &client::HttpClient,
    key: &SecretKey,
    network_id: [u8; 32],
    net_hex: &str,
    entries: &[chain::ChainEntry],
    after_rev: u64,
) -> Result<(), RpcError> {
    for entry in entries.iter().filter(|e| e.rev > after_rev) {
        let prev_hex = chain::hex_encode(&entry.prev_hash);
        let entry_hex = chain::hex_encode(&entry.entry_hash());
        match client.append(key, net_hex, &prev_hex, entry).await {
            Ok(client::AppendOutcome::Committed { .. }) => {}
            Ok(client::AppendOutcome::Conflict { head_rev, head_hash, .. })
                if head_rev == entry.rev && head_hash == entry_hex => {}
            Ok(client::AppendOutcome::Conflict { head_rev, .. }) if head_rev > entry.rev => {
                let page = client.chain_page(key, network_id, entry.rev, 1).await.map_err(client_rpc_error)?;
                let matches =
                    page.entries.first().is_some_and(|e| e.rev == entry.rev && e.entry_hash() == entry.entry_hash());
                if !matches {
                    return Err(RpcError::new(
                        "conflict",
                        format!("new relay chain diverged at rev {} (mirror head rev {head_rev})", entry.rev),
                        "",
                    ));
                }
            }
            Ok(client::AppendOutcome::Conflict { head_rev, .. }) => {
                return Err(RpcError::new(
                    "conflict",
                    format!("new relay chain diverged at rev {head_rev} while seeding rev {}", entry.rev),
                    "",
                ));
            }
            Err(err) => return Err(client_rpc_error(err)),
        }
    }
    Ok(())
}

async fn probe_matching_genesis_head(
    client: &client::HttpClient,
    key: &SecretKey,
    network_id: [u8; 32],
    entries: &[chain::ChainEntry],
) -> Result<Option<u64>, client::ClientError> {
    let Some(genesis) = entries.first() else {
        return Ok(None);
    };
    let page = client.chain_page(key, network_id, 0, 1).await?;
    if !page.entries.first().is_some_and(|e| e.rev == 0 && e.entry_hash() == genesis.entry_hash()) {
        return Ok(None);
    }
    if page.head_rev == 0 {
        return Ok(Some(0));
    }
    let Some(local_at_head) = entries.iter().find(|e| e.rev == page.head_rev) else {
        return Ok(None);
    };
    let head_page = client.chain_page(key, network_id, page.head_rev, 1).await?;
    let head_matches = head_page
        .entries
        .first()
        .is_some_and(|e| e.rev == page.head_rev && e.entry_hash() == local_at_head.entry_hash());
    Ok(head_matches.then_some(page.head_rev))
}

impl Network {
    fn require_live_admin(&self, view: &View, action: &str, non_admin_hint: &str) -> Result<u64, RpcError> {
        if view.local.equivocation.is_some() {
            return Err(RpcError::new(
                "denied",
                "network is quarantined due to equivocation",
                "inspect `hc network status`",
            ));
        }
        let now = chain::clock();
        if !view.state.is_live_admin(self.endpoint.id(), now) {
            return Err(RpcError::new("denied", format!("only live admins can {action}"), non_admin_hint));
        }
        Ok(now)
    }

    pub(crate) fn block(&self, core: &Arc<Core>, member: &str, off: bool) -> Result<NetworkBlockResult, RpcError> {
        let (key, snapshot, entries_len) = {
            let view = self.lock_view();
            let key = view
                .local
                .resolve_member(&view.state, member)
                .or_else(|err| if off { member.trim().to_ascii_lowercase().parse().map_err(|_| err) } else { Err(err) })
                .map_err(|msg| RpcError::invalid_params(msg).with_hint("see `hc machine ls`"))?;
            if key == self.endpoint.id() {
                return Err(RpcError::invalid_params("this is your own device key").with_hint("see `hc machine ls`"));
            }
            let mut next = view.local.clone();
            if off {
                next.blocked.remove(&key);
            } else {
                next.blocked.insert(key);
            }
            let len = next.entries.len();
            (key, next, len)
        };
        let saved =
            store::save_matching_network(&core.paths, &snapshot).map_err(|e| RpcError::internal(e.to_string()))?;
        if !saved {
            return Err(RpcError::new("unavailable", "network membership changed or left", ""));
        }
        let resync_snapshot = {
            let mut view = self.lock_view();
            if off {
                view.local.blocked.remove(&key);
            } else {
                view.local.blocked.insert(key);
            }
            let resync = (view.local.entries.len() != entries_len).then(|| view.local.clone());
            self.reconcile(core, view);
            resync
        };
        if let Some(fresh) = resync_snapshot {
            let _ = store::save_matching_network(&core.paths, &fresh);
        }
        Ok(NetworkBlockResult { key: key.to_string(), blocked: !off })
    }

    pub(crate) async fn create_invite_rpc(
        &self,
        p: NetworkInviteCreateParams,
        requested_by: Option<EndpointId>,
    ) -> Result<NetworkInviteResult, RpcError> {
        let me = self.endpoint.id();
        let active_relays: Vec<iroh::RelayUrl> = self.endpoint.addr().relay_urls().cloned().collect();
        let (now, inbound, outbound, member_expires_at, admin, os_warning, mode, relays, mirror) = {
            let view = self.lock_view();
            let now = self.require_live_admin(&view, "create invites", "")?;
            let inbound = match &p.inbound {
                Some(raw) => parse_scope(raw, &view.local, &view.state)?,
                None => chain::Scope::Everyone,
            };
            let outbound = match &p.outbound {
                Some(raw) => parse_scope(raw, &view.local, &view.state)?,
                None => chain::Scope::Everyone,
            };
            if inbound == chain::Scope::Nobody && outbound == chain::Scope::Nobody {
                return Err(RpcError::invalid_params(DEAD_END_SCOPE_ERR));
            }
            let member_expires_at = p
                .ttl
                .as_deref()
                .map(|raw| chain::parse_duration(raw).map(|s| now.saturating_add(s)))
                .transpose()
                .map_err(|e| RpcError::invalid_params(e.to_string()))?;
            let restricted = member_expires_at.is_some() || outbound != chain::Scope::Everyone;
            let admin = match p.admin {
                Some(true) if restricted => {
                    return Err(RpcError::invalid_params("admin invites cannot set --ttl or restrict --outbound"));
                }
                Some(v) => v,
                None => !restricted && inbound == chain::Scope::Everyone,
            };
            let reaches_admin =
                !admin && view.state.members.values().any(|m| m.admin && m.policy.live(now) && outbound.permits(m.key));
            let os_warning = reaches_admin.then(|| {
                "warning: this non-admin device can reach an admin machine; if they share an OS user account, shell access there can read that machine's admin key".to_string()
            });
            let relays = if matches!(view.local.mode, store::NetworkMode::SelfHosted { .. }) {
                prioritize_active_relays(self.relay_endpoints(&view), &active_relays)
            } else {
                Vec::new()
            };
            let mirror = self.mirror_client(&view).map_err(|e| RpcError::internal(e.to_string()))?;
            (now, inbound, outbound, member_expires_at, admin, os_warning, view.local.mode.clone(), relays, mirror)
        };

        let pending = self
            .create_invite(sync::InviteRequest {
                admin,
                inbound,
                outbound,
                expires_at: member_expires_at,
                ttl_secs: Some(sync::INVITE_TTL_SECS),
                hidden: p.hidden,
                requested_by,
            })
            .map_err(append_rpc_error)?;
        let mut guard = PendingInviteGuard { net: self, id: Some(pending.id.clone()) };

        let net_hex = self.id_hex();
        let mut expires_at = pending.invite_expires_at;
        let mut invite = chain::Invite {
            v: 2,
            network_id: net_hex.clone(),
            mode: chain::InviteMode::Hosted,
            cloud_url: None,
            relays: Vec::new(),
            admin_key: me,
            admin_hints: Vec::new(),
            join_token: pending.join_token,
            bootstrap_secret: None,
            admin_bootstrap: None,
        };

        match mode {
            store::NetworkMode::Hosted { cloud_url, .. } => {
                let bootstrap_secret = chain::hex_encode(&random_bytes::<32>());
                let secret_hash = client::sha256_hex(bootstrap_secret.as_bytes());
                let cloud_exp = mirror
                    .register_bootstrap(&self.secret_key, &net_hex, &secret_hash)
                    .await
                    .map_err(client_rpc_error)?;
                if cloud_exp > now && cloud_exp < expires_at {
                    expires_at = cloud_exp;
                    if let Some(slot) = self.invites.lock().unwrap_or_else(|p| p.into_inner()).get_mut(&pending.id) {
                        slot.invite_expires_at = expires_at;
                    }
                }
                invite.cloud_url = Some(cloud_url);
                invite.bootstrap_secret = Some(bootstrap_secret);
            }
            store::NetworkMode::SelfHosted { .. } => {
                let ticket = chain::AdminBootstrapTicket::sign(
                    self.network_id,
                    &self.secret_key,
                    expires_at,
                    random_bytes::<16>(),
                )
                .encode()
                .map_err(|err| RpcError::internal(err.to_string()))?;
                invite.mode = chain::InviteMode::SelfHosted;
                invite.relays = relays.into_iter().take(1).collect();
                invite.admin_bootstrap = Some(ticket);
            }
        }

        let token = invite.encode().map_err(|err| RpcError::internal(err.to_string()))?;
        guard.id = None;
        let qr_svg = invite_qr_svg(&token);
        Ok(NetworkInviteResult { id: pending.id, token, admin, expires_at, os_warning, qr_svg })
    }

    pub(crate) fn cancel_invite_rpc(
        &self,
        id: Option<&str>,
        requested_by: Option<EndpointId>,
    ) -> NetworkInviteCancelResult {
        let mut invites = self.live_invites(chain::clock());
        let matches_caller = |inv: &sync::PendingInvite| requested_by.is_none() || inv.requested_by == requested_by;
        let cancelled = match id {
            None => {
                let before = invites.len();
                invites.retain(|_, inv| !matches_caller(inv));
                before - invites.len()
            }
            Some(target) => {
                let q = target.trim().to_ascii_lowercase();
                let exact = if invites.get(&q).is_some_and(matches_caller) {
                    Some(q)
                } else {
                    let matches: Vec<String> = invites
                        .iter()
                        .filter(|(k, inv)| k.starts_with(&q) && matches_caller(inv))
                        .map(|(k, _)| k.clone())
                        .collect();
                    (matches.len() == 1).then(|| matches[0].clone())
                };
                exact.map_or(0, |key| usize::from(invites.remove(&key).is_some()))
            }
        };
        drop(invites);
        let is_hosted = matches!(self.lock_view().local.mode, store::NetworkMode::Hosted { .. });
        let note = (is_hosted && cancelled > 0).then(|| {
            "local invite cancelled; hosted cloud voucher slots release automatically after their 10-minute TTL".into()
        });
        NetworkInviteCancelResult { cancelled, note }
    }

    pub(crate) async fn revoke_member_rpc(
        &self,
        core: &Arc<Core>,
        member: &str,
    ) -> Result<NetworkRevokeResult, RpcError> {
        let (target, name) = {
            let view = self.lock_view();
            self.require_live_admin(
                &view,
                "revoke network members",
                "use `hc machine block` to block this device locally",
            )?;
            let target = view
                .local
                .resolve_member(&view.state, member)
                .map_err(|msg| RpcError::invalid_params(msg).with_hint("see `hc machine ls`"))?;
            if target == self.endpoint.id() {
                return Err(RpcError::invalid_params("cannot revoke this device from itself")
                    .with_hint("use `hc network leave` to leave the network from this device"));
            }
            (target, view.local.display_name_for(&view.state, target))
        };
        let entry = self.append_op(core, chain::Op::RevokeMember { target }).await.map_err(append_rpc_error)?;
        Ok(NetworkRevokeResult { key: target.to_string(), name, rev: entry.rev })
    }

    pub(crate) async fn set_access_rpc(
        &self,
        core: &Arc<Core>,
        p: crate::api::MachineAccessParams,
    ) -> Result<NetworkAccessResult, RpcError> {
        if p.no_expiry && p.extend.is_some() {
            return Err(RpcError::invalid_params("cannot combine --no-expiry and --extend"));
        }
        if p.inbound.is_none() && p.outbound.is_none() && p.admin.is_none() && p.extend.is_none() && !p.no_expiry {
            return Err(RpcError::invalid_params(
                "specify at least one of --inbound, --outbound, --admin, --extend, or --no-expiry",
            ));
        }

        let (target, ops) = {
            let view = self.lock_view();
            let now = self.require_live_admin(&view, "change member access", "")?;
            let target = view
                .local
                .resolve_member(&view.state, &p.machine)
                .map_err(|msg| RpcError::invalid_params(msg).with_hint("see `hc machine ls`"))?;
            let current = view.state.members.get(&target).ok_or_else(|| RpcError::invalid_params("unknown member"))?;
            let next_inbound = match &p.inbound {
                Some(raw) => parse_scope(raw, &view.local, &view.state)?,
                None => current.policy.inbound.clone(),
            };
            let next_outbound = match &p.outbound {
                Some(raw) => parse_scope(raw, &view.local, &view.state)?,
                None => current.policy.outbound.clone(),
            };
            if (p.inbound.is_some() || p.outbound.is_some())
                && next_inbound == chain::Scope::Nobody
                && next_outbound == chain::Scope::Nobody
            {
                return Err(RpcError::invalid_params(DEAD_END_SCOPE_ERR)
                    .with_hint("use `hc machine rm` to revoke or `hc machine block` to block locally"));
            }
            let next_expiry =
                if p.no_expiry {
                    None
                } else if let Some(raw) = &p.extend {
                    Some(now.saturating_add(
                        chain::parse_duration(raw).map_err(|e| RpcError::invalid_params(e.to_string()))?,
                    ))
                } else {
                    current.policy.expires_at
                };
            let next_admin = p.admin.unwrap_or(current.admin);
            if next_admin && (next_expiry.is_some() || next_outbound != chain::Scope::Everyone) {
                return Err(RpcError::invalid_params("admins must have no expiry and outbound=everyone"));
            }

            if target == self.endpoint.id()
                && p.admin == Some(false)
                && current.admin
                && (p.inbound.is_some() || p.outbound.is_some() || p.no_expiry || p.extend.is_some())
            {
                return Err(RpcError::invalid_params("cannot demote this device and change its access in one command")
                    .with_hint("change its access from another admin, or demote it on its own"));
            }

            // Demote before restricting and promote after widening/clearing expiry so
            // every intermediate chain entry satisfies admin invariants.
            let mut ops = Vec::new();
            if p.admin == Some(false) && current.admin {
                ops.push(chain::Op::SetAdmin { target, admin: false });
            }
            if p.inbound.is_some() || p.outbound.is_some() {
                ops.push(chain::Op::SetPolicy { target, inbound: next_inbound, outbound: next_outbound });
            }
            if p.no_expiry || p.extend.is_some() {
                ops.push(chain::Op::SetExpiry { target, expires_at: next_expiry });
            }
            if p.admin == Some(true) && !current.admin {
                ops.push(chain::Op::SetAdmin { target, admin: true });
            }
            (target, ops)
        };

        for op in ops {
            self.append_op(core, op).await.map_err(append_rpc_error)?;
        }

        let view = self.lock_view();
        let updated = view
            .state
            .members
            .get(&target)
            .ok_or_else(|| RpcError::internal("member vanished during access update"))?;
        Ok(NetworkAccessResult {
            key: target.to_string(),
            name: view.local.display_name_for(&view.state, target),
            admin: updated.admin,
            inbound: format_scope(&updated.policy.inbound, &view.local, &view.state),
            outbound: format_scope(&updated.policy.outbound, &view.local, &view.state),
            expires_at: updated.policy.expires_at,
            rev: view.state.rev,
        })
    }

    pub(crate) async fn set_relays_rpc(
        &self,
        core: &Arc<Core>,
        relays: Vec<chain::RelayEndpoint>,
        claim_token: Option<String>,
    ) -> Result<NetworkRelaysResult, RpcError> {
        let (current_mirror_url, current_entries) = {
            let view = self.lock_view();
            self.require_live_admin(&view, "update relays", "")?;
            match &view.local.mode {
                store::NetworkMode::Hosted { .. } => {
                    return Err(RpcError::new(
                        "denied",
                        "hosted networks use cloud-managed relays; `hc network relays --set` is for self-hosted networks only",
                        "",
                    ));
                }
                store::NetworkMode::SelfHosted { mirror_url, .. } => (mirror_url.clone(), view.local.entries.clone()),
            }
        };
        if relays.len() != 1 {
            return Err(RpcError::invalid_params("self-hosted v1 supports exactly one pinned relay/mirror URL"));
        }
        net::RelayConfigSpec::from_endpoint(&relays[0], None).map_err(|e| RpcError::invalid_params(e.to_string()))?;
        let next_url = net::relay_url(&relays[0].url).map_err(|e| RpcError::invalid_params(e.to_string()))?;
        let url_changed = net::relay_url(&current_mirror_url).ok().as_ref() != Some(&next_url);

        if self.relay_migrating.swap(true, Ordering::AcqRel) {
            return Err(RpcError::new("conflict", "another relay update is already in progress", ""));
        }
        let _guard = MigrationGuard(&self.relay_migrating);

        let net_hex = self.id_hex();
        let migration_client = if url_changed || claim_token.is_some() {
            let genesis =
                current_entries.first().ok_or_else(|| RpcError::internal("stored network missing genesis"))?;
            let pin = relays[0]
                .ca_sha256
                .as_deref()
                .map(chain::hex_decode_32)
                .transpose()
                .map_err(|e| RpcError::invalid_params(e.to_string()))?;
            let new_client =
                client::HttpClient::relay(&relays[0].url, pin).map_err(|e| RpcError::invalid_params(e.to_string()))?;

            let remote_head_rev = if let Some(token) = claim_token.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                match new_client.self_hosted_claim(token, genesis).await {
                    Ok(_) => 0,
                    Err(err @ client::ClientError::Conflict(_)) => {
                        match probe_matching_genesis_head(
                            &new_client,
                            &self.secret_key,
                            self.network_id,
                            &current_entries,
                        )
                        .await
                        {
                            Ok(Some(head_rev)) => head_rev,
                            _ => return Err(client_rpc_error(err)),
                        }
                    }
                    Err(err) => return Err(client_rpc_error(err)),
                }
            } else {
                match probe_matching_genesis_head(&new_client, &self.secret_key, self.network_id, &current_entries)
                    .await
                {
                    Ok(Some(head_rev)) => head_rev,
                    Err(client::ClientError::Transport(msg)) => {
                        return Err(RpcError::new(
                            "unavailable",
                            format!("cannot reach new self-hosted relay: {msg}"),
                            "check URL/CA pin, or pass --claim <token> from the new relay",
                        ));
                    }
                    _ => {
                        return Err(RpcError::invalid_params(
                            "moving to a new self-hosted relay requires --claim <token> from the new relay (or the destination mirror has a divergent chain)",
                        ));
                    }
                }
            };

            replay_entries_to_mirror(
                &new_client,
                &self.secret_key,
                self.network_id,
                &net_hex,
                &current_entries,
                remote_head_rev,
            )
            .await?;
            let seeded_rev = current_entries.last().map(|e| e.rev).unwrap_or(0).max(remote_head_rev);
            Some((new_client, seeded_rev))
        } else {
            None
        };

        let entry =
            self.append_op(core, chain::Op::SetRelays { relays: relays.clone() }).await.map_err(append_rpc_error)?;

        let mut sync_err = None;
        if let Some((new_client, seeded_rev)) = migration_client {
            let all_entries = self.lock_view().local.entries.clone();
            if let Err(first_err) = replay_entries_to_mirror(
                &new_client,
                &self.secret_key,
                self.network_id,
                &net_hex,
                &all_entries,
                seeded_rev,
            )
            .await
            {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                if let Err(err) = replay_entries_to_mirror(
                    &new_client,
                    &self.secret_key,
                    self.network_id,
                    &net_hex,
                    &all_entries,
                    seeded_rev,
                )
                .await
                {
                    eprintln!(
                        "core: warning: failed to append committed SetRelays entry to new mirror: {} (retry: {})",
                        first_err.message, err.message
                    );
                    sync_err = Some(err);
                }
            }
        }

        let snapshot = {
            let mut view = self.lock_view();
            view.local.mode = store::NetworkMode::SelfHosted {
                mirror_url: relays[0].url.clone(),
                ca_sha256: relays[0].ca_sha256.clone(),
            };
            view.local.clone()
        };
        store::save_matching_network(&core.paths, &snapshot).map_err(|e| RpcError::internal(e.to_string()))?;
        drop(_guard);
        let _ = reload(core);
        if let Some(err) = sync_err {
            return Err(RpcError::new(
                "unavailable",
                format!(
                    "relays updated at rev {} on the previous mirror, but syncing that entry to the new mirror failed: {}",
                    entry.rev, err.message
                ),
                "verify the new relay is reachable and re-run the same command (include --claim <token>) to finish syncing",
            ));
        }
        Ok(NetworkRelaysResult { relays, rev: entry.rev })
    }

    pub(crate) fn merge_machine_views(&self, machines: &mut Vec<crate::remote::MachineView>) {
        let (members, hidden) = {
            let view = self.lock_view();
            (member_views(&view.local, &view.state, &view.peer_cores, self.endpoint.id()), view.local.hidden.clone())
        };
        let mut represented = BTreeSet::new();
        let mut shadowed_cores = BTreeSet::new();
        for view in machines.iter_mut() {
            if !view.network {
                view.shadows_network = self.shadowed_name(&view.machine.id);
                if view.shadows_network.is_some() {
                    shadowed_cores.insert(view.machine.id.clone());
                }
            } else if let Some(key) = view.machine.target.strip_prefix(super::TARGET) {
                represented.insert(key.to_string());
                if let Some(member) = members.iter().find(|m| m.key == key) {
                    view.key = Some(member.key.clone());
                    view.admin = Some(member.admin);
                    view.machine.temporary |= member.inbound == "nobody";
                    view.inbound = Some(member.inbound.clone());
                    view.outbound = Some(member.outbound.clone());
                    view.expires_at = member.expires_at;
                }
            }
        }
        for member in members {
            if member.is_self || represented.contains(&member.key) {
                continue;
            }
            if member.core_id.as_ref().is_some_and(|id| shadowed_cores.contains(id)) {
                continue;
            }
            let target = format!("{}{}", super::TARGET, member.key);
            let id = member.core_id.unwrap_or_else(|| target.clone());
            machines.push(crate::remote::MachineView {
                route_id: target.clone(),
                machine: Machine {
                    name: member.name,
                    target,
                    via: false,
                    temporary: member.inbound == "nobody"
                        || member.key.parse::<EndpointId>().ok().is_some_and(|k| hidden.contains(&k)),
                    session: None,
                    id,
                    host: String::new(),
                    version: String::new(),
                    keeps_running_after_logout: None,
                    logout_linger_user: None,
                },
                network: true,
                state: if member.blocked { "blocked" } else { "inbound_only" }.into(),
                since_ms: None,
                why: None,
                shadows_network: None,
                key: Some(member.key),
                admin: Some(member.admin),
                inbound: Some(member.inbound),
                outbound: Some(member.outbound),
                expires_at: member.expires_at,
            });
        }
    }
}

fn invite_qr_svg(token: &str) -> Option<String> {
    use std::fmt::Write as _;

    let qr = qrcode::QrCode::with_error_correction_level(token.as_bytes(), qrcode::EcLevel::L).ok()?;
    let margin = 4;
    let size = qr.width() + 2 * margin;
    let mut modules = String::new();
    for y in 0..qr.width() {
        for x in 0..qr.width() {
            if qr[(x, y)] == qrcode::Color::Dark {
                let _ = write!(modules, "M{} {}h1v1h-1z", x + margin, y + margin);
            }
        }
    }
    Some(format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {size} {size}" shape-rendering="crispEdges"><path fill="white" d="M0 0h{size}v{size}H0z"/><path fill="black" d="{modules}"/></svg>"#
    ))
}

fn client_rpc_error(err: client::ClientError) -> RpcError {
    match err {
        client::ClientError::Unauthorized(msg) | client::ClientError::NotLiveMember(msg) => {
            RpcError::new("denied", msg, "")
        }
        client::ClientError::PlanLimit(msg) | client::ClientError::Cut(msg) => {
            RpcError::new("denied", msg, "check your Herdr Cloud account")
        }
        client::ClientError::Conflict(msg) => RpcError::new("conflict", msg, ""),
        other => RpcError::new("unavailable", other.to_string(), ""),
    }
}

fn append_rpc_error(err: io::Error) -> RpcError {
    match err.kind() {
        io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => RpcError::invalid_params(err.to_string()),
        io::ErrorKind::PermissionDenied => RpcError::new("denied", err.to_string(), ""),
        _ => RpcError::new("unavailable", err.to_string(), ""),
    }
}

// --- Status & Leave ----------------------------------------------------------

pub(crate) fn status(core: &Core) -> Result<NetworkStatusResult, RpcError> {
    let machines = core.lock().machines.clone();
    let removed_net = core.network_enrollment.0.lock().unwrap_or_else(|p| p.into_inner()).removed_network;
    status_with(&core.paths, core.network().as_deref(), &machines, removed_net)
}

pub(crate) fn status_offline(paths: &Paths) -> Result<NetworkStatusResult, RpcError> {
    let machines: Vec<Machine> =
        read_state(&paths.state.join("machines.json")).map_err(|e| RpcError::internal(e.to_string()))?;
    status_with(paths, None, &machines, None)
}

fn mode_summary(mode: &NetworkMode) -> (String, Option<String>) {
    match mode {
        NetworkMode::Hosted { cloud_url, .. } => ("hosted".into(), Some(cloud_url.clone())),
        NetworkMode::SelfHosted { .. } => ("self_hosted".into(), None),
    }
}

fn status_with(
    paths: &Paths,
    network: Option<&Network>,
    machines: &[Machine],
    removed_net: Option<[u8; 32]>,
) -> Result<NetworkStatusResult, RpcError> {
    let build_status = |local: &LocalNetwork,
                        state: Option<&chain::NetworkState>,
                        peer_cores: &BTreeMap<EndpointId, crate::api::CoreInfo>,
                        own: EndpointId,
                        sync: SyncState,
                        sync_error: Option<String>|
     -> NetworkStatusResult {
        let now = clock();
        let (mode_str, cloud_url) = mode_summary(&local.mode);
        let relays = match state {
            Some(s) => relay_endpoints_for(&local.mode, s).into_iter().map(|r| r.url).collect(),
            None => match &local.mode {
                NetworkMode::Hosted { relays, .. } if !relays.is_empty() => relays.clone(),
                NetworkMode::Hosted { .. } => super::DEFAULT_PUBLIC_RELAYS.iter().map(|s| (*s).into()).collect(),
                NetworkMode::SelfHosted { mirror_url, .. } => vec![mirror_url.clone()],
            },
        };
        let blocked = local
            .blocked
            .iter()
            .map(|key| NetworkBlockedMember {
                key: key.to_string(),
                name: state.map(|s| local.display_name_for(s, *key)).or_else(|| local.names.get(key).cloned()),
            })
            .collect();
        let shadowed = state
            .map(|s| {
                peer_cores
                    .iter()
                    .filter_map(|(key, info)| {
                        let ssh = machines.iter().find(|m| !is_network_machine(m) && m.id == info.id)?;
                        Some(NetworkShadowedMember {
                            member: local.display_name_for(s, *key),
                            machine: ssh.name.clone(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        NetworkStatusResult {
            joined: true,
            network_id: Some(hex_encode(&local.network_id)),
            mode: Some(mode_str),
            cloud_url,
            rev: state.map(|s| s.rev),
            relays,
            own_key: Some(own.to_string()),
            own_name: local.self_name.clone().or_else(|| local.names.get(&own).cloned()),
            fingerprint: Some(fingerprint(own)),
            admin: state.is_some_and(|s| s.is_live_admin(own, now)),
            sync_state: Some(sync.as_str().into()),
            sync_error,
            ticket_exp: local.ticket.as_ref().map(|t| t.exp),
            relay_state: local.hosted_relay_state(now).map(str::to_string),
            equivocated: local.equivocation.is_some(),
            members: state.map(|s| member_views(local, s, peer_cores, own)).unwrap_or_default(),
            blocked,
            shadowed,
        }
    };

    if let Some(network) = network {
        let view = network.lock_view();
        let sync = *network.sync_state.lock().unwrap_or_else(|p| p.into_inner());
        let sync_error = matches!(sync, SyncState::KxMismatch).then(|| net::KX_UPDATE.to_string());
        return Ok(build_status(&view.local, Some(&view.state), &view.peer_cores, network.own_key(), sync, sync_error));
    }

    let Some(local) = store::load_network(paths).map_err(|e| RpcError::internal(e.to_string()))? else {
        return Ok(NetworkStatusResult::default());
    };
    let own = local.public_key();
    let state = local.replay().ok();
    let removed = removed_net == Some(local.network_id)
        || local.seen_removed.contains(&own)
        || state.as_ref().is_none_or(|s| !s.is_live_member(own, clock()));
    let sync = if local.equivocation.is_some() {
        SyncState::Equivocated
    } else if removed {
        SyncState::Removed
    } else {
        SyncState::Offline
    };
    Ok(build_status(&local, state.as_ref(), &BTreeMap::new(), own, sync, None))
}

fn leave_local(paths: &Paths) -> io::Result<NetworkLeaveResult> {
    if !paths.state.exists() {
        return Ok(NetworkLeaveResult { left: false, network_id: None, own_key: None, note: None });
    }
    let _lock = store::lock_now(paths)?;
    let saved = store::load_network(paths).ok().flatten();
    let (network_id, own_key) = match &saved {
        Some(local) => (Some(hex_encode(&local.network_id)), Some(local.public_key().to_string())),
        None => (None, None),
    };
    let deleted_network = store::delete_network(paths)?;
    let deleted_join = store::remove_if_exists(&store::pending_join_path(paths))?;
    let deleted_login = store::remove_if_exists(&store::pending_login_path(paths))?;
    let deleted_claim = store::remove_if_exists(&store::pending_claim_path(paths))?;
    for path in [store::hints_path(paths), store::peer_relays_path(paths), store::udp_path(paths)] {
        store::remove_if_exists(&path)?;
    }
    let left = deleted_network || deleted_join || deleted_login || deleted_claim;
    let note = left.then(|| {
        "local network credentials removed; remote membership and cloud device slots are unchanged (revoke from another admin device with `hc machine rm`)".to_string()
    });
    Ok(NetworkLeaveResult { left, network_id, own_key, note })
}

fn leave_rpc_error(err: io::Error) -> RpcError {
    if err.kind() == io::ErrorKind::WouldBlock {
        RpcError::new("unavailable", err.to_string(), "try again shortly")
    } else {
        RpcError::internal(err.to_string())
    }
}

pub(crate) fn leave_offline(paths: &Paths) -> Result<NetworkLeaveResult, RpcError> {
    leave_local(paths).map_err(leave_rpc_error)
}

pub(crate) async fn leave(core: &Arc<Core>) -> Result<NetworkLeaveResult, RpcError> {
    core.network_enrollment.clear_invites();
    let result = leave_local(&core.paths).map_err(leave_rpc_error)?;
    reload(core).map_err(|e| RpcError::internal(e.to_string()))?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while core.network().is_some() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prioritize_active_relays_places_home_relay_first() {
        let relays = vec![
            chain::RelayEndpoint { url: "https://relay-eu1.herdr.dev".into(), qad_port: None, ca_sha256: None },
            chain::RelayEndpoint { url: "https://relay-us1.herdr.dev".into(), qad_port: Some(7842), ca_sha256: None },
        ];
        let active = vec![net::relay_url("https://relay-us1.herdr.dev/").unwrap()];
        let ordered = prioritize_active_relays(relays, &active);
        assert_eq!(ordered.len(), 2);
        assert_eq!(ordered[0].url, "https://relay-us1.herdr.dev");
        assert_eq!(ordered[0].qad_port, Some(7842));
        assert_eq!(ordered[1].url, "https://relay-eu1.herdr.dev");
    }
}
