//! TLS only proves a peer's Ed25519 key. Everything that trusts a peer takes a [`VerifiedConn`],
//! which exists only after the peer proved its ML-DSA key on that same connection too.

use super::chain::{EXPORTER_LABEL, EndpointId, HybridSignature, Identity, PeerChannel, PublicIdentity, Purpose, Role};
use super::net::error;
use iroh::endpoint::{Connection, WeakConnectionHandle};
use std::io;
use std::ops::Deref;

#[derive(Clone, Debug)]
pub(crate) struct VerifiedConn {
    conn: Connection,
    peer: PublicIdentity,
}

impl VerifiedConn {
    pub(super) fn peer(&self) -> &PublicIdentity {
        &self.peer
    }

    pub(super) fn downgrade(&self) -> WeakVerifiedConn {
        WeakVerifiedConn { conn: self.conn.weak_handle(), peer: self.peer.clone() }
    }
}

impl Deref for VerifiedConn {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        &self.conn
    }
}

#[derive(Clone)]
pub(super) struct WeakVerifiedConn {
    conn: WeakConnectionHandle,
    peer: PublicIdentity,
}

impl WeakVerifiedConn {
    pub(super) fn upgrade(&self) -> Option<VerifiedConn> {
        self.conn.upgrade().map(|conn| VerifiedConn { conn, peer: self.peer.clone() })
    }
}

/// One side of proving identities on a connection. Both proofs sign this TLS session's exporter
/// secret, so a machine in the middle can't pass them on.
pub(super) struct Handshake<'a> {
    conn: &'a Connection,
    channel: PeerChannel<'a>,
    role: Role,
    exporter: [u8; 32],
}

impl<'a> Handshake<'a> {
    pub(super) fn new(
        conn: &'a Connection,
        me: EndpointId,
        network_id: [u8; 32],
        purpose: Purpose,
    ) -> io::Result<Self> {
        let remote = conn.remote_id();
        let (role, dialer, acceptor) =
            if conn.side().is_client() { (Role::Dialer, me, remote) } else { (Role::Acceptor, remote, me) };
        let channel = PeerChannel { network_id, dialer, acceptor, alpn: conn.alpn(), purpose };
        let mut exporter = [0; 32];
        conn.export_keying_material(&mut exporter, EXPORTER_LABEL, &channel.exporter_context())
            .map_err(|_| error("cannot export keying material"))?;
        Ok(Self { conn, channel, role, exporter })
    }

    pub(super) fn prove(&self, identity: &Identity) -> HybridSignature {
        self.channel.prove(self.role, &self.exporter, identity)
    }

    /// `peer` comes from the chain or the invite, never from what the peer says about itself.
    pub(super) fn verify(&self, peer: &PublicIdentity, proof: &HybridSignature) -> io::Result<VerifiedConn> {
        self.channel.verify(self.role.other(), &self.exporter, peer, proof).map_err(|_| {
            self.conn.close(2u32.into(), b"identity proof failed");
            io::Error::new(io::ErrorKind::PermissionDenied, "peer failed to prove its identity")
        })?;
        Ok(VerifiedConn { conn: self.conn.clone(), peer: peer.clone() })
    }
}

#[cfg(test)]
mod tests;
