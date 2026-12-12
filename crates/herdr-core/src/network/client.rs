use super::chain::{ChainEntry, clock, hex_decode_32, hex_encode};
use super::net;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::Bytes;
use hyper::{Method, Request, StatusCode, Uri};
use hyper_util::rt::TokioIo;
use iroh::SecretKey;
use rustls::pki_types::ServerName;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;

const API_AUTH_DOMAIN: &str = "herdr-api/1\0";
const BOOTSTRAP_POP_DOMAIN: &str = "herdr-api/1 bootstrap\0";
const MIRROR_AUTH_DOMAIN: &[u8] = b"herdr-mirror/1 auth\0";

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RESPONSE_BYTES: usize = 256 * 1024;
const MAX_CHAIN_RESPONSE_BYTES: usize = 5 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClientError {
    Unauthorized(String),
    NotLiveMember(String),
    Cut(String),
    Conflict(String),
    PlanLimit(String),
    NotFound(String),
    RateLimited { retry_after: Option<u64>, message: String },
    Status(u16, String),
    Transport(String),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unauthorized(msg)
            | Self::NotLiveMember(msg)
            | Self::Cut(msg)
            | Self::Conflict(msg)
            | Self::PlanLimit(msg)
            | Self::NotFound(msg)
            | Self::Transport(msg) => f.write_str(msg),
            Self::RateLimited { message, .. } => f.write_str(message),
            Self::Status(code, msg) => write!(f, "HTTP {code}: {msg}"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<ClientError> for io::Error {
    fn from(err: ClientError) -> Self {
        io::Error::other(err)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CloudAuthHeaders {
    pub key: String,
    pub ts: String,
    pub nonce: String,
    pub sig: String,
}

fn transport(msg: impl Into<String>) -> ClientError {
    ClientError::Transport(msg.into())
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex_encode(&Sha256::digest(bytes))
}

pub(crate) fn fresh_nonce() -> String {
    let mut raw = [0u8; 24];
    aws_lc_rs::rand::fill(&mut raw).expect("system CSPRNG");
    URL_SAFE_NO_PAD.encode(raw)
}

pub(crate) fn sign_cloud_request(key: &SecretKey, action: &str, body: &[u8], ts: u64, nonce: &str) -> CloudAuthHeaders {
    let body_hash = sha256_hex(body);
    let msg = format!("{API_AUTH_DOMAIN}{action}\n{body_hash}\n{ts}\n{nonce}");
    let sig = hex_encode(&key.sign(msg.as_bytes()).to_bytes());
    CloudAuthHeaders { key: hex_encode(key.public().as_bytes()), ts: ts.to_string(), nonce: nonce.to_string(), sig }
}

pub(crate) fn sign_bootstrap_pop(key: &SecretKey, bootstrap_secret: &str) -> String {
    // Cloud hashes the UTF-8 bytes of bootstrap_secret (not hex-decoded).
    let secret_hash = sha256_hex(bootstrap_secret.as_bytes());
    let msg = format!("{BOOTSTRAP_POP_DOMAIN}{secret_hash}\n{}", key.public());
    hex_encode(&key.sign(msg.as_bytes()).to_bytes())
}

pub(crate) fn sign_login_v2(
    key: &SecretKey,
    challenge: &str,
    hostname: &str,
    session: &str,
    name: &str,
    binding_hash: &str,
    network_id: &str,
) -> String {
    let pubkey = key.public();
    let msg = format!(
        "herdr-cloud login v2\n{challenge}\n{pubkey}\n{hostname}\n{session}\n{name}\n{binding_hash}\n{network_id}"
    );
    hex_encode(&key.sign(msg.as_bytes()).to_bytes())
}

pub(crate) fn sign_self_hosted_auth(key: &SecretKey, network_id: [u8; 32], challenge: &str) -> String {
    let mut msg = Vec::with_capacity(MIRROR_AUTH_DOMAIN.len() + 32 + challenge.len());
    msg.extend_from_slice(MIRROR_AUTH_DOMAIN);
    msg.extend_from_slice(&network_id);
    msg.extend_from_slice(challenge.as_bytes());
    URL_SAFE_NO_PAD.encode(key.sign(&msg).to_bytes())
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct LoginStartRequest {
    pub key: String,
    pub challenge: String,
    pub signature: String,
    pub hostname: String,
    pub session: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub binding: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub genesis: Option<ChainEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct LoginStartResponse {
    pub user_code: String,
    pub device_code: String,
    pub url: String,
    pub fingerprint: String,
    pub interval: u64,
    pub expires_in: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum LoginPollResponse {
    Pending,
    Denied,
    Expired,
    Approved { network_id: String, relays: Vec<String>, ticket: String, exp: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HeadPoll {
    NotModified,
    Changed { rev: u64, head_hash: String, etag: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct ChainPage {
    pub entries: Vec<ChainEntry>,
    pub has_more: bool,
    pub head_rev: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct AppendCommitted {
    pub rev: u64,
    pub head_hash: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AppendOutcome {
    Committed { rev: u64, head_hash: String },
    Conflict { head_rev: u64, head_hash: String, missing: Vec<ChainEntry>, has_more: bool },
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct BootstrapTicketResponse {
    pub network_id: String,
    pub relays: Vec<String>,
    pub ticket: String,
    pub exp: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct MemberTicketResponse {
    #[serde(default)]
    pub network_id: String,
    pub relays: Vec<String>,
    pub ticket: String,
    pub exp: u64,
}

#[derive(Clone, Debug)]
struct BaseUrl {
    https: bool,
    connect_host: String,
    port: u16,
    host_header: String,
    path_prefix: String,
    server_name: Option<ServerName<'static>>,
}

impl BaseUrl {
    fn parse(raw: &str) -> Result<Self, ClientError> {
        if raw.is_empty() || raw.bytes().any(|b| b.is_ascii_whitespace() || b.is_ascii_control()) {
            return Err(transport(format!("invalid URL: {raw}")));
        }
        if raw.contains('#') {
            return Err(transport("base URL must not contain a fragment"));
        }
        let uri: Uri = raw.parse().map_err(|_| transport(format!("invalid URL: {raw}")))?;
        if uri.query().is_some() {
            return Err(transport("base URL must not contain a query string"));
        }
        let https = match uri.scheme_str() {
            Some(s) if s.eq_ignore_ascii_case("https") => true,
            Some(s) if s.eq_ignore_ascii_case("http") => false,
            _ => return Err(transport("URL must use https:// (or http:// for loopback)")),
        };
        let authority = uri.authority().ok_or_else(|| transport("URL missing host"))?;
        if authority.as_str().contains('@') {
            return Err(transport("URL must not contain credentials"));
        }
        let raw_host = authority.host();
        if raw_host.is_empty() {
            return Err(transport("URL missing host"));
        }
        let bare_host = raw_host.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(raw_host);
        let resolved_v6 = net::resolve_ipv6_alias(bare_host);
        let connect_host = resolved_v6.map_or_else(|| bare_host.to_string(), |ip| ip.to_string());
        let is_loopback = resolved_v6.is_some_and(|ip| ip.is_loopback())
            || bare_host.trim_end_matches('.').eq_ignore_ascii_case("localhost")
            || bare_host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
        if !https && !is_loopback {
            return Err(transport("plain http:// is only allowed for loopback addresses"));
        }
        let default_port = if https { 443 } else { 80 };
        let port = match authority.port_u16() {
            Some(0) => return Err(transport("URL port must be nonzero")),
            Some(p) => p,
            None => default_port,
        };
        let host_header = if port == default_port { raw_host.to_string() } else { format!("{raw_host}:{port}") };
        let path_prefix = uri.path().trim_end_matches('/').to_string();
        let server_name = https
            .then(|| {
                ServerName::try_from(connect_host.clone())
                    .map_err(|_| transport(format!("invalid TLS host: {bare_host}")))
            })
            .transpose()?;
        Ok(Self { https, connect_host, port, host_header, path_prefix, server_name })
    }

    fn join_path(&self, path_and_query: &str) -> String {
        format!("{}{}", self.path_prefix, path_and_query)
    }
}

#[derive(Clone)]
pub(crate) struct HttpClient {
    base: BaseUrl,
    tls: Option<Arc<rustls::ClientConfig>>,
    timeout: Duration,
    hosted: bool,
}

struct RawResponse {
    status: StatusCode,
    etag: Option<String>,
    retry_after: Option<u64>,
    body: Vec<u8>,
}

impl HttpClient {
    pub(crate) fn cloud(base_url: &str) -> Result<Self, ClientError> {
        Self::from_base(BaseUrl::parse(base_url)?, BTreeMap::new(), net::cloud_provider(), true)
    }

    pub(crate) fn relay(base_url: &str, ca_sha256: Option<[u8; 32]>) -> Result<Self, ClientError> {
        let base = BaseUrl::parse(base_url)?;
        let mut pins = BTreeMap::new();
        if let Some(pin) = ca_sha256 {
            pins.insert(net::normalize_pin_host(&base.connect_host), pin);
        }
        Self::from_base(base, pins, net::pq_provider(), false)
    }

    fn from_base(
        base: BaseUrl,
        pins: BTreeMap<String, [u8; 32]>,
        provider: Arc<rustls::crypto::CryptoProvider>,
        hosted: bool,
    ) -> Result<Self, ClientError> {
        let tls = if base.https {
            let mut cfg = net::tls_client_config(pins, provider).map_err(|e| transport(e.to_string()))?;
            cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
            Some(Arc::new(cfg))
        } else {
            None
        };
        Ok(Self { base, tls, timeout: DEFAULT_TIMEOUT, hosted })
    }

    async fn send(
        &self,
        method: Method,
        path_and_query: &str,
        headers: &[(&str, &str)],
        body: Vec<u8>,
        max_body: usize,
    ) -> Result<RawResponse, ClientError> {
        let uri_path = self.base.join_path(path_and_query);
        let is_post = method == Method::POST;
        let mut builder = Request::builder()
            .method(method)
            .uri(&uri_path)
            .header(hyper::header::HOST, &self.base.host_header)
            .header(hyper::header::CONNECTION, "close")
            .header(hyper::header::USER_AGENT, concat!("herdr-core/", env!("CARGO_PKG_VERSION")));
        if is_post {
            builder = builder.header(hyper::header::CONTENT_TYPE, "application/json");
        }
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let req = builder
            .body(Full::new(Bytes::from(body)))
            .map_err(|e| ClientError::Transport(format!("failed to build request: {e}")))?;

        tokio::time::timeout(self.timeout, self.dispatch(req, max_body))
            .await
            .map_err(|_| ClientError::Transport(format!("request timed out after {}s", self.timeout.as_secs())))?
    }

    async fn dispatch(&self, req: Request<Full<Bytes>>, max_body: usize) -> Result<RawResponse, ClientError> {
        let proxy = super::proxy::for_target(self.base.https, &self.base.connect_host, self.base.port)
            .map_err(|e| ClientError::Transport(e.to_string()))?;
        let io = if let Some(proxy) = proxy {
            super::proxy::connect_tunnel(&proxy, &self.base.connect_host, self.base.port)
                .await
                .map_err(|e| ClientError::Transport(format!("connect {}: {}", self.base.host_header, e)))?
        } else {
            let tcp = TcpStream::connect((self.base.connect_host.as_str(), self.base.port))
                .await
                .map_err(|e| ClientError::Transport(format!("connect {}: {}", self.base.host_header, e)))?;
            let _ = tcp.set_nodelay(true);
            super::proxy::ProxyStream::Plain(tcp)
        };
        if let Some(tls) = &self.tls {
            let name = self.base.server_name.clone().expect("https URL has TLS server name");
            let stream = tokio_rustls::TlsConnector::from(tls.clone())
                .connect(name, io)
                .await
                .map_err(|e| ClientError::Transport(format!("TLS handshake {}: {}", self.base.host_header, e)))?;
            send_over(stream, req, max_body).await
        } else {
            send_over(io, req, max_body).await
        }
    }

    fn signed_action(&self, method: &Method, path_and_query: &str) -> String {
        format!("{} {}", method.as_str(), self.base.join_path(path_and_query))
    }

    async fn send_signed_cloud(
        &self,
        key: &SecretKey,
        method: Method,
        path_and_query: &str,
        body: Vec<u8>,
        max_body: usize,
    ) -> Result<RawResponse, ClientError> {
        let action = self.signed_action(&method, path_and_query);
        let auth = sign_cloud_request(key, &action, &body, clock(), &fresh_nonce());
        let headers = [
            ("x-herdr-key", auth.key.as_str()),
            ("x-herdr-ts", auth.ts.as_str()),
            ("x-herdr-nonce", auth.nonce.as_str()),
            ("x-herdr-sig", auth.sig.as_str()),
        ];
        self.send(method, path_and_query, &headers, body, max_body).await
    }

    // --- Hosted cloud endpoints ------------------------------------------------

    pub(crate) async fn login_challenge(&self) -> Result<String, ClientError> {
        #[derive(Deserialize)]
        struct Resp {
            challenge: String,
        }
        let res = self.send(Method::POST, "/api/v1/login/challenge", &[], b"{}".to_vec(), MAX_RESPONSE_BYTES).await?;
        Ok(decode_ok::<Resp>(res)?.challenge)
    }

    pub(crate) async fn login_start(&self, req: &LoginStartRequest) -> Result<LoginStartResponse, ClientError> {
        let body = serialize_json(req)?;
        let res = self.send(Method::POST, "/api/v1/login/start", &[], body, MAX_RESPONSE_BYTES).await?;
        decode_ok(res)
    }

    pub(crate) async fn login_poll(
        &self,
        device_code: &str,
        binding_secret: &str,
    ) -> Result<LoginPollResponse, ClientError> {
        let body = serialize_json(&json!({ "device_code": device_code, "binding": binding_secret }))?;
        let res = self.send(Method::POST, "/api/v1/login/poll", &[], body, MAX_RESPONSE_BYTES).await?;
        decode_ok(res)
    }

    pub(crate) async fn hosted_head(
        &self,
        network_id_hex: &str,
        if_none_match: Option<&str>,
    ) -> Result<HeadPoll, ClientError> {
        #[derive(Deserialize)]
        struct Resp {
            rev: u64,
            head_hash: String,
        }
        validate_hex64(network_id_hex, "network_id")?;
        let path = format!("/api/v1/net/{network_id_hex}/head");
        let headers = if_none_match.map(|etag| vec![("if-none-match", etag)]).unwrap_or_default();
        let res = self.send(Method::GET, &path, &headers, Vec::new(), MAX_RESPONSE_BYTES).await?;
        if res.status == StatusCode::NOT_MODIFIED {
            return Ok(HeadPoll::NotModified);
        }
        if !res.status.is_success() {
            return Err(parse_error_response(res.status.as_u16(), &res.body, res.retry_after));
        }
        let etag = res.etag;
        let parsed: Resp = decode_json(&res.body)?;
        let etag = etag.unwrap_or_else(|| format!("\"{}\"", parsed.head_hash));
        Ok(HeadPoll::Changed { rev: parsed.rev, head_hash: parsed.head_hash, etag })
    }

    pub(crate) async fn chain_page(
        &self,
        key: &SecretKey,
        network_id: [u8; 32],
        since: u64,
        limit: usize,
    ) -> Result<ChainPage, ClientError> {
        if self.hosted {
            self.hosted_chain_page(key, &hex_encode(&network_id), since, limit).await
        } else {
            self.self_hosted_chain_page(key, network_id, since, limit).await
        }
    }

    pub(crate) async fn append(
        &self,
        key: &SecretKey,
        network_id_hex: &str,
        expected_prev_hash: &str,
        entry: &ChainEntry,
    ) -> Result<AppendOutcome, ClientError> {
        if self.hosted {
            self.hosted_append(key, network_id_hex, expected_prev_hash, entry).await
        } else {
            self.self_hosted_append(network_id_hex, expected_prev_hash, entry).await
        }
    }

    async fn hosted_chain_page(
        &self,
        key: &SecretKey,
        network_id_hex: &str,
        since: u64,
        limit: usize,
    ) -> Result<ChainPage, ClientError> {
        validate_hex64(network_id_hex, "network_id")?;
        let path = format!("/api/v1/net/{network_id_hex}/chain?since={since}&limit={limit}");
        let res = self.send_signed_cloud(key, Method::GET, &path, Vec::new(), MAX_CHAIN_RESPONSE_BYTES).await?;
        decode_ok(res)
    }

    async fn hosted_append(
        &self,
        key: &SecretKey,
        network_id_hex: &str,
        expected_prev_hash: &str,
        entry: &ChainEntry,
    ) -> Result<AppendOutcome, ClientError> {
        validate_hex64(network_id_hex, "network_id")?;
        validate_hex64(expected_prev_hash, "expected_prev_hash")?;
        let path = format!("/api/v1/net/{network_id_hex}/append");
        let body = serialize_json(&json!({ "expected_prev_hash": expected_prev_hash, "entry": entry }))?;
        let res = self.send_signed_cloud(key, Method::POST, &path, body, MAX_CHAIN_RESPONSE_BYTES).await?;
        decode_append_outcome(res)
    }

    pub(crate) async fn register_bootstrap(
        &self,
        key: &SecretKey,
        network_id_hex: &str,
        secret_hash: &str,
    ) -> Result<u64, ClientError> {
        #[derive(Deserialize)]
        struct Resp {
            expires_at: u64,
        }
        validate_hex64(network_id_hex, "network_id")?;
        validate_hex64(secret_hash, "secret_hash")?;
        let body = serialize_json(&json!({ "network_id": network_id_hex, "secret_hash": secret_hash }))?;
        let res =
            self.send_signed_cloud(key, Method::POST, "/api/v1/bootstrap/register", body, MAX_RESPONSE_BYTES).await?;
        Ok(normalize_unix_secs(decode_ok::<Resp>(res)?.expires_at))
    }

    pub(crate) async fn redeem_bootstrap_ticket(
        &self,
        key: &SecretKey,
        bootstrap_secret: &str,
    ) -> Result<BootstrapTicketResponse, ClientError> {
        let body = serialize_json(&json!({
            "bootstrap_secret": bootstrap_secret,
            "pubkey": hex_encode(key.public().as_bytes()),
            "pop_signature": sign_bootstrap_pop(key, bootstrap_secret),
        }))?;
        let res = self.send(Method::POST, "/api/v1/bootstrap/ticket", &[], body, MAX_RESPONSE_BYTES).await?;
        decode_ok(res)
    }

    pub(crate) async fn fetch_member_ticket(
        &self,
        key: &SecretKey,
        network_id_hex: &str,
        name: &str,
    ) -> Result<MemberTicketResponse, ClientError> {
        validate_hex64(network_id_hex, "network_id")?;
        let body = serialize_json(&json!({ "network_id": network_id_hex, "name": name }))?;
        let res = self.send_signed_cloud(key, Method::POST, "/api/v1/ticket", body, MAX_RESPONSE_BYTES).await?;
        let mut resp: MemberTicketResponse = decode_ok(res)?;
        if resp.network_id.is_empty() {
            resp.network_id = network_id_hex.to_string();
        }
        Ok(resp)
    }

    pub(crate) async fn renew_ticket(&self, token: &str) -> Result<usize, ClientError> {
        #[derive(Deserialize)]
        struct Coverage {
            covered: usize,
        }
        let bearer = format!("Bearer {token}");
        let res = self.send(Method::POST, "/v1/ticket", &[("authorization", &bearer)], Vec::new(), 4096).await?;
        match res.status {
            StatusCode::OK => Ok(decode_json::<Coverage>(&res.body)?.covered),
            StatusCode::FORBIDDEN => Err(ClientError::Cut("relay denied renewal".into())),
            StatusCode::NOT_FOUND => Err(ClientError::NotFound("relay does not support renewal".into())),
            status => Err(ClientError::Status(status.as_u16(), "relay renewal failed".into())),
        }
    }

    // --- Self-hosted relay mirror endpoints ------------------------------------

    pub(crate) async fn self_hosted_claim(
        &self,
        claim_token: &str,
        genesis: &ChainEntry,
    ) -> Result<AppendCommitted, ClientError> {
        let body = serialize_json(&json!({ "claim_token": claim_token, "genesis": genesis }))?;
        let res = self.send(Method::POST, "/v1/claim", &[], body, MAX_RESPONSE_BYTES).await?;
        decode_ok(res)
    }

    pub(crate) async fn self_hosted_challenge(&self, network_id_hex: &str) -> Result<String, ClientError> {
        #[derive(Deserialize)]
        struct Resp {
            challenge: String,
        }
        validate_hex64(network_id_hex, "network_id")?;
        let path = format!("/v1/net/{network_id_hex}/challenge");
        let res = self.send(Method::POST, &path, &[], b"{}".to_vec(), MAX_RESPONSE_BYTES).await?;
        Ok(decode_ok::<Resp>(res)?.challenge)
    }

    async fn self_hosted_chain_page(
        &self,
        key: &SecretKey,
        network_id: [u8; 32],
        since: u64,
        limit: usize,
    ) -> Result<ChainPage, ClientError> {
        let network_id_hex = hex_encode(&network_id);
        let challenge = self.self_hosted_challenge(&network_id_hex).await?;
        let sig = sign_self_hosted_auth(key, network_id, &challenge);
        let pubkey = key.public().to_string();
        let path = format!("/v1/net/{network_id_hex}/chain?since={since}&limit={limit}");
        let headers = [
            ("x-herdr-key", pubkey.as_str()),
            ("x-herdr-challenge", challenge.as_str()),
            ("x-herdr-sig", sig.as_str()),
        ];
        let res = self.send(Method::GET, &path, &headers, Vec::new(), MAX_CHAIN_RESPONSE_BYTES).await?;
        decode_ok(res)
    }

    async fn self_hosted_append(
        &self,
        network_id_hex: &str,
        expected_prev_hash: &str,
        entry: &ChainEntry,
    ) -> Result<AppendOutcome, ClientError> {
        validate_hex64(network_id_hex, "network_id")?;
        validate_hex64(expected_prev_hash, "expected_prev_hash")?;
        let path = format!("/v1/net/{network_id_hex}/append");
        let body = serialize_json(&json!({ "expected_prev_hash": expected_prev_hash, "entry": entry }))?;
        let res = self.send(Method::POST, &path, &[], body, MAX_CHAIN_RESPONSE_BYTES).await?;
        decode_append_outcome(res)
    }
}

#[derive(Deserialize)]
struct ConflictBody {
    head_rev: u64,
    head_hash: String,
    missing: Vec<ChainEntry>,
    #[serde(default)]
    has_more: bool,
}

async fn send_over<IO>(io: IO, req: Request<Full<Bytes>>, max_body: usize) -> Result<RawResponse, ClientError>
where
    IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(io))
        .await
        .map_err(|e| ClientError::Transport(format!("HTTP handshake failed: {e}")))?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let res =
        sender.send_request(req).await.map_err(|e| ClientError::Transport(format!("HTTP request failed: {e}")))?;
    let status = res.status();
    let etag = res.headers().get(hyper::header::ETAG).and_then(|v| v.to_str().ok()).map(|s| s.trim().to_string());
    let retry_after = res
        .headers()
        .get(hyper::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok());
    let collected = Limited::new(res.into_body(), max_body).collect().await.map_err(|err| {
        if err.is::<LengthLimitError>() {
            ClientError::Transport(format!("response exceeded {max_body} byte limit"))
        } else {
            ClientError::Transport(format!("failed reading response body: {err}"))
        }
    })?;
    Ok(RawResponse { status, etag, retry_after, body: collected.to_bytes().to_vec() })
}

fn normalize_unix_secs(raw: u64) -> u64 {
    if raw > 10_000_000_000 { raw / 1000 } else { raw }
}

fn validate_hex64(value: &str, label: &str) -> Result<(), ClientError> {
    if hex_decode_32(value).is_err() || !value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(ClientError::Transport(format!("{label} must be 64-char lowercase hex")));
    }
    Ok(())
}

fn serialize_json(value: &impl Serialize) -> Result<Vec<u8>, ClientError> {
    serde_json::to_vec(value).map_err(|e| ClientError::Transport(format!("failed to serialize request: {e}")))
}

fn decode_json<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, ClientError> {
    serde_json::from_slice(body).map_err(|e| ClientError::Transport(format!("invalid JSON response: {e}")))
}

fn decode_ok<T: serde::de::DeserializeOwned>(res: RawResponse) -> Result<T, ClientError> {
    if !res.status.is_success() {
        return Err(parse_error_response(res.status.as_u16(), &res.body, res.retry_after));
    }
    decode_json(&res.body)
}

fn decode_append_outcome(res: RawResponse) -> Result<AppendOutcome, ClientError> {
    if res.status == StatusCode::CONFLICT
        && let Ok(conflict) = serde_json::from_slice::<ConflictBody>(&res.body)
    {
        return Ok(AppendOutcome::Conflict {
            head_rev: conflict.head_rev,
            head_hash: conflict.head_hash,
            missing: conflict.missing,
            has_more: conflict.has_more,
        });
    }
    let committed: AppendCommitted = decode_ok(res)?;
    Ok(AppendOutcome::Committed { rev: committed.rev, head_hash: committed.head_hash })
}

pub(crate) fn parse_error_response(status: u16, body: &[u8], retry_after: Option<u64>) -> ClientError {
    let (kind, mut message) = extract_error_fields(status, body);
    let lower = message.to_ascii_lowercase();
    if (lower.contains("clock") || lower.contains("timestamp") || lower.contains("skew"))
        && !lower.contains("check your system clock")
    {
        message.push_str(" (check your system clock)");
    }
    match status {
        401 => ClientError::Unauthorized(message),
        403 => {
            if kind.as_deref() == Some("plan_limit") {
                ClientError::PlanLimit(message)
            } else if lower.contains("relay access cut") {
                ClientError::Cut(message)
            } else if lower.contains("not a live member")
                || lower.contains("not a live network member")
                || lower.contains("membership has expired")
            {
                ClientError::NotLiveMember(message)
            } else {
                ClientError::Status(403, message)
            }
        }
        404 => ClientError::NotFound(message),
        409 => ClientError::Conflict(message),
        429 => ClientError::RateLimited { retry_after, message },
        code => ClientError::Status(code, message),
    }
}

fn extract_error_fields(status: u16, body: &[u8]) -> (Option<String>, String) {
    if let Ok(serde_json::Value::Object(mut map)) = serde_json::from_slice::<serde_json::Value>(body)
        && let Some(err_val) = map.remove("error")
    {
        match err_val {
            serde_json::Value::Object(mut err_obj) => {
                let kind = match err_obj.remove("kind") {
                    Some(serde_json::Value::String(s)) => Some(s),
                    _ => None,
                };
                if let Some(serde_json::Value::String(msg)) = err_obj.remove("message") {
                    return (kind, msg);
                }
            }
            serde_json::Value::String(msg) => return (None, msg),
            _ => {}
        }
    }
    let fallback = String::from_utf8_lossy(body).trim().to_string();
    if fallback.is_empty() {
        (None, format!("HTTP {status}"))
    } else {
        let truncated: String = fallback.chars().take(256).collect();
        (None, truncated)
    }
}

#[cfg(test)]
mod tests {
    use super::super::chain::hex_decode_64;
    use super::*;
    use iroh::Signature;

    fn decode_sig_hex(hex: &str) -> Signature {
        assert!(hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        Signature::from_bytes(&hex_decode_64(hex).unwrap())
    }

    #[test]
    fn golden_sign_cloud_request_matches_herdr_cloud_wire_format() {
        let key = SecretKey::from_bytes(&[0x42; 32]);
        let body = br#"{"network_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#;
        let action = "POST /api/v1/ticket";
        let ts = 1_750_000_123u64;
        let nonce = "AbCdEfGhIjKlMnOpQrStUvWxYz012345";

        let headers = sign_cloud_request(&key, action, body, ts, nonce);
        assert_eq!(headers.key, key.public().to_string());
        assert_eq!(headers.key.len(), 64);
        assert_eq!(headers.ts, "1750000123");
        assert_eq!(headers.nonce, nonce);

        // Independently construct the exact wire message checked by herdr-cloud/src/tickets.ts.
        let expected_body_hash = sha256_hex(body);
        let expected_msg = format!("herdr-api/1\0{action}\n{expected_body_hash}\n{ts}\n{nonce}");
        let sig = decode_sig_hex(&headers.sig);
        key.public().verify(expected_msg.as_bytes(), &sig).unwrap();

        // Empty-body GET with query string keeps the exact query string in action.
        let get_action = "GET /api/v1/net/aa/chain?since=5&limit=256";
        let get_headers = sign_cloud_request(&key, get_action, b"", ts, nonce);
        let empty_sha256 = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let expected_get_msg = format!("herdr-api/1\0{get_action}\n{empty_sha256}\n{ts}\n{nonce}");
        key.public().verify(expected_get_msg.as_bytes(), &decode_sig_hex(&get_headers.sig)).unwrap();

        // Fresh nonces are 32-char base64url (valid against /^[A-Za-z0-9_-]{16,128}$/) and unique.
        let n1 = fresh_nonce();
        let n2 = fresh_nonce();
        assert_eq!(n1.len(), 32);
        assert_ne!(n1, n2);
        assert!(n1.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'));
    }

    #[test]
    fn golden_sign_bootstrap_pop_hashes_utf8_string_bytes() {
        let key = SecretKey::from_bytes(&[0x19; 32]);
        // Deliberately use a 64-hex string to verify UTF-8 hashing (NOT hex-decoding).
        let secret = "deadbeef".repeat(8);
        let sig_hex = sign_bootstrap_pop(&key, &secret);
        let sig = decode_sig_hex(&sig_hex);

        let expected_hash = sha256_hex(secret.as_bytes());
        let expected_msg = format!("herdr-api/1 bootstrap\0{expected_hash}\n{}", key.public());
        key.public().verify(expected_msg.as_bytes(), &sig).unwrap();

        // Hashing decoded bytes instead of UTF-8 bytes must NOT verify.
        let decoded_hash = sha256_hex(&hex_decode_32(&secret).unwrap());
        let wrong_msg = format!("herdr-api/1 bootstrap\0{decoded_hash}\n{}", key.public());
        assert!(key.public().verify(wrong_msg.as_bytes(), &sig).is_err());
    }

    #[test]
    fn golden_sign_login_v2_matches_herdr_cloud_machines_ts() {
        let key = SecretKey::from_bytes(&[0x77; 32]);
        let challenge = "abc123.1750000300.deadbeef";
        let hostname = "macbook";
        let session = "default";
        let binding_hash = "11".repeat(32);
        let network_id = "22".repeat(32);

        // With name and network_id populated.
        let sig_hex = sign_login_v2(&key, challenge, hostname, session, "my-mac", &binding_hash, &network_id);
        let expected = format!(
            "herdr-cloud login v2\n{challenge}\n{}\n{hostname}\n{session}\nmy-mac\n{binding_hash}\n{network_id}",
            key.public()
        );
        key.public().verify(expected.as_bytes(), &decode_sig_hex(&sig_hex)).unwrap();

        // With empty optional name and network_id.
        let sig_empty = sign_login_v2(&key, challenge, hostname, session, "", &binding_hash, "");
        let expected_empty =
            format!("herdr-cloud login v2\n{challenge}\n{}\n{hostname}\n{session}\n\n{binding_hash}\n", key.public());
        key.public().verify(expected_empty.as_bytes(), &decode_sig_hex(&sig_empty)).unwrap();
    }

    #[test]
    fn golden_sign_self_hosted_auth_matches_herdr_relay_mirror() {
        let key = SecretKey::from_bytes(&[0x33; 32]);
        let network_id = [0xab; 32];
        let challenge = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

        let encoded = sign_self_hosted_auth(&key, network_id, challenge);
        let raw_sig = URL_SAFE_NO_PAD.decode(&encoded).unwrap();
        let sig_arr: [u8; 64] = raw_sig.try_into().unwrap();
        let sig = Signature::from_bytes(&sig_arr);

        let expected = [b"herdr-mirror/1 auth\0".as_slice(), &network_id, challenge.as_bytes()].concat();
        key.public().verify(&expected, &sig).unwrap();
    }

    #[test]
    fn url_validation_enforces_https_loopback_only_http_and_no_credentials() {
        for ok in [
            "https://cloud.herdr.dev",
            "https://relay-eu1.herdr.dev:8443",
            "https://[::1]:8443",
            "http://127.0.0.1:8787",
            "http://[::1]:8787",
            "http://localhost:8787",
        ] {
            assert!(BaseUrl::parse(ok).is_ok(), "{ok} should be accepted");
        }
        for bad in [
            "https://user:pass@cloud.herdr.dev",
            "https://user@cloud.herdr.dev",
            "http://cloud.herdr.dev",
            "http://192.168.1.5:8080",
            "ftp://cloud.herdr.dev",
            "https://cloud.herdr.dev?foo=bar",
            "https://cloud.herdr.dev#frag",
            "https://cloud.herdr.dev:0",
            " https://cloud.herdr.dev",
            "",
        ] {
            assert!(BaseUrl::parse(bad).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn error_parsing_handles_cloud_and_relay_wire_shapes() {
        let cases: &[(u16, &[u8], ClientError)] = &[
            (
                401,
                br#"{"error":{"kind":"unauthorized","message":"request timestamp outside allowed skew"}}"#,
                ClientError::Unauthorized("request timestamp outside allowed skew (check your system clock)".into()),
            ),
            (
                403,
                br#"{"error":{"kind":"forbidden","message":"caller is not a live network member"}}"#,
                ClientError::NotLiveMember("caller is not a live network member".into()),
            ),
            (
                403,
                br#"{"error":{"kind":"forbidden","message":"caller membership has expired"}}"#,
                ClientError::NotLiveMember("caller membership has expired".into()),
            ),
            (
                403,
                br#"{"error":{"kind":"forbidden","message":"relay access cut by account owner"}}"#,
                ClientError::Cut("relay access cut by account owner".into()),
            ),
            (
                403,
                br#"{"error":{"kind":"plan_limit","message":"plan allows at most 5 active members"}}"#,
                ClientError::PlanLimit("plan allows at most 5 active members".into()),
            ),
            (
                403,
                br#"{"error":{"kind":"forbidden","message":"caller is not a live admin"}}"#,
                ClientError::Status(403, "caller is not a live admin".into()),
            ),
            (
                409,
                br#"{"error":{"kind":"conflict","message":"invite this device with hc invite --admin"}}"#,
                ClientError::Conflict("invite this device with hc invite --admin".into()),
            ),
            (
                404,
                br#"{"error":{"kind":"not_found","message":"network not found"}}"#,
                ClientError::NotFound("network not found".into()),
            ),
            (
                403,
                br#"{"error":"key is not a live member"}"#,
                ClientError::NotLiveMember("key is not a live member".into()),
            ),
            (409, br#"{"error":"mirror already claimed"}"#, ClientError::Conflict("mirror already claimed".into())),
            (
                429,
                br#"{"error":{"kind":"rate_limited","message":"too many requests"}}"#,
                ClientError::RateLimited { retry_after: None, message: "too many requests".into() },
            ),
            (502, b"bad gateway", ClientError::Status(502, "bad gateway".into())),
        ];
        for (status, body, expected) in cases {
            assert_eq!(&parse_error_response(*status, body, None), expected);
        }
        assert_eq!(
            parse_error_response(429, b"slow down", Some(45)),
            ClientError::RateLimited { retry_after: Some(45), message: "slow down".into() }
        );
    }

    #[test]
    fn member_ticket_and_self_hosted_conflict_deserialize_exact_wire_shapes() {
        // Real herdr-cloud POST /api/v1/ticket omits network_id.
        let ticket: MemberTicketResponse = serde_json::from_slice(
            br#"{"ticket":"abc.def","exp":1750086400,"relays":["https://relay-eu1.herdr.dev"]}"#,
        )
        .unwrap();
        assert_eq!(ticket.network_id, "");
        assert_eq!(ticket.ticket, "abc.def");
        assert_eq!(ticket.exp, 1_750_086_400);

        // Self-hosted 409 omits `has_more`, defaulting to false.
        let outcome = decode_append_outcome(RawResponse {
            status: StatusCode::CONFLICT,
            etag: None,
            retry_after: None,
            body: br#"{"head_rev":3,"head_hash":"aa","missing":[]}"#.to_vec(),
        })
        .unwrap();
        assert_eq!(
            outcome,
            AppendOutcome::Conflict { head_rev: 3, head_hash: "aa".into(), missing: Vec::new(), has_more: false }
        );

        // LoginPollResponse all 4 statuses.
        assert_eq!(
            serde_json::from_str::<LoginPollResponse>(r#"{"status":"pending"}"#).unwrap(),
            LoginPollResponse::Pending
        );
        assert_eq!(
            serde_json::from_str::<LoginPollResponse>(r#"{"status":"denied"}"#).unwrap(),
            LoginPollResponse::Denied
        );
        assert_eq!(
            serde_json::from_str::<LoginPollResponse>(r#"{"status":"expired"}"#).unwrap(),
            LoginPollResponse::Expired
        );
        assert!(matches!(
            serde_json::from_str::<LoginPollResponse>(
                r#"{"status":"approved","network_id":"aa","relays":["https://r"],"ticket":"t","exp":99}"#
            )
            .unwrap(),
            LoginPollResponse::Approved { exp: 99, .. }
        ));
    }

    #[test]
    fn normalize_unix_secs_converts_milliseconds_and_keeps_seconds() {
        assert_eq!(normalize_unix_secs(1_750_000_600_000), 1_750_000_600);
        assert_eq!(normalize_unix_secs(1_750_000_600), 1_750_000_600);
        assert_eq!(normalize_unix_secs(10_000_000_000), 10_000_000_000);
        assert_eq!(normalize_unix_secs(10_000_000_001), 10_000_000);
    }

    #[tokio::test]
    async fn signed_cloud_request_includes_base_path_prefix_and_register_bootstrap_normalizes_ms() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let root = HttpClient::cloud("https://cloud.herdr.dev").unwrap();
        assert_eq!(
            root.signed_action(&Method::GET, "/api/v1/net/aa/chain?since=0&limit=10"),
            "GET /api/v1/net/aa/chain?since=0&limit=10"
        );
        let prefixed = HttpClient::cloud("https://cloud.herdr.dev/staging/").unwrap();
        assert_eq!(
            prefixed.signed_action(&Method::GET, "/api/v1/net/aa/chain?since=0&limit=10"),
            "GET /staging/api/v1/net/aa/chain?since=0&limit=10"
        );

        // End-to-end check over loopback HTTP with a base path prefix and ms expires_at.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let key = SecretKey::from_bytes(&[0x55; 32]);
        let expected_pub = key.public();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let (head, body) = req.split_once("\r\n\r\n").unwrap();
            let req_line = head.lines().next().unwrap();
            assert_eq!(req_line, "POST /cloud/api/v1/bootstrap/register HTTP/1.1");

            let mut hdrs = BTreeMap::new();
            for line in head.lines().skip(1) {
                if let Some((k, v)) = line.split_once(':') {
                    hdrs.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                }
            }
            let ts = &hdrs["x-herdr-ts"];
            let nonce = &hdrs["x-herdr-nonce"];
            let sig = decode_sig_hex(&hdrs["x-herdr-sig"]);
            let body_hash = sha256_hex(body.as_bytes());
            let signed_msg =
                format!("{API_AUTH_DOMAIN}POST /cloud/api/v1/bootstrap/register\n{body_hash}\n{ts}\n{nonce}");
            expected_pub.verify(signed_msg.as_bytes(), &sig).unwrap();

            let resp_body = r#"{"expires_at":1750000600000}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let client = HttpClient::cloud(&format!("http://{addr}/cloud")).unwrap();
        let exp = client.register_bootstrap(&key, &"aa".repeat(32), &"bb".repeat(32)).await.unwrap();
        assert_eq!(exp, 1_750_000_600);
        server.await.unwrap();
    }
}
