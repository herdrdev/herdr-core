use super::api::{ApiRequest, Vouchers, chain_page, conflict};
use super::{TICKET_DOMAIN, bytes_resp, empty_resp, err_resp, json_resp, random_hex, serve_relay_conn, sha256_hex};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use herdr_core::network::chain::{
    ChainEntry, HybridSignature, Identity, LoginClaim, NetworkState, Op, clock, hex_decode_32, hex_encode,
};
use hyper::body::Incoming;
use hyper::{Method, Request, Response, StatusCode, header};
use hyper_util::rt::{TokioIo, TokioTimer};
use iroh::{EndpointId, SecretKey, Signature};
use iroh_relay::http::ProtocolVersion;
use iroh_relay::server::RelayUrls;
use iroh_relay::server::http_server::{BytesBody, RelayService};
use iroh_relay::server::streams::MaybeTlsStream;
use iroh_relay::server::{Access, AccessControl, ClientRequest, ConnectionId, Metrics};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;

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

#[derive(Debug)]
struct HostedRelayAccess {
    verifier: EndpointId,
    admitted_peers: Arc<Mutex<BTreeMap<EndpointId, String>>>,
}

impl AccessControl for HostedRelayAccess {
    async fn on_connect(&self, req: &ClientRequest) -> Access {
        let token = req.auth_token();
        let Some(token) = token.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
            return Access::Deny { reason: Some("missing relay ticket".into()) };
        };
        match verify_relay_ticket(token, req.endpoint_id(), &self.verifier, clock()) {
            Ok(()) => {
                self.admitted_peers.lock().unwrap().insert(req.endpoint_id(), sha256_hex(token.as_bytes()));
                Access::Allow
            }
            Err(reason) => Access::Deny { reason: Some(reason) },
        }
    }

    fn on_disconnect(&self, _: EndpointId, _: ConnectionId) {}
}

pub(super) struct HostedRelay {
    pub(super) url: String,
    admitted_peers: Arc<Mutex<BTreeMap<EndpointId, String>>>,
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
    pub(super) fn start(handle: &tokio::runtime::Handle, verifier: EndpointId) -> Self {
        let admitted_peers = Arc::new(Mutex::new(BTreeMap::new()));
        let access = Arc::new(HostedRelayAccess { verifier, admitted_peers: admitted_peers.clone() });
        let (addr, relay, task) = handle.block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let relay_urls = RelayUrls::new([format!("http://{addr}").parse().unwrap()]).unwrap();
            let relay = RelayService::builder()
                .key_cache(iroh_relay::KeyCache::new(1024))
                .access(access)
                .metrics(Arc::new(Metrics::default()))
                .relay_urls(relay_urls)
                .min_protocol_version(ProtocolVersion::V3)
                .build()
                .unwrap();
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

    pub(super) fn admitted_peer_count(&self) -> usize {
        self.admitted_peers.lock().unwrap().len()
    }
}

#[test]
fn relay_redial_uses_the_renewed_ticket() {
    use iroh::{Endpoint, RelayConfig, RelayMap, RelayMode, RelayUrl, endpoint::presets};

    let rt = super::TestRuntime::new();
    let signer = SecretKey::generate();
    let relay = HostedRelay::start(&rt.handle(), signer.public());
    let url: RelayUrl = relay.url.parse().unwrap();
    let key = SecretKey::generate();
    let id = key.public();
    let ticket = |ttl| sign_relay_ticket(&signer, id, [1; 32], ttl).0;
    let config = RelayConfig::from(url.clone()).with_auth_token(ticket(3600));
    let endpoint = rt.handle().block_on(async {
        let endpoint = Endpoint::builder(presets::Minimal)
            .crypto_provider(super::pq_provider())
            .secret_key(key)
            .clear_ip_transports()
            .relay_mode(RelayMode::Custom(RelayMap::from_iter([config])))
            .bind()
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), endpoint.online()).await.unwrap();
        endpoint
    });

    let renewed = ticket(7200);
    let expected = sha256_hex(renewed.as_bytes());
    let config = RelayConfig::from(url.clone()).with_auth_token(renewed);
    rt.handle().block_on(endpoint.insert_relay(url, Arc::new(config)));
    relay.admitted_peers.lock().unwrap().clear();
    super::wait_until("relay disconnect", || relay.relay.clients().disconnect(id, None));
    super::wait_until("relay redial", || relay.admitted_peer_count() == 1);
    assert_eq!(relay.admitted_peers.lock().unwrap().get(&id), Some(&expected));
    rt.handle().block_on(endpoint.close());
}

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
    vouchers: Vouchers,
    observed_requests: Vec<String>,
    nonces: BTreeSet<String>,
    first_login_ttl: u64,
    refresh_ticket_ttl: u64,
    ticket_refresh_calls: usize,
    ticket_names: BTreeMap<EndpointId, String>,
    head_and_chain_503: bool,
    force_403_not_live: bool,
    cut_relay: bool,
    demote_on_append: Option<Identity>,
    drop_append_reply: bool,
    hold_login: bool,
    login_conflict: bool,
    synthetic_head_rev_bump: u64,
}

pub(super) struct MockCloud {
    pub(super) url: String,
    state: Arc<Mutex<CloudState>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for MockCloud {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MockCloud {
    pub(super) fn start(handle: &tokio::runtime::Handle, relay_url: String, ticket_signer: SecretKey) -> Self {
        Self::start_multi(handle, vec![relay_url], ticket_signer)
    }

    pub(super) fn start_multi(handle: &tokio::runtime::Handle, relays: Vec<String>, ticket_signer: SecretKey) -> Self {
        let state = Arc::new(Mutex::new(CloudState {
            relays,
            ticket_signer,
            networks: BTreeMap::new(),
            pending_logins: BTreeMap::new(),
            vouchers: Vouchers::default(),
            observed_requests: Vec::new(),
            nonces: BTreeSet::new(),
            first_login_ttl: 3600,
            refresh_ticket_ttl: 3600,
            ticket_refresh_calls: 0,
            ticket_names: BTreeMap::new(),
            head_and_chain_503: false,
            force_403_not_live: false,
            cut_relay: false,
            demote_on_append: None,
            drop_append_reply: false,
            hold_login: false,
            login_conflict: false,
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
                            async move {
                                let append = req.uri().path().ends_with("/append");
                                let response = handle_cloud_req(req, state.clone()).await;
                                if append
                                    && response.status().is_success()
                                    && std::mem::take(&mut state.lock().unwrap().drop_append_reply)
                                {
                                    return Err(std::io::Error::other("lost append reply"));
                                }
                                Ok(response)
                            }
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

    pub(super) fn stop(&self) {
        self.task.abort();
    }

    pub(super) fn demote_on_next_append(&self, admin: Identity) {
        self.state.lock().unwrap().demote_on_append = Some(admin);
    }

    pub(super) fn drop_next_append_reply(&self) {
        self.state.lock().unwrap().drop_append_reply = true;
    }

    pub(super) fn self_revoked(&self, key: &str) -> bool {
        self.state.lock().unwrap().networks.values().any(|(entries, state)| {
            let last = entries.last().unwrap();
            last.signer.to_string() == key && state.revoked.contains_key(&last.signer)
        })
    }

    pub(super) fn saw_substring(&self, needle: &str) -> bool {
        self.state.lock().unwrap().observed_requests.iter().any(|entry| entry.contains(needle))
    }

    pub(super) fn set_head_and_chain_503(&self, down: bool) {
        self.state.lock().unwrap().head_and_chain_503 = down;
    }

    pub(super) fn set_first_login_ttl(&self, ttl: u64) {
        self.state.lock().unwrap().first_login_ttl = ttl;
    }

    pub(super) fn set_refresh_ticket_ttl(&self, ttl: u64) {
        self.state.lock().unwrap().refresh_ticket_ttl = ttl;
    }

    pub(super) fn cut_relay(&self, cut: bool) {
        self.state.lock().unwrap().cut_relay = cut;
    }

    pub(super) fn hold_login(&self, hold: bool) {
        self.state.lock().unwrap().hold_login = hold;
    }

    pub(super) fn set_login_conflict(&self) {
        self.state.lock().unwrap().login_conflict = true;
    }

    pub(super) fn ticket_refresh_calls(&self) -> usize {
        self.state.lock().unwrap().ticket_refresh_calls
    }

    pub(super) fn ticket_name(&self, key: &str) -> Option<String> {
        let id: EndpointId = key.parse().unwrap();
        self.state.lock().unwrap().ticket_names.get(&id).cloned()
    }

    pub(super) fn set_force_403_not_live(&self, on: bool, bump_head_rev: u64) {
        let mut st = self.state.lock().unwrap();
        st.force_403_not_live = on;
        st.synthetic_head_rev_bump = bump_head_rev;
    }
}

async fn handle_cloud_req(req: Request<Incoming>, state: Arc<Mutex<CloudState>>) -> Response<BytesBody> {
    let req = ApiRequest::read(req).await;
    state.lock().unwrap().observed_requests.push(format!(
        "{} {}?{} {}",
        req.method,
        req.path,
        req.query,
        String::from_utf8_lossy(&req.body)
    ));
    let caller_in = |net_id: [u8; 32]| {
        let mut guard = state.lock().unwrap();
        let st = &mut *guard;
        let (_, net_state) =
            st.networks.get(&net_id).ok_or_else(|| (StatusCode::NOT_FOUND, "unknown network".to_string()))?;
        req.caller(&mut st.nonces, |key| net_state.identity(key))
    };

    match (&req.method, req.path.as_str()) {
        (&Method::POST, "/api/v1/login/challenge") => {
            json_resp(StatusCode::OK, &json!({ "challenge": random_hex::<16>() }))
        }
        (&Method::POST, "/api/v1/login/start") => {
            let v = req.json();
            let device = req.device();
            let key = device.key;
            let field = |name: &str| v[name].as_str().unwrap_or_default();
            let claim = LoginClaim {
                challenge: field("challenge"),
                hostname: field("hostname"),
                session: field("session"),
                name: field("name"),
                binding_hash: field("binding"),
                network_id: field("network_id"),
            };
            let signature: HybridSignature = serde_json::from_value(v["signature"].clone()).unwrap();
            if claim.verify(&device, &signature).is_err() {
                return err_resp(StatusCode::UNAUTHORIZED, "invalid login signature");
            }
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
                    "interval": 1, "expires_in": 60,
                }),
            )
        }
        (&Method::POST, "/api/v1/login/poll") => {
            let v = req.json();
            let mut st = state.lock().unwrap();
            if st.login_conflict {
                return err_resp(StatusCode::CONFLICT, "account already has a network");
            }
            if st.hold_login {
                return json_resp(StatusCode::OK, &json!({ "status": "pending" }));
            }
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
            let v = req.json();
            let net_id = hex_decode_32(v["network_id"].as_str().unwrap_or_default()).unwrap();
            let caller = match caller_in(net_id) {
                Ok(caller) => caller,
                Err((status, why)) => return err_resp(status, &why),
            };
            let mut st = state.lock().unwrap();
            let Some((_, net_state)) = st.networks.get(&net_id) else {
                return err_resp(StatusCode::NOT_FOUND, "unknown network");
            };
            if !net_state.is_live_admin(caller, clock()) {
                return err_resp(StatusCode::FORBIDDEN, "caller is not a live network admin");
            }
            let expires_at = st.vouchers.register(net_id, v["secret_hash"].as_str().unwrap());
            json_resp(StatusCode::OK, &json!({ "expires_at": expires_at * 1000 }))
        }
        (&Method::POST, "/api/v1/bootstrap/ticket") => {
            let device = req.device();
            let mut st = state.lock().unwrap();
            if let Err((status, why)) = req.caller(&mut st.nonces, |_| Some(device.clone())) {
                return err_resp(status, &why);
            }
            let v = req.json();
            let Some((net_id, expires_at)) = st.vouchers.redeem(v["bootstrap_secret"].as_str().unwrap(), &device)
            else {
                return err_resp(StatusCode::NOT_FOUND, "invalid or already used bootstrap voucher");
            };
            let (ticket, exp) = sign_relay_ticket(&st.ticket_signer, device.key, net_id, expires_at - clock());
            json_resp(
                StatusCode::OK,
                &json!({ "network_id": hex_encode(&net_id), "relays": st.relays.clone(), "ticket": ticket, "exp": exp }),
            )
        }
        (&Method::POST, "/api/v1/ticket") => {
            let v = req.json();
            let net_id = hex_decode_32(v["network_id"].as_str().unwrap_or_default()).unwrap();
            let caller = match caller_in(net_id) {
                Ok(caller) => caller,
                Err((status, why)) => return err_resp(status, &why),
            };
            let mut st = state.lock().unwrap();
            st.ticket_refresh_calls += 1;
            if st.cut_relay {
                return err_resp(StatusCode::FORBIDDEN, "relay access cut by account owner");
            }
            if let Some(name) = v.get("name").and_then(Value::as_str) {
                st.ticket_names.insert(caller, name.to_string());
            }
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
                    if req
                        .headers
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
                    let caller = match caller_in(net_id) {
                        Ok(caller) => caller,
                        Err((status, why)) => return err_resp(status, &why),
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
                    if !net_state.members.contains_key(&caller) && !net_state.revoked.contains_key(&caller) {
                        return err_resp(StatusCode::FORBIDDEN, "caller is not a live network member");
                    }
                    chain_page(entries, &req.query)
                }
                (&Method::POST, "append") => {
                    let caller = match caller_in(net_id) {
                        Ok(caller) => caller,
                        Err((status, why)) => return err_resp(status, &why),
                    };
                    let v = req.json();
                    let expected_prev = v["expected_prev_hash"].as_str().unwrap_or_default();
                    let entry: ChainEntry = serde_json::from_value(v["entry"].clone()).unwrap();
                    let mut st = state.lock().unwrap();
                    let demote = st.demote_on_append.take();
                    let Some((entries, net_state)) = st.networks.get_mut(&net_id) else {
                        return err_resp(StatusCode::NOT_FOUND, "unknown network");
                    };
                    if let Some(admin) = demote {
                        let op = Op::SetAdmin { target: caller, admin: false };
                        let change = ChainEntry::sign_next(net_state, &op, &admin).unwrap();
                        *net_state = net_state.apply_on_server(&change).unwrap().state;
                        entries.push(change);
                    }
                    if !net_state.is_live_admin(caller, clock()) {
                        return err_resp(StatusCode::FORBIDDEN, "caller is not a live network admin");
                    }
                    if hex_encode(&net_state.head_hash) != expected_prev {
                        return conflict(entries, net_state);
                    }
                    match net_state.apply_on_server(&entry) {
                        Ok(next) => {
                            entries.push(entry);
                            *net_state = next.state;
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
