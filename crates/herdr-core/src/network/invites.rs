use super::Network;
use super::chain::{self, PublicIdentity, Scope};
use super::sync::{INVITE_TTL_SECS, denied, hash_token};
use iroh::EndpointId;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::io;

const MAX_PENDING_INVITES: usize = 64;

fn format_scope_short(scope: &Scope) -> String {
    match scope {
        Scope::Everyone => "everyone".into(),
        Scope::Nobody => "nobody".into(),
        Scope::Selected(keys) if keys.is_empty() => "nobody".into(),
        Scope::Selected(keys) => keys.iter().map(|k| k.to_string()[..8].to_string()).collect::<Vec<_>>().join(","),
    }
}

#[derive(Clone, Debug)]
pub(crate) struct InviteRequest {
    pub admin: bool,
    pub inbound: Scope,
    pub outbound: Scope,
    pub expires_at: Option<u64>,
    pub ttl_secs: Option<u64>,
    pub hidden: bool,
    pub requested_by: Option<EndpointId>,
}

#[derive(Clone)]
pub(crate) struct PendingInvite {
    pub id: String,
    pub token_hash: [u8; 32],
    /// Populated only on the value returned by `create_invite`; cleared before storing in `Network::invites`.
    pub join_token: String,
    pub admin: bool,
    pub inbound: Scope,
    pub outbound: Scope,
    pub expires_at_policy: Option<u64>,
    pub invite_expires_at: u64,
    /// Both keys, so nobody holding only one of them can take over a started join.
    pub reserved_by: Option<PublicIdentity>,
    pub joined_by: Option<EndpointId>,
    pub hidden: bool,
    pub requested_by: Option<EndpointId>,
}

impl fmt::Debug for PendingInvite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingInvite")
            .field("id", &self.id)
            .field("admin", &self.admin)
            .field("invite_expires_at", &self.invite_expires_at)
            .field("reserved_by", &self.reserved_by)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PendingInviteSummary {
    pub id: String,
    pub admin: bool,
    pub inbound: String,
    pub outbound: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_policy: Option<u64>,
    pub invite_expires_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub joined: Option<String>,
}

impl PendingInvite {
    fn summary(&self) -> PendingInviteSummary {
        PendingInviteSummary {
            id: self.id.clone(),
            admin: self.admin,
            inbound: format_scope_short(&self.inbound),
            outbound: format_scope_short(&self.outbound),
            expires_at_policy: self.expires_at_policy,
            invite_expires_at: self.invite_expires_at,
            joined: self.joined_by.map(|k| k.to_string()),
        }
    }
}

impl Network {
    pub(super) fn create_invite(&self, req: InviteRequest) -> io::Result<PendingInvite> {
        let now = chain::clock();
        {
            let view = self.lock_view();
            if view.local.equivocation.is_some() {
                return Err(denied("network is quarantined due to equivocation"));
            }
            if !view.state.is_live_admin(self.endpoint.id(), now) {
                return Err(denied("only live network admins can create invites"));
            }
        }
        if req.admin && (req.expires_at.is_some() || req.outbound != Scope::Everyone) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "admins must have no expiry and outbound=everyone",
            ));
        }
        if req.expires_at.is_some_and(|exp| exp <= now) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "member expiry must be in the future"));
        }

        let mut invites = self.live_invites(now);
        if invites.len() >= MAX_PENDING_INVITES {
            return Err(io::Error::other(format!("too many pending invites (limit {MAX_PENDING_INVITES})")));
        }
        let mut id = chain::hex_encode(&chain::random_bytes::<4>());
        while invites.contains_key(&id) {
            id = chain::hex_encode(&chain::random_bytes::<4>());
        }
        let join_token = chain::hex_encode(&chain::random_bytes::<32>());
        let invite_expires_at = now.saturating_add(req.ttl_secs.unwrap_or(INVITE_TTL_SECS).clamp(1, INVITE_TTL_SECS));
        let stored = PendingInvite {
            id: id.clone(),
            token_hash: hash_token(&join_token),
            join_token: String::new(),
            admin: req.admin,
            inbound: req.inbound,
            outbound: req.outbound,
            expires_at_policy: req.expires_at,
            invite_expires_at,
            reserved_by: None,
            joined_by: None,
            hidden: req.hidden,
            requested_by: req.requested_by,
        };
        invites.insert(id, stored.clone());
        Ok(PendingInvite { join_token, ..stored })
    }

    pub(crate) fn list_invites(&self, requested_by: Option<EndpointId>) -> Vec<PendingInviteSummary> {
        let invites = self.live_invites(chain::clock());
        let mut out: Vec<PendingInviteSummary> = invites
            .values()
            .filter(|inv| requested_by.is_none() || inv.requested_by == requested_by)
            .map(PendingInvite::summary)
            .collect();
        out.sort_by(|a, b| a.invite_expires_at.cmp(&b.invite_expires_at).then_with(|| a.id.cmp(&b.id)));
        out
    }

    pub(super) fn cancel_invite(&self, id: Option<&str>) -> usize {
        let mut invites = self.live_invites(chain::clock());
        match id {
            Some(target) => usize::from(invites.remove(target).is_some()),
            None => {
                let count = invites.len();
                invites.clear();
                count
            }
        }
    }
}
