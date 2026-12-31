use super::chain::{
    ApiAuth, ChainEntry, HybridSignature, Identity, InviteMode, PublicIdentity, bootstrap_secret_hash, clock,
    hex_decode_32, hex_encode, random_bytes,
};
use super::net;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::body::Bytes;
use hyper::{Method, Request, StatusCode, Uri};
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;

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

fn transport(msg: impl Into<String>) -> ClientError {
    ClientError::Transport(msg.into())
}

fn fresh_nonce() -> String {
    URL_SAFE_NO_PAD.encode(random_bytes::<24>())
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct LoginStartRequest {
    #[serde(flatten)]
    pub device: PublicIdentity,
    pub challenge: String,
    pub signature: HybridSignature,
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
    /// Cloud and self-hosted mirrors serve the same signed API under different roots.
    api_root: &'static str,
}

struct RawResponse {
    status: StatusCode,
    etag: Option<String>,
    retry_after: Option<u64>,
    body: Vec<u8>,
}

impl HttpClient {
    pub(crate) fn cloud(base_url: &str) -> Result<Self, ClientError> {
        Self::from_base(BaseUrl::parse(base_url)?, BTreeMap::new(), net::cloud_provider(), "/api/v1")
    }

    pub(crate) fn relay(base_url: &str, ca_sha256: Option<[u8; 32]>) -> Result<Self, ClientError> {
        let base = BaseUrl::parse(base_url)?;
        let mut pins = BTreeMap::new();
        if let Some(pin) = ca_sha256 {
            pins.insert(net::normalize_pin_host(&base.connect_host), pin);
        }
        Self::from_base(base, pins, net::pq_provider(), "/v1")
    }

    /// Where an invite keeps its bootstrap secret, for the admin who makes it and the device using it.
    pub(crate) fn for_invite(mode: &InviteMode) -> io::Result<Self> {
        match mode {
            InviteMode::Hosted { cloud_url } => Ok(Self::cloud(cloud_url)?),
            InviteMode::SelfHosted { relay } => {
                let pin = relay.ca_sha256.as_deref().map(hex_decode_32).transpose()?;
                Ok(Self::relay(&relay.url, pin)?)
            }
        }
    }

    fn from_base(
        base: BaseUrl,
        pins: BTreeMap<String, [u8; 32]>,
        provider: Arc<rustls::crypto::CryptoProvider>,
        api_root: &'static str,
    ) -> Result<Self, ClientError> {
        let tls = if base.https {
            let mut cfg = net::tls_client_config(pins, provider).map_err(|e| transport(e.to_string()))?;
            cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
            Some(Arc::new(cfg))
        } else {
            None
        };
        Ok(Self { base, tls, timeout: DEFAULT_TIMEOUT, api_root })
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

    async fn send_signed(
        &self,
        identity: &Identity,
        method: Method,
        path_and_query: &str,
        body: Vec<u8>,
        max_body: usize,
    ) -> Result<RawResponse, ClientError> {
        let action = self.signed_action(&method, path_and_query);
        let auth = ApiAuth::sign(identity, &action, &body, clock(), fresh_nonce()).headers();
        let headers = auth.each_ref().map(|(name, value)| (*name, value.as_str()));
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
        network_id: [u8; 32],
        if_none_match: Option<&str>,
    ) -> Result<HeadPoll, ClientError> {
        #[derive(Deserialize)]
        struct Resp {
            rev: u64,
            head_hash: String,
        }
        let path = format!("/api/v1/net/{}/head", hex_encode(&network_id));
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

    // --- Signed endpoints, on the cloud and on self-hosted mirrors --------------

    pub(crate) async fn chain_page(
        &self,
        identity: &Identity,
        network_id: [u8; 32],
        since: u64,
        limit: usize,
    ) -> Result<ChainPage, ClientError> {
        let path = format!("{}/net/{}/chain?since={since}&limit={limit}", self.api_root, hex_encode(&network_id));
        let res = self.send_signed(identity, Method::GET, &path, Vec::new(), MAX_CHAIN_RESPONSE_BYTES).await?;
        decode_ok(res)
    }

    pub(crate) async fn append(&self, identity: &Identity, entry: &ChainEntry) -> Result<AppendOutcome, ClientError> {
        let path = format!("{}/net/{}/append", self.api_root, hex_encode(&entry.network_id));
        let body = serialize_json(&json!({ "expected_prev_hash": hex_encode(&entry.prev_hash), "entry": entry }))?;
        let res = self.send_signed(identity, Method::POST, &path, body, MAX_CHAIN_RESPONSE_BYTES).await?;
        decode_append_outcome(res)
    }

    /// Registers the hash of an invite's bootstrap secret, so whoever holds the secret can reach the relay.
    pub(crate) async fn register_bootstrap(
        &self,
        identity: &Identity,
        network_id: [u8; 32],
        bootstrap_secret: &str,
    ) -> Result<u64, ClientError> {
        #[derive(Deserialize)]
        struct Resp {
            expires_at: u64,
        }
        let secret_hash = bootstrap_secret_hash(bootstrap_secret);
        let body = serialize_json(&json!({ "network_id": hex_encode(&network_id), "secret_hash": secret_hash }))?;
        let path = format!("{}/bootstrap/register", self.api_root);
        let res = self.send_signed(identity, Method::POST, &path, body, MAX_RESPONSE_BYTES).await?;
        Ok(normalize_unix_secs(decode_ok::<Resp>(res)?.expires_at))
    }

    pub(crate) async fn redeem_bootstrap_ticket(
        &self,
        identity: &Identity,
        bootstrap_secret: &str,
    ) -> Result<BootstrapTicketResponse, ClientError> {
        let PublicIdentity { key, pq_key } = identity.public();
        let body = serialize_json(&json!({ "bootstrap_secret": bootstrap_secret, "key": key, "pq_key": pq_key }))?;
        let path = format!("{}/bootstrap/ticket", self.api_root);
        let res = self.send_signed(identity, Method::POST, &path, body, MAX_RESPONSE_BYTES).await?;
        decode_ok(res)
    }

    pub(crate) async fn fetch_member_ticket(
        &self,
        identity: &Identity,
        network_id: [u8; 32],
        name: &str,
    ) -> Result<MemberTicketResponse, ClientError> {
        let network_id = hex_encode(&network_id);
        let body = serialize_json(&json!({ "network_id": network_id, "name": name }))?;
        let res = self.send_signed(identity, Method::POST, "/api/v1/ticket", body, MAX_RESPONSE_BYTES).await?;
        let mut resp: MemberTicketResponse = decode_ok(res)?;
        if resp.network_id.is_empty() {
            resp.network_id = network_id;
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

    // --- Self-hosted mirror setup ----------------------------------------------

    pub(crate) async fn self_hosted_claim(
        &self,
        claim_token: &str,
        genesis: &ChainEntry,
    ) -> Result<AppendCommitted, ClientError> {
        let body = serialize_json(&json!({ "claim_token": claim_token, "genesis": genesis }))?;
        let res = self.send(Method::POST, "/v1/claim", &[], body, MAX_RESPONSE_BYTES).await?;
        decode_ok(res)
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
    use super::*;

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
        let identity = Identity::generate();
        let caller = identity.public().clone();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            while !raw.ends_with(b"}") {
                assert_ne!(sock.read_buf(&mut raw).await.unwrap(), 0);
            }
            let req = String::from_utf8(raw).unwrap();
            let (head, body) = req.split_once("\r\n\r\n").unwrap();
            let req_line = head.lines().next().unwrap();
            assert_eq!(req_line, "POST /cloud/api/v1/bootstrap/register HTTP/1.1");

            let mut hdrs = BTreeMap::new();
            for line in head.lines().skip(1) {
                if let Some((k, v)) = line.split_once(':') {
                    hdrs.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                }
            }
            let auth = ApiAuth::from_headers(|name| hdrs.get(name).map(String::as_str)).unwrap();
            auth.verify(&caller, "POST /cloud/api/v1/bootstrap/register", body.as_bytes()).unwrap();
            let expected = json!({ "network_id": "aa".repeat(32), "secret_hash": bootstrap_secret_hash("secret") });
            assert_eq!(serde_json::from_str::<serde_json::Value>(body).unwrap(), expected);

            let resp_body = r#"{"expires_at":1750000600000}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let client = HttpClient::cloud(&format!("http://{addr}/cloud")).unwrap();
        let exp = client.register_bootstrap(&identity, [0xaa; 32], "secret").await.unwrap();
        assert_eq!(exp, 1_750_000_600);
        server.await.unwrap();
    }
}
