use crate::*;
use tokio::io::AsyncBufReadExt;

fn phone_provider() -> std::sync::Arc<rustls::crypto::CryptoProvider> {
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider.kx_groups = vec![rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768];
    std::sync::Arc::new(provider)
}

fn assert_hybrid(conn: &iroh::endpoint::Connection) {
    let handshake = conn.handshake_data().unwrap().downcast::<noq::crypto::rustls::HandshakeData>().unwrap();
    assert_eq!(handshake.negotiated_key_exchange_group, Some(rustls::NamedGroup::X25519MLKEM768));
}

#[test]
fn cores_attach_from_cached_direct_hints_and_lose_access_on_removal() {
    let home = Home::new();
    let a = Session::new();
    let b = Session::new();
    join(&a, &home.invite(), &["--name", "desk"]);
    let second = join(&b, &home.invite(), &["--name", "box"]);
    let status = || machine(&a, "box");
    eventually(Duration::from_secs(15), || status()["state"] == "connected");
    assert_eq!(status()["home"], true);
    let key = second["key"].as_str().unwrap();
    let a_state = a.root.join("state/herdr-core/test");
    let b_state = b.root.join("state/herdr-core/test");
    eventually(Duration::from_secs(8), || {
        let Ok(bytes) = std::fs::read(a_state.join("home-hints.json")) else { return false };
        let cache: Value = serde_json::from_slice(&bytes).unwrap_or_default();
        cache[key].as_array().is_some_and(|hints| !hints.is_empty())
    });
    let port = std::fs::read(b_state.join("home-udp.json")).unwrap();
    home.0.json(&["home", "stop"]);
    assert!(b.hc(&["server", "restart"]).status.success());
    assert!(a.hc(&["server", "restart"]).status.success());
    eventually(Duration::from_secs(15), || {
        status()["state"] == "connected" && a.hc(&["exec", "--on", "box", "true"]).status.success()
    });
    assert_eq!(std::fs::read(b_state.join("home-udp.json")).unwrap(), port);
    let run = a.json(&["run", "--bg", "--on", "box", "stty raw -echo; printf 'ready'; cat"]);
    let address = run["address"].as_str().unwrap();
    let list = a.json(&["ls", "--on", "box"]);
    let terminals = list["terminals"].as_array().unwrap();
    assert_eq!(terminals.len(), 1);
    assert_eq!(terminals[0]["address"], address);
    let mut viewer = Viewer::attach(&a, address, 80, 24, json!({}));
    viewer.shows("ready");
    viewer.typed(b"direct");
    viewer.shows("direct");

    let state = home.state();
    let (_, port) = state["addr"]["server"].as_str().unwrap().rsplit_once(':').unwrap();
    home.0.json(&["home", "init", "--ip", "127.0.0.1", "--port", port]);
    eventually(Duration::from_secs(25), || {
        [a_state.as_path(), b_state.as_path()].into_iter().all(|state| {
            let logs = std::fs::read_to_string(state.join("core.log")).unwrap_or_default();
            logs.matches("Home control connected").count() >= 2
        })
    });
    let running = b.root.join("exec-running");
    let mut exec = a
        .cmd()
        .args([
            "exec",
            "--on",
            "box",
            "--",
            "sh",
            "-c",
            "echo $$ > \"$1\"; exec sleep 30",
            "sh",
            running.to_str().unwrap(),
        ])
        .spawn()
        .unwrap();
    eventually(Duration::from_secs(3), || running.is_file());
    let start = Instant::now();
    home.0.json(&["home", "rm", "box"]);
    viewer.until("revoked viewer to close", |viewer| viewer.closed.is_some());
    assert!(start.elapsed() < Duration::from_secs(1));
    eventually(Duration::from_secs(1), || exec.try_wait().unwrap().is_some_and(|status| !status.success()));
}

#[tokio::test]
async fn coreless_client_attaches_over_the_relay_with_no_ip_transport() {
    use herdr_core::wire;
    use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMap, RelayMode, RelayUrl, SecretKey, endpoint::presets};

    let home = Home::start("--host", "localhost");
    let invite = home.invite();
    let before = home.state();
    home.0.json(&["home", "stop"]);
    let mut expired = before.clone();
    expired["leaf_expires_at"] = json!(0);
    std::fs::write(home.0.root.join("state/herdr-home/test/home.json"), serde_json::to_vec(&expired).unwrap()).unwrap();
    let (_, port) = before["addr"]["server"].as_str().unwrap().rsplit_once(':').unwrap();
    home.0.json(&["home", "init", "--host", "localhost", "--port", port]);
    let service = home.state();
    assert_eq!(service["ca"], before["ca"]);
    assert_ne!(service["cert"], before["cert"]);
    let server = Session::new();
    let server_key: EndpointId = join(&server, &invite, &["--name", "desk"])["key"].as_str().unwrap().parse().unwrap();
    let client = Session::new();
    let joined = join_client(&client, &home.invite(), None);
    let state = |session: &Session, file: &str| -> Value {
        serde_json::from_slice(&std::fs::read(session.root.join("state/herdr-core/test").join(file)).unwrap()).unwrap()
    };
    let local = state(&client, "home-member.json");
    eventually(Duration::from_secs(8), || {
        let cache = state(&server, "home-member.json");
        let book: Value = serde_json::from_str(cache["snapshot"]["book"]["payload"].as_str().unwrap()).unwrap();
        book["members"].get(joined["key"].as_str().unwrap()).is_some()
    });
    let key = SecretKey::from_bytes(&serde_json::from_value(local["key"].clone()).unwrap());
    let ca: Vec<u8> = serde_json::from_value(service["ca"].clone()).unwrap();
    let relay: RelayUrl = format!("https://{}", service["addr"]["server"].as_str().unwrap()).parse().unwrap();
    let endpoint = Endpoint::builder(presets::Minimal)
        .crypto_provider(phone_provider())
        .secret_key(key)
        .clear_ip_transports()
        .relay_mode(RelayMode::Custom(RelayMap::from_iter([relay.clone()])))
        .ca_tls_config(iroh_relay::tls::CaTlsConfig::custom_roots([ca.into()]))
        .bind()
        .await
        .unwrap();
    let run = server.json(&["run", "--bg", "stty raw -echo; printf 'hello phone'; cat"]);
    let test = async {
        let conn =
            endpoint.connect(EndpointAddr::new(server_key).with_relay_url(relay), b"herdr-core/0").await.unwrap();
        assert_hybrid(&conn);
        let (mut tx, rx) = conn.open_bi().await.unwrap();
        let mut rx = tokio::io::BufReader::new(rx);
        tx.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"hello\",\"params\":{\"framed\":true}}\n")
            .await
            .unwrap();
        let mut line = String::new();
        rx.read_line(&mut line).await.unwrap();
        let hello: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(hello["result"]["framed"], true);
        for (method, params) in super::security::admin_calls() {
            let request = json!({"jsonrpc": "2.0", "id": 2, "method": method, "params": params});
            tx.write_all(&wire::encode(0, wire::DATA, request.to_string().as_bytes())).await.unwrap();
            let (_, _, bytes) = wire::read_frame(&mut rx).await.unwrap().unwrap();
            let reply: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(reply["error"]["data"]["kind"], "denied", "{method}: {reply}");
        }
        let attach = json!({"jsonrpc":"2.0", "id":2, "method":"terminal.attach", "params":{"terminal":run["address"], "cols":80, "rows":24}});
        tx.write_all(&wire::encode(0, wire::DATA, attach.to_string().as_bytes())).await.unwrap();
        let (_, _, reply) = wire::read_frame(&mut rx).await.unwrap().unwrap();
        let reply: Value = serde_json::from_slice(&reply).unwrap();
        let channel = reply["result"]["channel"].as_u64().unwrap() as u32;
        loop {
            let (stream, kind, bytes) = wire::read_frame(&mut rx).await.unwrap().unwrap();
            if stream == channel && kind == wire::DATA && String::from_utf8_lossy(&bytes).contains("hello phone") {
                break;
            }
        }
        assert!(conn.paths().iter().any(|path| path.is_selected() && path.is_relay()));
        tx.write_all(&wire::encode(channel, wire::DATA, b"echo-one")).await.unwrap();
        loop {
            let (stream, kind, bytes) = wire::read_frame(&mut rx).await.unwrap().unwrap();
            if stream == channel && kind == wire::DATA && bytes.windows(8).any(|part| part == b"echo-one") {
                break;
            }
        }
        let machines = server.json(&["machine", "ls"]);
        assert_eq!(machines["machines"].as_array().unwrap().len(), 1);
        assert_eq!(machines["machines"][0]["id"], service["designated"]);
    };
    tokio::time::timeout(Duration::from_secs(15), test).await.unwrap();
}

#[tokio::test]
async fn a_same_instance_can_replace_its_stream_and_then_its_connection() {
    use iroh::{
        Endpoint, EndpointAddr, RelayMode, SecretKey,
        endpoint::{Connection, RecvStream, SendStream, presets},
    };
    use tokio::io::BufReader;

    async fn open(conn: &Connection, identity: &Value) -> (SendStream, BufReader<RecvStream>) {
        let (mut tx, rx) = conn.open_bi().await.unwrap();
        let mut rx = BufReader::new(rx);
        let hello = json!({"jsonrpc":"2.0","id":1,"method":"hello","params":{"framed":true,"core":identity}});
        tx.write_all(format!("{hello}\n").as_bytes()).await.unwrap();
        let mut line = String::new();
        rx.read_line(&mut line).await.unwrap();
        let reply: Value = serde_json::from_str(&line).expect(&line);
        assert_eq!(reply["result"]["framed"], true, "{reply}");
        (tx, rx)
    }

    let home = Home::new();
    let receiver = &home.0;
    let sender = Session::new();
    let joined = join(&sender, &home.invite(), &["--name", "sender"]);
    eventually(Duration::from_secs(8), || machine(receiver, "sender")["state"] == "connected");
    let identity = sender.json(&["server", "status"])["core"].clone();
    let local = load(&sender, "state/herdr-core/test/home-member.json");
    let key = SecretKey::from_bytes(&serde_json::from_value(local["key"].clone()).unwrap());
    sender.json(&["server", "stop"]);
    let owner = receiver.json(&["home", "ls"])["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|member| member["key"] != joined["key"])
        .unwrap()["key"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let port = load(receiver, "state/herdr-core/test/home-udp.json")["v4"].as_u64().unwrap();
    let address = EndpointAddr::new(owner).with_ip_addr(format!("127.0.0.1:{port}").parse().unwrap());
    let endpoint = Endpoint::builder(presets::Minimal)
        .crypto_provider(phone_provider())
        .secret_key(key)
        .relay_mode(RelayMode::Disabled)
        .bind()
        .await
        .unwrap();
    let dial = async || {
        let conn = endpoint.connect(address.clone(), b"herdr-core/1").await.unwrap();
        assert_hybrid(&conn);
        assert!(conn.paths().iter().any(|path| path.is_selected() && !path.is_relay()));
        let (mut tx, mut rx) = conn.open_bi().await.unwrap();
        tx.write_all(&[37; 32]).await.unwrap();
        tx.finish().unwrap();
        rx.read_exact(&mut [0; 32]).await.unwrap();
        conn
    };
    let exercise = async {
        let first = dial().await;
        let (_first_tx, mut first_rx) = open(&first, &identity).await;
        let (_replacement_tx, _replacement_rx) = open(&first, &identity).await;
        let old_stream = herdr_core::wire::read_frame(&mut first_rx).await;
        assert!(matches!(old_stream, Ok(None) | Err(_)));
        let newer = dial().await;
        let (_tx, _rx) = open(&newer, &identity).await;
        assert!(first.close_reason().is_some());
    };
    tokio::time::timeout(Duration::from_secs(3), exercise).await.unwrap();
    endpoint.close().await;
}

#[test]
fn a_home_core_cannot_claim_an_existing_ssh_machine() {
    let home = Home::new();
    let mut desk = Session::new();
    let claimant = Session::new();
    desk.env.push(common::fake_ssh(&desk, &[("sshbox", &claimant)]));
    desk.json(&["machine", "add", "sshbox"]);
    let claimant_id = machine(&desk, "sshbox")["id"].clone();
    let ssh_ready = || machine(&desk, "sshbox")["state"] == "connected";
    eventually(Duration::from_secs(5), ssh_ready);
    join(&desk, &home.invite(), &["--name", "desk"]);
    home.0.json(&["home", "access", "desk", "--outbound", "off"]);
    join(&claimant, &home.invite(), &["--name", "claimant"]);
    eventually(Duration::from_secs(8), || {
        let m = machine(&claimant, "desk");
        m["state"] == "unreachable" && m["why"].as_str().is_some_and(|w| w.contains("hc machine rm sshbox"))
    });
    assert_eq!(machine(&desk, "sshbox")["id"], claimant_id);
    assert_eq!(machine(&desk, "sshbox")["shadows_home"], "claimant");
    assert_eq!(desk.json(&["home", "status"])["shadowed"], json!([{"member": "claimant", "machine": "sshbox"}]));
    // Blocking the colliding member clears both machine ls shadows_home and home status shadowed.
    desk.json(&["home", "block", "claimant"]);
    assert!(machine(&desk, "sshbox").get("shadows_home").is_none());
    assert!(desk.json(&["home", "status"]).get("shadowed").is_none());
    desk.json(&["home", "block", "claimant", "--off"]);
    assert_eq!(machine(&desk, "sshbox")["shadows_home"], "claimant");
    assert_eq!(desk.json(&["home", "status"])["shadowed"], json!([{"member": "claimant", "machine": "sshbox"}]));
    assert!(machine(&desk, "claimant").is_null());
    assert_eq!(machine(&desk, "sshbox")["state"], "connected");
    assert!(desk.hc(&["exec", "--on", "sshbox", "true"]).status.success());

    // Even with outbound access enabled, sshbox still hides claimant until removed; removing sshbox reveals Home immediately.
    home.0.json(&["home", "access", "desk", "--outbound", "on"]);
    eventually(Duration::from_secs(5), || machine(&desk, "sshbox")["shadows_home"] == "claimant");
    assert!(machine(&desk, "claimant").is_null());
    desk.json(&["machine", "rm", "sshbox"]);
    eventually(Duration::from_secs(8), || {
        machine(&desk, "claimant")["home"] == true
            && machine(&desk, "claimant")["state"] == "connected"
            && machine(&claimant, "desk")["state"] == "connected"
    });
    assert!(desk.json(&["home", "status"]).get("shadowed").is_none());
    drop(desk);
}

#[test]
fn an_ipv6_home_and_a_member_with_an_occupied_saved_port_still_connect() {
    let home = Home::start("--ip", "::1");
    let desk = Session::new();
    let boat = Session::new();
    let udp = std::net::UdpSocket::bind("[::1]:0").unwrap();
    let taken = udp.local_addr().unwrap().port();
    boat.json(&["server", "start"]);
    let saved_ports = boat.root.join("state/herdr-core/test/home-udp.json");
    std::fs::write(&saved_ports, format!("{{\"v4\":0,\"v6\":{taken}}}")).unwrap();
    join(&desk, &home.invite(), &["--name", "desk"]);
    join(&boat, &home.invite(), &["--name", "boat"]);
    eventually(Duration::from_secs(8), || machine(&desk, "boat")["state"] == "connected");
    let ports: Value = serde_json::from_slice(&std::fs::read(saved_ports).unwrap()).unwrap();
    assert!((1..=65535).contains(&ports["v6"].as_u64().unwrap()));
    assert_ne!(ports["v6"], taken);
    assert!(desk.hc(&["exec", "--on", "boat", "true"]).status.success());
}

#[tokio::test]
async fn removing_a_member_closes_lines_even_while_it_is_dialing() {
    use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, SecretKey, endpoint::presets};

    let home = Home::new();
    let desk = Session::new();
    let client = Session::new();
    let desk_key: EndpointId =
        join(&desk, &home.invite(), &["--name", "desk"])["key"].as_str().unwrap().parse().unwrap();
    let client_key = join_client(&client, &home.invite(), Some("client"))["key"].as_str().unwrap().to_owned();
    eventually(Duration::from_secs(5), || {
        load(&desk, "state/herdr-core/test/home-member.json")["snapshot"]["book"]["payload"]
            .as_str()
            .is_some_and(|payload| payload.contains(&client_key))
    });
    let port = load(&desk, "state/herdr-core/test/home-udp.json")["v4"].as_u64().unwrap() as u16;
    let address = EndpointAddr::new(desk_key).with_ip_addr(([127, 0, 0, 1], port).into());
    let secret = load(&client, "state/herdr-core/test/home-member.json")["key"].clone();
    let endpoint = Endpoint::builder(presets::Minimal)
        .crypto_provider(phone_provider())
        .secret_key(SecretKey::from_bytes(&serde_json::from_value(secret).unwrap()))
        .relay_mode(RelayMode::Disabled)
        .bind()
        .await
        .unwrap();
    let first = endpoint.connect(address.clone(), b"herdr-core/0").await.unwrap();
    assert!(first.close_reason().is_none());
    let mut dialing = tokio::task::JoinSet::new();
    for _ in 0..16 {
        let (endpoint, address) = (endpoint.clone(), address.clone());
        dialing.spawn(async move { endpoint.connect(address, b"herdr-core/0").await });
    }
    let removal = tokio::task::spawn_blocking(move || {
        home.0.json(&["home", "rm", "client"]);
        home
    });
    let _home = removal.await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        first.closed().await;
        while let Some(result) = dialing.join_next().await {
            if let Ok(conn) = result.unwrap() {
                conn.closed().await;
            }
        }
    })
    .await
    .expect("all direct QUIC connections to the removed key must close");
}

#[test]
fn relay_off_unreachable_message_and_instant_inbound_shared_connection() {
    let home = Home::start_private();
    assert_eq!(home.state()["addr"]["relay_off"], true);
    let desk = Session::new();
    let mac = Session::new();
    let desk_joined = join(&desk, &home.invite(), &["--name", "desk"]);
    join(&mac, &home.invite(), &["--name", "mac"]);
    eventually(Duration::from_secs(10), || {
        machine(&desk, "mac")["state"] == "connected" && machine(&mac, "desk")["state"] == "connected"
    });
    // Wait until mac caches desk's direct hint so mac can dial in with Home offline.
    let desk_key = desk_joined["key"].as_str().unwrap();
    eventually(Duration::from_secs(8), || {
        let Ok(bytes) = std::fs::read(mac.root.join("state/herdr-core/test/home-hints.json")) else {
            return false;
        };
        let cache: Value = serde_json::from_slice(&bytes).unwrap_or_default();
        cache[desk_key].as_array().is_some_and(|addrs| !addrs.is_empty())
    });

    // Simulate one-way reachability: stop Home & mac, clear desk's hint for mac so desk can't dial mac.
    home.0.json(&["home", "stop"]);
    mac.json(&["server", "stop"]);
    std::fs::write(desk.root.join("state/herdr-core/test/home-hints.json"), b"{}").unwrap();
    desk.json(&["server", "restart"]);
    eventually(Duration::from_secs(5), || {
        let m = machine(&desk, "mac");
        m["state"] == "unreachable" && m["why"].as_str().is_some_and(|w| w.contains("private-network"))
    });
    // Let desk advance past its initial short backoffs into a multi-second backoff sleep.
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(machine(&desk, "mac")["state"], "unreachable");

    // Now mac comes back and dials IN to desk: desk must reuse the inbound shared connection right away.
    let start = Instant::now();
    mac.json(&["server", "start"]);
    eventually(Duration::from_secs(3), || {
        machine(&desk, "mac")["state"] == "connected" && desk.hc(&["exec", "--on", "mac", "true"]).status.success()
    });
    assert!(start.elapsed() < Duration::from_secs(3), "desk took too long ({:?}) to use inbound link", start.elapsed());
}
