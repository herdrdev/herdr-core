use super::chain::{RelayEndpoint, hex_decode_32};
use iroh::endpoint::{BindError, BindOpts, ConnectError, ConnectingError, Connection, QuicTransportConfig, presets};
use iroh::{Endpoint, RelayMap, RelayMode, SecretKey, Watcher};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::{CryptoProvider, aws_lc_rs};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, RootCertStore, SignatureScheme, client::danger::*};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

pub(crate) const SHARED_CORE_ALPN: &[u8] = b"herdr-core/1";
pub(crate) const NET_SYNC_ALPN: &[u8] = b"herdr-net/1";
pub(crate) const KX_UPDATE: &str = "that device needs hc update";

mod resolver;

static PQ_PROVIDER: LazyLock<Arc<CryptoProvider>> = LazyLock::new(|| {
    let mut provider = aws_lc_rs::default_provider();
    provider.kx_groups = vec![aws_lc_rs::kx_group::X25519MLKEM768];
    Arc::new(provider)
});

static CLOUD_PROVIDER: LazyLock<Arc<CryptoProvider>> = LazyLock::new(|| Arc::new(aws_lc_rs::default_provider()));

/// Strict post-quantum hybrid (`X25519MLKEM768`) provider for P2P QUIC and `herdr-relay`.
pub(crate) fn pq_provider() -> Arc<CryptoProvider> {
    PQ_PROVIDER.clone()
}

/// Standard `aws_lc_rs` provider (`X25519MLKEM768` + TLS 1.3 fallback) for `cloud.herdr.dev`.
pub(crate) fn cloud_provider() -> Arc<CryptoProvider> {
    CLOUD_PROVIDER.clone()
}

pub(crate) fn error(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}

pub(crate) fn dial_kx_mismatch(err: &io::Error) -> bool {
    match err.get_ref().and_then(|err| err.downcast_ref::<ConnectError>()) {
        Some(ConnectError::Connecting { source, .. }) => incoming_kx_mismatch(source),
        Some(ConnectError::Connection { source, .. }) => quic_kx_mismatch(source),
        _ => false,
    }
}

fn incoming_kx_mismatch(err: &ConnectingError) -> bool {
    matches!(err, ConnectingError::ConnectionError { source, .. } if quic_kx_mismatch(source))
}

pub(crate) fn log_incoming_kx_mismatch(err: &ConnectingError) {
    if incoming_kx_mismatch(err) {
        log_kx_mismatch();
    }
}

pub(crate) fn quic_kx_mismatch(err: &noq::ConnectionError) -> bool {
    // Only rustls's local error identifies the reason. Remote close text is untrusted.
    matches!(err, noq::ConnectionError::TransportError(err) if
        err.crypto.as_deref().is_some_and(|source| tls_kx_mismatch(source)))
}

pub(crate) fn tls_kx_mismatch(err: &(dyn std::error::Error + 'static)) -> bool {
    matches!(
        err.downcast_ref::<rustls::Error>(),
        Some(rustls::Error::PeerIncompatible(rustls::PeerIncompatible::NoKxGroupsInCommon))
    )
}

pub(crate) fn log_kx_mismatch() {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|p| p.into_inner());
    let now = Instant::now();
    if last.is_none_or(|prev| now.duration_since(prev) >= Duration::from_secs(5)) {
        *last = Some(now);
        eprintln!("Network TLS key exchange failed: {KX_UPDATE}");
    }
}

pub(crate) fn resolve_ipv6_alias(host: &str) -> Option<Ipv6Addr> {
    resolver::ipv6_alias(host)
}

pub(crate) fn normalize_pin_host(host: &str) -> String {
    let trimmed = host.trim();
    let bare = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(trimmed);
    if let Some(ip) = resolver::ipv6_alias(bare) {
        return IpAddr::V6(ip).to_canonical().to_string();
    }
    if let Ok(ip) = bare.parse::<IpAddr>() {
        return ip.to_canonical().to_string();
    }
    bare.trim_end_matches('.').to_ascii_lowercase()
}

fn normalize_pins(pins: BTreeMap<String, [u8; 32]>) -> BTreeMap<String, [u8; 32]> {
    pins.into_iter().map(|(host, sha)| (normalize_pin_host(&host), sha)).collect()
}

const MAX_CA_BUNDLE_BYTES: u64 = 4 * 1024 * 1024;

fn load_ca_bundle(path: &std::path::Path) -> Result<Vec<CertificateDer<'static>>, String> {
    use rustls::pki_types::pem::PemObject;
    use std::io::Read;

    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("not a regular file".into());
    }
    if meta.len() > MAX_CA_BUNDLE_BYTES {
        return Err(format!("exceeds {MAX_CA_BUNDLE_BYTES} bytes"));
    }
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_CA_BUNDLE_BYTES + 1).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_CA_BUNDLE_BYTES {
        return Err(format!("exceeds {MAX_CA_BUNDLE_BYTES} bytes"));
    }
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&bytes).filter_map(Result::ok).collect();
    if certs.is_empty() {
        return Err("no PEM certificates found".into());
    }
    let mut probe = RootCertStore::empty();
    let (added, _) = probe.add_parsable_certificates(certs.iter().cloned());
    if added == 0 {
        return Err("no valid X.509 certificates found".into());
    }
    Ok(certs)
}

fn env_extra_ca_certs() -> &'static [CertificateDer<'static>] {
    static EXTRA: std::sync::OnceLock<Vec<CertificateDer<'static>>> = std::sync::OnceLock::new();
    EXTRA.get_or_init(|| {
        let Some(raw) = std::env::var_os("SSL_CERT_FILE").filter(|v| !v.is_empty()) else {
            return Vec::new();
        };
        let path = std::path::PathBuf::from(raw);
        match load_ca_bundle(&path) {
            Ok(certs) => certs,
            Err(err) => {
                eprintln!("network: ignoring SSL_CERT_FILE ({}): {err}", path.display());
                Vec::new()
            }
        }
    })
}

#[derive(Debug)]
pub(crate) struct HostTlsVerifier {
    pins: BTreeMap<String, [u8; 32]>,
    provider: Arc<CryptoProvider>,
    webpki: Arc<WebPkiServerVerifier>,
}

impl HostTlsVerifier {
    pub(crate) fn new(pins: BTreeMap<String, [u8; 32]>, provider: Arc<CryptoProvider>) -> io::Result<Self> {
        Self::with_extra_roots(pins, provider, env_extra_ca_certs())
    }

    fn with_extra_roots(
        pins: BTreeMap<String, [u8; 32]>,
        provider: Arc<CryptoProvider>,
        extra: &[CertificateDer<'static>],
    ) -> io::Result<Self> {
        let mut roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        if !extra.is_empty() {
            roots.add_parsable_certificates(extra.iter().cloned());
        }
        let webpki =
            WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone()).build().map_err(error)?;
        Ok(Self { pins: normalize_pins(pins), provider, webpki })
    }
}

impl ServerCertVerifier for HostTlsVerifier {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        server: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        use rustls::CertificateError;
        let identity = match server {
            ServerName::DnsName(name) => resolver::ipv6_alias(name.as_ref())
                .map_or_else(|| server.to_owned(), |ip| ServerName::IpAddress(IpAddr::V6(ip).into())),
            _ => server.to_owned(),
        };
        let host_key = match &identity {
            ServerName::DnsName(name) => normalize_pin_host(name.as_ref()),
            ServerName::IpAddress(ip) => IpAddr::from(*ip).to_canonical().to_string(),
            _ => String::new(),
        };
        if let Some(pin) = self.pins.get(&host_key) {
            let ca = chain.last().filter(|ca| Sha256::digest(ca.as_ref()).as_slice() == pin);
            let ca = ca.ok_or(rustls::Error::InvalidCertificate(CertificateError::UnknownIssuer))?;
            let mut roots = RootCertStore::empty();
            roots.add(ca.clone().into_owned())?;
            let verifier = WebPkiServerVerifier::builder_with_provider(roots.into(), self.provider.clone())
                .build()
                .map_err(|_| rustls::Error::InvalidCertificate(CertificateError::UnknownIssuer))?;
            return verifier.verify_server_cert(leaf, &chain[..chain.len() - 1], &identity, ocsp, now);
        }
        self.webpki.verify_server_cert(leaf, chain, &identity, ocsp, now)
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("Herdr requires TLS 1.3".into()))
    }

    fn verify_tls13_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(msg, cert, signature, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

pub(crate) fn ca_tls_config(pins: BTreeMap<String, [u8; 32]>) -> iroh_relay::tls::CaTlsConfig {
    let pins = normalize_pins(pins);
    iroh_relay::tls::CaTlsConfig::custom_server_cert_verifier(Arc::new(move |provider| {
        Ok(Arc::new(HostTlsVerifier::new(pins.clone(), provider)?))
    }))
}

pub(crate) fn tls_client_config(
    pins: BTreeMap<String, [u8; 32]>,
    provider: Arc<CryptoProvider>,
) -> io::Result<rustls::ClientConfig> {
    let verifier = Arc::new(HostTlsVerifier::new(pins, provider.clone())?);
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(error)?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    Ok(config)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RelayConfigSpec {
    pub url: String,
    pub qad_port: Option<u16>,
    pub ca_sha256: Option<[u8; 32]>,
    pub auth_token: Option<String>,
}

impl RelayConfigSpec {
    pub(crate) fn from_endpoint(endpoint: &RelayEndpoint, auth_token: Option<String>) -> io::Result<Self> {
        let ca_sha256 = endpoint.ca_sha256.as_deref().map(hex_decode_32).transpose()?;
        Ok(Self { url: endpoint.url.clone(), qad_port: endpoint.qad_port, ca_sha256, auth_token })
    }
}

fn invalid_input(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

fn parse_relay_parts(raw: &str) -> io::Result<(&'static str, String, Option<u16>, String)> {
    let uri: hyper::Uri = raw.parse().map_err(|_| invalid_input(format!("invalid relay URL: {raw}")))?;
    let scheme = match uri.scheme_str() {
        Some(s) if s.eq_ignore_ascii_case("https") => "https",
        Some(s) if s.eq_ignore_ascii_case("http") => "http",
        _ => return Err(invalid_input("relay URL must use https:// or http://")),
    };
    let authority = uri.authority().ok_or_else(|| invalid_input("relay URL missing host"))?;
    if authority.as_str().contains('@') {
        return Err(invalid_input("relay URL must not contain credentials"));
    }
    let raw_host = authority.host();
    if raw_host.is_empty() {
        return Err(invalid_input("relay URL missing host"));
    }
    let bare_host = raw_host.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(raw_host);
    if scheme == "http" && !is_loopback_host(bare_host) {
        return Err(invalid_input("plain http:// relay URLs are only allowed for loopback addresses"));
    }
    if authority.port_u16() == Some(0) {
        return Err(invalid_input("relay URL port must be nonzero"));
    }
    Ok((scheme, bare_host.to_string(), authority.port_u16(), uri.path().to_string()))
}

pub(crate) fn is_loopback_host(host: &str) -> bool {
    let bare = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(host);
    if let Some(ip) = resolver::ipv6_alias(bare) {
        return ip.is_loopback();
    }
    bare.trim_end_matches('.').eq_ignore_ascii_case("localhost")
        || bare.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

pub(crate) fn is_loopback_url(raw: &str) -> bool {
    parse_relay_parts(raw).is_ok_and(|(_, host, _, _)| is_loopback_host(&host))
}

fn relay_url_from_parts(scheme: &str, bare_host: &str, port: Option<u16>, path: &str) -> io::Result<iroh::RelayUrl> {
    let url_host = match bare_host.parse::<Ipv6Addr>() {
        Ok(ip) => resolver::format_ipv6_alias(ip),
        Err(_) => bare_host.to_string(),
    };
    let port_part = port.map_or(String::new(), |p| format!(":{p}"));
    let path_part = if path == "/" { "" } else { path };
    format!("{scheme}://{url_host}{port_part}{path_part}").parse().map_err(error)
}

/// Converts a relay URL string to `iroh::RelayUrl`, rewriting IPv6 literals to `.herdr-net.invalid`
/// because `iroh-relay 1.5` passes bracketed `host_str` directly to `rustls::ServerName`.
pub(crate) fn relay_url(raw: &str) -> io::Result<iroh::RelayUrl> {
    let (scheme, bare_host, port, path) = parse_relay_parts(raw)?;
    relay_url_from_parts(scheme, &bare_host, port, &path)
}

pub(crate) fn relay_config(spec: &RelayConfigSpec) -> io::Result<iroh::RelayConfig> {
    let mut cfg = iroh::RelayConfig::from(relay_url(&spec.url)?);
    cfg.quic = spec.qad_port.map(iroh_relay::RelayQuicConfig::new);
    if let Some(token) = &spec.auth_token {
        cfg = cfg.with_auth_token(token.clone());
    }
    Ok(cfg)
}

pub(crate) async fn endpoint(
    key: SecretKey,
    alpns: &[&[u8]],
    relays: &[RelayConfigSpec],
    binds: &[SocketAddr],
) -> io::Result<Endpoint> {
    let transport = QuicTransportConfig::builder()
        .keep_alive_interval(Duration::from_secs(12))
        .max_idle_timeout(Some(Duration::from_secs(30).try_into().expect("30 seconds is a QUIC timeout")))
        .build();
    let mut reports = iroh::NetReportConfig::default();
    reports.captive_portal_check = false;
    let mut builder = Endpoint::builder(presets::Minimal)
        .crypto_provider(pq_provider())
        .secret_key(key)
        .alpns(alpns.iter().map(|alpn| alpn.to_vec()).collect())
        .transport_config(transport)
        .net_report_config(reports)
        .dns_resolver(iroh::dns::DnsResolver::custom(resolver::System))
        .clear_address_lookup()
        .clear_ip_transports();

    builder = if relays.is_empty() {
        builder.relay_mode(RelayMode::Disabled)
    } else {
        let mut configs = Vec::with_capacity(relays.len());
        let mut pins = BTreeMap::new();
        let mut effective_proxy: Option<Option<String>> = None;
        for spec in relays {
            let (scheme, bare_host, port, _path) = parse_relay_parts(&spec.url)?;
            let effective_port = port.unwrap_or(if scheme == "https" { 443 } else { 80 });
            let relay_proxy =
                super::proxy::for_target(scheme == "https", &bare_host, effective_port)?.map(|p| p.raw_url);
            match &effective_proxy {
                None => effective_proxy = Some(relay_proxy),
                Some(prev) if prev != &relay_proxy => {
                    return Err(invalid_input("relays have conflicting proxy settings (check HTTPS_PROXY / NO_PROXY)"));
                }
                Some(_) => {}
            }
            if let Some(pin) = spec.ca_sha256 {
                let host_key = normalize_pin_host(&bare_host);
                if let Some(prev) = pins.insert(host_key, pin)
                    && prev != pin
                {
                    return Err(invalid_input("conflicting ca_sha256 pins for relay host"));
                }
            }
            configs.push(relay_config(spec)?);
        }
        let mut b =
            builder.relay_mode(RelayMode::Custom(RelayMap::from_iter(configs))).ca_tls_config(ca_tls_config(pins));
        if let Some(Some(raw_proxy)) = effective_proxy {
            let parsed: iroh::RelayUrl =
                raw_proxy.parse().map_err(|_| invalid_input("invalid proxy URL for relay endpoint"))?;
            b = b.proxy_url(parsed.into());
        }
        b
    };

    let v4 = binds.iter().any(SocketAddr::is_ipv4);
    let first_v4 = binds.iter().position(SocketAddr::is_ipv4);
    let first_v6 = binds.iter().position(SocketAddr::is_ipv6);
    let prefixes = if binds.iter().any(|b| !b.ip().is_unspecified() && !b.ip().is_loopback()) {
        interface_prefixes().await
    } else {
        std::collections::HashMap::new()
    };
    // Register non-default binds before the default per family: iroh rejects any
    // bind added after a default route of the same family.
    for (idx, bind) in binds.iter().enumerate().rev() {
        let optional_ipv6 = v4 && bind.is_ipv6();
        let default_route = Some(idx) == if bind.is_ipv4() { first_v4 } else { first_v6 };
        let prefix = route_prefix(bind.ip(), prefixes.get(&bind.ip().to_canonical()).copied());
        let opts = BindOpts::default()
            .set_prefix_len(prefix)
            .set_is_required(!optional_ipv6)
            .set_is_default_route(default_route);
        builder = builder.bind_addr_with_opts(*bind, opts).map_err(error)?;
    }
    builder.bind().await.map_err(|err| match err {
        BindError::Sockets { source, .. } => source,
        other => error(other),
    })
}

pub(crate) fn binds(loopback_only: bool, v4: u16, v6: u16) -> Vec<SocketAddr> {
    if loopback_only {
        vec![SocketAddr::new(Ipv4Addr::LOCALHOST.into(), v4), SocketAddr::new(Ipv6Addr::LOCALHOST.into(), v6)]
    } else {
        vec![SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), v4), SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), v6)]
    }
}

pub(crate) fn route_prefix(ip: IpAddr, iface_prefix: Option<u8>) -> u8 {
    let ip = ip.to_canonical();
    if ip.is_unspecified() || ip.is_loopback() {
        0
    } else if tailnet(ip) {
        if ip.is_ipv4() { 10 } else { 48 }
    } else {
        iface_prefix.unwrap_or(0)
    }
}

async fn interface_prefixes() -> std::collections::HashMap<IpAddr, u8> {
    let state = netwatch::interfaces::State::new().await;
    host_interface_nets(&state).map(|(ip, prefix)| (ip.to_canonical(), prefix)).collect()
}

pub(crate) fn tailnet(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => ip.octets()[0] == 100 && (64..128).contains(&ip.octets()[1]),
        IpAddr::V6(ip) => ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

/// Private addresses reachable on a local network or tailnet (RFC 1918 LAN,
/// RFC 6598 tailnet/CGNAT, and IPv6 ULA including Tailscale).
#[cfg(test)]
pub(crate) fn is_private_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.is_private() || tailnet(IpAddr::V4(v4)),
        IpAddr::V6(v6) => (v6.segments()[0] & 0xfe00) == 0xfc00,
    }
}

pub(crate) fn routable(ip: IpAddr) -> bool {
    !ip.is_unspecified()
        && !ip.is_multicast()
        && match ip {
            IpAddr::V4(ip) => !ip.is_link_local() && !ip.is_broadcast(),
            IpAddr::V6(ip) => !ip.is_unicast_link_local(),
        }
}

fn interface_ips(state: &netwatch::interfaces::State) -> impl Iterator<Item = IpAddr> + '_ {
    state.interfaces.values().filter(|iface| iface.is_up()).flat_map(|iface| iface.addrs().map(|net| net.addr()))
}

fn host_interface_nets(state: &netwatch::interfaces::State) -> impl Iterator<Item = (IpAddr, u8)> + '_ {
    state
        .interfaces
        .iter()
        .filter(|(name, iface)| {
            iface.is_up() && !["docker", "br-", "veth"].iter().any(|prefix| name.starts_with(prefix))
        })
        .flat_map(|(_, iface)| {
            iface.addrs().map(|net| match net {
                netwatch::interfaces::IpNet::V4(v4) => (IpAddr::V4(v4.addr()), v4.prefix_len()),
                netwatch::interfaces::IpNet::V6 { net, .. } => (IpAddr::V6(net.addr()), net.prefix_len()),
            })
        })
}

pub(crate) fn free_port(mut addr: SocketAddr) -> SocketAddr {
    if addr.port() != 0 && UdpSocket::bind(addr).is_err_and(|err| err.kind() == io::ErrorKind::AddrInUse) {
        addr.set_port(0);
    }
    addr
}

pub(crate) async fn wait_network_change() {
    let Ok(monitor) = netwatch::netmon::Monitor::new().await else {
        std::future::pending::<()>().await;
        unreachable!()
    };
    let mut states = monitor.interface_state();
    let initial = states.get();
    let initial_ips: BTreeSet<_> = interface_ips(&initial).collect();
    loop {
        match states.updated().await {
            Ok(updated) => {
                let ips: BTreeSet<_> = interface_ips(&updated).collect();
                if ips != initial_ips
                    || updated.is_major_change(&initial)
                    || updated.last_unsuspend != initial.last_unsuspend
                {
                    return;
                }
            }
            Err(_) => std::future::pending::<()>().await,
        }
    }
}

pub(crate) async fn watch_network(endpoint: &Endpoint) -> ! {
    let Ok(monitor) = netwatch::netmon::Monitor::new().await else { std::future::pending().await };
    let mut states = monitor.interface_state();
    let mut state = states.get();
    let mut explicit = BTreeSet::new();
    loop {
        let next: BTreeSet<_> = interface_ips(&state)
            .filter(|ip| ip.is_ipv6() && tailnet(*ip))
            .flat_map(|ip| {
                endpoint
                    .bound_sockets()
                    .into_iter()
                    .filter(SocketAddr::is_ipv6)
                    .filter(move |addr| addr.ip().is_unspecified() || addr.ip() == ip)
                    .map(move |addr| SocketAddr::new(ip, addr.port()))
            })
            .collect();
        for addr in explicit.difference(&next) {
            endpoint.remove_external_addr(addr).await;
        }
        for addr in next.difference(&explicit) {
            endpoint.add_external_addr(*addr).await;
        }
        explicit = next;
        let Ok(updated) = states.updated().await else { std::future::pending().await };
        if updated.is_major_change(&state) || updated.last_unsuspend != state.last_unsuspend {
            endpoint.network_change().await;
        }
        state = updated;
    }
}

pub(crate) fn log_paths(conn: Connection, peer: iroh::EndpointId) {
    use n0_future::StreamExt;
    tokio::spawn(async move {
        let mut paths = conn.paths_stream();
        let mut last = Vec::new();
        while let Some(list) = paths.next().await {
            let current: Vec<_> =
                list.iter().filter(|path| path.is_selected()).map(|path| path.remote_addr().clone()).collect();
            if !current.is_empty() && current != last {
                eprintln!("core: network line {peer}: {current:?}");
                last = current;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::EndpointAddr;

    #[tokio::test]
    async fn a_classic_only_peer_cannot_connect_in_either_direction() {
        let bind: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let hybrid = endpoint(SecretKey::generate(), &[NET_SYNC_ALPN], &[], &[bind]).await.unwrap();
        let mut classic = rustls::crypto::aws_lc_rs::default_provider();
        classic.kx_groups = vec![rustls::crypto::aws_lc_rs::kx_group::X25519];
        let classic = Endpoint::builder(presets::Minimal)
            .crypto_provider(Arc::new(classic))
            .alpns(vec![NET_SYNC_ALPN.to_vec()])
            .relay_mode(RelayMode::Disabled)
            .clear_ip_transports()
            .bind_addr(bind)
            .unwrap()
            .bind()
            .await
            .unwrap();
        let addr = |ep: &Endpoint| EndpointAddr::new(ep.id()).with_ip_addr(ep.bound_sockets()[0]);
        for (client, server) in [(&hybrid, &classic), (&classic, &hybrid)] {
            let err = tokio::time::timeout(Duration::from_secs(5), async {
                let dial = client.connect(addr(server), NET_SYNC_ALPN);
                tokio::pin!(dial);
                tokio::select! {
                    biased;
                    incoming = async { server.accept().await.unwrap().await } => incoming.unwrap_err(),
                    result = &mut dial => panic!("dial completed before the server's rejection: {:?}", result.err()),
                }
            })
            .await
            .unwrap();
            let ConnectingError::ConnectionError { source: noq::ConnectionError::TransportError(local), .. } = &err
            else {
                panic!("expected a local transport error: {err}");
            };
            let closed = noq::ConnectionError::ConnectionClosed(noq::ConnectionClose {
                error_code: local.code,
                frame_type: local.frame,
                reason: local.reason.clone().into(),
            });
            let received_by_dialer: ConnectError = ConnectingError::from(closed).into();
            let received_by_dialer = io::Error::other(received_by_dialer);
            assert!(!dial_kx_mismatch(&received_by_dialer));
            assert!(received_by_dialer.to_string().contains("NoKxGroupsInCommon"));
            assert!(incoming_kx_mismatch(&err));
            assert!(dial_kx_mismatch(&io::Error::other(ConnectError::from(err))));
        }
    }

    #[test]
    fn host_tls_verifier_enforces_pins_and_resolves_ipv6_aliases() {
        let ca_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let mut ca_params = rcgen::CertificateParams::default();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![rcgen::KeyUsagePurpose::KeyCertSign, rcgen::KeyUsagePurpose::CrlSign];
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();
        let issuer = rcgen::Issuer::new(ca_params, &ca_key);

        let leaf_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let mut leaf_params =
            rcgen::CertificateParams::new(vec!["relay.local".into(), "127.0.0.1".into(), "::1".into()]).unwrap();
        leaf_params.distinguished_name = rcgen::DistinguishedName::new();
        leaf_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        let leaf_cert = leaf_params.signed_by(&leaf_key, &issuer).unwrap();

        let ca_der = CertificateDer::from(ca_cert.der().to_vec());
        let leaf_der = CertificateDer::from(leaf_cert.der().to_vec());
        let pin: [u8; 32] = Sha256::digest(ca_der.as_ref()).into();
        let now = UnixTime::now();

        let pins = BTreeMap::from([("RELAY.LOCAL".into(), pin), ("[::1]".into(), pin)]);
        let verifier = HostTlsVerifier::new(pins, pq_provider()).unwrap();

        // Pinned DNS name succeeds with matching CA.
        let dns = ServerName::try_from("relay.local").unwrap();
        assert!(verifier.verify_server_cert(&leaf_der, std::slice::from_ref(&ca_der), &dns, &[], now).is_ok());

        // Pinned IPv6 accessed via ipv6_alias succeeds and resolves to ServerName::IpAddress(::1).
        let alias_name = resolver::format_ipv6_alias(Ipv6Addr::LOCALHOST);
        let alias = ServerName::try_from(alias_name).unwrap();
        assert!(verifier.verify_server_cert(&leaf_der, std::slice::from_ref(&ca_der), &alias, &[], now).is_ok());

        // Unpinned host falls back to webpki-roots and rejects the private CA.
        let unpinned = ServerName::try_from("127.0.0.1").unwrap();
        assert!(verifier.verify_server_cert(&leaf_der, std::slice::from_ref(&ca_der), &unpinned, &[], now).is_err());

        // Wrong pin is rejected.
        let wrong = HostTlsVerifier::new(BTreeMap::from([("relay.local".into(), [0x55; 32])]), pq_provider()).unwrap();
        assert!(wrong.verify_server_cert(&leaf_der, std::slice::from_ref(&ca_der), &dns, &[], now).is_err());

        // Additive SSL_CERT_FILE bundle trusts an unpinned host signed by that CA,
        // while an explicit pin still overrides it.
        let dir = crate::test_tmp().join(format!("hc-ca-bundle-{}", crate::platform::random_hex()));
        std::fs::create_dir_all(&dir).unwrap();
        let pem_path = dir.join("proxy-ca.pem");
        std::fs::write(&pem_path, ca_cert.pem()).unwrap();
        let loaded = load_ca_bundle(&pem_path).unwrap();
        let with_extra = HostTlsVerifier::with_extra_roots(BTreeMap::new(), pq_provider(), &loaded).unwrap();
        assert!(with_extra.verify_server_cert(&leaf_der, &[], &dns, &[], now).is_ok());
        let pinned_wrong = HostTlsVerifier::with_extra_roots(
            BTreeMap::from([("relay.local".into(), [0x55; 32])]),
            pq_provider(),
            &loaded,
        )
        .unwrap();
        assert!(pinned_wrong.verify_server_cert(&leaf_der, &[ca_der], &dns, &[], now).is_err());

        // Missing or empty/garbage files fail soft.
        assert!(load_ca_bundle(&dir.join("missing.pem")).is_err());
        let garbage = dir.join("garbage.pem");
        std::fs::write(&garbage, "not a pem").unwrap();
        assert!(load_ca_bundle(&garbage).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn relay_url_rewrites_ipv6_and_rejects_credentials_or_non_loopback_http() {
        let v6 = relay_url("https://[::1]:8443").unwrap();
        assert_eq!(v6.as_str(), "https://ip6-00000000000000000000000000000001.herdr-net.invalid:8443/");
        assert!(is_loopback_url("https://[::1]:8443"));
        assert!(is_loopback_url("http://127.0.0.1:8080"));
        assert!(!is_loopback_url("https://relay-eu1.herdr.dev"));
        assert!(relay_url("https://user:pass@relay.example").is_err());
        assert!(relay_url("http://relay.example").is_err());
        assert!(relay_url("http://127.0.0.1:8080").is_ok());
    }

    #[test]
    fn binds_and_ip_classification() {
        assert_eq!(
            binds(true, 4000, 6000),
            vec![SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 4000), SocketAddr::new(Ipv6Addr::LOCALHOST.into(), 6000)]
        );
        assert_eq!(
            binds(false, 4000, 6000),
            vec![
                SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 4000),
                SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), 6000),
            ]
        );
        for addr in ["10.0.0.5", "172.16.4.2", "192.168.1.10", "100.65.10.2", "fd7a:115c:a1e0::42", "fd12:3456::1"] {
            assert!(is_private_ip(addr.parse().unwrap()), "{addr} should be private");
        }
        for addr in ["1.1.1.1", "203.0.113.10", "2001:db8::1", "127.0.0.1", "::1"] {
            assert!(!is_private_ip(addr.parse().unwrap()), "{addr} must not be private");
        }
        assert_eq!(route_prefix("100.87.26.114".parse().unwrap(), Some(32)), 10);
        assert_eq!(route_prefix("fd7a:115c:a1e0::1".parse().unwrap(), Some(128)), 48);
        assert_eq!(route_prefix("192.168.1.233".parse().unwrap(), Some(24)), 24);
        assert_eq!(route_prefix("127.0.0.1".parse().unwrap(), Some(8)), 0);
        assert_eq!(route_prefix("0.0.0.0".parse().unwrap(), Some(0)), 0);
    }
}
