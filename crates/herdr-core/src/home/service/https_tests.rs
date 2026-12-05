use super::*;
use rustls::pki_types::ServerName;
use std::net::IpAddr;

#[test]
fn per_ip_connection_limits_isolate_flooding_sources() {
    let a: IpAddr = "198.51.100.1".parse().unwrap();
    let a_v4mapped: IpAddr = "::ffff:198.51.100.1".parse().unwrap();
    let b: IpAddr = "198.51.100.2".parse().unwrap();
    let v6_a1: IpAddr = "2001:db8:1:2::1".parse().unwrap();
    let v6_a2: IpAddr = "2001:db8:1:3::9999".parse().unwrap();
    let v6_other: IpAddr = "2001:db8:2:1::1".parse().unwrap();

    let conns = Arc::new(ConnLimit::default());
    let mut guards = Vec::new();
    for _ in 0..MAX_CONNS_PER_IP {
        guards.push(conns.try_acquire(a).expect("under per-IP conn cap"));
    }
    assert!(conns.try_acquire(a).is_none(), "flooding IP hits per-IP conn cap");
    assert!(conns.try_acquire(a_v4mapped).is_none(), "v4-mapped IP shares v4 bucket");
    assert!(conns.try_acquire(b).is_some(), "other IP is unaffected");
    guards.pop();
    assert!(conns.try_acquire(a).is_some(), "slot returns on drop");

    let mut v6_guards = Vec::new();
    for _ in 0..MAX_CONNS_PER_IP {
        v6_guards.push(conns.try_acquire(v6_a1).expect("under /48 cap"));
    }
    assert!(conns.try_acquire(v6_a2).is_none(), "second subnet in same /48 shares bucket");
    assert!(conns.try_acquire(v6_other).is_some(), "different /48 is unaffected");
}

#[tokio::test]
async fn stalled_tls_handshake_closes_within_tight_timeout() {
    let running = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = running.local_addr().unwrap();
    let state =
        State::with_leaf(super::super::Server::try_from("127.0.0.1:443".to_string()).unwrap(), None, false).unwrap();
    let (tls, _) = server_tls(&state).unwrap();
    let shared = Arc::new(Shared::new(std::path::PathBuf::new(), state));
    let relay = RelayService::new(
        Handlers::default(),
        Default::default(),
        None,
        iroh_relay::KeyCache::new(16),
        shared.clone(),
        Arc::new(Metrics::default()),
    );
    let conns = Arc::new(ConnLimit::default());
    let client = tokio::spawn(async move {
        let _stream = TcpStream::connect(addr).await.unwrap();
        tokio::time::sleep(Duration::from_secs(10)).await;
    });
    let (stream, peer) = running.accept().await.unwrap();
    let guard = conns.try_acquire(peer.ip().to_canonical()).unwrap();
    let start = std::time::Instant::now();
    connection(stream, peer.ip(), guard, shared, Some(relay), acceptor(&tls)).await;
    assert!(start.elapsed() < Duration::from_secs(4), "TLS timeout took {:?}", start.elapsed());
    client.abort();
}

#[test]
fn privileged_port_permission_denied_explains_how_to_fix() {
    let low = format_bind_error(
        "0.0.0.0:443".parse().unwrap(),
        io::Error::new(io::ErrorKind::PermissionDenied, "permission denied"),
    );
    assert_eq!(low.kind(), io::ErrorKind::PermissionDenied);
    assert!(low.to_string().contains("ports below 1024"));
    assert!(low.to_string().contains("--port"));

    let high = format_bind_error(
        "0.0.0.0:8443".parse().unwrap(),
        io::Error::new(io::ErrorKind::PermissionDenied, "permission denied"),
    );
    assert!(!high.to_string().contains("ports below 1024"));

    let busy =
        format_bind_error("0.0.0.0:443".parse().unwrap(), io::Error::new(io::ErrorKind::AddrInUse, "address in use"));
    assert_eq!(busy.kind(), io::ErrorKind::AddrInUse);
}

#[test]
fn public_cert_hides_private_addresses_and_uses_neutral_names() {
    let params = ca_params();
    let mut names = params.distinguished_name.iter();
    assert_eq!(names.next(), Some((&DnType::CommonName, &rcgen::DnValue::Utf8String("localhost".into()))));
    assert!(names.next().is_none());

    let mut state =
        State::with_leaf(super::super::Server::try_from("home.example.com:8443".to_string()).unwrap(), None, false)
            .unwrap();
    state.addr.known = vec![
        super::super::Server::try_from("192.168.1.42:8443".to_string()).unwrap(),
        super::super::Server::try_from("100.64.0.10:8443".to_string()).unwrap(),
    ];
    issue_leaf(&mut state).unwrap();
    assert!(!state.ca.windows(b"Herdr".len()).any(|w| w == b"Herdr"));
    assert!(!state.cert.windows(b"Herdr".len()).any(|w| w == b"Herdr"));
    assert!(state.cert.windows(b"home.example.com".len()).any(|w| w == b"home.example.com"));
    // IPv4 SANs are encoded as 4 raw octets in the X.509 IPAddress SAN extension.
    assert!(!state.cert.windows(4).any(|w| w == [192, 168, 1, 42]));
    assert!(!state.cert.windows(4).any(|w| w == [100, 64, 0, 10]));

    // Private Homes still include their Tailscale fallback addresses.
    let mut private =
        State::with_leaf(super::super::Server::try_from("100.64.0.10:8443".to_string()).unwrap(), None, true).unwrap();
    private.addr.known = vec![super::super::Server::try_from("100.64.0.11:8443".to_string()).unwrap()];
    issue_leaf(&mut private).unwrap();
    assert!(private.cert.windows(4).any(|w| w == [100, 64, 0, 10]));
    assert!(private.cert.windows(4).any(|w| w == [100, 64, 0, 11]));
}

#[tokio::test]
async fn address_discovery_uses_the_bound_http_families() {
    let state = State::with_leaf(super::super::Server::new("localhost".into(), 443).unwrap(), None, false).unwrap();
    let pin = state.addr.ca_sha256;
    let mut state: State = serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
    issue_leaf(&mut state).unwrap();
    let (tls, _) = server_tls(&state).unwrap();
    let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = udp.local_addr().unwrap().port();
    drop(udp);
    let v4 = listener("127.0.0.1:0".parse().unwrap()).unwrap();
    let one = address_discovery(&tls, &[v4], port, false).unwrap();
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    assert_eq!(one[0].quic_addr(), Some(addr));
    let mut client = ca_config(ServerName::from(addr.ip()), pin).client_config(provider()).unwrap();
    client.alpn_protocols = vec![ALPN_QUIC_ADDR_DISC.to_vec()];
    let client = noq::crypto::rustls::QuicClientConfig::try_from(client).unwrap();
    let ep = noq::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let connecting = ep.connect_with(noq::ClientConfig::new(Arc::new(client)), addr, "127.0.0.1").unwrap();
    let conn = tokio::time::timeout(QAD_ESTABLISH_TIMEOUT, connecting).await.unwrap().unwrap();
    let data = conn.handshake_data().unwrap().downcast::<noq::crypto::rustls::HandshakeData>().unwrap();
    assert_eq!(data.negotiated_key_exchange_group, Some(rustls::NamedGroup::X25519MLKEM768));
    drop(one);

    if let Ok(v6) = listener("[::1]:0".parse().unwrap()) {
        let v4 = listener("127.0.0.1:0".parse().unwrap()).unwrap();
        let both = address_discovery(&tls, &[v4, v6], 0, false).unwrap();
        assert_eq!(both.len(), if crate::platform::QAD_IPV6_LOOPBACK { 2 } else { 1 });
        if crate::platform::QAD_IPV6_LOOPBACK {
            assert!(both[0].quic_addr().unwrap().is_ipv6());
        }
        assert!(both.last().unwrap().quic_addr().unwrap().is_ipv4());
    }
}

#[tokio::test]
async fn enrollment_negotiates_hybrid_and_limits_the_request_body() {
    let running = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = running.local_addr().unwrap();
    let state =
        State::with_leaf(super::super::Server::new(addr.ip().to_string(), addr.port()).unwrap(), None, false).unwrap();
    let (tls, _) = server_tls(&state).unwrap();
    let home = state.addr.clone();
    let shared = Arc::new(Shared::new(std::path::PathBuf::new(), state));
    let relay = RelayService::new(
        Handlers::default(),
        Default::default(),
        None,
        iroh_relay::KeyCache::new(16),
        shared.clone(),
        Arc::new(Metrics::default()),
    );
    let server = tokio::spawn(async move {
        for saturated in [false, false, true, true] {
            let _permits = saturated.then(|| shared.join_limit.try_acquire_many(MAX_JOIN_INFLIGHT as u32).unwrap());
            let (stream, _) = running.accept().await.unwrap();
            let stream = acceptor(&tls).accept(stream).await.unwrap();
            assert_eq!(
                stream.get_ref().1.negotiated_key_exchange_group().unwrap().name(),
                rustls::NamedGroup::X25519MLKEM768,
            );
            let service = hyper::service::service_fn(|request| {
                let (shared, relay) = (shared.clone(), relay.clone());
                async move {
                    Ok::<_, Infallible>(
                        dispatch(request, addr.ip(), shared, Some(relay), Arc::new(tokio::sync::Notify::new())).await,
                    )
                }
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .keep_alive(false)
                .serve_connection(TokioIo::new(stream), service)
                .await;
        }
    });
    // A JSON string is not an enrollment. At 4 KiB it reaches decoding, above it the body is rejected.
    for (size, expected) in [
        (4096, StatusCode::FORBIDDEN),
        (4097, StatusCode::BAD_REQUEST),
        (4096, StatusCode::TOO_MANY_REQUESTS),
        (4097, StatusCode::BAD_REQUEST),
    ] {
        let (status, _) = post(&home, JOIN_PATH, &"a".repeat(size - 2)).await.unwrap();
        assert_eq!(status, expected);
    }
    server.await.unwrap();
}

#[tokio::test]
async fn the_pinned_ca_still_requires_the_correct_ip_san() {
    let running = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = running.local_addr().unwrap();
    let state =
        State::with_leaf(super::super::Server::try_from("127.0.0.2:443".to_string()).unwrap(), None, false).unwrap();
    let (tls, _) = server_tls(&state).unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = running.accept().await.unwrap();
        assert!(acceptor(&tls).accept(stream).await.is_err());
    });
    let wrong: IpAddr = "127.0.0.3".parse().unwrap();
    let config = ca_config(ServerName::from(wrong), state.addr.ca_sha256).client_config(provider()).unwrap();
    let stream = TcpStream::connect(addr).await.unwrap();
    let rejected =
        tokio_rustls::TlsConnector::from(Arc::new(config)).connect(ServerName::from(wrong), stream).await.unwrap_err();
    assert!(rejected.to_string().contains("not valid for name"), "{rejected}");
    server.await.unwrap();
}

#[tokio::test]
async fn relay_upgrade_holds_conn_guard_until_auth_or_timeout() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let running = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = running.local_addr().unwrap();
    let state =
        State::with_leaf(super::super::Server::try_from("127.0.0.1:443".to_string()).unwrap(), None, false).unwrap();
    let (tls, _) = server_tls(&state).unwrap();
    let ca_sha = state.addr.ca_sha256;
    let shared = Arc::new(Shared::new(std::path::PathBuf::new(), state));
    let relay = RelayService::new(
        Handlers::default(),
        Default::default(),
        None,
        iroh_relay::KeyCache::new(16),
        shared.clone(),
        Arc::new(Metrics::default()),
    );
    let conns = Arc::new(ConnLimit::default());
    let server = tokio::spawn({
        let conns = conns.clone();
        async move {
            let (stream, peer) = running.accept().await.unwrap();
            let guard = conns.try_acquire(peer.ip().to_canonical()).unwrap();
            connection(stream, peer.ip(), guard, shared, Some(relay), acceptor(&tls)).await;
        }
    });
    let ip: IpAddr = "127.0.0.1".parse().unwrap();
    let cfg = ca_config(ServerName::from(ip), ca_sha).client_config(provider()).unwrap();
    let tcp = TcpStream::connect(addr).await.unwrap();
    let mut client = tokio_rustls::TlsConnector::from(Arc::new(cfg)).connect(ServerName::from(ip), tcp).await.unwrap();
    assert_eq!(client.get_ref().1.negotiated_key_exchange_group().unwrap().name(), rustls::NamedGroup::X25519MLKEM768,);
    client
        .write_all(
            b"GET /relay HTTP/1.1\r\n\
              Host: 127.0.0.1\r\n\
              Upgrade: websocket\r\n\
              Connection: upgrade\r\n\
              Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
              Sec-WebSocket-Version: 13\r\n\
              Sec-WebSocket-Protocol: iroh-relay-v2\r\n\r\n",
        )
        .await
        .unwrap();
    let mut buf = [0u8; 512];
    let n = client.read(&mut buf).await.unwrap();
    assert!(buf[..n].starts_with(b"HTTP/1.1 101"), "unexpected response: {:?}", &buf[..n.min(64)]);
    tokio::time::sleep(Duration::from_millis(150)).await;
    let held = conns.0.lock().unwrap().get(&source_key(ip)).copied().unwrap_or(0);
    assert_eq!(held, 1, "unauthenticated upgraded relay socket must keep holding ConnGuard");
    server.abort();
}

#[tokio::test]
async fn accept_rotates_start_index_across_multiple_listeners() {
    let l1 = listener("127.0.0.1:0".parse().unwrap()).unwrap();
    let l2 = listener("127.0.0.1:0".parse().unwrap()).unwrap();
    let a1 = l1.local_addr().unwrap();
    let a2 = l2.local_addr().unwrap();
    let _c1 = TcpStream::connect(a1).await.unwrap();
    let _c2 = TcpStream::connect(a2).await.unwrap();
    let _c3 = TcpStream::connect(a1).await.unwrap();
    let listeners = [l1, l2];
    let mut turn = 0;
    let (s1, _) = accept(&listeners, &mut turn).await.unwrap();
    let (s2, _) = accept(&listeners, &mut turn).await.unwrap();
    assert_eq!(s1.local_addr().unwrap(), a1);
    assert_eq!(s2.local_addr().unwrap(), a2, "second listener must not be starved while first has queued connections");
}
