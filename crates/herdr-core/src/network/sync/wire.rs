//! What peers say on a sync connection, and how a connection opens.

use super::super::chain::{
    ChainEntry, HybridSignature, Identity, MAX_ENTRY_BYTES, PqPublicKey, PublicIdentity, Purpose,
};
use super::super::net::{self, NET_SYNC_ALPN};
use super::super::verified::{Handshake, VerifiedConn};
use super::{SYNC_TIMEOUT, bad_data, timeout_err};
use crate::api::CoreInfo;
use iroh::endpoint::Connection;
use iroh::{EndpointAddr, EndpointId};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub(in crate::network) const MAX_SYNC_FRAME: usize = 4 * 1024 * 1024 + 64 * 1024;
pub(in crate::network) const MAX_JOIN_FRAME: usize = 32 * 1024;
pub(super) const PUSH_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(in crate::network) enum SyncMsg {
    /// First message both ways on a sync connection.
    Auth {
        proof: HybridSignature,
    },
    Hello {
        network_id: [u8; 32],
        rev: u64,
        head_hash: [u8; 32],
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        core_info: Option<CoreInfo>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        hints: Vec<SocketAddr>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        home_relay: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        entries: Vec<ChainEntry>,
    },
    PushEntries {
        network_id: [u8; 32],
        entries: Vec<ChainEntry>,
    },
    /// Opens a join instead of `Auth`. Carries no secret: the admin has proved nothing yet.
    JoinHello {
        identity: PublicIdentity,
    },
    JoinProof {
        pq_key: PqPublicKey,
        proof: HybridSignature,
    },
    JoinRequest {
        join_token: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        client_only: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        core_info: Option<CoreInfo>,
        proof: HybridSignature,
    },
    /// Repeated until `has_more` is false. `names` come with the first page.
    JoinResponse {
        entries: Vec<ChainEntry>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        names: BTreeMap<EndpointId, String>,
        has_more: bool,
    },
    Ack {
        rev: u64,
    },
    Error {
        message: String,
    },
}

pub(in crate::network) async fn write_frame<T: Serialize, W: AsyncWrite + Unpin>(
    tx: &mut W,
    msg: &T,
) -> io::Result<()> {
    let bytes = serde_json::to_vec(msg).map_err(|e| bad_data(format!("encode sync frame: {e}")))?;
    if bytes.len() > MAX_SYNC_FRAME {
        return Err(bad_data("sync frame exceeds maximum size"));
    }
    tx.write_all(&(bytes.len() as u32).to_be_bytes()).await?;
    tx.write_all(&bytes).await
}

pub(in crate::network) async fn read_frame<T: DeserializeOwned, R: AsyncRead + Unpin>(
    rx: &mut R,
    max_len: usize,
) -> io::Result<T> {
    let mut header = [0u8; 4];
    rx.read_exact(&mut header).await?;
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 || len > max_len {
        return Err(bad_data(format!("sync frame length {len} outside 1..={max_len}")));
    }
    let mut buf = vec![0u8; len];
    rx.read_exact(&mut buf).await?;
    serde_json::from_slice(&buf).map_err(|e| bad_data(format!("invalid sync JSON: {e}")))
}

// So `first_page` always gets at least one entry in.
const _: () = assert!(MAX_ENTRY_BYTES < MAX_SYNC_FRAME / 2);

/// The first entries that fit one frame together.
pub(in crate::network) fn first_page(entries: &[ChainEntry]) -> &[ChainEntry] {
    let mut total = 0;
    let fits = entries.iter().take_while(|entry| {
        total += entry.wire_len() + 1;
        total <= MAX_SYNC_FRAME / 2
    });
    &entries[..fits.count()]
}

pub(super) async fn exchange_frame(
    conn: &Connection,
    msg: &SyncMsg,
    limit: Duration,
    max_resp: usize,
) -> io::Result<SyncMsg> {
    tokio::time::timeout(limit, async {
        let (mut tx, mut rx) = conn.open_bi().await.map_err(net::error)?;
        write_frame(&mut tx, msg).await?;
        tx.finish().map_err(net::error)?;
        read_frame::<SyncMsg, _>(&mut rx, max_resp).await
    })
    .await
    .map_err(|_| timeout_err("sync frame timed out"))?
}

/// Dials `peer` for sync and proves identities both ways before anything else is said.
pub(super) async fn connect_sync(
    endpoint: &iroh::Endpoint,
    identity: &Identity,
    network_id: [u8; 32],
    peer: &PublicIdentity,
    addr: EndpointAddr,
) -> io::Result<VerifiedConn> {
    let conn = endpoint.connect(addr, NET_SYNC_ALPN).await.map_err(io::Error::other)?;
    let handshake = Handshake::new(&conn, identity.key(), network_id, Purpose::Sync)?;
    let auth = SyncMsg::Auth { proof: handshake.prove(identity) };
    match exchange_frame(&conn, &auth, SYNC_TIMEOUT, MAX_JOIN_FRAME).await? {
        SyncMsg::Auth { proof } => handshake.verify(peer, &proof),
        _ => Err(bad_data("unexpected sync opening")),
    }
}

pub(super) async fn send_push(conn: &VerifiedConn, msg: &SyncMsg) -> io::Result<()> {
    exchange_frame(conn, msg, PUSH_TIMEOUT, MAX_JOIN_FRAME).await.map(|_| ())
}
