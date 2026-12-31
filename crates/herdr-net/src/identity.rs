use crate::encoding::{b64_decode_exact, b64_encode, random_bytes};
use crate::{hex_encode, invalid_data};
use aws_lc_rs::signature::{KeyPair, ML_DSA_65, ML_DSA_65_SIGNING, PqdsaKeyPair, UnparsedPublicKey};
use iroh_base::{EndpointId, SecretKey, Signature};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};
use sha2::{Digest, Sha256};
use std::fmt;
use std::io;
use std::sync::Arc;

const PAIR_ID_DOMAIN: &[u8] = b"herdr-net/1 pair-id\0";

/// ML-DSA-65 public key. Shared, because replaying a chain clones the member list per entry.
#[derive(Clone, PartialEq, Eq)]
pub struct PqPublicKey(Arc<[u8; Self::LEN]>);

impl PqPublicKey {
    pub const LEN: usize = 1952;

    pub fn as_bytes(&self) -> &[u8; Self::LEN] {
        &self.0
    }
}

impl fmt::Display for PqPublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&b64_encode(&*self.0))
    }
}

impl std::str::FromStr for PqPublicKey {
    type Err = io::Error;

    fn from_str(s: &str) -> io::Result<Self> {
        Ok(Self(Arc::from(b64_decode_exact(s)?)))
    }
}

impl fmt::Debug for PqPublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PqPublicKey({}..)", hex_encode(&self.0[..8]))
    }
}

impl Serialize for PqPublicKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for PqPublicKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?.parse().map_err(D::Error::custom)
    }
}

/// Names one Ed25519 + ML-DSA-65 key pair. What people compare and what invites pin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairId(pub [u8; 32]);

impl PairId {
    /// Short form for people. Always computed here, never taken from a server.
    pub fn fingerprint(&self) -> String {
        let hex = hex_encode(&self.0[..8]);
        format!("{} {} {} {}", &hex[..4], &hex[4..8], &hex[8..12], &hex[12..])
    }
}

/// Both halves of a machine's public identity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicIdentity {
    pub key: EndpointId,
    pub pq_key: PqPublicKey,
}

impl PublicIdentity {
    pub fn pair_id(&self) -> PairId {
        let mut hasher = Sha256::new();
        hasher.update(PAIR_ID_DOMAIN);
        hasher.update(self.key.as_bytes());
        hasher.update(self.pq_key.as_bytes());
        PairId(hasher.finalize().into())
    }

    /// Succeeds only if both signatures are valid.
    pub fn verify(&self, msg: &[u8], signature: &HybridSignature) -> io::Result<()> {
        let ed = self.key.verify(msg, &Signature::from_bytes(&signature.ed));
        let pq = UnparsedPublicKey::new(&ML_DSA_65, self.pq_key.as_bytes()).verify(msg, &*signature.pq);
        if ed.is_err() || pq.is_err() {
            return Err(invalid_data("invalid hybrid signature"));
        }
        Ok(())
    }
}

/// An Ed25519 and an ML-DSA-65 signature over the same message.
#[derive(Clone, PartialEq, Eq)]
pub struct HybridSignature {
    pub(crate) ed: [u8; Self::ED_LEN],
    pub(crate) pq: Box<[u8; Self::PQ_LEN]>,
}

impl HybridSignature {
    const ED_LEN: usize = 64;
    const PQ_LEN: usize = 3309;
    pub const LEN: usize = Self::ED_LEN + Self::PQ_LEN;

    /// Ed25519 then ML-DSA-65, for binary framing.
    pub fn to_bytes(&self) -> Vec<u8> {
        [self.ed.as_slice(), self.pq.as_slice()].concat()
    }

    pub fn from_bytes(bytes: &[u8; Self::LEN]) -> Self {
        let (ed, pq) = bytes.split_at(Self::ED_LEN);
        Self { ed: ed.try_into().expect("split"), pq: Box::new(pq.try_into().expect("split")) }
    }

    pub(crate) fn to_base64(&self) -> (String, String) {
        (b64_encode(&self.ed), b64_encode(&*self.pq))
    }

    pub(crate) fn from_base64(ed: &str, pq: &str) -> io::Result<Self> {
        Ok(Self { ed: *b64_decode_exact(ed)?, pq: b64_decode_exact(pq)? })
    }
}

impl fmt::Debug for HybridSignature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HybridSignature({}..)", hex_encode(&self.ed[..8]))
    }
}

#[derive(Serialize, Deserialize)]
struct SignatureText {
    ed: String,
    pq: String,
}

impl Serialize for HybridSignature {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let (ed, pq) = self.to_base64();
        SignatureText { ed, pq }.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for HybridSignature {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = SignatureText::deserialize(deserializer)?;
        Self::from_base64(&text.ed, &text.pq).map_err(D::Error::custom)
    }
}

/// A machine's secret identity: two independent seeds, saved and loaded as one unit.
#[derive(Clone)]
pub struct Identity {
    ed: SecretKey,
    pq_seed: [u8; 32],
    pq: PqdsaKeyPair,
    public: PublicIdentity,
}

impl Identity {
    pub fn generate() -> Self {
        Self::from_seeds(&random_bytes(), &random_bytes())
    }

    pub fn from_seeds(ed_seed: &[u8; 32], pq_seed: &[u8; 32]) -> Self {
        let ed = SecretKey::from_bytes(ed_seed);
        let pq = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, pq_seed).expect("every 32-byte seed is an ML-DSA-65 key");
        let pq_key = PqPublicKey(Arc::new(pq.public_key().as_ref().try_into().expect("ML-DSA-65 public key size")));
        let public = PublicIdentity { key: ed.public(), pq_key };
        Self { ed, pq_seed: *pq_seed, pq, public }
    }

    pub fn public(&self) -> &PublicIdentity {
        &self.public
    }

    pub fn key(&self) -> EndpointId {
        self.public.key
    }

    /// The Ed25519 half, which is also the QUIC endpoint key.
    pub fn endpoint_key(&self) -> &SecretKey {
        &self.ed
    }

    pub fn sign(&self, msg: &[u8]) -> HybridSignature {
        let mut pq = Box::new([0u8; HybridSignature::PQ_LEN]);
        self.pq.sign(msg, pq.as_mut_slice()).expect("ML-DSA-65 signing");
        HybridSignature { ed: self.ed.sign(msg).to_bytes(), pq }
    }
}

impl PartialEq for Identity {
    fn eq(&self, other: &Self) -> bool {
        self.public == other.public
    }
}

impl Eq for Identity {}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Identity({})", self.public.key)
    }
}

/// `pair_id` ties the seeds together, so a half-replaced or damaged file fails to load.
#[derive(Serialize, Deserialize)]
struct SavedIdentity {
    ed_seed: [u8; 32],
    pq_seed: [u8; 32],
    pair_id: PairId,
}

impl Serialize for Identity {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        SavedIdentity { ed_seed: self.ed.to_bytes(), pq_seed: self.pq_seed, pair_id: self.public.pair_id() }
            .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Identity {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let saved = SavedIdentity::deserialize(deserializer)?;
        let identity = Self::from_seeds(&saved.ed_seed, &saved.pq_seed);
        if identity.public.pair_id() != saved.pair_id {
            return Err(D::Error::custom("saved identity seeds do not belong together"));
        }
        Ok(identity)
    }
}
