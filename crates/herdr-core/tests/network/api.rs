//! What the cloud and a self-hosted mirror check and answer the same way.

use super::{json_resp, parse_chain_query};
use herdr_core::network::chain::{
    ApiAuth, ChainEntry, EndpointId, NetworkState, PublicIdentity, bootstrap_secret_hash, clock, hex_encode,
};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::{HeaderMap, Method, Request, Response, StatusCode};
use iroh_relay::server::http_server::BytesBody;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Core refuses responses over 5 MiB.
const MAX_PAGE_BYTES: usize = 4 * 1024 * 1024;
const INVITE_TTL_SECS: u64 = 600;

pub(super) struct ApiRequest {
    pub(super) method: Method,
    pub(super) path: String,
    pub(super) query: String,
    pub(super) headers: HeaderMap,
    pub(super) body: Vec<u8>,
}

impl ApiRequest {
    pub(super) async fn read(req: Request<Incoming>) -> Self {
        let (parts, body) = req.into_parts();
        let body = body.collect().await.map(|b| b.to_bytes().to_vec()).unwrap_or_default();
        let query = parts.uri.query().unwrap_or_default().to_string();
        Self { method: parts.method, path: parts.uri.path().to_string(), query, headers: parts.headers, body }
    }

    pub(super) fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }

    /// The device the body describes, for one that isn't in a chain yet.
    pub(super) fn device(&self) -> PublicIdentity {
        serde_json::from_slice(&self.body).unwrap()
    }

    /// Who signed this request. `identity` says which ML-DSA key belongs to the claimed key.
    pub(super) fn caller(
        &self,
        nonces: &mut BTreeSet<String>,
        identity: impl FnOnce(EndpointId) -> Option<PublicIdentity>,
    ) -> Result<EndpointId, (StatusCode, String)> {
        let refuse = |why: String| (StatusCode::UNAUTHORIZED, why);
        let auth =
            ApiAuth::from_headers(|name| self.headers.get(name)?.to_str().ok()).map_err(|e| refuse(e.to_string()))?;
        let known = identity(auth.key)
            .ok_or_else(|| (StatusCode::FORBIDDEN, "caller is not a live network member".to_string()))?;
        let query = if self.query.is_empty() { String::new() } else { format!("?{}", self.query) };
        auth.verify(&known, &format!("{} {}{query}", self.method, self.path), &self.body)
            .map_err(|e| refuse(e.to_string()))?;
        if auth.ts.abs_diff(clock()) > 300 {
            return Err(refuse("stale timestamp".into()));
        }
        if !nonces.insert(auth.nonce) {
            return Err(refuse("repeated nonce".into()));
        }
        Ok(auth.key)
    }
}

/// The entries from `since` on that fit one response, and whether more follow.
fn page(entries: &[ChainEntry], since: u64, limit: usize) -> (Vec<&ChainEntry>, bool) {
    let mut bytes = 0;
    let rest = entries.iter().filter(|e| e.rev >= since);
    let page: Vec<_> = rest
        .take(limit)
        .take_while(|entry| {
            bytes += entry.wire_len() + 1;
            bytes < MAX_PAGE_BYTES
        })
        .collect();
    let has_more = page.last().is_some_and(|last| last.rev + 1 < entries.len() as u64);
    (page, has_more)
}

pub(super) fn chain_page(entries: &[ChainEntry], query: &str) -> Response<BytesBody> {
    let (since, limit) = parse_chain_query(query);
    let (page, has_more) = page(entries, since, limit);
    json_resp(StatusCode::OK, &json!({ "entries": page, "has_more": has_more, "head_rev": entries.len() - 1 }))
}

/// Answers an append that doesn't build on the newest entry.
pub(super) fn conflict(entries: &[ChainEntry], state: &NetworkState) -> Response<BytesBody> {
    let (missing, has_more) = page(entries, 0, usize::MAX);
    let head_hash = hex_encode(&state.head_hash);
    let body = json!({ "head_rev": state.rev, "head_hash": head_hash, "missing": missing, "has_more": has_more });
    json_resp(StatusCode::CONFLICT, &body)
}

struct Voucher {
    network_id: [u8; 32],
    expires_at: u64,
    holder: Option<PublicIdentity>,
}

/// Registered invite secrets by hash. The first device to use one keeps it: that device can ask
/// again when an answer got lost, and nobody else can use it.
#[derive(Default)]
pub(super) struct Vouchers(BTreeMap<String, Voucher>);

impl Vouchers {
    /// Returns when it expires.
    pub(super) fn register(&mut self, network_id: [u8; 32], secret_hash: &str) -> u64 {
        let expires_at = clock() + INVITE_TTL_SECS;
        self.0.insert(secret_hash.into(), Voucher { network_id, expires_at, holder: None });
        expires_at
    }

    /// The network `device` may join with this secret, and until when.
    pub(super) fn redeem(&mut self, secret: &str, device: &PublicIdentity) -> Option<([u8; 32], u64)> {
        let voucher = self.0.get_mut(&bootstrap_secret_hash(secret)).filter(|v| v.expires_at > clock())?;
        let holder = voucher.holder.get_or_insert_with(|| device.clone());
        (holder == device).then_some((voucher.network_id, voucher.expires_at))
    }
}
