//! The Herdr Network protocol, shared by core, relay and mobile. Pure: no IO, no clock, no sockets.
//! `vectors/v1.json` pins every byte format here for implementations in other languages.

mod api_auth;
mod chain;
mod encoding;
mod identity;
mod invite;
mod peer_auth;

pub use api_auth::{ApiAuth, LoginClaim, bootstrap_secret_hash, sha256_hex};
pub use chain::{
    Applied, ChainEntry, EquivocationProof, MAX_CLIENT_CHAIN_BYTES, MAX_ENTRY_BYTES, MAX_MEMBERS, MAX_RELAYS,
    MAX_SERVER_CHAIN_BYTES, Member, NetworkState, Op, Policy, REVOCATION_BYTE_HEADROOM, RelayEndpoint, Scope, parse_op,
    revoked_union, verify_equivocation,
};
pub use encoding::{hex_decode_32, hex_encode, random_bytes};
pub use identity::{HybridSignature, Identity, PairId, PqPublicKey, PublicIdentity};
pub use invite::{Invite, InviteMode};
pub use iroh_base::{EndpointId, SecretKey};
pub use peer_auth::{EXPORTER_LABEL, PeerChannel, Purpose, Role};

pub const VERSION_MISMATCH: &str = "this needs a newer Herdr, run hc update";
pub const DEFAULT_CLOUD_URL: &str = "https://cloud.herdr.dev";

fn invalid_data(msg: impl Into<String>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, msg.into())
}
