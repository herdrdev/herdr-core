use crate::{HybridSignature, Identity, PairId, PublicIdentity, hex_encode, invalid_data};
use iroh_base::EndpointId;
use sha2::{Digest, Sha256};
use std::io;

const API_DOMAIN: &str = "herdr-api/1\0";
const LOGIN_DOMAIN: &str = "herdr-login/1\0";

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex_encode(&Sha256::digest(bytes))
}

/// What an admin registers for an invite. Hashes the secret's hex text, not its decoded bytes.
pub fn bootstrap_secret_hash(secret_hex: &str) -> String {
    sha256_hex(secret_hex.as_bytes())
}

/// Signs one HTTP request to a cloud or self-hosted mirror. Servers look the ML-DSA key up from the
/// chain (or the request body for a device that hasn't joined), and must refuse stale `ts` and
/// repeated `nonce` values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiAuth {
    pub key: EndpointId,
    pub ts: u64,
    pub nonce: String,
    pub signature: HybridSignature,
}

impl ApiAuth {
    fn message(action: &str, body: &[u8], ts: u64, nonce: &str, pair_id: PairId) -> String {
        format!("{API_DOMAIN}{action}\n{}\n{ts}\n{nonce}\n{}", sha256_hex(body), hex_encode(&pair_id.0))
    }

    /// `action` is `METHOD /path?query` exactly as sent.
    pub fn sign(identity: &Identity, action: &str, body: &[u8], ts: u64, nonce: String) -> Self {
        let public = identity.public();
        let signature = identity.sign(Self::message(action, body, ts, &nonce, public.pair_id()).as_bytes());
        Self { key: public.key, ts, nonce, signature }
    }

    pub fn verify(&self, caller: &PublicIdentity, action: &str, body: &[u8]) -> io::Result<()> {
        if caller.key != self.key {
            return Err(invalid_data("request key does not match the caller"));
        }
        caller.verify(Self::message(action, body, self.ts, &self.nonce, caller.pair_id()).as_bytes(), &self.signature)
    }

    pub fn headers(&self) -> [(&'static str, String); 5] {
        let (ed, pq) = self.signature.to_base64();
        [
            ("x-herdr-key", self.key.to_string()),
            ("x-herdr-ts", self.ts.to_string()),
            ("x-herdr-nonce", self.nonce.clone()),
            ("x-herdr-sig", ed),
            ("x-herdr-pq-sig", pq),
        ]
    }

    pub fn from_headers<'a>(header: impl Fn(&str) -> Option<&'a str>) -> io::Result<Self> {
        let get = |name: &str| header(name).ok_or_else(|| invalid_data(format!("missing {name}")));
        Ok(Self {
            key: get("x-herdr-key")?.parse().map_err(|_| invalid_data("invalid x-herdr-key"))?,
            ts: get("x-herdr-ts")?.parse().map_err(|_| invalid_data("invalid x-herdr-ts"))?,
            nonce: get("x-herdr-nonce")?.to_string(),
            signature: HybridSignature::from_base64(get("x-herdr-sig")?, get("x-herdr-pq-sig")?)?,
        })
    }
}

/// What a device signs to start a browser login.
#[derive(Clone, Copy, Debug)]
pub struct LoginClaim<'a> {
    pub challenge: &'a str,
    pub hostname: &'a str,
    pub session: &'a str,
    /// Empty when the person gave no name.
    pub name: &'a str,
    pub binding_hash: &'a str,
    pub network_id: &'a str,
}

impl LoginClaim<'_> {
    fn message(&self, public: &PublicIdentity) -> String {
        let Self { challenge, hostname, session, name, binding_hash, network_id } = self;
        let pair_id = hex_encode(&public.pair_id().0);
        format!(
            "{LOGIN_DOMAIN}{challenge}\n{}\n{hostname}\n{session}\n{name}\n{binding_hash}\n{network_id}\n{pair_id}",
            public.key
        )
    }

    pub fn sign(&self, identity: &Identity) -> HybridSignature {
        identity.sign(self.message(identity.public()).as_bytes())
    }

    pub fn verify(&self, device: &PublicIdentity, signature: &HybridSignature) -> io::Result<()> {
        device.verify(self.message(device).as_bytes(), signature)
    }
}
