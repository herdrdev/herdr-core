#![cfg(unix)] // Windows: tests/windows.rs

mod common;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use common::{Session, wait_until, wait_until_for};
use herdr_core::network::chain::{
    self, AdminBootstrapTicket, ChainEntry, Invite, NetworkState, clock, hex_decode_32, hex_decode_64, hex_encode,
};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::service::Service;
use hyper::{Method, Request, Response, StatusCode, header};
use hyper_util::rt::{TokioIo, TokioTimer};
use iroh::{EndpointId, SecretKey, Signature};
use iroh_relay::http::{RELAY_PROBE_RELATIVE_PATH, RELAY_RELATIVE_PATH};
use iroh_relay::server::http_server::{BytesBody, Handlers, RelayService, RelayServiceWithNotify};
use iroh_relay::server::streams::MaybeTlsStream;
use iroh_relay::server::{Access, AccessControl, ClientRequest, ConnectionId, Metrics};
use rustls::crypto::{CryptoProvider, aws_lc_rs as rustls_aws_lc_rs};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::future::Future;
use std::str::FromStr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Notify;

const TICKET_DOMAIN: &[u8] = b"herdr-ticket/1\0";
const API_AUTH_DOMAIN: &str = "herdr-api/1\0";
const BOOTSTRAP_POP_DOMAIN: &str = "herdr-api/1 bootstrap\0";
const MIRROR_AUTH_DOMAIN: &[u8] = b"herdr-mirror/1 auth\0";

struct TestRuntime(Option<tokio::runtime::Runtime>);

impl TestRuntime {
    fn new() -> Self {
        Self(Some(tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap()))
    }

    fn handle(&self) -> tokio::runtime::Handle {
        self.0.as_ref().unwrap().handle().clone()
    }
}

impl Drop for TestRuntime {
    fn drop(&mut self) {
        if let Some(rt) = self.0.take() {
            rt.shutdown_timeout(Duration::from_secs(2));
        }
    }
}

fn pq_provider() -> Arc<CryptoProvider> {
    let mut provider = rustls_aws_lc_rs::default_provider();
    provider.kx_groups = vec![rustls_aws_lc_rs::kx_group::X25519MLKEM768];
    Arc::new(provider)
}

fn build_pinned_pq_tls() -> (Arc<rustls::ServerConfig>, String) {
    let ca_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let mut ca_params = rcgen::CertificateParams::default();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
    ca_params.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign];
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let issuer = rcgen::Issuer::new(ca_params, &ca_key);

    let leaf_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let mut leaf_params =
        rcgen::CertificateParams::new(vec!["127.0.0.1".into(), "::1".into(), "localhost".into()]).unwrap();
    leaf_params.distinguished_name = rcgen::DistinguishedName::new();
    leaf_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    let leaf_cert = leaf_params.signed_by(&leaf_key, &issuer).unwrap();

    let ca_der = CertificateDer::from(ca_cert.der().to_vec());
    let leaf_der = CertificateDer::from(leaf_cert.der().to_vec());
    let ca_sha256 = hex_encode(&Sha256::digest(ca_der.as_ref()));
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der()));

    let cfg = rustls::ServerConfig::builder_with_provider(pq_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![leaf_der, ca_der], key_der)
        .unwrap();
    (Arc::new(cfg), ca_sha256)
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex_encode(&Sha256::digest(bytes))
}

fn random_hex<const N: usize>() -> String {
    let mut raw = [0u8; N];
    aws_lc_rs::rand::fill(&mut raw).unwrap();
    hex_encode(&raw)
}

fn json_resp(status: StatusCode, value: &Value) -> Response<BytesBody> {
    bytes_resp(status, serde_json::to_vec(value).unwrap(), &[])
}

fn bytes_resp(status: StatusCode, body: Vec<u8>, extra: &[(&str, &str)]) -> Response<BytesBody> {
    let mut b = Response::builder().status(status).header(header::CONTENT_TYPE, "application/json");
    for &(k, v) in extra {
        b = b.header(k, v);
    }
    b.body(Box::new(Full::new(Bytes::from(body))) as BytesBody).unwrap()
}

fn err_resp(status: StatusCode, msg: &str) -> Response<BytesBody> {
    json_resp(status, &json!({ "error": msg }))
}

fn empty_resp(status: StatusCode) -> Response<BytesBody> {
    Response::builder().status(status).body(Box::new(Full::new(Bytes::new())) as BytesBody).unwrap()
}

fn parse_chain_query(query: &str) -> (u64, usize) {
    let (mut since, mut limit) = (0u64, 256usize);
    for pair in query.split('&') {
        match pair.split_once('=') {
            Some(("since", v)) => since = v.parse().unwrap_or(0),
            Some(("limit", v)) => limit = v.parse().unwrap_or(256),
            _ => {}
        }
    }
    (since, limit)
}

async fn serve_relay_conn<F, Fut>(io: TokioIo<MaybeTlsStream>, relay: RelayService, fallback: F)
where
    F: Fn(Request<Incoming>) -> Fut + Clone + Send + 'static,
    Fut: Future<Output = Response<BytesBody>> + Send,
{
    let established = Arc::new(Notify::new());
    let svc = hyper::service::service_fn(move |req: Request<Incoming>| {
        let (relay, established, fallback) = (relay.clone(), established.clone(), fallback.clone());
        async move {
            let path = req.uri().path().strip_prefix('/').unwrap_or(req.uri().path());
            let resp = match (req.method(), path) {
                (&Method::GET, RELAY_RELATIVE_PATH) => {
                    RelayServiceWithNotify::with_timeout(relay, established, Duration::from_secs(4))
                        .call(req)
                        .await
                        .unwrap()
                }
                (&Method::GET, RELAY_PROBE_RELATIVE_PATH) => empty_resp(StatusCode::OK),
                _ => fallback(req).await,
            };
            Ok::<_, Infallible>(resp)
        }
    });
    let _ = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .keep_alive(false)
        .serve_connection(io, svc)
        .with_upgrades()
        .await;
}

// --- Ed25519 Relay Tickets (herdr-ticket/1) ----------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RelayTicket {
    v: u32,
    kid: String,
    pubkey: EndpointId,
    network_id: [u8; 32],
    iat: u64,
    exp: u64,
}

fn sign_relay_ticket(signer: &SecretKey, pubkey: EndpointId, network_id: [u8; 32], ttl_secs: u64) -> (String, u64) {
    let now = clock();
    let exp = now.saturating_add(ttl_secs);
    let ticket = RelayTicket { v: 1, kid: "test-k1".into(), pubkey, network_id, iat: now, exp };
    let payload = serde_json::to_vec(&ticket).unwrap();
    let msg = [TICKET_DOMAIN, &payload].concat();
    let sig = signer.sign(&msg);
    (format!("{}.{}", URL_SAFE_NO_PAD.encode(&payload), URL_SAFE_NO_PAD.encode(sig.to_bytes())), exp)
}

fn verify_relay_ticket(raw: &str, expected_peer: EndpointId, verifier: &EndpointId, now: u64) -> Result<(), String> {
    let (payload_b64, sig_b64) = raw.split_once('.').ok_or("malformed ticket")?;
    let payload = URL_SAFE_NO_PAD.decode(payload_b64).map_err(|_| "bad payload base64")?;
    let sig_arr: [u8; 64] =
        URL_SAFE_NO_PAD.decode(sig_b64).map_err(|_| "bad sig base64")?.try_into().map_err(|_| "bad sig length")?;
    let ticket: RelayTicket = serde_json::from_slice(&payload).map_err(|_| "bad ticket json")?;
    if ticket.v != 1 || ticket.kid != "test-k1" {
        return Err("unsupported ticket version or kid".into());
    }
    verifier.verify(&[TICKET_DOMAIN, &payload].concat(), &Signature::from_bytes(&sig_arr)).map_err(|_| "bad sig")?;
    if ticket.pubkey != expected_peer {
        return Err("ticket pubkey mismatch".into());
    }
    if now >= ticket.exp {
        return Err("ticket expired".into());
    }
    Ok(())
}

// --- Hosted in-process iroh-relay server (Bearer RelayTicket auth) -----------

#[derive(Debug)]
struct HostedRelayAccess {
    verifier: EndpointId,
    admitted_peers: Arc<Mutex<BTreeSet<EndpointId>>>,
}

impl AccessControl for HostedRelayAccess {
    async fn on_connect(&self, req: &ClientRequest) -> Access {
        let token = req.auth_token();
        let Some(token) = token.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            return Access::Deny { reason: Some("missing relay ticket".into()) };
        };
        match verify_relay_ticket(token, req.endpoint_id(), &self.verifier, clock()) {
            Ok(()) => {
                self.admitted_peers.lock().unwrap().insert(req.endpoint_id());
                Access::Allow
            }
            Err(reason) => Access::Deny { reason: Some(reason) },
        }
    }

    fn on_disconnect(&self, _: EndpointId, _: ConnectionId) {}
}

struct HostedRelay {
    url: String,
    admitted_peers: Arc<Mutex<BTreeSet<EndpointId>>>,
    relay: RelayService,
    handle: tokio::runtime::Handle,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for HostedRelay {
    fn drop(&mut self) {
        self.task.abort();
        self.handle.block_on(self.relay.shutdown());
    }
}

impl HostedRelay {
    fn start(handle: &tokio::runtime::Handle, verifier: EndpointId) -> Self {
        let admitted_peers = Arc::new(Mutex::new(BTreeSet::new()));
        let access = Arc::new(HostedRelayAccess { verifier, admitted_peers: admitted_peers.clone() });
        let (addr, relay, task) = handle.block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let relay = RelayService::new(
                Handlers::default(),
                Default::default(),
                None,
                iroh_relay::KeyCache::new(1024),
                access,
                Arc::new(Metrics::default()),
            );
            let accept_relay = relay.clone();
            let task = tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let relay = accept_relay.clone();
                    tokio::spawn(serve_relay_conn(TokioIo::new(MaybeTlsStream::Plain(stream)), relay, |_| async {
                        empty_resp(StatusCode::NOT_FOUND)
                    }));
                }
            });
            (addr, relay, task)
        });
        Self { url: format!("http://{addr}"), admitted_peers, relay, handle: handle.clone(), task }
    }

    fn admitted_peer_count(&self) -> usize {
        self.admitted_peers.lock().unwrap().len()
    }
}

// --- Mock herdr-cloud HTTP loopback server -----------------------------------

struct PendingDeviceLogin {
    key: EndpointId,
    binding_hash: String,
    genesis: Option<ChainEntry>,
    network_id: Option<[u8; 32]>,
}

struct CloudState {
    relays: Vec<String>,
    ticket_signer: SecretKey,
    networks: BTreeMap<[u8; 32], (Vec<ChainEntry>, NetworkState)>,
    pending_logins: BTreeMap<String, PendingDeviceLogin>,
    vouchers: BTreeMap<String, [u8; 32]>,
    observed_requests: Vec<String>,
    first_login_ttl: u64,
    refresh_ticket_ttl: u64,
    ticket_refresh_calls: usize,
    head_and_chain_503: bool,
    force_403_not_live: bool,
    synthetic_head_rev_bump: u64,
}

struct MockCloud {
    url: String,
    state: Arc<Mutex<CloudState>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for MockCloud {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MockCloud {
    fn start(handle: &tokio::runtime::Handle, relay_url: String, ticket_signer: SecretKey) -> Self {
        Self::start_multi(handle, vec![relay_url], ticket_signer)
    }

    fn start_multi(handle: &tokio::runtime::Handle, relays: Vec<String>, ticket_signer: SecretKey) -> Self {
        let state = Arc::new(Mutex::new(CloudState {
            relays,
            ticket_signer,
            networks: BTreeMap::new(),
            pending_logins: BTreeMap::new(),
            vouchers: BTreeMap::new(),
            observed_requests: Vec::new(),
            first_login_ttl: 3600,
            refresh_ticket_ttl: 3600,
            ticket_refresh_calls: 0,
            head_and_chain_503: false,
            force_403_not_live: false,
            synthetic_head_rev_bump: 0,
        }));
        let st_clone = state.clone();
        let (addr, task) = handle.block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let task = tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let state = st_clone.clone();
                    tokio::spawn(async move {
                        let svc = hyper::service::service_fn(move |req: Request<Incoming>| {
                            let state = state.clone();
                            async move { Ok::<_, Infallible>(handle_cloud_req(req, state).await) }
                        });
                        let _ = hyper::server::conn::http1::Builder::new()
                            .timer(TokioTimer::new())
                            .keep_alive(false)
                            .serve_connection(TokioIo::new(stream), svc)
                            .await;
                    });
                }
            });
            (addr, task)
        });
        Self { url: format!("http://{addr}"), state, task }
    }

    fn saw_substring(&self, needle: &str) -> bool {
        self.state.lock().unwrap().observed_requests.iter().any(|entry| entry.contains(needle))
    }

    fn set_head_and_chain_503(&self, down: bool) {
        self.state.lock().unwrap().head_and_chain_503 = down;
    }

    fn set_first_login_ttl(&self, ttl: u64) {
        self.state.lock().unwrap().first_login_ttl = ttl;
    }

    fn set_refresh_ticket_ttl(&self, ttl: u64) {
        self.state.lock().unwrap().refresh_ticket_ttl = ttl;
    }

    fn ticket_refresh_calls(&self) -> usize {
        self.state.lock().unwrap().ticket_refresh_calls
    }

    fn set_force_403_not_live(&self, on: bool, bump_head_rev: u64) {
        let mut st = self.state.lock().unwrap();
        st.force_403_not_live = on;
        st.synthetic_head_rev_bump = bump_head_rev;
    }
}

async fn handle_cloud_req(req: Request<Incoming>, state: Arc<Mutex<CloudState>>) -> Response<BytesBody> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or_default().to_string();
    let (parts, body_stream) = req.into_parts();
    let body = body_stream.collect().await.map(|b| b.to_bytes().to_vec()).unwrap_or_default();
    let headers = parts.headers;

    {
        let mut st = state.lock().unwrap();
        st.observed_requests.push(format!("{method} {path}?{query} {}", String::from_utf8_lossy(&body)));
    }

    let check_auth = || -> Result<EndpointId, String> {
        let hdr = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("missing {name}"))
        };
        let key = EndpointId::from_str(hdr("x-herdr-key")?).map_err(|_| "bad x-herdr-key")?;
        let sig = Signature::from_bytes(&hex_decode_64(hdr("x-herdr-sig")?).map_err(|_| "bad x-herdr-sig")?);
        let pq = if query.is_empty() { path.clone() } else { format!("{path}?{query}") };
        let msg = format!(
            "{API_AUTH_DOMAIN}{} {pq}\n{}\n{}\n{}",
            method.as_str(),
            sha256_hex(&body),
            hdr("x-herdr-ts")?,
            hdr("x-herdr-nonce")?
        );
        key.verify(msg.as_bytes(), &sig).map_err(|_| "invalid cloud signature")?;
        Ok(key)
    };

    match (&method, path.as_str()) {
        (&Method::POST, "/api/v1/login/challenge") => {
            json_resp(StatusCode::OK, &json!({ "challenge": random_hex::<16>() }))
        }
        (&Method::POST, "/api/v1/login/start") => {
            let v: Value = serde_json::from_slice(&body).unwrap();
            let key = EndpointId::from_str(v["key"].as_str().unwrap_or_default()).unwrap();
            let genesis: Option<ChainEntry> = match v.get("genesis") {
                Some(g) if !g.is_null() => Some(serde_json::from_value(g.clone()).unwrap()),
                _ => None,
            };
            let network_id: Option<[u8; 32]> =
                v.get("network_id").and_then(|n| n.as_str()).map(|h| hex_decode_32(h).unwrap());
            let mut st = state.lock().unwrap();
            if let Some(ref g) = genesis {
                if g.signer != key {
                    return err_resp(StatusCode::BAD_REQUEST, "genesis.signer !== key");
                }
                if NetworkState::from_genesis(g).is_err() {
                    return err_resp(StatusCode::BAD_REQUEST, "invalid genesis");
                }
            } else {
                let Some(net_id) = network_id else {
                    return err_resp(StatusCode::BAD_REQUEST, "missing genesis or network_id");
                };
                let Some((_, net_state)) = st.networks.get(&net_id) else {
                    return err_resp(StatusCode::NOT_FOUND, "unknown network");
                };
                if !net_state.is_live_admin(key, clock()) {
                    return err_resp(StatusCode::FORBIDDEN, "caller is not a live network admin");
                }
            }
            let device_code = random_hex::<16>();
            st.pending_logins.insert(
                device_code.clone(),
                PendingDeviceLogin { key, binding_hash: v["binding"].as_str().unwrap().into(), genesis, network_id },
            );
            json_resp(
                StatusCode::OK,
                &json!({
                    "user_code": "TEST-1234", "device_code": device_code, "url": "http://127.0.0.1/approve",
                    "fingerprint": chain::fingerprint(key), "interval": 1, "expires_in": 60,
                }),
            )
        }
        (&Method::POST, "/api/v1/login/poll") => {
            let v: Value = serde_json::from_slice(&body).unwrap();
            let mut st = state.lock().unwrap();
            let Some(pending) = st.pending_logins.remove(v["device_code"].as_str().unwrap_or_default()) else {
                return json_resp(StatusCode::OK, &json!({ "status": "expired" }));
            };
            if sha256_hex(v["binding"].as_str().unwrap_or_default().as_bytes()) != pending.binding_hash {
                return err_resp(StatusCode::UNAUTHORIZED, "binding mismatch");
            }
            let net_id = if let Some(genesis) = pending.genesis {
                let net_id = genesis.network_id;
                let net_state = NetworkState::from_genesis(&genesis).unwrap();
                st.networks.entry(net_id).or_insert((vec![genesis], net_state));
                net_id
            } else {
                let Some(net_id) = pending.network_id else {
                    return err_resp(StatusCode::BAD_REQUEST, "missing network_id");
                };
                let Some((_, net_state)) = st.networks.get(&net_id) else {
                    return err_resp(StatusCode::NOT_FOUND, "unknown network");
                };
                if !net_state.is_live_admin(pending.key, clock()) {
                    return err_resp(StatusCode::FORBIDDEN, "caller is not a live network admin");
                }
                net_id
            };
            let ttl = st.first_login_ttl;
            let (ticket, exp) = sign_relay_ticket(&st.ticket_signer, pending.key, net_id, ttl);
            json_resp(
                StatusCode::OK,
                &json!({ "status": "approved", "network_id": hex_encode(&net_id), "relays": st.relays.clone(), "ticket": ticket, "exp": exp }),
            )
        }
        (&Method::POST, "/api/v1/bootstrap/register") => {
            let caller = match check_auth() {
                Ok(k) => k,
                Err(e) => return err_resp(StatusCode::UNAUTHORIZED, &e),
            };
            let v: Value = serde_json::from_slice(&body).unwrap();
            let net_id = hex_decode_32(v["network_id"].as_str().unwrap_or_default()).unwrap();
            let mut st = state.lock().unwrap();
            let Some((_, net_state)) = st.networks.get(&net_id) else {
                return err_resp(StatusCode::NOT_FOUND, "unknown network");
            };
            if !net_state.is_live_admin(caller, clock()) {
                return err_resp(StatusCode::FORBIDDEN, "caller is not a live network admin");
            }
            st.vouchers.insert(v["secret_hash"].as_str().unwrap().into(), net_id);
            // Match real herdr-cloud which returns `expires_at` in milliseconds.
            json_resp(StatusCode::OK, &json!({ "expires_at": (clock() + 600) * 1000 }))
        }
        (&Method::POST, "/api/v1/bootstrap/ticket") => {
            let v: Value = serde_json::from_slice(&body).unwrap();
            let secret = v["bootstrap_secret"].as_str().unwrap_or_default();
            let secret_hash = sha256_hex(secret.as_bytes());
            let pubkey = EndpointId::from_str(v["pubkey"].as_str().unwrap_or_default()).unwrap();
            let pop_sig =
                Signature::from_bytes(&hex_decode_64(v["pop_signature"].as_str().unwrap_or_default()).unwrap());
            if pubkey.verify(format!("{BOOTSTRAP_POP_DOMAIN}{secret_hash}\n{pubkey}").as_bytes(), &pop_sig).is_err() {
                return err_resp(StatusCode::UNAUTHORIZED, "invalid bootstrap pop signature");
            }
            let mut st = state.lock().unwrap();
            let Some(net_id) = st.vouchers.remove(&secret_hash) else {
                return err_resp(StatusCode::NOT_FOUND, "invalid or already used bootstrap voucher");
            };
            let (ticket, exp) = sign_relay_ticket(&st.ticket_signer, pubkey, net_id, 300);
            json_resp(
                StatusCode::OK,
                &json!({ "network_id": hex_encode(&net_id), "relays": st.relays.clone(), "ticket": ticket, "exp": exp }),
            )
        }
        (&Method::POST, "/api/v1/ticket") => {
            let caller = match check_auth() {
                Ok(k) => k,
                Err(e) => return err_resp(StatusCode::UNAUTHORIZED, &e),
            };
            let v: Value = serde_json::from_slice(&body).unwrap();
            let net_id = hex_decode_32(v["network_id"].as_str().unwrap_or_default()).unwrap();
            let mut st = state.lock().unwrap();
            st.ticket_refresh_calls += 1;
            if st.force_403_not_live {
                return err_resp(StatusCode::FORBIDDEN, "caller is not a live network member");
            }
            let Some((_, net_state)) = st.networks.get(&net_id) else {
                return err_resp(StatusCode::NOT_FOUND, "unknown network");
            };
            if !net_state.is_live_member(caller, clock()) {
                return err_resp(StatusCode::FORBIDDEN, "caller is not a live network member");
            }
            let ttl = st.refresh_ticket_ttl;
            let (ticket, exp) = sign_relay_ticket(&st.ticket_signer, caller, net_id, ttl);
            json_resp(
                StatusCode::OK,
                &json!({ "network_id": hex_encode(&net_id), "relays": st.relays.clone(), "ticket": ticket, "exp": exp }),
            )
        }
        (method, p) if p.starts_with("/api/v1/net/") => {
            let Some((net_hex, action)) = p["/api/v1/net/".len()..].split_once('/') else {
                return err_resp(StatusCode::NOT_FOUND, "not found");
            };
            let Ok(net_id) = hex_decode_32(net_hex) else {
                return err_resp(StatusCode::BAD_REQUEST, "invalid network_id");
            };
            match (method, action) {
                (&Method::GET, "head") => {
                    let st = state.lock().unwrap();
                    if st.head_and_chain_503 {
                        return err_resp(StatusCode::SERVICE_UNAVAILABLE, "mirror temporarily unavailable");
                    }
                    let Some((_, net_state)) = st.networks.get(&net_id) else {
                        return err_resp(StatusCode::NOT_FOUND, "unknown network");
                    };
                    let rev = net_state.rev + st.synthetic_head_rev_bump;
                    let head_hash = hex_encode(&net_state.head_hash);
                    let etag = format!("\"{head_hash}-{rev}\"");
                    if headers
                        .get(header::IF_NONE_MATCH)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|v| v.trim() == etag)
                    {
                        return empty_resp(StatusCode::NOT_MODIFIED);
                    }
                    bytes_resp(
                        StatusCode::OK,
                        serde_json::to_vec(&json!({ "rev": rev, "head_hash": head_hash })).unwrap(),
                        &[("etag", &etag)],
                    )
                }
                (&Method::GET, "chain") => {
                    let caller = match check_auth() {
                        Ok(k) => k,
                        Err(e) => return err_resp(StatusCode::UNAUTHORIZED, &e),
                    };
                    let st = state.lock().unwrap();
                    if st.force_403_not_live {
                        return err_resp(StatusCode::FORBIDDEN, "caller is not a live network member");
                    }
                    if st.head_and_chain_503 {
                        return err_resp(StatusCode::SERVICE_UNAVAILABLE, "mirror temporarily unavailable");
                    }
                    let Some((entries, net_state)) = st.networks.get(&net_id) else {
                        return err_resp(StatusCode::NOT_FOUND, "unknown network");
                    };
                    if !net_state.is_live_member(caller, clock()) {
                        return err_resp(StatusCode::FORBIDDEN, "caller is not a live network member");
                    }
                    let (since, limit) = parse_chain_query(&query);
                    let slice: Vec<ChainEntry> =
                        entries.iter().filter(|e| e.rev >= since).take(limit).cloned().collect();
                    let has_more = slice.last().is_some_and(|last| last.rev < net_state.rev);
                    json_resp(
                        StatusCode::OK,
                        &json!({ "entries": slice, "has_more": has_more, "head_rev": net_state.rev }),
                    )
                }
                (&Method::POST, "append") => {
                    let caller = match check_auth() {
                        Ok(k) => k,
                        Err(e) => return err_resp(StatusCode::UNAUTHORIZED, &e),
                    };
                    let v: Value = serde_json::from_slice(&body).unwrap();
                    let expected_prev = v["expected_prev_hash"].as_str().unwrap_or_default();
                    let entry: ChainEntry = serde_json::from_value(v["entry"].clone()).unwrap();
                    let mut st = state.lock().unwrap();
                    let Some((entries, net_state)) = st.networks.get_mut(&net_id) else {
                        return err_resp(StatusCode::NOT_FOUND, "unknown network");
                    };
                    if !net_state.is_live_admin(caller, clock()) {
                        return err_resp(StatusCode::FORBIDDEN, "caller is not a live network admin");
                    }
                    if hex_encode(&net_state.head_hash) != expected_prev {
                        return json_resp(
                            StatusCode::CONFLICT,
                            &json!({ "head_rev": net_state.rev, "head_hash": hex_encode(&net_state.head_hash), "missing": entries, "has_more": false }),
                        );
                    }
                    match net_state.apply_entry(&entry) {
                        Ok(next) => {
                            entries.push(entry);
                            *net_state = next;
                            json_resp(
                                StatusCode::OK,
                                &json!({ "rev": net_state.rev, "head_hash": hex_encode(&net_state.head_hash) }),
                            )
                        }
                        Err(e) => err_resp(StatusCode::BAD_REQUEST, &e.to_string()),
                    }
                }
                _ => err_resp(StatusCode::NOT_FOUND, "not found"),
            }
        }
        _ => err_resp(StatusCode::NOT_FOUND, "not found"),
    }
}

// --- Self-hosted PQ TLS 1.3 iroh-relay + mirror server -----------------------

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

struct SelfHostedRelay {
    url: String,
    ca_sha256: String,
    claim_token: String,
    bootstrap_admitted: Arc<AtomicUsize>,
    member_admitted: Arc<Mutex<BTreeSet<EndpointId>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for SelfHostedRelay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl SelfHostedRelay {
    fn start(handle: &tokio::runtime::Handle) -> Self {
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
            let relay = RelayService::new(
                Handlers::default(),
                Default::default(),
                None,
                iroh_relay::KeyCache::new(1024),
                access,
                Arc::new(Metrics::default()),
            );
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

// --- Test helpers ------------------------------------------------------------

fn machine_state(s: &Session, name: &str) -> Option<String> {
    s.json(&["machine", "ls"])["machines"]
        .as_array()?
        .iter()
        .find(|m| m["name"] == name)
        .and_then(|m| m["state"].as_str())
        .map(str::to_string)
}

fn wait_connected(s: &Session, name: &str) {
    let start = std::time::Instant::now();
    while machine_state(s, name).as_deref() != Some("connected") {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "timed out waiting for {name} connected; machine ls = {}",
            s.json(&["machine", "ls"])
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn exec_stdout(s: &Session, machine: &str, argv: &[&str]) -> String {
    let mut args = vec!["exec", "--on", machine, "--"];
    args.extend_from_slice(argv);
    let res = s.json(&args);
    assert_eq!(res["code"], 0, "exec on {machine} failed: {res}");
    String::from_utf8_lossy(&STANDARD.decode(res["stdout"].as_str().unwrap()).unwrap()).into_owned()
}

fn join_via_stdin(s: &Session, invite: &str, name: &str) -> Value {
    let out = s.hc_input(&["--json", "join", "--name", name], format!("{invite}\n").as_bytes());
    assert!(out.status.success(), "hc join failed: {}\n{}", out.status, String::from_utf8_lossy(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap()
}

// --- E2E Tests ---------------------------------------------------------------

#[test]
fn hosted_login_invite_join_remote_run_access_narrowing_and_p2p_revoke_while_mirror_down() {
    let rt = TestRuntime::new();
    let ticket_signer = SecretKey::generate();
    let relay = HostedRelay::start(&rt.handle(), ticket_signer.public());
    let cloud = MockCloud::start(&rt.handle(), relay.url.clone(), ticket_signer);

    let a = Session::new();
    let b = Session::new();

    // 1. Device A logs in via hosted cloud and starts its core.
    let login = a.json(&["login", "--cloud", &cloud.url, "--name", "admin"]);
    assert_eq!(login["admin"], true);
    let _ = a.json(&["server", "status"]);
    wait_until("admin connected to mirror", || {
        let st = a.json(&["network", "status"]);
        st["joined"] == true && st["admin"] == true && st["rev"] == 0 && st["sync_state"] == "connected"
    });

    // 2. Device A creates a non-admin invite; join_token must NEVER touch the cloud.
    let inv = a.json(&["invite", "--no-admin"]);
    let invite_code = inv["token"].as_str().unwrap().to_string();
    let parsed_invite = Invite::decode(&invite_code).unwrap();
    assert!(!cloud.saw_substring(&parsed_invite.join_token), "join_token must never be sent to herdr-cloud");
    assert!(!cloud.saw_substring(&invite_code), "raw invite token must never be sent to herdr-cloud");
    let expected_hash = sha256_hex(parsed_invite.bootstrap_secret.as_deref().unwrap().as_bytes());
    assert!(cloud.saw_substring(&expected_hash), "cloud should receive SHA256(bootstrap_secret)");

    // 3. Device B joins using stdin invite path and connects both ways.
    let joined = join_via_stdin(&b, &invite_code, "worker");
    assert_eq!(joined["admin"], false);
    assert_eq!(joined["mode"], "hosted");
    let _ = b.json(&["server", "status"]);
    wait_connected(&a, "worker");
    wait_connected(&b, "admin");
    assert_eq!(relay.admitted_peer_count(), 2, "relay must admit both distinct peers with valid tickets");

    // 4. Remote terminal run + read + exec over the encrypted P2P network.
    let ran = a.json(&["run", "--on", "worker", "--", "sh", "-c", "echo hello-from-worker"]);
    let addr = ran["address"].as_str().unwrap();
    assert!(addr.starts_with("worker/"), "unexpected address: {addr}");
    assert!(common::text(&a, addr).contains("hello-from-worker"));
    assert_eq!(exec_stdout(&a, "worker", &["echo", "exec-ok"]).trim(), "exec-ok");

    // 5. Non-admin cannot revoke, but CAN unilaterally block/unblock locally.
    let (_, deny_err) = b.err(&["--json", "machine", "rm", "admin"]);
    assert_eq!(deny_err["error"]["kind"], "denied");

    let blocked = b.json(&["machine", "block", "admin"]);
    assert_eq!(blocked["blocked"], true);
    assert_eq!(machine_state(&b, "admin").as_deref(), Some("blocked"));
    let _ = b.err(&["--json", "exec", "--on", "admin", "--", "echo", "nope"]);
    wait_until("admin sees worker reject after block", || {
        !a.hc(&["--json", "exec", "--on", "worker", "--", "echo", "nope"]).status.success()
    });

    let unblocked = b.json(&["machine", "block", "admin", "--off"]);
    assert_eq!(unblocked["blocked"], false);
    wait_connected(&a, "worker");
    wait_connected(&b, "admin");
    assert_eq!(exec_stdout(&a, "worker", &["echo", "unblocked-ok"]).trim(), "unblocked-ok");

    // 6. Access narrowing: `--inbound nobody` immediately cuts A -> B and rejects new exec.
    let narrowed = a.json(&["machine", "access", "worker", "--inbound", "nobody"]);
    assert_eq!(narrowed["inbound"], "nobody");
    assert!(machine_state(&a, "worker").as_deref() != Some("connected"));
    let _ = a.err(&["--json", "exec", "--on", "worker", "--", "echo", "blocked-by-policy"]);

    // 7. Restore `--inbound everyone`, reconnect, then break mirror `/head` & `/chain` (503)
    //    while still allowing A's `/append`, and verify immediate P2P revocation push to B.
    let restored = a.json(&["machine", "access", "worker", "--inbound", "everyone"]);
    assert_eq!(restored["inbound"], "everyone");
    wait_connected(&a, "worker");
    assert_eq!(exec_stdout(&a, "worker", &["echo", "restored-ok"]).trim(), "restored-ok");

    cloud.set_head_and_chain_503(true);
    let rm = a.json(&["machine", "rm", "worker"]);
    assert_eq!(rm["removed"], "worker");
    let revoke_rev = a.json(&["network", "status"])["rev"].as_u64().unwrap();

    wait_until("worker receives P2P revocation push while mirror returns 503", || {
        let st = b.json(&["network", "status"]);
        st["sync_state"] == "removed" && st["rev"] == revoke_rev
    });
    assert!(machine_state(&b, "admin").is_none());
    let _ = a.err(&["--json", "exec", "--on", "worker", "--", "echo", "after-revoke"]);
    let _ = b.err(&["--json", "exec", "--on", "admin", "--", "echo", "after-revoke"]);
}

#[test]
fn self_hosted_claim_invite_join_run_and_revoke() {
    let rt = TestRuntime::new();
    let relay = SelfHostedRelay::start(&rt.handle());

    let a = Session::new();
    let b = Session::new();

    // 1. Device A claims the self-hosted PQ TLS relay using pinned ca_sha256.
    let created = a.json(&[
        "network",
        "new",
        "--relay",
        &relay.url,
        "--ca-sha256",
        &relay.ca_sha256,
        "--claim",
        &relay.claim_token,
        "--name",
        "box-a",
    ]);
    assert_eq!(created["claimed"], true);
    let _ = a.json(&["server", "status"]);
    wait_until("box-a connected to self-hosted mirror", || {
        let st = a.json(&["network", "status"]);
        st["joined"] == true && st["mode"] == "self_hosted" && st["sync_state"] == "connected"
    });

    // 2. Invite + join (positional arg) over pinned-CA PQ TLS relay using AdminBootstrapTicket.
    let inv = a.json(&["invite"]);
    let invite_code = inv["token"].as_str().unwrap().to_string();
    let joined = b.json(&["join", &invite_code, "--name", "box-b"]);
    assert_eq!(joined["mode"], "self_hosted");
    let _ = b.json(&["server", "status"]);
    wait_connected(&a, "box-b");
    wait_connected(&b, "box-a");
    assert!(relay.bootstrap_admitted.load(Ordering::Relaxed) >= 1, "box-b must join via AdminBootstrapTicket");
    assert_eq!(relay.member_admitted.lock().unwrap().len(), 2, "both live members must be admitted by relay");

    // 3. Remote exec over pinned-CA PQ relay.
    assert_eq!(exec_stdout(&a, "box-b", &["echo", "self-hosted-ok"]).trim(), "self-hosted-ok");

    // 4. Revoke box-b -> immediate cutoff & removal.
    let rm = a.json(&["machine", "rm", "box-b"]);
    assert_eq!(rm["removed"], "box-b");
    assert!(machine_state(&a, "box-b").is_none());
    assert!(
        !a.json(&["network", "status"])["members"].as_array().unwrap().iter().any(|m| m["name"] == "box-b"),
        "box-b should be removed from admin member list"
    );
    wait_until("box-b transitions to removed", || b.json(&["network", "status"])["sync_state"] == "removed");
    let _ = a.err(&["--json", "exec", "--on", "box-b", "--", "echo", "nope"]);
    let _ = b.err(&["--json", "exec", "--on", "box-a", "--", "echo", "nope"]);
}

#[test]
fn hosted_ticket_refresh_and_revoked_403_and_legacy_home_guidance() {
    let rt = TestRuntime::new();
    let ticket_signer = SecretKey::generate();
    let relay = HostedRelay::start(&rt.handle(), ticket_signer.public());
    let cloud = MockCloud::start(&rt.handle(), relay.url.clone(), ticket_signer);
    cloud.set_first_login_ttl(6);
    cloud.set_refresh_ticket_ttl(3600);

    let a = Session::new();
    let login = a.json(&["login", "--cloud", &cloud.url, "--name", "admin"]);
    let initial_exp = login["ticket_exp"].as_u64().unwrap();

    // Starting core triggers immediate ticket refresh since initial_exp is within lead window.
    let _ = a.json(&["server", "status"]);
    wait_until_for("automatic ticket refresh via POST /api/v1/ticket", Duration::from_secs(10), || {
        cloud.ticket_refresh_calls() >= 1 && a.json(&["network", "status"])["sync_state"] == "connected"
    });
    let st = a.json(&["network", "status"]);
    let refreshed_exp = st["ticket_exp"].as_u64().unwrap();
    assert!(refreshed_exp > initial_exp + 1800, "ticket_exp should advance: {initial_exp} -> {refreshed_exp}");

    // Flip mock cloud `/ticket` & `/chain` to 403 "caller is not a live network member"
    // and reload -> core transitions cleanly to `removed` without crashing.
    cloud.set_force_403_not_live(true, 1);
    let mut conn = a.connect();
    let _ = conn.call(1, "network.reload", json!({}));
    wait_until("device reports removed on 403 NotLiveMember", || {
        a.json(&["network", "status"])["sync_state"] == "removed"
    });
    assert!(cloud.ticket_refresh_calls() >= 2, "reload should have hit /ticket and received 403");
    assert!(a.json(&["server", "status"])["pid"].as_u64().is_some());

    // Separate isolated session with legacy `home-member.json` and no `network.json`.
    let legacy = Session::new();
    let state_dir = legacy.root.join("state/herdr-core/test");
    std::fs::create_dir_all(&state_dir).unwrap();
    let legacy_file = state_dir.join("home-member.json");
    let legacy_bytes = br#"{"legacy":"do-not-touch"}"#;
    std::fs::write(&legacy_file, legacy_bytes).unwrap();

    let offline = legacy.json(&["network", "status"]);
    assert_eq!(offline["joined"], false);
    assert_eq!(offline["legacy_home_present"], true);
    let _ = legacy.json(&["server", "status"]);
    let online = legacy.json(&["network", "status"]);
    assert_eq!(online["joined"], false);
    assert_eq!(online["legacy_home_present"], true);
    assert_eq!(std::fs::read(&legacy_file).unwrap(), legacy_bytes, "home-member.json must not be modified or deleted");
}

#[test]
fn invited_admin_hosted_relogin_succeeds() {
    let rt = TestRuntime::new();
    let ticket_signer = SecretKey::generate();
    let relay = HostedRelay::start(&rt.handle(), ticket_signer.public());
    let cloud = MockCloud::start(&rt.handle(), relay.url.clone(), ticket_signer);

    let a = Session::new();
    let b = Session::new();

    let login_a = a.json(&["login", "--cloud", &cloud.url, "--name", "founder"]);
    assert_eq!(login_a["admin"], true);
    let _ = a.json(&["server", "status"]);
    wait_until("founder connected", || a.json(&["network", "status"])["sync_state"] == "connected");

    // Invite device B as an admin (non-founder).
    let inv = a.json(&["invite", "--admin"]);
    let joined_b = join_via_stdin(&b, inv["token"].as_str().unwrap(), "admin-b");
    assert_eq!(joined_b["admin"], true);
    let _ = b.json(&["server", "status"]);
    wait_connected(&a, "admin-b");
    wait_connected(&b, "founder");

    // Invited (non-founder) admin runs `hc login` to re-attach (must send genesis: None).
    let relogin_b = b.json(&["login", "--cloud", &cloud.url, "--name", "admin-b"]);
    assert_eq!(relogin_b["admin"], true);
    assert_eq!(relogin_b["network_id"], login_a["network_id"]);
    assert_eq!(relogin_b["own_key"], joined_b["key"]);

    // Founding admin can also re-login cleanly without hitting genesis conflicts.
    let relogin_a = a.json(&["login", "--cloud", &cloud.url, "--name", "founder"]);
    assert_eq!(relogin_a["admin"], true);
    assert_eq!(relogin_a["network_id"], login_a["network_id"]);

    wait_connected(&b, "founder");
    assert_eq!(exec_stdout(&b, "founder", &["echo", "relogin-ok"]).trim(), "relogin-ok");
}

#[test]
fn ticket_refresh_reload_preserves_pending_invites() {
    let rt = TestRuntime::new();
    let ticket_signer = SecretKey::generate();
    let relay = HostedRelay::start(&rt.handle(), ticket_signer.public());
    let cloud = MockCloud::start(&rt.handle(), relay.url.clone(), ticket_signer);
    cloud.set_first_login_ttl(120);
    cloud.set_refresh_ticket_ttl(120);

    let a = Session::new();
    let b = Session::new();

    let _ = a.json(&["login", "--cloud", &cloud.url, "--name", "admin"]);
    let _ = a.json(&["server", "status"]);
    wait_until("admin connected after initial refresh", || {
        cloud.ticket_refresh_calls() >= 1 && a.json(&["network", "status"])["sync_state"] == "connected"
    });
    let exp_before = a.json(&["network", "status"])["ticket_exp"].as_u64().unwrap();

    // Create a pending invite before reload.
    let inv = a.json(&["invite", "--no-admin"]);
    let inv_id = inv["id"].as_str().unwrap().to_string();
    let invite_code = inv["token"].as_str().unwrap().to_string();
    let listed_before = a.json(&["invite", "--list"]);
    assert!(
        listed_before["invites"].as_array().unwrap().iter().any(|i| i["id"] == inv_id),
        "invite should be listed before reload: {listed_before}"
    );

    // Trigger a reload that fetches a refreshed ticket and rebuilds Network + Endpoint.
    cloud.set_refresh_ticket_ttl(7200);
    let mut conn = a.connect();
    let _ = conn.call(1, "network.reload", json!({}));
    wait_until_for("admin reloaded with refreshed ticket", Duration::from_secs(10), || {
        let st = a.json(&["network", "status"]);
        cloud.ticket_refresh_calls() >= 2
            && st["sync_state"] == "connected"
            && st["ticket_exp"].as_u64().unwrap_or(0) > exp_before + 3600
    });

    // Pending invite must survive the reload and remain redeemable by Device B.
    let listed_after = a.json(&["invite", "--list"]);
    assert!(
        listed_after["invites"].as_array().unwrap().iter().any(|i| i["id"] == inv_id),
        "invite must be preserved across reload: {listed_after}"
    );
    let joined = join_via_stdin(&b, &invite_code, "late-joiner");
    assert_eq!(joined["admin"], false);
    let _ = b.json(&["server", "status"]);
    wait_connected(&a, "late-joiner");
    assert_eq!(exec_stdout(&a, "late-joiner", &["echo", "survived-reload"]).trim(), "survived-reload");
}

#[test]
fn self_hosted_relay_migration_with_claim_moves_live_peers() {
    let rt = TestRuntime::new();
    let relay1 = SelfHostedRelay::start(&rt.handle());
    let relay2 = SelfHostedRelay::start(&rt.handle());

    let a = Session::new();
    let b = Session::new();

    // 1. Provision self-hosted network on relay1 and join box-b.
    let created = a.json(&[
        "network",
        "new",
        "--relay",
        &relay1.url,
        "--ca-sha256",
        &relay1.ca_sha256,
        "--claim",
        &relay1.claim_token,
        "--name",
        "box-a",
    ]);
    assert_eq!(created["claimed"], true);
    let _ = a.json(&["server", "status"]);
    wait_until("box-a connected to relay1", || a.json(&["network", "status"])["sync_state"] == "connected");

    let inv = a.json(&["invite"]);
    let _ = b.json(&["join", inv["token"].as_str().unwrap(), "--name", "box-b"]);
    let _ = b.json(&["server", "status"]);
    wait_connected(&a, "box-b");
    wait_connected(&b, "box-a");
    assert_eq!(exec_stdout(&a, "box-b", &["echo", "before-move"]).trim(), "before-move");

    // 2. Moving to an unclaimed relay2 without --claim must fail cleanly without bricking.
    let (_, missing_claim_err) =
        a.err(&["--json", "network", "relays", "--set", &relay2.url, "--ca-sha256", &relay2.ca_sha256]);
    assert!(
        missing_claim_err["error"]["message"].as_str().unwrap_or_default().contains("--claim"),
        "expected --claim guidance, got: {missing_claim_err}"
    );
    assert_eq!(a.json(&["network", "status"])["relays"][0], relay1.url);

    // 3. Migrate with --claim -> claims & seeds relay2, commits SetRelays, moves both peers.
    let moved = a.json(&[
        "network",
        "relays",
        "--set",
        &relay2.url,
        "--ca-sha256",
        &relay2.ca_sha256,
        "--claim",
        &relay2.claim_token,
    ]);
    assert_eq!(moved["relays"][0]["url"], relay2.url);

    wait_until_for("box-a moved to relay2", Duration::from_secs(15), || {
        let st = a.json(&["network", "status"]);
        st["sync_state"] == "connected" && st["relays"][0] == relay2.url
    });
    wait_until_for("box-b moved to relay2 via P2P SetRelays", Duration::from_secs(15), || {
        let st = b.json(&["network", "status"]);
        st["sync_state"] == "connected" && st["relays"][0] == relay2.url
    });
    wait_until_for("both live peers admitted by relay2", Duration::from_secs(15), || {
        relay2.member_admitted.lock().unwrap().len() == 2
    });
    wait_connected(&a, "box-b");
    assert_eq!(exec_stdout(&a, "box-b", &["echo", "after-move"]).trim(), "after-move");
}

#[test]
fn invite_hidden_decoupled_from_ttl_and_rejects_nobody_off() {
    let rt = TestRuntime::new();
    let relay = SelfHostedRelay::start(&rt.handle());
    let a = Session::new();
    let b = Session::new();
    let c = Session::new();

    let _ = a.json(&[
        "network",
        "new",
        "--relay",
        &relay.url,
        "--ca-sha256",
        &relay.ca_sha256,
        "--claim",
        &relay.claim_token,
        "--name",
        "admin",
    ]);
    let _ = a.json(&["server", "status"]);
    wait_until("admin connected", || a.json(&["network", "status"])["sync_state"] == "connected");

    // Nonsensical dead-end policy must be rejected on invite.
    let (_, bad_inv) = a.err(&["--json", "invite", "--inbound", "nobody", "--outbound", "off"]);
    assert_eq!(bad_inv["error"]["kind"], "invalid_params");

    // --ttl alone sets expiry without hiding the machine (temporary == false).
    let ttl_inv = a.json(&["invite", "--ttl", "2h"]);
    let _ = b.json(&["join", ttl_inv["token"].as_str().unwrap(), "--name", "expiring"]);
    wait_connected(&a, "expiring");
    let expiring = a.json(&["machine", "ls"])["machines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == "expiring")
        .cloned()
        .expect("expiring listed");
    assert_eq!(expiring["temporary"], false, "ttl must not hide machine: {expiring}");
    assert!(expiring["expires_at"].as_u64().is_some());

    // --hidden without --ttl hides the joined machine on the inviter's core without setting expiry.
    let hidden_inv = a.json(&["invite", "--outbound", "off", "--hidden"]);
    let _ = c.json(&["join", hidden_inv["token"].as_str().unwrap(), "--name", "hidden-box"]);
    wait_connected(&a, "hidden-box");
    let hidden = a.json(&["machine", "ls"])["machines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == "hidden-box")
        .cloned()
        .expect("hidden-box listed");
    assert_eq!(hidden["temporary"], true, "--hidden must hide machine: {hidden}");
    assert!(hidden["expires_at"].is_null(), "--hidden alone must not set expiry: {hidden}");

    // Nonsensical dead-end policy must also be rejected on machine access.
    let (_, bad_acc) = a.err(&["--json", "machine", "access", "expiring", "--inbound", "nobody", "--outbound", "off"]);
    assert_eq!(bad_acc["error"]["kind"], "invalid_params");
}

#[test]
fn multi_relay_persists_peer_home_relay_and_recovers_from_stale_hint() {
    let rt = TestRuntime::new();
    let ticket_signer = SecretKey::generate();
    let relay1 = HostedRelay::start(&rt.handle(), ticket_signer.public());
    let relay2 = HostedRelay::start(&rt.handle(), ticket_signer.public());
    let (url1, url2) = (relay1.url.clone(), relay2.url.clone());
    let cloud = MockCloud::start_multi(&rt.handle(), vec![url1.clone(), url2.clone()], ticket_signer);
    let mut r1 = Some(relay1);
    let mut r2 = Some(relay2);

    let a = Session::new();
    let b = Session::new();

    let login = a.json(&["login", "--cloud", &cloud.url, "--name", "box-a"]);
    let a_key = login["own_key"].as_str().unwrap().to_string();
    let _ = a.json(&["server", "status"]);
    wait_until("box-a connected", || a.json(&["network", "status"])["sync_state"] == "connected");

    // Invite box-b as outbound=off so it cannot dial box-a back; box-a must dial it directly
    // and rely on its own relay fallback + box-b's re-home announcement.
    let inv = a.json(&["invite", "--outbound", "off"]);
    let _ = join_via_stdin(&b, inv["token"].as_str().unwrap(), "box-b");
    wait_connected(&a, "box-b");
    let b_key = b.json(&["network", "status"])["own_key"].as_str().unwrap().to_string();
    assert_eq!(exec_stdout(&a, "box-b", &["echo", "initial-ok"]).trim(), "initial-ok");

    let a_state = a.root.join("state/herdr-core/test");
    let b_state = b.root.join("state/herdr-core/test");
    let a_relays_path = a_state.join("network-peer-relays.json");
    let b_relays_path = b_state.join("network-peer-relays.json");
    let read_peer_relay = |path: &std::path::Path, key: &str| -> Option<String> {
        let raw = std::fs::read_to_string(path).ok()?;
        let val: Value = serde_json::from_str(&raw).ok()?;
        val.get(key)?.as_str().map(String::from)
    };
    wait_until_for("box-a persisted box-b home relay", Duration::from_secs(15), || {
        read_peer_relay(&a_relays_path, &b_key).is_some()
    });
    let initial_b_relay = read_peer_relay(&a_relays_path, &b_key).unwrap();
    let initial_b_norm = initial_b_relay.trim_end_matches('/');
    assert!(
        initial_b_norm == url1.trim_end_matches('/') || initial_b_norm == url2.trim_end_matches('/'),
        "unexpected persisted relay {initial_b_relay} (relays: {url1}, {url2})"
    );
    wait_until_for("box-b persisted box-a home relay", Duration::from_secs(15), || {
        read_peer_relay(&b_relays_path, &a_key).is_some()
    });

    // Drop whichever relay box-b was using so box-b fails over and announces its new home relay.
    let surviving = if initial_b_norm == url1.trim_end_matches('/') {
        drop(r1.take());
        url2
    } else {
        drop(r2.take());
        url1
    };
    wait_until_for("box-a learned box-b new home relay after failover", Duration::from_secs(15), || {
        read_peer_relay(&a_relays_path, &b_key)
            .is_some_and(|r| r.trim_end_matches('/') == surviving.trim_end_matches('/'))
    });

    // Now restart box-a with a stale dead peer_relay and no direct IP hints.
    // Because box-b is outbound=off, box-a must recover via its own relay fallback.
    let _ = a.json(&["server", "stop"]);
    let mut a_relays: Value = serde_json::from_str(&std::fs::read_to_string(&a_relays_path).unwrap()).unwrap();
    a_relays[&b_key] = Value::String(initial_b_relay);
    std::fs::write(&a_relays_path, serde_json::to_vec_pretty(&a_relays).unwrap()).unwrap();
    let _ = std::fs::remove_file(a_state.join("network-hints.json"));
    let _ = a.json(&["server", "status"]);

    wait_connected(&a, "box-b");
    assert_eq!(exec_stdout(&a, "box-b", &["echo", "failover-ok"]).trim(), "failover-ok");
    wait_until_for("box-a refreshed stale peer_relay to surviving relay", Duration::from_secs(15), || {
        read_peer_relay(&a_relays_path, &b_key)
            .is_some_and(|r| r.trim_end_matches('/') == surviving.trim_end_matches('/'))
    });
}
