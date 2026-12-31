use crate::{HybridSignature, Identity, PublicIdentity};
use iroh_base::EndpointId;
use std::io;

pub const EXPORTER_LABEL: &[u8] = b"EXPORTER-herdr-net-v1";
const EXPORTER_DOMAIN: &[u8] = b"herdr-net/1 exporter\0";
const PEER_AUTH_DOMAIN: &[u8] = b"herdr-net/1 peer-auth\0";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Role {
    Dialer = 0,
    Acceptor = 1,
}

impl Role {
    pub fn other(self) -> Self {
        match self {
            Self::Dialer => Self::Acceptor,
            Self::Acceptor => Self::Dialer,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Purpose {
    SharedCore = 0,
    Sync = 1,
    Join = 2,
}

/// One finished TLS session between two endpoints. A proof signs the session's exporter secret, so
/// someone relaying between two sessions holds proofs for neither.
#[derive(Clone, Debug)]
pub struct PeerChannel<'a> {
    pub network_id: [u8; 32],
    pub dialer: EndpointId,
    pub acceptor: EndpointId,
    pub alpn: &'a [u8],
    pub purpose: Purpose,
}

impl PeerChannel<'_> {
    fn alpn_and_purpose(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&u16::try_from(self.alpn.len()).expect("ALPN is at most 255 bytes").to_be_bytes());
        out.extend_from_slice(self.alpn);
        out.push(self.purpose as u8);
    }

    /// The `context` argument for exporting 32 bytes with [`EXPORTER_LABEL`].
    pub fn exporter_context(&self) -> Vec<u8> {
        let mut out = [EXPORTER_DOMAIN, &self.network_id].concat();
        self.alpn_and_purpose(&mut out);
        out
    }

    fn transcript(&self, role: Role, exporter: &[u8; 32]) -> Vec<u8> {
        let mut out = PEER_AUTH_DOMAIN.to_vec();
        out.push(role as u8);
        out.extend_from_slice(&self.network_id);
        out.extend_from_slice(self.dialer.as_bytes());
        out.extend_from_slice(self.acceptor.as_bytes());
        self.alpn_and_purpose(&mut out);
        out.extend_from_slice(exporter);
        out
    }

    pub fn prove(&self, role: Role, exporter: &[u8; 32], identity: &Identity) -> HybridSignature {
        identity.sign(&self.transcript(role, exporter))
    }

    /// `peer` must be the identity this side already trusts for `role`, not one the peer claims.
    pub fn verify(
        &self,
        role: Role,
        exporter: &[u8; 32],
        peer: &PublicIdentity,
        proof: &HybridSignature,
    ) -> io::Result<()> {
        let expected = match role {
            Role::Dialer => self.dialer,
            Role::Acceptor => self.acceptor,
        };
        if peer.key != expected {
            return Err(crate::invalid_data("peer identity does not match the connection"));
        }
        peer.verify(&self.transcript(role, exporter), proof)
    }
}
