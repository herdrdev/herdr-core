use crate::{HybridSignature, Identity, PqPublicKey, PublicIdentity, VERSION_MISMATCH, invalid_data};
use iroh_base::EndpointId;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io;

const ENTRY_DOMAIN: &[u8] = b"herdr-net/1 entry\0";
const ENTRY_HASH_DOMAIN: &[u8] = b"herdr-net/1 entry-hash\0";
const GENESIS_DOMAIN: &[u8] = b"herdr-net/1 genesis\0";

/// Chain sizes count whole serialized entries, signatures included. Members accept more than a
/// server does, so a chain a server took always loads everywhere.
pub const MAX_CLIENT_CHAIN_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_SERVER_CHAIN_BYTES: usize = 8 * 1024 * 1024;
/// Only revocations may use this. Fits one for every machine that can be removed from a full chain.
pub const REVOCATION_BYTE_HEADROOM: usize = 1536 * 1024;
/// Keeps every entry small enough for one page, however it is sent.
pub const MAX_ENTRY_BYTES: usize = 256 * 1024;
pub const MAX_MEMBERS: usize = 256;
pub const MAX_RELAYS: usize = 8;

const KNOWN_OP_TYPES: &[&str] =
    &["genesis", "add_member", "revoke_member", "set_admin", "set_policy", "set_expiry", "set_relays"];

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

impl Member {
    pub fn identity(&self) -> PublicIdentity {
        PublicIdentity { key: self.key, pq_key: self.pq_key.clone() }
    }
}

impl Policy {
    pub fn live(&self, now: u64) -> bool {
        self.expires_at.is_none_or(|expiry| now < expiry)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub key: EndpointId,
    pub pq_key: PqPublicKey,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_id: Option<String>,
    pub admin: bool,
    pub policy: Policy,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema), schemars(rename = "RelayEndpointView"))]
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
        founding_pq_key: PqPublicKey,
        relays: Vec<RelayEndpoint>,
        salt: [u8; 32],
    },
    AddMember {
        key: EndpointId,
        pq_key: PqPublicKey,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        core_id: Option<String>,
        admin: bool,
        inbound: Scope,
        outbound: Scope,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_at: Option<u64>,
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
    pub signature: HybridSignature,
}

fn genesis_network_id(payload: &str) -> [u8; 32] {
    Sha256::new().chain_update(GENESIS_DOMAIN).chain_update(payload).finalize().into()
}

fn signing_bytes(
    network_id: [u8; 32],
    rev: u64,
    prev_hash: [u8; 32],
    signer: &PublicIdentity,
    payload: &str,
) -> Vec<u8> {
    let (rev, pair_id) = (rev.to_be_bytes(), signer.pair_id());
    [ENTRY_DOMAIN, &network_id, &rev, &prev_hash, signer.key.as_bytes(), &pair_id.0, payload.as_bytes()].concat()
}

impl ChainEntry {
    /// Leaves the signature out: ML-DSA signing is randomized, so one entry can have many valid
    /// signatures, and re-signing it must not look like a second entry.
    pub fn entry_hash(&self) -> [u8; 32] {
        Sha256::new()
            .chain_update(ENTRY_HASH_DOMAIN)
            .chain_update(self.network_id)
            .chain_update(self.rev.to_be_bytes())
            .chain_update(self.prev_hash)
            .chain_update(self.signer.as_bytes())
            .chain_update(&self.payload)
            .finalize()
            .into()
    }

    /// Bytes this entry takes as compact JSON, which is what the chain size limits count.
    pub fn wire_len(&self) -> usize {
        serde_json::to_vec(self).expect("chain entry serializes").len()
    }

    fn checked_wire_len(&self) -> io::Result<usize> {
        let len = self.wire_len();
        if len > MAX_ENTRY_BYTES {
            return Err(invalid_data(format!("chain entry exceeds max size ({MAX_ENTRY_BYTES} bytes)")));
        }
        Ok(len)
    }

    fn sign(network_id: [u8; 32], rev: u64, prev_hash: [u8; 32], payload: String, identity: &Identity) -> Self {
        let signature = identity.sign(&signing_bytes(network_id, rev, prev_hash, identity.public(), &payload));
        Self { network_id, rev, prev_hash, signer: identity.key(), payload, signature }
    }

    pub fn sign_genesis(op: &Op, identity: &Identity) -> io::Result<Self> {
        let Op::Genesis { founding_admin, founding_pq_key, .. } = op else {
            return Err(invalid_data("sign_genesis requires Op::Genesis"));
        };
        if *founding_admin != identity.key() || *founding_pq_key != identity.public().pq_key {
            return Err(invalid_data("genesis founding admin must match the signing identity"));
        }
        let payload = serde_json::to_string(op)?;
        Ok(Self::sign(genesis_network_id(&payload), 0, [0; 32], payload, identity))
    }

    /// Signs the entry that follows `state`.
    pub fn sign_next(state: &NetworkState, op: &Op, identity: &Identity) -> io::Result<Self> {
        Ok(Self::sign(state.network_id, state.rev + 1, state.head_hash, serde_json::to_string(op)?, identity))
    }

    fn verify_signature(&self, signer: &PublicIdentity) -> io::Result<()> {
        let msg = signing_bytes(self.network_id, self.rev, self.prev_hash, signer, &self.payload);
        signer.verify(&msg, &self.signature).map_err(|_| invalid_data("invalid entry signature"))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkState {
    pub network_id: [u8; 32],
    pub rev: u64,
    pub head_hash: [u8; 32],
    /// Serialized size of every entry up to `rev`.
    pub chain_bytes: usize,
    pub members: BTreeMap<EndpointId, Member>,
    /// Removed machines keep their ML-DSA key: it still identifies them when their removal is
    /// delivered, and neither of their keys can come back.
    pub revoked: BTreeMap<EndpointId, PqPublicKey>,
    pub relays: Vec<RelayEndpoint>,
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

fn check_chain_bytes(bytes: usize, max: usize) -> io::Result<()> {
    if bytes > max {
        return Err(invalid_data(format!("chain exceeds max size ({max} bytes)")));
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
        let Op::Genesis { version, founding_admin, founding_pq_key, relays, .. } = parse_op(&entry.payload)? else {
            return Err(invalid_data("genesis entry must contain Op::Genesis"));
        };
        if version != 1 {
            return Err(invalid_data(format!("unsupported genesis version {version}: {VERSION_MISMATCH}")));
        }
        if entry.signer != founding_admin {
            return Err(invalid_data("genesis signer must match founding_admin"));
        }
        entry.verify_signature(&PublicIdentity { key: founding_admin, pq_key: founding_pq_key.clone() })?;
        validate_relays(&relays)?;
        let chain_bytes = entry.checked_wire_len()?;

        let founder = Member {
            key: founding_admin,
            pq_key: founding_pq_key,
            core_id: None,
            admin: true,
            policy: Policy { inbound: Scope::Everyone, outbound: Scope::Everyone, expires_at: None },
        };
        Ok(Self {
            network_id: entry.network_id,
            rev: 0,
            head_hash: entry.entry_hash(),
            chain_bytes,
            members: BTreeMap::from([(founding_admin, founder)]),
            revoked: BTreeMap::new(),
            relays,
        })
    }

    /// The identity this chain binds to `key`, also after its removal.
    pub fn identity(&self, key: EndpointId) -> Option<PublicIdentity> {
        let removed = || self.revoked.get(&key).map(|pq_key| PublicIdentity { key, pq_key: pq_key.clone() });
        self.members.get(&key).map(Member::identity).or_else(removed)
    }

    pub fn apply_entry(&self, entry: &ChainEntry) -> io::Result<Self> {
        self.apply_with_meta(entry).map(|applied| applied.state)
    }

    /// For servers accepting a new entry: the smaller size limit, with room kept for revocations.
    pub fn apply_on_server(&self, entry: &ChainEntry) -> io::Result<Applied> {
        let applied = self.apply_with_meta(entry)?;
        let headroom = if applied.revoked.is_some() { REVOCATION_BYTE_HEADROOM } else { 0 };
        check_chain_bytes(applied.state.chain_bytes, MAX_SERVER_CHAIN_BYTES + headroom)?;
        Ok(applied)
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
        let Some(signer) = self.members.get(&entry.signer).filter(|m| m.admin) else {
            return Err(invalid_data("entry signer is not an admin"));
        };
        let chain_bytes = self.chain_bytes.saturating_add(entry.checked_wire_len()?);
        check_chain_bytes(chain_bytes, MAX_CLIENT_CHAIN_BYTES)?;
        entry.verify_signature(&signer.identity())?;

        let op = parse_op(&entry.payload)?;
        let mut next = self.clone();
        next.rev = entry.rev;
        next.head_hash = entry.entry_hash();
        next.chain_bytes = chain_bytes;
        let mut revoked = None;

        match op {
            Op::Genesis { .. } => return Err(invalid_data("genesis op is not allowed after rev 0")),
            Op::AddMember { key, pq_key, core_id, admin, inbound, outbound, expires_at } => {
                if next.members.contains_key(&key) {
                    return Err(invalid_data("member already exists"));
                }
                if next.revoked.contains_key(&key) {
                    return Err(invalid_data("revoked key cannot be re-added"));
                }
                if next.members.values().map(|m| &m.pq_key).chain(next.revoked.values()).any(|used| *used == pq_key) {
                    return Err(invalid_data("pq_key already belongs to another machine"));
                }
                if next.members.len() >= MAX_MEMBERS {
                    return Err(invalid_data(format!("member limit ({MAX_MEMBERS}) reached")));
                }
                if admin && (expires_at.is_some() || outbound != Scope::Everyone) {
                    return Err(invalid_data("admins must have no expiry and outbound=everyone"));
                }
                let policy = Policy { inbound, outbound, expires_at };
                next.members.insert(key, Member { key, pq_key, core_id, admin, policy });
            }
            Op::RevokeMember { target } => {
                let Some(member) = next.members.get(&target) else {
                    return Err(invalid_data("cannot revoke unknown member"));
                };
                if member.admin && admin_count(&next.members) <= 1 {
                    return Err(invalid_data("cannot revoke the last admin"));
                }
                next.revoke(target);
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
        rest.iter().try_fold(Self::from_genesis(genesis)?, |state, entry| state.apply_entry(entry))
    }

    /// Moves a member to `revoked`.
    pub fn revoke(&mut self, key: EndpointId) {
        if let Some(member) = self.members.remove(&key) {
            self.revoked.insert(key, member.pq_key);
        }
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

/// Two different entries an admin validly signed for the same place in the chain.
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
    if a.entry_hash() == b.entry_hash() {
        return Err(invalid_data("equivocation entries must differ"));
    }
    // Applying checks both signatures, the shared parent and that each entry was allowed.
    state_at_prev.apply_entry(a)?;
    state_at_prev.apply_entry(b)?;
    Ok(EquivocationProof { a: a.clone(), b: b.clone() })
}

pub fn revoked_union(state_at_prev: &NetworkState, proof: &EquivocationProof) -> BTreeSet<EndpointId> {
    let branches = [&proof.a, &proof.b].into_iter().filter_map(|entry| state_at_prev.apply_with_meta(entry).ok());
    state_at_prev.revoked.keys().copied().chain(branches.filter_map(|applied| applied.revoked)).collect()
}

#[cfg(test)]
mod tests;
