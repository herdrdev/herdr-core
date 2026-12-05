use super::book::{HomeAddr, Server};
use iroh::endpoint::{BindError, BindOpts, ConnectError, ConnectingError, Connection, QuicTransportConfig, presets};
use iroh::{Endpoint, EndpointAddr, RelayMap, RelayMode, SecretKey, Watcher};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::{CryptoProvider, aws_lc_rs};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, RootCertStore, SignatureScheme, client::danger::*};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

pub(crate) const CORE_ALPN: &[u8] = b"herdr-core/0";
pub(crate) const SHARED_CORE_ALPN: &[u8] = b"herdr-core/1";
pub(crate) const HOME_ALPN: &[u8] = b"herdr-home/0";

mod resolver;

static PROVIDER: LazyLock<Arc<CryptoProvider>> = LazyLock::new(|| {
    let mut provider = aws_lc_rs::default_provider();
    provider.kx_groups = vec![aws_lc_rs::kx_group::X25519MLKEM768];
    Arc::new(provider)
});

pub(super) fn provider() -> Arc<CryptoProvider> {
    PROVIDER.clone()
}

pub(super) fn error(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}

pub(super) const KX_UPDATE: &str = "that device needs hc update";

pub(super) fn dial_kx_mismatch(err: &io::Error) -> bool {
    match err.get_ref().and_then(|err| err.downcast_ref::<ConnectError>()) {
        Some(ConnectError::Connecting { source, .. }) => incoming_kx_mismatch(source),
        Some(ConnectError::Connection { source, .. }) => quic_kx_mismatch(source),
        _ => false,
    }
}

fn incoming_kx_mismatch(err: &ConnectingError) -> bool {
    matches!(err, ConnectingError::ConnectionError { source, .. } if quic_kx_mismatch(source))
}

pub(super) fn log_incoming_kx_mismatch(err: &ConnectingError) {
    if incoming_kx_mismatch(err) {
        log_kx_mismatch();
    }
}

pub(super) fn quic_kx_mismatch(err: &noq::ConnectionError) -> bool {
    // Only rustls's local error identifies the reason. Remote close text is untrusted.
    matches!(err, noq::ConnectionError::TransportError(err) if
        err.crypto.as_deref().is_some_and(|source| tls_kx_mismatch(source)))
}

pub(super) fn tls_kx_mismatch(err: &(dyn std::error::Error + 'static)) -> bool {
    matches!(
        err.downcast_ref::<rustls::Error>(),
        Some(rustls::Error::PeerIncompatible(rustls::PeerIncompatible::NoKxGroupsInCommon))
    )
}

pub(super) fn log_kx_mismatch() {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|p| p.into_inner());
    let now = Instant::now();
    if last.is_none_or(|prev| now.duration_since(prev) >= Duration::from_secs(5)) {
        *last = Some(now);
        eprintln!("Home TLS key exchange failed: {KX_UPDATE}");
    }
}

#[derive(Debug)]
struct PinnedCa {
    sha256: [u8; 32],
    name: Option<ServerName<'static>>,
    /// When set, verify the server's leaf certificate against this identity regardless of the
    /// dialed address (used for public Homes whose fallback `known` IPs are excluded from the cert).
    cert_name: Option<ServerName<'static>>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedCa {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        server: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        use rustls::CertificateError;
        let identity = if let Some(cert_name) = &self.cert_name {
            cert_name.clone()
        } else {
            match (&self.name, server) {
                (Some(name), _) if name == server => name.clone(),
                (Some(_), _) => return Err(rustls::Error::InvalidCertificate(CertificateError::NotValidForName)),
                (None, ServerName::DnsName(name)) => resolver::ipv6_alias(name.as_ref())
                    .map_or_else(|| server.to_owned(), |ip| ServerName::IpAddress(IpAddr::V6(ip).into())),
                (None, _) => server.to_owned(),
            }
        };
        let ca = chain.last().filter(|ca| Sha256::digest(ca.as_ref()).as_slice() == self.sha256);
        let ca = ca.ok_or(rustls::Error::InvalidCertificate(CertificateError::UnknownIssuer))?;
        let mut roots = RootCertStore::empty();
        roots.add(ca.clone().into_owned())?;
        let verifier = WebPkiServerVerifier::builder_with_provider(roots.into(), self.provider.clone())
            .build()
            .map_err(|_| rustls::Error::InvalidCertificate(CertificateError::UnknownIssuer))?;
        verifier.verify_server_cert(leaf, &chain[..chain.len() - 1], &identity, ocsp, now)
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("Home requires TLS 1.3".into()))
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

pub(super) fn ca_config(server: ServerName<'static>, sha256: [u8; 32]) -> iroh_relay::tls::CaTlsConfig {
    pinned_ca(Some(server), None, sha256)
}

fn pinned_ca(
    name: Option<ServerName<'static>>,
    cert_name: Option<ServerName<'static>>,
    sha256: [u8; 32],
) -> iroh_relay::tls::CaTlsConfig {
    iroh_relay::tls::CaTlsConfig::custom_server_cert_verifier(Arc::new(move |provider| {
        Ok(Arc::new(PinnedCa { sha256, name: name.clone(), cert_name: cert_name.clone(), provider }))
    }))
}

fn relay(server: &Server, qad: Option<u16>) -> io::Result<iroh::RelayConfig> {
    let mut relay = iroh::RelayConfig::from(server.relay_url()?);
    relay.quic = qad.map(iroh_relay::RelayQuicConfig::new);
    Ok(relay)
}

pub(super) async fn add_relay_aliases(endpoint: &Endpoint, previous: &HomeAddr, next: &HomeAddr) -> io::Result<()> {
    if !next.relay_off {
        for server in next.known.iter().filter(|server| !previous.known.contains(server)) {
            let config = relay(server, next.qad)?;
            endpoint.insert_relay(config.url.clone(), Arc::new(config)).await;
        }
    }
    Ok(())
}

pub(super) async fn endpoint(
    key: SecretKey,
    alpns: &[&[u8]],
    home: Option<&HomeAddr>,
    binds: &[SocketAddr],
) -> io::Result<Endpoint> {
    let transport = QuicTransportConfig::builder()
        .keep_alive_interval(Duration::from_secs(12))
        .max_idle_timeout(Some(Duration::from_secs(30).try_into().expect("30 seconds is a QUIC timeout")))
        .build();
    let mut reports = iroh::NetReportConfig::default();
    reports.captive_portal_check = false;
    let mut builder = Endpoint::builder(presets::Minimal)
        .crypto_provider(provider())
        .secret_key(key)
        .alpns(alpns.iter().map(|alpn| alpn.to_vec()).collect())
        .transport_config(transport)
        .net_report_config(reports)
        .dns_resolver(iroh::dns::DnsResolver::custom(resolver::System))
        .clear_address_lookup()
        .clear_ip_transports();
    builder = match home.filter(|home| !home.relay_off) {
        Some(home) => {
            let relays = home.servers().map(|server| relay(server, home.qad)).collect::<io::Result<Vec<_>>>()?;
            let cert_name = (!home.loopback()).then(|| home.server.tls_name()).transpose()?;
            builder.relay_mode(RelayMode::Custom(RelayMap::from_iter(relays))).ca_tls_config(pinned_ca(
                None,
                cert_name,
                home.ca_sha256,
            ))
        }
        None => builder.relay_mode(RelayMode::Disabled),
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

pub(super) fn allows_incoming(home: &HomeAddr, addr: &iroh::endpoint::IncomingAddr) -> bool {
    if !home.relay_off {
        return true;
    }
    match addr {
        iroh::endpoint::IncomingAddr::Ip(sock) => home.allows_ip(sock.ip()),
        _ => false,
    }
}

fn route_prefix(ip: IpAddr, iface_prefix: Option<u8>) -> u8 {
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

pub(super) fn tailnet(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => ip.octets()[0] == 100 && (64..128).contains(&ip.octets()[1]),
        IpAddr::V6(ip) => ip.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

/// Private addresses reachable on a local network or tailnet (RFC 1918 LAN,
/// RFC 6598 tailnet/CGNAT, and IPv6 ULA including Tailscale).
pub(super) fn is_private_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.is_private() || tailnet(IpAddr::V4(v4)),
        IpAddr::V6(v6) => (v6.segments()[0] & 0xfe00) == 0xfc00,
    }
}

fn usable(ip: IpAddr) -> bool {
    !ip.is_loopback() && routable(ip)
}

pub(super) fn routable(ip: IpAddr) -> bool {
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

fn host_interface_ips(state: &netwatch::interfaces::State) -> impl Iterator<Item = IpAddr> + '_ {
    host_interface_nets(state).map(|(ip, _)| ip)
}

fn rank_private_ip(ip: IpAddr) -> (u8, IpAddr) {
    let ip = ip.to_canonical();
    let tier = match ip {
        IpAddr::V4(_) if tailnet(ip) => 0,
        IpAddr::V4(_) => 1,
        IpAddr::V6(_) if tailnet(ip) => 2,
        IpAddr::V6(_) => 3,
    };
    (tier, ip)
}

/// Active private (tailnet and LAN) addresses on this machine, preferring tailnet
/// IPv4, LAN IPv4, tailnet IPv6, then LAN ULA IPv6.
pub(super) async fn private_ips() -> Vec<IpAddr> {
    let state = netwatch::interfaces::State::new().await;
    let mut ips: Vec<IpAddr> =
        host_interface_ips(&state).map(|ip| ip.to_canonical()).filter(|ip| usable(*ip) && is_private_ip(*ip)).collect();
    ips.sort_by_key(|ip| rank_private_ip(*ip));
    ips.dedup();
    ips
}

pub(super) async fn known_servers(primary: &Server, bound: &[SocketAddr]) -> Vec<Server> {
    if primary.loopback() {
        return Vec::new();
    }
    let mut ips: BTreeSet<_> = bound.iter().map(|addr| addr.ip()).filter(|ip| usable(*ip)).collect();
    if bound.iter().any(|addr| addr.ip().is_unspecified()) {
        let state = netwatch::interfaces::State::new().await;
        ips.extend(host_interface_ips(&state).map(|ip| ip.to_canonical()).filter(|ip| {
            usable(*ip) && bound.iter().any(|addr| addr.ip().is_unspecified() && addr.is_ipv4() == ip.is_ipv4())
        }));
    }
    ips.into_iter()
        .filter_map(|ip| Server::new(ip.to_string(), primary.port).ok())
        .filter(|candidate| candidate != primary)
        .take(8)
        .collect()
}

/// Bind addresses for the Home service itself. Private Homes bind only this
/// machine's private (LAN and tailnet) addresses (or loopback when offline);
/// public Homes with a locally assigned `--ip` bind only that IP plus loopback
/// for the Home's own relay client; other public Homes bind all interfaces.
pub(super) async fn binds_for_home(home: &HomeAddr) -> Vec<SocketAddr> {
    let port = home.server.port;
    if !home.relay_off
        && !home.loopback()
        && let Ok(ip) = home.server.host.parse::<IpAddr>()
    {
        let ip = ip.to_canonical();
        if !ip.is_unspecified() && !ip.is_loopback() {
            let state = netwatch::interfaces::State::new().await;
            if host_interface_ips(&state).any(|assigned| assigned.to_canonical() == ip) {
                return vec![SocketAddr::new(ip, port), SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port)];
            }
        }
    }
    binds(home, port, port).await
}

pub(super) async fn binds(home: &HomeAddr, v4: u16, v6: u16) -> Vec<SocketAddr> {
    if home.loopback() {
        return vec![SocketAddr::new(Ipv4Addr::LOCALHOST.into(), v4), SocketAddr::new(Ipv6Addr::LOCALHOST.into(), v6)];
    }
    if home.relay_off {
        let addrs: Vec<SocketAddr> =
            private_ips().await.into_iter().map(|ip| SocketAddr::new(ip, if ip.is_ipv4() { v4 } else { v6 })).collect();
        if !addrs.is_empty() {
            return addrs;
        }
        return vec![SocketAddr::new(Ipv4Addr::LOCALHOST.into(), v4), SocketAddr::new(Ipv6Addr::LOCALHOST.into(), v6)];
    }
    vec![SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), v4), SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), v6)]
}

pub(super) fn free_port(mut addr: SocketAddr) -> SocketAddr {
    if addr.port() != 0 && UdpSocket::bind(addr).is_err_and(|err| err.kind() == io::ErrorKind::AddrInUse) {
        addr.set_port(0);
    }
    addr
}

pub(super) async fn control_addr(home: &HomeAddr) -> io::Result<EndpointAddr> {
    let mut address = EndpointAddr::new(home.key);
    for server in home.servers() {
        if home.relay_off {
            if let Ok(addrs) = tokio::net::lookup_host((server.host.as_str(), server.port)).await {
                for addr in addrs.filter(|addr| home.allows_ip(addr.ip())) {
                    address = address.with_ip_addr(addr);
                }
            }
        } else {
            address = address.with_relay_url(server.relay_url()?);
        }
    }
    Ok(address)
}

pub(super) fn is_transient_bind_error(err: &io::Error) -> bool {
    matches!(err.kind(), io::ErrorKind::AddrInUse | io::ErrorKind::AddrNotAvailable)
}

pub(super) async fn wait_network_change() {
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

pub(super) async fn watch_network(endpoint: &Endpoint) -> ! {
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

pub(super) fn log_paths(conn: Connection, peer: iroh::EndpointId) {
    use n0_future::StreamExt;
    tokio::spawn(async move {
        let mut paths = conn.paths_stream();
        let mut last = Vec::new();
        while let Some(list) = paths.next().await {
            let current: Vec<_> =
                list.iter().filter(|path| path.is_selected()).map(|path| path.remote_addr().clone()).collect();
            if !current.is_empty() && current != last {
                eprintln!("core: home line {peer}: {current:?}");
                last = current;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_classic_only_peer_cannot_connect_in_either_direction() {
        let bind: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let hybrid = endpoint(SecretKey::generate(), &[HOME_ALPN], None, &[bind]).await.unwrap();
        let mut classic = rustls::crypto::aws_lc_rs::default_provider();
        classic.kx_groups = vec![rustls::crypto::aws_lc_rs::kx_group::X25519];
        let classic = Endpoint::builder(presets::Minimal)
            .crypto_provider(Arc::new(classic))
            .alpns(vec![HOME_ALPN.to_vec()])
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
                let dial = client.connect(addr(server), HOME_ALPN);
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
    fn private_ip_classification_covers_lan_and_tailnet_and_excludes_public() {
        for addr in ["10.0.0.5", "172.16.4.2", "192.168.1.10", "100.65.10.2", "fd7a:115c:a1e0::42", "fd12:3456::1"] {
            let ip: IpAddr = addr.parse().unwrap();
            assert!(is_private_ip(ip), "{addr} should be private");
        }
        for addr in ["1.1.1.1", "203.0.113.10", "2001:db8::1", "127.0.0.1", "::1"] {
            let ip: IpAddr = addr.parse().unwrap();
            assert!(!is_private_ip(ip), "{addr} must not be classified as private LAN/tailnet");
        }
        let mut ranked: Vec<IpAddr> =
            ["fd12::1", "192.168.1.5", "fd7a:115c:a1e0::1", "100.65.10.2"].iter().map(|s| s.parse().unwrap()).collect();
        ranked.sort_by_key(|ip| rank_private_ip(*ip));
        assert_eq!(
            ranked,
            vec![
                "100.65.10.2".parse::<IpAddr>().unwrap(),
                "192.168.1.5".parse::<IpAddr>().unwrap(),
                "fd7a:115c:a1e0::1".parse::<IpAddr>().unwrap(),
                "fd12::1".parse::<IpAddr>().unwrap(),
            ]
        );
    }

    #[test]
    fn route_prefix_uses_tailnet_range_and_lan_subnet() {
        assert_eq!(route_prefix("100.87.26.114".parse().unwrap(), Some(32)), 10);
        assert_eq!(route_prefix("fd7a:115c:a1e0::1".parse().unwrap(), Some(128)), 48);
        assert_eq!(route_prefix("192.168.1.233".parse().unwrap(), Some(24)), 24);
        assert_eq!(route_prefix("127.0.0.1".parse().unwrap(), Some(8)), 0);
        assert_eq!(route_prefix("0.0.0.0".parse().unwrap(), Some(0)), 0);
    }

    #[test]
    fn private_home_rejects_public_and_relayed_incoming_addrs() {
        let priv_home = HomeAddr {
            key: SecretKey::generate().public(),
            ca_sha256: [0; 32],
            server: Server::new("192.168.1.10".into(), 7501).unwrap(),
            known: Vec::new(),
            qad: None,
            relay_off: true,
        };
        assert!(allows_incoming(&priv_home, &iroh::endpoint::IncomingAddr::Ip("192.168.1.20:1234".parse().unwrap())));
        assert!(allows_incoming(&priv_home, &iroh::endpoint::IncomingAddr::Ip("100.65.0.2:1234".parse().unwrap())));
        assert!(allows_incoming(&priv_home, &iroh::endpoint::IncomingAddr::Ip("127.0.0.1:1234".parse().unwrap())));
        assert!(!allows_incoming(&priv_home, &iroh::endpoint::IncomingAddr::Ip("203.0.113.5:1234".parse().unwrap())));
        assert!(!allows_incoming(&priv_home, &iroh::endpoint::IncomingAddr::Ip("[2001:db8::1]:1234".parse().unwrap())));
        assert!(!allows_incoming(
            &priv_home,
            &iroh::endpoint::IncomingAddr::Relay {
                url: "https://127.0.0.1:443".parse().unwrap(),
                endpoint_id: SecretKey::generate().public(),
            }
        ));
    }

    #[tokio::test]
    async fn public_home_with_locally_assigned_ip_binds_only_that_ip_plus_loopback() {
        let Some(local_ip) = private_ips().await.into_iter().next() else { return };
        let home = HomeAddr {
            key: SecretKey::generate().public(),
            ca_sha256: [0; 32],
            server: Server::new(local_ip.to_string(), 8443).unwrap(),
            known: Vec::new(),
            qad: Some(8443),
            relay_off: false,
        };
        let binds = binds_for_home(&home).await;
        assert_eq!(binds, vec![SocketAddr::new(local_ip, 8443), SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 8443)]);
        assert!(known_servers(&home.server, &binds).await.is_empty());
    }
}
