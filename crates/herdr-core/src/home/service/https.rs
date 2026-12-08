use super::state::{Shared, kick_removed};
use super::{State, book};
use crate::home::book::{Enroll, HomeAddr, LeaveRequest, RemovalProbe, Snapshot};
use crate::home::net::{self, ca_config, error, provider};
use aws_lc_rs::signature::{KeyPair as _, ML_DSA_65_SIGNING, PqdsaKeyPair};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::{Method, Request, Response, StatusCode, service::Service};
use hyper_util::rt::{TokioIo, TokioTimer};
use iroh_relay::http::{RELAY_PROBE_RELATIVE_PATH, RELAY_RELATIVE_PATH};
use iroh_relay::quic::{ALPN_QUIC_ADDR_DISC, QUIC_ADDR_DISC_CLOSE_CODE, QUIC_ADDR_DISC_CLOSE_REASON};
use iroh_relay::server::http_server::{BytesBody, Handlers, RelayService, RelayServiceWithNotify};
use iroh_relay::server::streams::MaybeTlsStream;
use iroh_relay::server::{ClientRateLimit, Metrics};
use noq::crypto::rustls::QuicServerConfig;
use rcgen::{
    BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, KeyUsagePurpose, PKCS_ML_DSA_65, PublicKeyData,
    SigningKey,
};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use std::collections::HashMap;
use std::convert::Infallible;
use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};

const JOIN_PATH: &str = "/join";
pub(super) const PEER_IP_HEADER: &str = "x-herdr-peer-ip";
const MAX_CONNS_PER_IP: usize = 8;
const MAX_QAD_PER_IP: usize = 4;
const MAX_QAD_TASKS: usize = 256;
pub(super) const MAX_HTTPS_TASKS: usize = 1024;
pub(super) const MAX_JOIN_INFLIGHT: usize = 64;
const TLS_TIMEOUT: Duration = Duration::from_secs(2);
const HEADER_TIMEOUT: Duration = Duration::from_secs(2);
const BODY_TIMEOUT: Duration = Duration::from_secs(2);
const RELAY_AUTH_TIMEOUT: Duration = Duration::from_secs(4);
const QAD_ESTABLISH_TIMEOUT: Duration = Duration::from_secs(2);
const QAD_IDLE_TIMEOUT: Duration = Duration::from_secs(10);
const QAD_MAX_LIFETIME: Duration = Duration::from_secs(15);
const RELAY_BYTES_PER_SEC: u32 = 16 * 1024 * 1024;
const RELAY_BURST_BYTES: u32 = 4 * 1024 * 1024;

pub(super) fn source_key(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) if v6.is_loopback() => IpAddr::V6(v6),
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & (!0u128 << 80))),
    }
}

#[derive(Default)]
pub(super) struct ConnLimit(Mutex<HashMap<IpAddr, usize>>);

pub(super) struct ConnGuard {
    limit: Arc<ConnLimit>,
    ip: IpAddr,
}

impl ConnLimit {
    pub(super) fn try_acquire(self: &Arc<Self>, ip: IpAddr) -> Option<ConnGuard> {
        self.try_acquire_max(ip, MAX_CONNS_PER_IP)
    }

    pub(super) fn try_acquire_max(self: &Arc<Self>, ip: IpAddr, max: usize) -> Option<ConnGuard> {
        let ip = source_key(ip);
        let mut counts = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let count = counts.entry(ip).or_insert(0);
        if *count >= max {
            return None;
        }
        *count += 1;
        Some(ConnGuard { limit: self.clone(), ip })
    }
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        let mut counts = self.limit.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(count) = counts.get_mut(&self.ip) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.ip);
            }
        }
    }
}

fn ca_params() -> CertificateParams {
    let mut ca = CertificateParams::default();
    ca.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    ca.distinguished_name = rcgen::DistinguishedName::new();
    ca.distinguished_name.push(DnType::CommonName, "localhost");
    ca
}

pub(super) fn authority() -> io::Result<(Vec<u8>, Vec<u8>)> {
    let key = KeyPair::generate_for(&PKCS_ML_DSA_65).map_err(error)?;
    let cert = ca_params().self_signed(&key).map_err(error)?;
    Ok((cert.der().to_vec(), key.serialize_der()))
}

// rcgen generates ML-DSA keys but cannot reload their PKCS#8 encoding yet.
struct PqCaKey(PqdsaKeyPair);

impl PublicKeyData for PqCaKey {
    fn der_bytes(&self) -> &[u8] {
        self.0.public_key().as_ref()
    }

    fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
        &PKCS_ML_DSA_65
    }
}

impl SigningKey for PqCaKey {
    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
        let mut signature = vec![0; self.0.algorithm().signature_len()];
        self.0.sign(msg, &mut signature).map_err(|_| rcgen::Error::RemoteKeyError)?;
        Ok(signature)
    }
}

pub(super) fn issue_leaf(state: &mut State) -> io::Result<()> {
    let ca_key = PqCaKey(PqdsaKeyPair::from_pkcs8(&ML_DSA_65_SIGNING, &state.ca_key).map_err(error)?);
    let issuer = Issuer::new(ca_params(), ca_key);
    let mut names = std::collections::BTreeSet::from(["127.0.0.1".to_string(), "::1".to_string()]);
    if state.addr.relay_off || state.addr.loopback() {
        for server in state.addr.servers() {
            names.insert(server.host.clone());
        }
    } else {
        // Public Homes keep private LAN/VPC/tailnet fallback addresses out of the public TLS cert.
        names.insert(state.addr.server.host.clone());
    }
    let mut leaf = CertificateParams::new(names.into_iter().collect::<Vec<_>>()).map_err(error)?;
    leaf.distinguished_name = rcgen::DistinguishedName::new();
    leaf.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    let now = time::OffsetDateTime::now_utc();
    leaf.not_before = now - time::Duration::minutes(5);
    leaf.not_after = now + time::Duration::days(90);
    let key = KeyPair::generate_for(&PKCS_ML_DSA_65).map_err(error)?;
    let cert = leaf.signed_by(&key, &issuer).map_err(error)?;
    state.cert = cert.der().to_vec();
    state.leaf_key = key.serialize_der();
    state.leaf_expires_at = leaf.not_after.unix_timestamp() as u64;
    Ok(())
}

fn certified(state: &State) -> io::Result<Arc<rustls::sign::CertifiedKey>> {
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(state.leaf_key.clone()));
    let chain = vec![state.cert.clone().into(), state.ca.clone().into()];
    Ok(Arc::new(rustls::sign::CertifiedKey::from_der(chain, key, &provider()).map_err(error)?))
}

#[derive(Debug)]
pub(super) struct Leaf(RwLock<Arc<rustls::sign::CertifiedKey>>);

impl Leaf {
    pub fn reload(&self, state: &State) -> io::Result<()> {
        *self.0.write().unwrap() = certified(state)?;
        Ok(())
    }
}

impl rustls::server::ResolvesServerCert for Leaf {
    fn resolve(&self, _: rustls::server::ClientHello<'_>) -> Option<Arc<rustls::sign::CertifiedKey>> {
        Some(self.0.read().unwrap().clone())
    }
}

pub(super) fn server_tls(state: &State) -> io::Result<(Arc<rustls::ServerConfig>, Arc<Leaf>)> {
    let leaf = Arc::new(Leaf(RwLock::new(certified(state)?)));
    let tls = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(error)?
        .with_no_client_auth()
        .with_cert_resolver(leaf.clone());
    Ok((Arc::new(tls), leaf))
}

pub(super) fn format_bind_error(bind: SocketAddr, err: io::Error) -> io::Error {
    if err.kind() == io::ErrorKind::PermissionDenied && bind.port() < 1024 {
        return io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("cannot bind {bind}: ports below 1024 need root or CAP_NET_BIND_SERVICE; pick one with --port"),
        );
    }
    err
}

fn bind_tcp_all(binds: &[SocketAddr]) -> io::Result<Vec<std::net::TcpListener>> {
    let mut http = Vec::new();
    for bind in binds {
        match bind_tcp(*bind) {
            Ok(listener) => http.push(listener),
            Err(err) if bind.is_ipv6() && binds.iter().any(SocketAddr::is_ipv4) && platform_ipv6_absent(&err) => {}
            Err(err) => return Err(format_bind_error(*bind, err)),
        }
    }
    Ok(http)
}

pub(super) fn check_binds(binds: &[SocketAddr], home: &HomeAddr) -> io::Result<Vec<SocketAddr>> {
    let http = bind_tcp_all(binds)?;
    let bound = http.iter().map(std::net::TcpListener::local_addr).collect::<io::Result<Vec<_>>>()?;
    let udp_port = home.qad.or_else(|| home.relay_off.then_some(home.server.port));
    if let Some(port) = udp_port {
        let ipv6_loopback = home.server.host.parse::<Ipv6Addr>().is_ok_and(|ip| ip.is_loopback());
        for mut bind in udp_binds(bound.clone(), home.relay_off, ipv6_loopback) {
            bind.set_port(port);
            let sock = socket2::Socket::new(
                socket2::Domain::for_address(bind),
                socket2::Type::DGRAM,
                Some(socket2::Protocol::UDP),
            )?;
            if bind.is_ipv6() {
                let _ = sock.set_only_v6(true);
            }
            sock.bind(&bind.into()).map_err(|err| format_bind_error(bind, err))?;
        }
    }
    Ok(bound)
}

fn relay_rate_limit() -> ClientRateLimit {
    let mut limit = ClientRateLimit::new(NonZeroU32::new(RELAY_BYTES_PER_SEC).expect("nonzero rate"));
    limit.max_burst_bytes = Some(NonZeroU32::new(RELAY_BURST_BYTES).expect("nonzero burst"));
    limit
}

/// Bounded QUIC address-discovery (QAD) listener with global/per-source admission
/// budgets, establishment timeout, and hard connection lifetime.
pub(super) struct QadServer {
    endpoint: noq::Endpoint,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for QadServer {
    fn drop(&mut self) {
        self.task.abort();
        self.endpoint.close(QUIC_ADDR_DISC_CLOSE_CODE, QUIC_ADDR_DISC_CLOSE_REASON);
    }
}

impl QadServer {
    #[cfg(test)]
    fn quic_addr(&self) -> Option<SocketAddr> {
        self.endpoint.local_addr().ok()
    }

    fn spawn(bind: SocketAddr, tls: &rustls::ServerConfig) -> io::Result<Self> {
        let mut tls = tls.clone();
        tls.alpn_protocols = vec![ALPN_QUIC_ADDR_DISC.to_vec()];
        let crypto = QuicServerConfig::try_from(tls).map_err(error)?;
        let mut server_config = noq::ServerConfig::with_crypto(Arc::new(crypto));
        server_config.max_incoming(MAX_QAD_TASKS);
        let transport = Arc::get_mut(&mut server_config.transport).expect("unique transport config");
        transport
            .max_concurrent_uni_streams(0u8.into())
            .max_concurrent_bidi_streams(0u8.into())
            .max_idle_timeout(Some(QAD_IDLE_TIMEOUT.try_into().expect("valid idle timeout")))
            .send_observed_address_reports(true);
        let endpoint = noq::Endpoint::server(server_config, bind)
            .map_err(|err| error(format!("Home address discovery on {bind}: {err:#}")))?;
        let ep = endpoint.clone();
        let task = tokio::spawn(async move {
            let per_ip = Arc::new(ConnLimit::default());
            let mut tasks = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    biased;
                    Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
                    incoming = ep.accept() => {
                        let Some(incoming) = incoming else { break };
                        let peer_ip = incoming.remote_address().ip();
                        let guard = if tasks.len() < MAX_QAD_TASKS {
                            per_ip.try_acquire_max(peer_ip, MAX_QAD_PER_IP)
                        } else {
                            None
                        };
                        let Some(guard) = guard else {
                            incoming.refuse();
                            continue;
                        };
                        tasks.spawn(async move {
                            let _guard = guard;
                            let Ok(result) = tokio::time::timeout(QAD_ESTABLISH_TIMEOUT, incoming).await else {
                                return;
                            };
                            let Ok(conn) = result.inspect_err(|err| {
                                if net::quic_kx_mismatch(err) {
                                    net::log_kx_mismatch();
                                }
                            }) else {
                                return;
                            };
                            let _ = tokio::time::timeout(QAD_MAX_LIFETIME, conn.closed()).await;
                            conn.close(QUIC_ADDR_DISC_CLOSE_CODE, QUIC_ADDR_DISC_CLOSE_REASON);
                        });
                    }
                }
            }
            tasks.abort_all();
        });
        Ok(Self { endpoint, task })
    }
}

pub(super) async fn listen(
    shared: Arc<Shared>,
    tls: &rustls::ServerConfig,
    binds: &[SocketAddr],
    home: &HomeAddr,
) -> io::Result<(Vec<TcpListener>, Option<RelayService>, Vec<QadServer>)> {
    let http = bind_tcp_all(binds)?.into_iter().map(TcpListener::from_std).collect::<io::Result<Vec<_>>>()?;
    let relay = (!home.relay_off).then(|| {
        RelayService::new(
            Handlers::default(),
            Default::default(),
            Some(relay_rate_limit()),
            iroh_relay::KeyCache::new(1024),
            shared,
            Arc::new(Metrics::default()),
        )
    });
    let qad = if let Some(port) = home.qad {
        let ipv6_loopback = home.server.host.parse::<Ipv6Addr>().is_ok_and(|ip| ip.is_loopback());
        address_discovery(tls, &http, port, ipv6_loopback)?
    } else {
        Vec::new()
    };
    Ok((http, relay, qad))
}

fn platform_ipv6_absent(err: &io::Error) -> bool {
    matches!(err.kind(), io::ErrorKind::AddrNotAvailable | io::ErrorKind::Unsupported)
        || crate::platform::address_family_unavailable(err)
}

fn address_discovery(
    tls: &rustls::ServerConfig,
    http: &[TcpListener],
    port: u16,
    ipv6_loopback_required: bool,
) -> io::Result<Vec<QadServer>> {
    let bound = http.iter().map(TcpListener::local_addr).collect::<io::Result<Vec<_>>>()?;
    let mut binds = udp_binds(bound, false, ipv6_loopback_required);
    binds.sort_by_key(SocketAddr::is_ipv4);
    let mut servers = Vec::new();
    for mut bind in binds {
        bind.set_port(port);
        let dual_stack = bind.is_ipv6()
            && bind.ip().is_unspecified()
            && socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))
                .is_ok_and(|socket| socket.set_only_v6(false).is_ok());
        servers.push(QadServer::spawn(bind, tls)?);
        if dual_stack {
            break;
        }
    }
    Ok(servers)
}

fn udp_binds(mut binds: Vec<SocketAddr>, private: bool, ipv6_loopback_required: bool) -> Vec<SocketAddr> {
    if !private && binds.iter().any(|addr| !addr.ip().is_loopback()) {
        binds.retain(|addr| !addr.ip().is_loopback());
    }
    if !crate::platform::QAD_IPV6_LOOPBACK && !ipv6_loopback_required && binds.iter().any(SocketAddr::is_ipv4) {
        binds.retain(|addr| !(addr.is_ipv6() && addr.ip().is_loopback()));
    }
    binds
}

fn bind_tcp(bind: SocketAddr) -> io::Result<std::net::TcpListener> {
    let sock =
        socket2::Socket::new(socket2::Domain::for_address(bind), socket2::Type::STREAM, Some(socket2::Protocol::TCP))?;
    if bind.is_ipv6() {
        sock.set_only_v6(true)?;
    }
    sock.set_reuse_address(true)?;
    sock.set_nonblocking(true)?;
    sock.bind(&bind.into())?;
    sock.listen(128)?;
    Ok(sock.into())
}

#[cfg(test)]
fn listener(bind: SocketAddr) -> io::Result<TcpListener> {
    TcpListener::from_std(bind_tcp(bind)?)
}

pub(super) async fn accept(listeners: &[TcpListener], start: &mut usize) -> io::Result<(TcpStream, IpAddr)> {
    let len = listeners.len();
    if len == 0 {
        return Err(error("no Home HTTPS listener"));
    }
    std::future::poll_fn(|cx| {
        for offset in 0..len {
            let idx = (*start + offset) % len;
            if let std::task::Poll::Ready(result) = listeners[idx].poll_accept(cx) {
                *start = (idx + 1) % len;
                return std::task::Poll::Ready(result.map(|(stream, peer)| (stream, peer.ip().to_canonical())));
            }
        }
        std::task::Poll::Pending
    })
    .await
}

pub(super) fn acceptor(tls: &Arc<rustls::ServerConfig>) -> tokio_rustls::TlsAcceptor {
    tokio_rustls::TlsAcceptor::from(tls.clone())
}

pub(super) async fn connection(
    stream: TcpStream,
    peer_ip: IpAddr,
    _guard: ConnGuard,
    shared: Arc<Shared>,
    relay: Option<RelayService>,
    tls: tokio_rustls::TlsAcceptor,
) {
    let Ok(result) = tokio::time::timeout(TLS_TIMEOUT, tls.accept(stream)).await else { return };
    let Ok(stream) = result.inspect_err(|err| {
        if err.get_ref().is_some_and(|source| net::tls_kx_mismatch(source)) {
            net::log_kx_mismatch();
        }
    }) else {
        return;
    };
    let io = TokioIo::new(MaybeTlsStream::Tls(stream));
    let established = Arc::new(tokio::sync::Notify::new());
    let upgraded = Arc::new(AtomicBool::new(false));
    let wait_established = established.notified();
    tokio::pin!(wait_established);
    wait_established.as_mut().enable();
    let service = hyper::service::service_fn({
        let (shared, relay, established, upgraded) =
            (shared.clone(), relay.clone(), established.clone(), upgraded.clone());
        move |req| {
            let (shared, relay, established, upgraded) =
                (shared.clone(), relay.clone(), established.clone(), upgraded.clone());
            async move {
                let res = dispatch(req, peer_ip, shared, relay, established).await;
                if res.status() == StatusCode::SWITCHING_PROTOCOLS {
                    upgraded.store(true, Ordering::Release);
                }
                Ok::<_, Infallible>(res)
            }
        }
    });
    let _ = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_TIMEOUT)
        .keep_alive(false)
        .serve_connection(io, service)
        .with_upgrades()
        .await;
    if upgraded.load(Ordering::Acquire) {
        let _ = tokio::time::timeout(RELAY_AUTH_TIMEOUT, wait_established).await;
    }
}

async fn dispatch(
    mut req: Request<Incoming>,
    peer_ip: IpAddr,
    shared: Arc<Shared>,
    relay: Option<RelayService>,
    established: Arc<tokio::sync::Notify>,
) -> Response<BytesBody> {
    match (req.method(), req.uri().path().strip_prefix('/').unwrap_or_default()) {
        (&Method::GET, RELAY_RELATIVE_PATH) => {
            let Some(relay) = relay else { return response(StatusCode::NOT_FOUND, "not found") };
            // Strip any client-supplied internal header and attach the verified TCP peer IP.
            req.headers_mut().remove(PEER_IP_HEADER);
            if let Ok(val) = hyper::header::HeaderValue::from_str(&peer_ip.to_string()) {
                req.headers_mut().insert(PEER_IP_HEADER, val);
            }
            RelayServiceWithNotify::with_timeout(relay, established, RELAY_AUTH_TIMEOUT)
                .call(req)
                .await
                .expect("relay returns an HTTP response")
        }
        (&Method::GET, RELAY_PROBE_RELATIVE_PATH) => response(StatusCode::OK, Bytes::new()),
        (&Method::POST, route @ ("join" | "removed" | "leave")) => {
            let route = match route {
                "join" => "join",
                "leave" => "leave",
                _ => "removed",
            };
            let body =
                tokio::time::timeout(BODY_TIMEOUT, Limited::new(req.into_body(), book::MAX_JOIN).collect()).await;
            let Ok(Ok(body)) = body else { return response(StatusCode::BAD_REQUEST, "invalid Home request") };
            let body = body.to_bytes();
            let Ok(permit) = shared.join_limit.clone().try_acquire_owned() else {
                return response(StatusCode::TOO_MANY_REQUESTS, "Home is busy, try again shortly");
            };
            let result = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                match route {
                    "join" => serde_json::from_slice(&body)
                        .map_err(error)
                        .and_then(|request| shared.enroll(request))
                        .and_then(|snapshot| serde_json::to_vec(&snapshot).map(Some).map_err(error))
                        .map(|bytes| (bytes, None)),
                    "leave" => serde_json::from_slice(&body)
                        .map_err(error)
                        .and_then(|request| shared.leave(request))
                        .map(|removed| (Some(b"{}".to_vec()), removed)),
                    _ => serde_json::from_slice(&body)
                        .map_err(error)
                        .and_then(|probe| {
                            shared.removed(probe).map(|receipt| serde_json::to_vec(&receipt).map_err(error)).transpose()
                        })
                        .map(|bytes| (bytes, None)),
                }
            })
            .await;
            let result = match result {
                Ok(inner) => inner,
                Err(e) => Err(error(e)),
            };
            match result {
                Ok((Some(bytes), removed)) => {
                    if let (Some(relay), Some(key)) = (relay.as_ref(), removed) {
                        kick_removed(relay, key);
                    }
                    response(StatusCode::OK, bytes)
                }
                Ok((None, _)) => response(StatusCode::NOT_FOUND, "not found"),
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => response(StatusCode::GONE, e.to_string()),
                Err(e) => response(StatusCode::FORBIDDEN, e.to_string()),
            }
        }
        _ => response(StatusCode::NOT_FOUND, "not found"),
    }
}

fn response(status: StatusCode, body: impl Into<Bytes>) -> Response<BytesBody> {
    let mut result = Response::new(Box::new(Full::new(body.into())) as BytesBody);
    *result.status_mut() = status;
    result
}

pub(super) async fn enroll(home: &HomeAddr, request: Enroll) -> io::Result<Snapshot> {
    let (status, body) = post(home, JOIN_PATH, &request).await?;
    match status {
        StatusCode::OK => Ok(serde_json::from_slice(&body)?),
        StatusCode::GONE => Err(crate::home::removed_error()),
        _ => Err(error(String::from_utf8_lossy(&body))),
    }
}

pub(super) async fn removed(home: &HomeAddr, probe: RemovalProbe) -> io::Result<Option<super::Revocation>> {
    let (status, body) = post(home, "/removed", &probe).await?;
    match status {
        StatusCode::OK => Ok(Some(serde_json::from_slice(&body)?)),
        StatusCode::NOT_FOUND => Ok(None),
        _ => Err(error(String::from_utf8_lossy(&body))),
    }
}

pub(super) async fn leave(home: &HomeAddr, request: LeaveRequest) -> io::Result<()> {
    let (status, body) = post(home, "/leave", &request).await?;
    match status {
        StatusCode::OK => Ok(()),
        _ => Err(error(String::from_utf8_lossy(&body))),
    }
}

async fn post(home: &HomeAddr, path: &str, body: &impl serde::Serialize) -> io::Result<(StatusCode, Bytes)> {
    let mut servers = home.servers();
    let mut latest = None;
    for server in &mut servers {
        match tokio::time::timeout(Duration::from_secs(2), post_to(home, server, path, body)).await {
            Ok(Ok(response)) => return Ok(response),
            Ok(Err(err)) => latest = Some(err),
            Err(err) => latest = Some(error(err)),
        }
    }
    Err(latest.unwrap_or_else(|| error("no Home address")))
}

async fn post_to(
    home: &HomeAddr,
    server: &super::Server,
    path: &str,
    body: &impl serde::Serialize,
) -> io::Result<(StatusCode, Bytes)> {
    // Public Homes keep private fallback addresses out of the leaf cert, so validate against the public identity.
    let name = if !home.relay_off && !home.loopback() { home.server.tls_name()? } else { server.tls_name()? };
    let tls = ca_config(name.clone(), home.ca_sha256).client_config(provider()).map_err(error)?;
    let stream = if home.relay_off {
        let addresses: Vec<_> = tokio::net::lookup_host((server.host.as_str(), server.port))
            .await?
            .filter(|address| home.allows_ip(address.ip()))
            .collect();
        TcpStream::connect(addresses.as_slice()).await?
    } else {
        TcpStream::connect((server.host.as_str(), server.port)).await?
    };
    let stream = tokio_rustls::TlsConnector::from(Arc::new(tls)).connect(name, stream).await.map_err(|err| {
        if err.get_ref().is_some_and(|source| net::tls_kx_mismatch(source)) {
            net::log_kx_mismatch();
            io::Error::new(err.kind(), net::KX_UPDATE)
        } else {
            err
        }
    })?;
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await.map_err(error)?;
    let driver = tokio::spawn(conn);
    let result = async {
        let request = Request::post(path)
            .header(hyper::header::HOST, server.to_string())
            .header(hyper::header::CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from(serde_json::to_vec(&body)?)))
            .map_err(error)?;
        let response = sender.send_request(request).await.map_err(error)?;
        let status = response.status();
        let body = Limited::new(response.into_body(), book::MAX_BOOK).collect().await.map_err(error)?.to_bytes();
        Ok((status, body))
    }
    .await;
    driver.abort();
    result
}

#[cfg(test)]
#[path = "https_tests.rs"]
mod tests;
