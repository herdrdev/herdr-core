use super::api::{ApiRequest, Vouchers, chain_page, conflict};
use super::{build_pinned_pq_tls, err_resp, json_resp, random_hex, serve_relay_conn};
use herdr_core::network::chain::{ChainEntry, EndpointId, MAX_SERVER_CHAIN_BYTES, NetworkState, clock, hex_encode};
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use iroh_relay::http::ProtocolVersion;
use iroh_relay::server::RelayUrls;
use iroh_relay::server::http_server::{BytesBody, RelayService};
use iroh_relay::server::streams::MaybeTlsStream;
use iroh_relay::server::{Access, AccessControl, ClientRequest, ConnectionId, Metrics};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;

struct SelfHostedMirror {
    claim_token: String,
    claimed: Option<(Vec<ChainEntry>, NetworkState)>,
    nonces: BTreeSet<String>,
    vouchers: Vouchers,
    /// Bootstrap tickets, each for one key until it expires.
    tickets: BTreeMap<String, (EndpointId, u64)>,
    chain_down: bool,
    lose_next_ticket: bool,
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
        let m = self.mirror.lock().unwrap();
        let Some((_, state)) = &m.claimed else {
            return Access::Deny { reason: Some("relay not claimed".into()) };
        };
        if state.is_live_member(id, now) {
            self.member_admitted.lock().unwrap().insert(id);
            return Access::Allow;
        }
        if state.revoked.contains_key(&id) {
            return Access::Deny { reason: Some("membership revoked".into()) };
        }
        let raw_token = req.auth_token();
        if let Some(raw) = raw_token.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            if m.tickets.get(raw).is_none_or(|(key, exp)| *key != id || *exp <= now) {
                return Access::Deny { reason: Some("invalid bootstrap ticket".into()) };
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
    mirror: Arc<Mutex<SelfHostedMirror>>,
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
            nonces: BTreeSet::new(),
            vouchers: Vouchers::default(),
            tickets: BTreeMap::new(),
            chain_down: false,
            lose_next_ticket: false,
            relay: None,
        }));
        let bootstrap_admitted = Arc::new(AtomicUsize::new(0));
        let member_admitted = Arc::new(Mutex::new(BTreeSet::new()));
        let access = Arc::new(SelfHostedAccess {
            mirror: mirror.clone(),
            bootstrap_admitted: bootstrap_admitted.clone(),
            member_admitted: member_admitted.clone(),
        });
        let served = mirror.clone();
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
            served.lock().unwrap().relay = Some(relay.clone());
            let acceptor = tokio_rustls::TlsAcceptor::from(tls_cfg);
            let task = tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let (acceptor, relay, mirror) = (acceptor.clone(), relay.clone(), served.clone());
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
        let url = format!("https://{addr}");
        Self { url, ca_sha256, claim_token, bootstrap_admitted, member_admitted, mirror, task }
    }

    /// Makes the mirror count its chain as full.
    pub(super) fn fill_chain(&self) {
        self.mirror.lock().unwrap().claimed.as_mut().unwrap().1.chain_bytes = MAX_SERVER_CHAIN_BYTES;
    }

    /// Takes the next bootstrap secret, but its answer never arrives.
    pub(super) fn lose_next_ticket(&self) {
        self.mirror.lock().unwrap().lose_next_ticket = true;
    }

    pub(super) fn set_chain_down(&self) {
        self.mirror.lock().unwrap().chain_down = true;
    }
}

async fn handle_self_hosted_req(req: Request<Incoming>, mirror: Arc<Mutex<SelfHostedMirror>>) -> Response<BytesBody> {
    let req = ApiRequest::read(req).await;
    if req.method == Method::POST && req.path == "/v1/claim" {
        let v = req.json();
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

    let mut guard = mirror.lock().unwrap();
    let m = &mut *guard;
    let Some((entries, state)) = &mut m.claimed else {
        return err_resp(StatusCode::NOT_FOUND, "relay not claimed");
    };

    if req.method == Method::POST && req.path == "/v1/bootstrap/ticket" {
        let device = req.device();
        if let Err((status, why)) = req.caller(&mut m.nonces, |_| Some(device.clone())) {
            return err_resp(status, &why);
        }
        let v = req.json();
        let Some((_, exp)) = m.vouchers.redeem(v["bootstrap_secret"].as_str().unwrap(), &device) else {
            return err_resp(StatusCode::NOT_FOUND, "invalid or already used bootstrap voucher");
        };
        if std::mem::take(&mut m.lose_next_ticket) {
            return err_resp(StatusCode::BAD_GATEWAY, "answer lost");
        }
        let ticket = random_hex::<32>();
        m.tickets.insert(ticket.clone(), (device.key, exp));
        let relays: Vec<&str> = state.relays.iter().map(|relay| relay.url.as_str()).collect();
        let network_id = hex_encode(&state.network_id);
        return json_resp(
            StatusCode::OK,
            &json!({ "network_id": network_id, "relays": relays, "ticket": ticket, "exp": exp }),
        );
    }

    let net_path = format!("/v1/net/{}/", hex_encode(&state.network_id));
    let action = req.path.strip_prefix(&net_path);
    if (&req.method, action) == (&Method::POST, Some("append")) {
        return append(&req, entries, state, m.relay.as_ref());
    }

    let caller = match req.caller(&mut m.nonces, |key| state.identity(key)) {
        Ok(caller) => caller,
        Err((status, why)) => return err_resp(status, &why),
    };
    if req.method == Method::POST && req.path == "/v1/bootstrap/register" {
        if !state.is_live_admin(caller, clock()) {
            return err_resp(StatusCode::FORBIDDEN, "caller is not a live network admin");
        }
        let expires_at = m.vouchers.register(state.network_id, req.json()["secret_hash"].as_str().unwrap());
        return json_resp(StatusCode::OK, &json!({ "expires_at": expires_at }));
    }

    if (&req.method, action) != (&Method::GET, Some("chain")) {
        return err_resp(StatusCode::NOT_FOUND, "not found");
    }
    if m.chain_down {
        return err_resp(StatusCode::SERVICE_UNAVAILABLE, "mirror temporarily unavailable");
    }
    if !state.is_live_member(caller, clock()) {
        return err_resp(StatusCode::FORBIDDEN, "caller is not a live network member");
    }
    chain_page(entries, &req.query)
}

/// The entry itself proves which admin made it. An admin moving the network here may be unknown until
/// the entry that added them arrives, so who sent the request doesn't matter.
fn append(
    req: &ApiRequest,
    entries: &mut Vec<ChainEntry>,
    state: &mut NetworkState,
    relay: Option<&RelayService>,
) -> Response<BytesBody> {
    let v = req.json();
    let entry: ChainEntry = serde_json::from_value(v["entry"].clone()).unwrap();
    if v["expected_prev_hash"] != hex_encode(&state.head_hash) {
        return conflict(entries, state);
    }
    match state.apply_on_server(&entry) {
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
