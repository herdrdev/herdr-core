use super::{
    MIRROR_AUTH_DOMAIN, build_pinned_pq_tls, err_resp, json_resp, parse_chain_query, random_hex, serve_relay_conn,
};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use herdr_core::network::chain::{AdminBootstrapTicket, ChainEntry, NetworkState, clock, hex_decode_32, hex_encode};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use iroh::{EndpointId, Signature};
use iroh_relay::http::ProtocolVersion;
use iroh_relay::server::RelayUrls;
use iroh_relay::server::http_server::{BytesBody, RelayService};
use iroh_relay::server::streams::MaybeTlsStream;
use iroh_relay::server::{Access, AccessControl, ClientRequest, ConnectionId, Metrics};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::str::FromStr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;

struct SelfHostedMirror {
    claim_token: String,
    claimed: Option<(Vec<ChainEntry>, NetworkState)>,
    challenges: BTreeSet<String>,
    used_nonces: BTreeSet<[u8; 16]>,
    relay: Option<RelayService>,
}

struct SelfHostedAccess {
    mirror: Arc<Mutex<SelfHostedMirror>>,
    bootstrap_admitted: Arc<AtomicUsize>,
    member_admitted: Arc<Mutex<BTreeSet<EndpointId>>>,
}

impl std::fmt::Debug for SelfHostedAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SelfHostedAccess").finish()
    }
}

impl AccessControl for SelfHostedAccess {
    async fn on_connect(&self, req: &ClientRequest) -> Access {
        let (id, now) = (req.endpoint_id(), clock());
        let mut m = self.mirror.lock().unwrap();
        let Some((_, state)) = &m.claimed else {
            return Access::Deny { reason: Some("relay not claimed".into()) };
        };
        if state.is_live_member(id, now) {
            self.member_admitted.lock().unwrap().insert(id);
            return Access::Allow;
        }
        if state.revoked.contains(&id) {
            return Access::Deny { reason: Some("membership revoked".into()) };
        }
        let raw_token = req.auth_token();
        if let Some(raw) = raw_token.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let ticket = match AdminBootstrapTicket::decode(raw) {
                Ok(t) => t,
                Err(e) => return Access::Deny { reason: Some(e.to_string()) },
            };
            if let Err(e) = ticket.verify(state, now) {
                return Access::Deny { reason: Some(e.to_string()) };
            }
            if !m.used_nonces.insert(ticket.nonce) {
                return Access::Deny { reason: Some("bootstrap ticket already used".into()) };
            }
            self.bootstrap_admitted.fetch_add(1, Ordering::Relaxed);
            return Access::Allow;
        }
        Access::Deny { reason: Some("not a network member".into()) }
    }

    fn on_disconnect(&self, _: EndpointId, _: ConnectionId) {}
}

pub(super) struct SelfHostedRelay {
    pub(super) url: String,
    pub(super) ca_sha256: String,
    pub(super) claim_token: String,
    pub(super) bootstrap_admitted: Arc<AtomicUsize>,
    pub(super) member_admitted: Arc<Mutex<BTreeSet<EndpointId>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for SelfHostedRelay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl SelfHostedRelay {
    pub(super) fn start(handle: &tokio::runtime::Handle) -> Self {
        let (tls_cfg, ca_sha256) = build_pinned_pq_tls();
        let claim_token = random_hex::<16>();
        let mirror = Arc::new(Mutex::new(SelfHostedMirror {
            claim_token: claim_token.clone(),
            claimed: None,
            challenges: BTreeSet::new(),
            used_nonces: BTreeSet::new(),
            relay: None,
        }));
        let bootstrap_admitted = Arc::new(AtomicUsize::new(0));
        let member_admitted = Arc::new(Mutex::new(BTreeSet::new()));
        let access = Arc::new(SelfHostedAccess {
            mirror: mirror.clone(),
            bootstrap_admitted: bootstrap_admitted.clone(),
            member_admitted: member_admitted.clone(),
        });
        let (addr, task) = handle.block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let relay_urls = RelayUrls::new([format!("https://{addr}").parse().unwrap()]).unwrap();
            let relay = RelayService::builder()
                .key_cache(iroh_relay::KeyCache::new(1024))
                .access(access)
                .metrics(Arc::new(Metrics::default()))
                .relay_urls(relay_urls)
                .min_protocol_version(ProtocolVersion::V3)
                .build()
                .unwrap();
            mirror.lock().unwrap().relay = Some(relay.clone());
            let acceptor = tokio_rustls::TlsAcceptor::from(tls_cfg);
            let task = tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let (acceptor, relay, mirror) = (acceptor.clone(), relay.clone(), mirror.clone());
                    tokio::spawn(async move {
                        let Ok(tls) = acceptor.accept(stream).await else { return };
                        serve_relay_conn(TokioIo::new(MaybeTlsStream::Tls(tls)), relay, move |req| {
                            handle_self_hosted_req(req, mirror.clone())
                        })
                        .await;
                    });
                }
            });
            (addr, task)
        });
        Self { url: format!("https://{addr}"), ca_sha256, claim_token, bootstrap_admitted, member_admitted, task }
    }
}

async fn handle_self_hosted_req(req: Request<Incoming>, mirror: Arc<Mutex<SelfHostedMirror>>) -> Response<BytesBody> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or_default().to_string();
    let (parts, body_stream) = req.into_parts();
    let body = body_stream.collect().await.map(|b| b.to_bytes().to_vec()).unwrap_or_default();
    let headers = parts.headers;

    if method == Method::POST && path == "/v1/claim" {
        let v: Value = serde_json::from_slice(&body).unwrap();
        let genesis: ChainEntry = serde_json::from_value(v["genesis"].clone()).unwrap();
        let mut m = mirror.lock().unwrap();
        if m.claimed.is_some() {
            return err_resp(StatusCode::CONFLICT, "already claimed");
        }
        if v["claim_token"].as_str().unwrap_or_default() != m.claim_token {
            return err_resp(StatusCode::FORBIDDEN, "invalid claim token");
        }
        let state = NetworkState::from_genesis(&genesis).unwrap();
        let resp = json!({ "network_id": hex_encode(&state.network_id), "rev": state.rev, "head_hash": hex_encode(&state.head_hash) });
        m.claimed = Some((vec![genesis], state));
        return json_resp(StatusCode::OK, &resp);
    }

    let Some((net_hex, action)) = path.strip_prefix("/v1/net/").and_then(|r| r.split_once('/')) else {
        return err_resp(StatusCode::NOT_FOUND, "not found");
    };
    let Ok(network_id) = hex_decode_32(net_hex) else {
        return err_resp(StatusCode::BAD_REQUEST, "invalid network_id");
    };

    match (method, action) {
        (Method::POST, "challenge") => {
            let mut m = mirror.lock().unwrap();
            let Some((_, state)) = &m.claimed else {
                return err_resp(StatusCode::NOT_FOUND, "relay not claimed");
            };
            if state.network_id != network_id {
                return err_resp(StatusCode::FORBIDDEN, "wrong network");
            }
            let challenge = random_hex::<16>();
            m.challenges.insert(challenge.clone());
            json_resp(StatusCode::OK, &json!({ "challenge": challenge, "expires_at": clock() + 60 }))
        }
        (Method::GET, "chain") => {
            let hdr = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(str::trim).unwrap_or_default();
            let Ok(key) = EndpointId::from_str(hdr("x-herdr-key")) else {
                return err_resp(StatusCode::UNAUTHORIZED, "missing or invalid x-herdr-key");
            };
            let challenge = hdr("x-herdr-challenge").to_string();
            let Ok(sig_arr): Result<[u8; 64], _> =
                URL_SAFE_NO_PAD.decode(hdr("x-herdr-sig")).unwrap_or_default().try_into()
            else {
                return err_resp(StatusCode::UNAUTHORIZED, "invalid x-herdr-sig");
            };
            let msg = [MIRROR_AUTH_DOMAIN, &network_id, challenge.as_bytes()].concat();
            if key.verify(&msg, &Signature::from_bytes(&sig_arr)).is_err() {
                return err_resp(StatusCode::UNAUTHORIZED, "invalid mirror auth signature");
            }
            let mut m = mirror.lock().unwrap();
            if !m.challenges.remove(&challenge) {
                return err_resp(StatusCode::UNAUTHORIZED, "unknown or replayed challenge");
            }
            let Some((entries, state)) = &m.claimed else {
                return err_resp(StatusCode::NOT_FOUND, "relay not claimed");
            };
            if state.network_id != network_id || !state.is_live_member(key, clock()) {
                return err_resp(StatusCode::FORBIDDEN, "caller is not a live network member");
            }
            let (since, limit) = parse_chain_query(&query);
            let slice: Vec<ChainEntry> = entries.iter().filter(|e| e.rev >= since).take(limit).cloned().collect();
            let has_more = slice.last().is_some_and(|last| last.rev < state.rev);
            json_resp(StatusCode::OK, &json!({ "entries": slice, "has_more": has_more, "head_rev": state.rev }))
        }
        (Method::POST, "append") => {
            let v: Value = serde_json::from_slice(&body).unwrap();
            let expected_prev = v["expected_prev_hash"].as_str().unwrap_or_default();
            let entry: ChainEntry = serde_json::from_value(v["entry"].clone()).unwrap();
            let mut m = mirror.lock().unwrap();
            let relay = m.relay.clone();
            let Some((entries, state)) = &mut m.claimed else {
                return err_resp(StatusCode::NOT_FOUND, "relay not claimed");
            };
            if state.network_id != network_id {
                return err_resp(StatusCode::FORBIDDEN, "wrong network");
            }
            if hex_encode(&state.head_hash) != expected_prev {
                return json_resp(
                    StatusCode::CONFLICT,
                    &json!({ "head_rev": state.rev, "head_hash": hex_encode(&state.head_hash), "missing": entries, "has_more": false }),
                );
            }
            match state.apply_with_meta(&entry) {
                Ok(applied) => {
                    entries.push(entry);
                    *state = applied.state;
                    if let (Some(revoked), Some(relay)) = (applied.revoked, relay) {
                        relay.clients().disconnect(revoked, None);
                    }
                    json_resp(StatusCode::OK, &json!({ "rev": state.rev, "head_hash": hex_encode(&state.head_hash) }))
                }
                Err(e) => err_resp(StatusCode::BAD_REQUEST, &e.to_string()),
            }
        }
        _ => err_resp(StatusCode::NOT_FOUND, "not found"),
    }
}
