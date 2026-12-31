use super::{HostedRelay, MockCloud, TestRuntime, exec_stdout, join_via_stdin, wait_connected};
use crate::common::{Session, fake_ssh, framed::Framed, wait_until};
use herdr_core::wire;
use iroh::SecretKey;
use serde_json::{Value, json};
use std::io::{Read, Write};

#[test]
fn app_login_returns_a_code_before_approval_and_enrolls_the_core() {
    let rt = TestRuntime::new();
    let signer = SecretKey::generate();
    let relay = HostedRelay::start(&rt.handle(), signer.public());
    let cloud = MockCloud::start(&rt.handle(), relay.url.clone(), signer);
    let session = Session::new();
    let start = session.json(&["network", "login", "start", "--cloud", &cloud.url, "--name", "dev-vps"]);
    let fingerprint = &start["fingerprint"];
    let expected = json!({"url":"http://127.0.0.1/approve", "user_code":"TEST-1234", "fingerprint":fingerprint, "expires_in_secs":60});
    assert_eq!(start, expected);
    assert!(!cloud.saw_substring("/api/v1/login/poll"));
    assert_eq!(session.json(&["network", "status"])["joined"], false);
    let approved = session.json(&["network", "login", "wait"]);
    assert_eq!(approved["name"], "dev-vps");
    assert_eq!(approved["cloud_url"], cloud.url);
    let status = session.json(&["network", "status"]);
    assert_eq!(status["joined"], true);
    assert_eq!(status["network_id"], approved["network_id"]);
    assert_eq!(&status["fingerprint"], fingerprint);
    assert_eq!(status["own_name"], "dev-vps");
    let (_, err) = session.err(&["--json", "network", "login", "start", "--cloud", &cloud.url]);
    assert_eq!(err["error"]["kind"], "conflict", "{err}");
}

#[test]
fn app_login_cancel_unblocks_wait_and_cloud_conflict_gives_join_hint() {
    let rt = TestRuntime::new();
    let cloud = MockCloud::start(&rt.handle(), "http://127.0.0.1:1".into(), SecretKey::generate());
    let session = Session::new();
    cloud.hold_login(true);
    session.json(&["network", "login", "start", "--cloud", &cloud.url]);
    std::thread::scope(|scope| {
        let wait = scope.spawn(|| session.err(&["--json", "network", "login", "wait"]).1);
        wait_until("wait is polling", || cloud.saw_substring("/api/v1/login/poll"));
        assert_eq!(session.json(&["network", "login", "cancel"])["cancelled"], true);
        let error = wait.join().unwrap();
        assert_eq!(error["error"]["kind"], "cancelled", "{error}");
    });
    assert_eq!(session.json(&["network", "status"])["joined"], false);

    cloud.set_login_conflict();
    session.json(&["network", "login", "start", "--cloud", &cloud.url]);
    let (_, err) = session.err(&["--json", "network", "login", "wait"]);
    assert_eq!(err["error"]["kind"], "conflict", "{err}");
    assert!(err["error"]["message"].as_str().unwrap().contains("account already has a herd"), "{err}");
    assert!(err["error"]["hint"].as_str().unwrap().contains("invite"), "{err}");
    assert_eq!(session.json(&["network", "status"])["joined"], false);
}

#[test]
fn disconnected_or_cancelled_login_wait_clears_the_attempt() {
    let rt = TestRuntime::new();
    for framed in [false, true] {
        let cloud = MockCloud::start(&rt.handle(), "http://127.0.0.1:1".into(), SecretKey::generate());
        let session = Session::new();
        cloud.hold_login(true);
        session.json(&["network", "login", "start", "--cloud", &cloud.url]);
        let wait = json!({"jsonrpc": "2.0", "id": 42, "method": "network.login.wait", "params": {}});
        if framed {
            let mut conn = Framed::open(&session);
            conn.send(0, wire::DATA, wait.to_string().as_bytes());
            wait_until("framed wait is polling", || cloud.saw_substring("/api/v1/login/poll"));
            let cancel = json!({"jsonrpc": "2.0", "method": "$/cancelRequest", "params": {"id": 42}});
            conn.send(0, wire::DATA, cancel.to_string().as_bytes());
            assert_login_wait_cleared(&session);
        } else {
            let mut conn = session.connect();
            writeln!(conn.writer, "{wait}").unwrap();
            wait_until("plain wait is polling", || cloud.saw_substring("/api/v1/login/poll"));
            drop(conn);
            assert_login_wait_cleared(&session);
        }
        assert_eq!(session.json(&["network", "status"])["joined"], false);
    }
}

fn assert_login_wait_cleared(session: &Session) {
    wait_until("the abandoned wait releases the login attempt", || {
        let reply = session.connect().call(1, "network.login.wait", json!({}));
        reply["error"]["data"]["kind"] == "not_found"
    });
}

#[test]
fn a_peer_connection_cannot_manage_login() {
    let session = Session::new();
    session.json(&["server", "status"]);
    let mut conn = session.connect();
    let hello = conn.call(1, "hello", json!({"framed": true, "core": {"id": "peer-id", "name": "peer"}}));
    assert_eq!(hello["result"]["framed"], true);

    for method in ["network.login.start", "network.login.wait", "network.login.cancel"] {
        let request = json!({"jsonrpc": "2.0", "id": 2, "method": method, "params": {}});
        conn.writer.write_all(&wire::encode(0, wire::DATA, request.to_string().as_bytes())).unwrap();
        let mut header = [0; wire::HEADER];
        conn.reader.read_exact(&mut header).unwrap();
        let (channel, kind, len) = wire::decode_header(&header).unwrap();
        assert_eq!((channel, kind), (0, wire::DATA));
        let mut payload = vec![0; len];
        conn.reader.read_exact(&mut payload).unwrap();
        let reply: Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(reply["error"]["data"]["kind"], "denied", "{reply}");
    }
}

#[test]
fn hosted_relay_status_reports_cut_and_recovers_when_a_ticket_is_issued() {
    let rt = TestRuntime::new();
    let signer = SecretKey::generate();
    let relay = HostedRelay::start(&rt.handle(), signer.public());
    let cloud = MockCloud::start(&rt.handle(), relay.url.clone(), signer);
    let session = Session::new();
    cloud.cut_relay(true);
    cloud.set_first_login_ttl(60);
    session.json(&["login", "--cloud", &cloud.url]);

    wait_until("relay cut", || session.json(&["network", "status"])["relay_state"] == "cut");
    cloud.cut_relay(false);
    let calls = cloud.ticket_refresh_calls();
    let started = std::time::Instant::now();
    let refreshed = session.connect().call(1, "network.reload", json!({}));
    assert!(refreshed.get("error").is_none(), "{refreshed}");
    super::wait_until_for("background ticket recovery", std::time::Duration::from_secs(40), || {
        cloud.ticket_refresh_calls() > calls
    });
    assert!(started.elapsed() >= std::time::Duration::from_secs(29), "reload bypassed Cut backoff");
    wait_until("relay ticket renewed", || session.json(&["network", "status"])["relay_state"] == "ok");
}

#[test]
fn ssh_only_removal_leaves_the_shadowed_herd_member_available() {
    let rt = TestRuntime::new();
    let signer = SecretKey::generate();
    let relay = HostedRelay::start(&rt.handle(), signer.public());
    let cloud = MockCloud::start(&rt.handle(), relay.url.clone(), signer);
    let worker = Session::new();
    let mut admin = Session::new();
    admin.env.push(fake_ssh(&admin, &[("dev-vps", &worker)]));
    let ssh = admin.json(&["machine", "add", "dev-vps", "--session", "test"]);
    let ssh_id = &ssh["id"];
    assert!(ssh_id.is_string());
    admin.json(&["login", "--cloud", &cloud.url]);
    wait_until("admin connected to the mirror", || admin.json(&["network", "status"])["sync_state"] == "connected");
    let invite = admin.json(&["invite", "--no-admin"]);
    let joined = join_via_stdin(&worker, invite["token"].as_str().unwrap(), "dev-vps");
    wait_until("the herd member and SSH entry share the name dev-vps", || {
        let status = admin.json(&["network", "status"]);
        status["members"]
            .as_array()
            .unwrap()
            .iter()
            .any(|member| member["key"] == joined["key"] && member["name"] == "dev-vps")
    });
    let machines = admin.json(&["machine", "ls"]);
    let views = machines["machines"].as_array().unwrap();
    assert_eq!(views.len(), 1, "{views:?}");
    assert_eq!(&views[0]["id"], ssh_id);
    assert_ne!(views[0]["network"], true);
    assert_eq!(views[0]["shadows_network"], "dev-vps");

    let (_, err) = admin.err(&["--json", "machine", "rm", "dev-vps"]);
    assert_eq!(err["error"]["kind"], "invalid_params", "{err}");
    let removed = admin.json(&["machine", "rm", "--ssh", "dev-vps"]);
    assert_eq!(removed["removed"], "dev-vps");
    let (_, err) = admin.err(&["--json", "machine", "rm", "--ssh", "dev-vps"]);
    assert_eq!(err["error"]["kind"], "machine_unknown", "{err}");
    let status = admin.json(&["network", "status"]);
    assert!(status["members"].as_array().unwrap().iter().any(|m| m["key"] == joined["key"]), "{status}");
    let machines = admin.json(&["machine", "ls"]);
    let views = machines["machines"].as_array().unwrap();
    assert_eq!(views.len(), 1, "{views:?}");
    assert_eq!(views[0]["key"], joined["key"]);
    assert_eq!(&views[0]["id"], ssh_id);
    assert_eq!(views[0]["network"], true);
    wait_connected(&admin, "dev-vps");
    assert_eq!(exec_stdout(&admin, "dev-vps", &["echo", "via-herd"]).trim(), "via-herd");
}
