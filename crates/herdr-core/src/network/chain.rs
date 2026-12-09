use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use iroh::{EndpointId, SecretKey, Signature};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io;
use std::net::SocketAddr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const ENTRY_DOMAIN: &[u8] = b"herdr-net/1 entry\0";
pub const GENESIS_DOMAIN: &[u8] = b"herdr-net/1 genesis\0";
pub const JOIN_POP_DOMAIN: &[u8] = b"herdr-net/1 join-pop\0";
pub const BOOTSTRAP_DOMAIN: &[u8] = b"herdr-net/1 bootstrap\0";

pub const INVITE_PREFIX: &str = "herdr-invite/2:";
pub const VERSION_MISMATCH: &str = "this needs a newer Herdr, run hc update";

const INVITE_FLAG_SELF_HOSTED: u8 = 0x01;
const INVITE_FLAG_CUSTOM_CLOUD: u8 = 0x02;
const INVITE_FLAG_CA_PIN: u8 = 0x04;
const INVITE_FLAG_QAD_PORT: u8 = 0x08;
const MAX_INVITE_URL_BYTES: usize = 1024;

pub const MAX_CHAIN_ENTRIES: usize = 10_000;
pub const MAX_CHAIN_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_MEMBERS: usize = 256;
pub const MAX_RELAYS: usize = 8;
pub const BOOTSTRAP_MAX_TTL_SECS: u64 = 600;
/// 100 years; keeps `clock() + secs` well within JS `Number.MAX_SAFE_INTEGER` (2^53 - 1).
pub const MAX_DURATION_SECS: u64 = 3_155_760_000;
const MAX_SAFE_INT: u64 = 9_007_199_254_740_991;

const KNOWN_OP_TYPES: &[&str] =
    &["genesis", "add_member", "revoke_member", "set_admin", "set_policy", "set_expiry", "set_relays"];

fn invalid_data(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    #[default]
    Everyone,
    Selected(BTreeSet<EndpointId>),
    Nobody,
}

impl Scope {
    pub fn permits(&self, peer: EndpointId) -> bool {
        match self {
            Self::Everyone => true,
            Self::Selected(keys) => keys.contains(&peer),
            Self::Nobody => false,
        }
    }
}

impl<'de> Deserialize<'de> for Scope {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        match value {
            serde_json::Value::String(s) if s == "everyone" => Ok(Self::Everyone),
            serde_json::Value::String(s) if s == "nobody" => Ok(Self::Nobody),
            serde_json::Value::Object(mut map) if map.len() == 1 && map.contains_key("selected") => {
                let raw = map.remove("selected").expect("checked");
                let keys: BTreeSet<EndpointId> = serde_json::from_value(raw).map_err(serde::de::Error::custom)?;
                Ok(Self::Selected(keys))
            }
            // Unknown future variants fail closed so older nodes keep replaying revocations.
            serde_json::Value::String(_) | serde_json::Value::Object(_) => Ok(Self::Nobody),
            other => Err(serde::de::Error::custom(format!("invalid scope: {other}"))),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Policy {
    pub inbound: Scope,
    pub outbound: Scope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
}

impl Policy {
    pub fn live(&self, now: u64) -> bool {
        self.expires_at.is_none_or(|expiry| now < expiry)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub key: EndpointId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_id: Option<String>,
    pub admin: bool,
    pub policy: Policy,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(rename = "RelayEndpointView")]
pub struct RelayEndpoint {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qad_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_sha256: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Op {
    Genesis {
        version: u32,
        created_at: u64,
        founding_admin: EndpointId,
        relays: Vec<RelayEndpoint>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recovery_pubkey: Option<EndpointId>,
        salt: [u8; 32],
    },
    AddMember {
        key: EndpointId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        core_id: Option<String>,
        admin: bool,
        inbound: Scope,
        outbound: Scope,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_at: Option<u64>,
        pop_signature: Signature,
    },
    RevokeMember {
        target: EndpointId,
    },
    SetAdmin {
        target: EndpointId,
        admin: bool,
    },
    SetPolicy {
        target: EndpointId,
        inbound: Scope,
        outbound: Scope,
    },
    SetExpiry {
        target: EndpointId,
        #[serde(default)]
        expires_at: Option<u64>,
    },
    SetRelays {
        relays: Vec<RelayEndpoint>,
    },
}

pub fn parse_op(payload: &str) -> io::Result<Op> {
    match serde_json::from_str::<Op>(payload) {
        Ok(op) => Ok(op),
        Err(err) => {
            if let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(payload)
                && let Some(serde_json::Value::String(ty)) = map.get("type")
                && !KNOWN_OP_TYPES.contains(&ty.as_str())
            {
                return Err(invalid_data(format!("unknown op type {ty:?}: {VERSION_MISMATCH}")));
            }
            Err(invalid_data(format!("invalid entry payload: {err}")))
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChainEntry {
    pub network_id: [u8; 32],
    pub rev: u64,
    pub prev_hash: [u8; 32],
    pub signer: EndpointId,
    pub payload: String,
    pub signature: Signature,
}

pub fn genesis_network_id(payload: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(GENESIS_DOMAIN);
    hasher.update(payload.as_bytes());
    hasher.finalize().into()
}

pub fn join_pop_message(network_id: [u8; 32], key: EndpointId) -> Vec<u8> {
    let mut msg = Vec::with_capacity(JOIN_POP_DOMAIN.len() + 32 + 32);
    msg.extend_from_slice(JOIN_POP_DOMAIN);
    msg.extend_from_slice(&network_id);
    msg.extend_from_slice(key.as_bytes());
    msg
}

pub fn sign_join_pop(network_id: [u8; 32], key: &SecretKey) -> Signature {
    key.sign(&join_pop_message(network_id, key.public()))
}

fn signing_bytes(network_id: [u8; 32], rev: u64, prev_hash: [u8; 32], signer: EndpointId, payload: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(ENTRY_DOMAIN.len() + 32 + 8 + 32 + 32 + payload.len());
    out.extend_from_slice(ENTRY_DOMAIN);
    out.extend_from_slice(&network_id);
    out.extend_from_slice(&rev.to_be_bytes());
    out.extend_from_slice(&prev_hash);
    out.extend_from_slice(signer.as_bytes());
    out.extend_from_slice(payload.as_bytes());
    out
}

impl ChainEntry {
    pub fn entry_hash(&self) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(signing_bytes(self.network_id, self.rev, self.prev_hash, self.signer, &self.payload));
        hasher.update(self.signature.to_bytes());
        hasher.finalize().into()
    }

    pub fn sign_genesis(op: &Op, key: &SecretKey) -> io::Result<Self> {
        let Op::Genesis { founding_admin, .. } = op else {
            return Err(invalid_data("sign_genesis requires Op::Genesis"));
        };
        let signer = key.public();
        if *founding_admin != signer {
            return Err(invalid_data("genesis founding_admin must match signing key"));
        }
        let payload = serde_json::to_string(op)?;
        let network_id = genesis_network_id(&payload);
        let prev_hash = [0u8; 32];
        let signature = key.sign(&signing_bytes(network_id, 0, prev_hash, signer, &payload));
        Ok(Self { network_id, rev: 0, prev_hash, signer, payload, signature })
    }

    pub fn sign_next(
        network_id: [u8; 32],
        rev: u64,
        prev_hash: [u8; 32],
        op: &Op,
        key: &SecretKey,
    ) -> io::Result<Self> {
        let signer = key.public();
        let payload = serde_json::to_string(op)?;
        let signature = key.sign(&signing_bytes(network_id, rev, prev_hash, signer, &payload));
        Ok(Self { network_id, rev, prev_hash, signer, payload, signature })
    }

    pub fn verify_signature(&self) -> io::Result<Op> {
        let msg = signing_bytes(self.network_id, self.rev, self.prev_hash, self.signer, &self.payload);
        self.signer.verify(&msg, &self.signature).map_err(|_| invalid_data("invalid entry signature"))?;
        parse_op(&self.payload)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkState {
    pub network_id: [u8; 32],
    pub rev: u64,
    pub head_hash: [u8; 32],
    pub members: BTreeMap<EndpointId, Member>,
    pub revoked: BTreeSet<EndpointId>,
    pub relays: Vec<RelayEndpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_pubkey: Option<EndpointId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Applied {
    pub state: NetworkState,
    pub revoked: Option<EndpointId>,
}

fn validate_relays(relays: &[RelayEndpoint]) -> io::Result<()> {
    if relays.is_empty() || relays.len() > MAX_RELAYS {
        return Err(invalid_data(format!("relays must contain 1..={MAX_RELAYS} entries")));
    }
    if relays.iter().any(|r| r.url.trim().is_empty()) {
        return Err(invalid_data("relay url must not be empty"));
    }
    Ok(())
}

fn admin_count(members: &BTreeMap<EndpointId, Member>) -> usize {
    members.values().filter(|m| m.admin).count()
}

impl NetworkState {
    pub fn from_genesis(entry: &ChainEntry) -> io::Result<Self> {
        if entry.rev != 0 {
            return Err(invalid_data("genesis entry must have rev 0"));
        }
        if entry.prev_hash != [0u8; 32] {
            return Err(invalid_data("genesis entry must have zero prev_hash"));
        }
        if entry.network_id != genesis_network_id(&entry.payload) {
            return Err(invalid_data("genesis network_id does not match payload hash"));
        }
        let op = entry.verify_signature()?;
        let Op::Genesis { version, founding_admin, relays, recovery_pubkey, .. } = op else {
            return Err(invalid_data("genesis entry must contain Op::Genesis"));
        };
        if version != 1 {
            return Err(invalid_data(format!("unsupported genesis version {version}: {VERSION_MISMATCH}")));
        }
        if entry.signer != founding_admin {
            return Err(invalid_data("genesis signer must match founding_admin"));
        }
        validate_relays(&relays)?;

        let founder = Member {
            key: founding_admin,
            core_id: None,
            admin: true,
            policy: Policy { inbound: Scope::Everyone, outbound: Scope::Everyone, expires_at: None },
        };
        Ok(Self {
            network_id: entry.network_id,
            rev: 0,
            head_hash: entry.entry_hash(),
            members: BTreeMap::from([(founding_admin, founder)]),
            revoked: BTreeSet::new(),
            relays,
            recovery_pubkey,
        })
    }

    pub fn apply_entry(&self, entry: &ChainEntry) -> io::Result<Self> {
        self.apply_with_meta(entry).map(|applied| applied.state)
    }

    pub fn apply_with_meta(&self, entry: &ChainEntry) -> io::Result<Applied> {
        if entry.network_id != self.network_id {
            return Err(invalid_data("entry network_id mismatch"));
        }
        if self.rev.checked_add(1) != Some(entry.rev) {
            return Err(invalid_data("entry rev must be previous rev + 1"));
        }
        if entry.prev_hash != self.head_hash {
            return Err(invalid_data("entry prev_hash does not match head_hash"));
        }
        // Historical replay checks structural admin authority only, never wall clock.
        if !self.members.get(&entry.signer).is_some_and(|m| m.admin) {
            return Err(invalid_data("entry signer is not an admin"));
        }

        let op = entry.verify_signature()?;
        let mut next = self.clone();
        next.rev = entry.rev;
        next.head_hash = entry.entry_hash();
        let mut revoked = None;

        match op {
            Op::Genesis { .. } => return Err(invalid_data("genesis op is not allowed after rev 0")),
            Op::AddMember { key, core_id, admin, inbound, outbound, expires_at, pop_signature } => {
                if next.members.contains_key(&key) {
                    return Err(invalid_data("member already exists"));
                }
                if next.revoked.contains(&key) {
                    return Err(invalid_data("revoked key cannot be re-added"));
                }
                if next.members.len() >= MAX_MEMBERS {
                    return Err(invalid_data(format!("member limit ({MAX_MEMBERS}) reached")));
                }
                if admin && (expires_at.is_some() || outbound != Scope::Everyone) {
                    return Err(invalid_data("admins must have no expiry and outbound=everyone"));
                }
                key.verify(&join_pop_message(self.network_id, key), &pop_signature)
                    .map_err(|_| invalid_data("invalid join proof-of-possession signature"))?;
                next.members
                    .insert(key, Member { key, core_id, admin, policy: Policy { inbound, outbound, expires_at } });
            }
            Op::RevokeMember { target } => {
                let Some(member) = next.members.get(&target) else {
                    return Err(invalid_data("cannot revoke unknown member"));
                };
                if member.admin && admin_count(&next.members) <= 1 {
                    return Err(invalid_data("cannot revoke the last admin"));
                }
                next.members.remove(&target);
                next.revoked.insert(target);
                revoked = Some(target);
            }
            Op::SetAdmin { target, admin } => {
                let Some(member) = next.members.get(&target) else {
                    return Err(invalid_data("cannot set admin on unknown member"));
                };
                if !admin && member.admin && admin_count(&next.members) <= 1 {
                    return Err(invalid_data("cannot demote the last admin"));
                }
                if admin && (member.policy.expires_at.is_some() || member.policy.outbound != Scope::Everyone) {
                    return Err(invalid_data("admins must have no expiry and outbound=everyone"));
                }
                next.members.get_mut(&target).expect("checked").admin = admin;
            }
            Op::SetPolicy { target, inbound, outbound } => {
                let Some(member) = next.members.get_mut(&target) else {
                    return Err(invalid_data("cannot set policy on unknown member"));
                };
                if member.admin && outbound != Scope::Everyone {
                    return Err(invalid_data("admins must have outbound=everyone"));
                }
                member.policy.inbound = inbound;
                member.policy.outbound = outbound;
            }
            Op::SetExpiry { target, expires_at } => {
                let Some(member) = next.members.get_mut(&target) else {
                    return Err(invalid_data("cannot set expiry on unknown member"));
                };
                if member.admin && expires_at.is_some() {
                    return Err(invalid_data("admins cannot have an expiry"));
                }
                member.policy.expires_at = expires_at;
            }
            Op::SetRelays { relays } => {
                validate_relays(&relays)?;
                next.relays = relays;
            }
        }

        Ok(Applied { state: next, revoked })
    }

    pub fn replay(entries: &[ChainEntry]) -> io::Result<Self> {
        let Some((genesis, rest)) = entries.split_first() else {
            return Err(invalid_data("chain cannot be empty"));
        };
        if entries.len() > MAX_CHAIN_ENTRIES {
            return Err(invalid_data(format!("chain exceeds max length ({MAX_CHAIN_ENTRIES})")));
        }
        if entries.iter().map(|e| e.payload.len()).sum::<usize>() > MAX_CHAIN_BYTES {
            return Err(invalid_data(format!("chain exceeds max size ({MAX_CHAIN_BYTES} bytes)")));
        }
        let mut state = Self::from_genesis(genesis)?;
        for entry in rest {
            state = state.apply_entry(entry)?;
        }
        Ok(state)
    }

    pub fn is_live_member(&self, key: EndpointId, now: u64) -> bool {
        self.members.get(&key).is_some_and(|m| m.policy.live(now))
    }

    pub fn is_live_admin(&self, key: EndpointId, now: u64) -> bool {
        self.members.get(&key).is_some_and(|m| m.admin && m.policy.live(now))
    }

    pub fn allows(&self, from: EndpointId, to: EndpointId, now: u64) -> bool {
        if from == to {
            return false;
        }
        let (Some(source), Some(target)) = (self.members.get(&from), self.members.get(&to)) else {
            return false;
        };
        source.policy.live(now)
            && target.policy.live(now)
            && source.policy.outbound.permits(to)
            && target.policy.inbound.permits(from)
    }

    pub fn next_expiry(&self, after: u64) -> Option<u64> {
        self.members.values().filter_map(|m| m.policy.expires_at).filter(|&expiry| expiry > after).min()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EquivocationProof {
    pub a: ChainEntry,
    pub b: ChainEntry,
}

pub fn verify_equivocation(
    state_at_prev: &NetworkState,
    a: &ChainEntry,
    b: &ChainEntry,
) -> io::Result<EquivocationProof> {
    if a.network_id != state_at_prev.network_id || b.network_id != state_at_prev.network_id {
        return Err(invalid_data("equivocation network_id mismatch"));
    }
    let Some(expected_rev) = state_at_prev.rev.checked_add(1) else {
        return Err(invalid_data("equivocation rev overflow"));
    };
    if a.rev != expected_rev || b.rev != expected_rev {
        return Err(invalid_data("equivocation entries must share rev = previous + 1"));
    }
    if a.prev_hash != state_at_prev.head_hash || b.prev_hash != state_at_prev.head_hash {
        return Err(invalid_data("equivocation entries must chain from state_at_prev"));
    }
    if a.entry_hash() == b.entry_hash() {
        return Err(invalid_data("equivocation entries must differ"));
    }
    state_at_prev.apply_entry(a)?;
    state_at_prev.apply_entry(b)?;
    Ok(EquivocationProof { a: a.clone(), b: b.clone() })
}

pub fn revoked_union(state_at_prev: &NetworkState, proof: &EquivocationProof) -> BTreeSet<EndpointId> {
    let mut out = state_at_prev.revoked.clone();
    if let Ok(applied) = state_at_prev.apply_with_meta(&proof.a) {
        out.extend(applied.state.revoked);
    }
    if let Ok(applied) = state_at_prev.apply_with_meta(&proof.b) {
        out.extend(applied.state.revoked);
    }
    out
}

/// Admin-signed short-lived bootstrap token for self-hosted joining.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminBootstrapTicket {
    pub network_id: [u8; 32],
    pub admin_key: EndpointId,
    pub exp: u64,
    pub nonce: [u8; 16],
    pub signature: Signature,
}

impl AdminBootstrapTicket {
    fn signing_bytes(network_id: [u8; 32], admin_key: EndpointId, exp: u64, nonce: [u8; 16]) -> Vec<u8> {
        let mut out = Vec::with_capacity(BOOTSTRAP_DOMAIN.len() + 32 + 32 + 8 + 16);
        out.extend_from_slice(BOOTSTRAP_DOMAIN);
        out.extend_from_slice(&network_id);
        out.extend_from_slice(admin_key.as_bytes());
        out.extend_from_slice(&exp.to_be_bytes());
        out.extend_from_slice(&nonce);
        out
    }

    pub fn sign(network_id: [u8; 32], admin_key: &SecretKey, exp: u64, nonce: [u8; 16]) -> Self {
        let admin_pub = admin_key.public();
        let signature = admin_key.sign(&Self::signing_bytes(network_id, admin_pub, exp, nonce));
        Self { network_id, admin_key: admin_pub, exp, nonce, signature }
    }

    pub fn encode(&self) -> io::Result<String> {
        Ok(URL_SAFE_NO_PAD.encode(serde_json::to_vec(self)?))
    }

    pub fn decode(raw: &str) -> io::Result<Self> {
        let clean: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
        let bytes =
            URL_SAFE_NO_PAD.decode(clean).map_err(|e| invalid_data(format!("invalid bootstrap ticket base64: {e}")))?;
        serde_json::from_slice(&bytes).map_err(|e| invalid_data(format!("invalid bootstrap ticket json: {e}")))
    }

    pub fn verify(&self, state: &NetworkState, now: u64) -> io::Result<()> {
        if self.network_id != state.network_id {
            return Err(invalid_data("bootstrap ticket network_id mismatch"));
        }
        if now >= self.exp {
            return Err(invalid_data("bootstrap ticket expired"));
        }
        if self.exp > now.saturating_add(BOOTSTRAP_MAX_TTL_SECS) {
            return Err(invalid_data("bootstrap ticket expiry exceeds max ttl"));
        }
        if !state.is_live_admin(self.admin_key, now) {
            return Err(invalid_data("bootstrap ticket signer is not a live admin"));
        }
        let msg = Self::signing_bytes(self.network_id, self.admin_key, self.exp, self.nonce);
        self.admin_key.verify(&msg, &self.signature).map_err(|_| invalid_data("invalid bootstrap ticket signature"))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InviteMode {
    Hosted,
    SelfHosted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Invite {
    pub v: u8,
    pub network_id: String,
    pub mode: InviteMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_url: Option<String>,
    pub relays: Vec<RelayEndpoint>,
    pub admin_key: EndpointId,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub admin_hints: Vec<SocketAddr>,
    pub join_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bootstrap_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admin_bootstrap: Option<String>,
}

impl Invite {
    pub fn validate(&self) -> io::Result<()> {
        if self.v > 2 {
            return Err(invalid_data(VERSION_MISMATCH));
        }
        if self.v == 0 {
            return Err(invalid_data("unsupported invite version 0"));
        }
        hex_decode_32(&self.network_id).map_err(|_| invalid_data("invite network_id must be 64 hex characters"))?;
        hex_decode_32(&self.join_token).map_err(|_| invalid_data("invite join_token must be 64 hex characters"))?;
        if let Some(secret) = &self.bootstrap_secret {
            if secret.trim().is_empty() {
                return Err(invalid_data("invite bootstrap_secret must not be empty"));
            }
            if secret.eq_ignore_ascii_case(&self.join_token) {
                return Err(invalid_data("invite bootstrap_secret must be distinct from join_token"));
            }
        }
        Ok(())
    }

    pub fn network_id_bytes(&self) -> io::Result<[u8; 32]> {
        hex_decode_32(&self.network_id)
    }

    /// Encodes a compact binary `herdr-invite/2:` invite suitable for small terminal QR codes.
    pub fn encode(&self) -> io::Result<String> {
        self.validate()?;
        let network_id = hex_decode_32(&self.network_id)?;
        let join_token = hex_decode_32(&self.join_token)?;
        let mut out = Vec::with_capacity(256);
        match self.mode {
            InviteMode::Hosted => {
                let secret_hex = self
                    .bootstrap_secret
                    .as_deref()
                    .ok_or_else(|| invalid_data("hosted invite missing bootstrap_secret"))?;
                let bootstrap_secret = hex_decode_32(secret_hex)
                    .map_err(|_| invalid_data("hosted invite bootstrap_secret must be 64 hex characters"))?;
                let custom_cloud = self
                    .cloud_url
                    .as_deref()
                    .map(|u| u.trim_end_matches('/'))
                    .filter(|u| !u.is_empty() && *u != super::DEFAULT_CLOUD_URL);
                let flags = if custom_cloud.is_some() { INVITE_FLAG_CUSTOM_CLOUD } else { 0 };
                out.push(flags);
                out.extend_from_slice(&network_id);
                out.extend_from_slice(self.admin_key.as_bytes());
                out.extend_from_slice(&join_token);
                out.extend_from_slice(&bootstrap_secret);
                if let Some(url) = custom_cloud {
                    write_invite_str(&mut out, url)?;
                }
            }
            InviteMode::SelfHosted => {
                let [primary] = self.relays.as_slice() else {
                    return Err(invalid_data("self-hosted invite must contain exactly one relay"));
                };
                let raw_ticket = self
                    .admin_bootstrap
                    .as_deref()
                    .ok_or_else(|| invalid_data("self-hosted invite missing admin_bootstrap"))?;
                let ticket = AdminBootstrapTicket::decode(raw_ticket)?;
                if ticket.network_id != network_id || ticket.admin_key != self.admin_key {
                    return Err(invalid_data("self-hosted bootstrap ticket does not match invite"));
                }
                let ca_pin = primary.ca_sha256.as_deref().map(hex_decode_32).transpose()?;
                let mut flags = INVITE_FLAG_SELF_HOSTED;
                if ca_pin.is_some() {
                    flags |= INVITE_FLAG_CA_PIN;
                }
                if primary.qad_port.is_some() {
                    flags |= INVITE_FLAG_QAD_PORT;
                }
                out.push(flags);
                out.extend_from_slice(&network_id);
                out.extend_from_slice(self.admin_key.as_bytes());
                out.extend_from_slice(&join_token);
                out.extend_from_slice(&ticket.exp.to_be_bytes());
                out.extend_from_slice(&ticket.nonce);
                out.extend_from_slice(&ticket.signature.to_bytes());
                write_invite_str(&mut out, &primary.url)?;
                if let Some(pin) = ca_pin {
                    out.extend_from_slice(&pin);
                }
                if let Some(port) = primary.qad_port {
                    out.extend_from_slice(&port.to_be_bytes());
                }
            }
        }
        Ok(format!("{INVITE_PREFIX}{}", URL_SAFE_NO_PAD.encode(&out)))
    }

    pub fn decode(raw: &str) -> io::Result<Self> {
        let (ver, data) = extract_invite_token(raw)?;
        match ver {
            "2" => Self::decode_v2(&data),
            "1" => Self::decode_v1(&data),
            _ => Err(invalid_data(VERSION_MISMATCH)),
        }
    }

    fn decode_v1(data: &str) -> io::Result<Self> {
        #[derive(Deserialize)]
        struct Header {
            v: u8,
        }
        let bytes = URL_SAFE_NO_PAD.decode(data).map_err(|e| invalid_data(format!("invalid invite base64: {e}")))?;
        if let Ok(header) = serde_json::from_slice::<Header>(&bytes)
            && header.v > 1
        {
            return Err(invalid_data(VERSION_MISMATCH));
        }
        let invite: Self = serde_json::from_slice(&bytes).map_err(|e| invalid_data(format!("invalid invite: {e}")))?;
        invite.validate()?;
        Ok(invite)
    }

    fn decode_v2(data: &str) -> io::Result<Self> {
        let bytes = URL_SAFE_NO_PAD.decode(data).map_err(|e| invalid_data(format!("invalid invite base64: {e}")))?;
        let mut cursor = bytes.as_slice();
        let flags = take_array::<1>(&mut cursor)?[0];
        let self_hosted = flags & INVITE_FLAG_SELF_HOSTED != 0;
        let allowed = if self_hosted {
            INVITE_FLAG_SELF_HOSTED | INVITE_FLAG_CA_PIN | INVITE_FLAG_QAD_PORT
        } else {
            INVITE_FLAG_CUSTOM_CLOUD
        };
        if flags & !allowed != 0 {
            return Err(invalid_data(VERSION_MISMATCH));
        }
        let network_id = take_array::<32>(&mut cursor)?;
        let admin_bytes = take_array::<32>(&mut cursor)?;
        let admin_key = EndpointId::from_bytes(&admin_bytes).map_err(|_| invalid_data("invalid invite admin_key"))?;
        let join_token = take_array::<32>(&mut cursor)?;

        let invite = if !self_hosted {
            let bootstrap_secret = take_array::<32>(&mut cursor)?;
            let cloud_url = if flags & INVITE_FLAG_CUSTOM_CLOUD != 0 {
                Some(take_invite_str(&mut cursor)?)
            } else {
                Some(super::DEFAULT_CLOUD_URL.to_string())
            };
            Self {
                v: 2,
                network_id: hex_encode(&network_id),
                mode: InviteMode::Hosted,
                cloud_url,
                relays: Vec::new(),
                admin_key,
                admin_hints: Vec::new(),
                join_token: hex_encode(&join_token),
                bootstrap_secret: Some(hex_encode(&bootstrap_secret)),
                admin_bootstrap: None,
            }
        } else {
            let exp = u64::from_be_bytes(take_array::<8>(&mut cursor)?);
            let nonce = take_array::<16>(&mut cursor)?;
            let signature = Signature::from_bytes(&take_array::<64>(&mut cursor)?);
            let relay_url = take_invite_str(&mut cursor)?;
            let ca_sha256 =
                if flags & INVITE_FLAG_CA_PIN != 0 { Some(hex_encode(&take_array::<32>(&mut cursor)?)) } else { None };
            let qad_port = if flags & INVITE_FLAG_QAD_PORT != 0 {
                Some(u16::from_be_bytes(take_array::<2>(&mut cursor)?))
            } else {
                None
            };
            let ticket = AdminBootstrapTicket { network_id, admin_key, exp, nonce, signature };
            Self {
                v: 2,
                network_id: hex_encode(&network_id),
                mode: InviteMode::SelfHosted,
                cloud_url: None,
                relays: vec![RelayEndpoint { url: relay_url, qad_port, ca_sha256 }],
                admin_key,
                admin_hints: Vec::new(),
                join_token: hex_encode(&join_token),
                bootstrap_secret: None,
                admin_bootstrap: Some(ticket.encode()?),
            }
        };
        if !cursor.is_empty() {
            return Err(invalid_data("unexpected trailing bytes in invite"));
        }
        invite.validate()?;
        Ok(invite)
    }
}

fn is_base64url_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_')
}

fn extract_invite_token(raw: &str) -> io::Result<(&str, String)> {
    let err = || invalid_data("expected a herdr-invite invitation");
    let idx = raw.find("herdr-invite/").ok_or_else(err)?;
    let after = &raw[idx + "herdr-invite/".len()..];
    let ver_len = after.bytes().take_while(u8::is_ascii_digit).count();
    let payload = (ver_len > 0).then(|| after[ver_len..].strip_prefix(':')).flatten().ok_or_else(err)?;
    let mut lines = payload.lines();
    let first = lines.next().unwrap_or_default();
    let mut out: String = first.chars().take_while(|&c| is_base64url_char(c)).collect();
    if out.len() == first.len() {
        for line in lines {
            if line.is_empty() || !line.chars().all(is_base64url_char) {
                break;
            }
            out.push_str(line);
        }
    }
    Ok((&after[..ver_len], out))
}

fn write_invite_str(out: &mut Vec<u8>, s: &str) -> io::Result<()> {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_INVITE_URL_BYTES {
        return Err(invalid_data("invite URL must be 1..=1024 bytes"));
    }
    out.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    out.extend_from_slice(bytes);
    Ok(())
}

fn take_array<const N: usize>(cursor: &mut &[u8]) -> io::Result<[u8; N]> {
    let (head, rest) = cursor.split_first_chunk::<N>().ok_or_else(|| invalid_data("truncated invite"))?;
    *cursor = rest;
    Ok(*head)
}

fn take_invite_str(cursor: &mut &[u8]) -> io::Result<String> {
    let len = u16::from_be_bytes(take_array::<2>(cursor)?) as usize;
    if len == 0 || len > MAX_INVITE_URL_BYTES || cursor.len() < len {
        return Err(invalid_data("invalid invite URL length"));
    }
    let (head, rest) = cursor.split_at(len);
    *cursor = rest;
    std::str::from_utf8(head).map(str::to_string).map_err(|_| invalid_data("invite URL is not valid UTF-8"))
}

pub fn clock() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

pub fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn hex_decode<const N: usize>(s: &str) -> io::Result<[u8; N]> {
    let bytes = s.as_bytes();
    if bytes.len() != N * 2 {
        return Err(invalid_data(format!("expected {} hex characters", N * 2)));
    }
    let nibble = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    };
    let mut out = [0u8; N];
    for (slot, pair) in out.iter_mut().zip(bytes.chunks_exact(2)) {
        let (Some(hi), Some(lo)) = (nibble(pair[0]), nibble(pair[1])) else {
            return Err(invalid_data("invalid hex digit"));
        };
        *slot = (hi << 4) | lo;
    }
    Ok(out)
}

pub fn hex_decode_32(s: &str) -> io::Result<[u8; 32]> {
    hex_decode::<32>(s)
}

pub fn hex_decode_64(s: &str) -> io::Result<[u8; 64]> {
    hex_decode::<64>(s)
}

pub fn fingerprint(key: EndpointId) -> String {
    let b = key.as_bytes();
    format!("{:02x}{:02x} {:02x}{:02x} {:02x}{:02x} {:02x}{:02x}", b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7])
}

pub fn valid_member_name(name: &str) -> bool {
    crate::addr::check_name(name).is_ok()
}

pub fn parse_duration(raw: &str) -> io::Result<u64> {
    let s = raw.trim();
    let digits = s.trim_end_matches(['s', 'm', 'h', 'd']);
    let factor = match &s[digits.len()..] {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        _ => 0,
    };
    if !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && factor > 0
        && let Some(secs) = digits.parse::<u64>().ok().and_then(|qty| qty.checked_mul(factor))
        && secs > 0
    {
        if secs > MAX_DURATION_SECS || clock().saturating_add(secs) > MAX_SAFE_INT {
            return Err(invalid_data(format!("duration {raw:?} exceeds maximum allowed (100 years)")));
        }
        return Ok(secs);
    }
    Err(invalid_data(format!("invalid duration {raw:?}: use a positive number followed by s, m, h, or d")))
}

pub async fn until_expiry(deadline: Option<u64>, now: u64) {
    if let Some(expiry) = deadline {
        // Short sleep slices also bound wall-clock drift after host suspend/resume.
        tokio::time::sleep(Duration::from_secs(expiry.saturating_sub(now).min(30))).await;
    } else {
        std::future::pending().await
    }
}

#[cfg(test)]
mod tests;
