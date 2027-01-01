#![cfg(unix)] // Windows: tests/windows.rs

mod api;
mod app_plumbing;
mod cloud;
#[path = "../common/mod.rs"]
mod common;
mod leave;
mod self_hosted;
mod streams;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use cloud::{HostedRelay, MockCloud};
use common::{Session, wait_until, wait_until_for};
use herdr_core::network::chain::{Invite, hex_encode};
use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::service::Service;
use hyper::{Method, Request, Response, StatusCode, header};
use hyper_util::rt::{TokioIo, TokioTimer};
use iroh::SecretKey;
use iroh_relay::http::{RELAY_PROBE_RELATIVE_PATH, RELAY_RELATIVE_PATH};
use iroh_relay::server::http_server::{BytesBody, RelayService, RelayServiceWithNotify};
use iroh_relay::server::streams::MaybeTlsStream;
use rustls::crypto::{CryptoProvider, aws_lc_rs as rustls_aws_lc_rs};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use self_hosted::SelfHostedRelay;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::Notify;

pub(crate) const TICKET_DOMAIN: &[u8] = b"herdr-ticket/1\0";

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

pub(crate) fn build_pinned_pq_tls() -> (Arc<rustls::ServerConfig>, String) {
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

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex_encode(&Sha256::digest(bytes))
}

pub(crate) fn random_hex<const N: usize>() -> String {
    let mut raw = [0u8; N];
    aws_lc_rs::rand::fill(&mut raw).unwrap();
    hex_encode(&raw)
}

pub(crate) fn json_resp(status: StatusCode, value: &Value) -> Response<BytesBody> {
    bytes_resp(status, serde_json::to_vec(value).unwrap(), &[])
}

pub(crate) fn bytes_resp(status: StatusCode, body: Vec<u8>, extra: &[(&str, &str)]) -> Response<BytesBody> {
    let mut b = Response::builder().status(status).header(header::CONTENT_TYPE, "application/json");
    for &(k, v) in extra {
        b = b.header(k, v);
    }
    b.body(Box::new(Full::new(Bytes::from(body))) as BytesBody).unwrap()
}

pub(crate) fn err_resp(status: StatusCode, msg: &str) -> Response<BytesBody> {
    json_resp(status, &json!({ "error": msg }))
}

pub(crate) fn empty_resp(status: StatusCode) -> Response<BytesBody> {
    Response::builder().status(status).body(Box::new(Full::new(Bytes::new())) as BytesBody).unwrap()
}

pub(crate) fn parse_chain_query(query: &str) -> (u64, usize) {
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

pub(crate) async fn serve_relay_conn<F, Fut>(io: TokioIo<MaybeTlsStream>, relay: RelayService, fallback: F)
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

#[test]
fn hosted_login_invite_join_remote_run_access_narrowing_and_p2p_revoke_while_mirror_down() {
    let rt = TestRuntime::new();
    let ticket_signer = SecretKey::generate();
    let relay = HostedRelay::start(&rt.handle(), ticket_signer.public());
    let cloud = MockCloud::start(&rt.handle(), relay.url.clone(), ticket_signer);

    let a = Session::new();
    let b = Session::new();
    let c = Session::new();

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
    let qr = inv["qr_svg"].as_str().expect("invite QR");
    assert!(qr.starts_with("<svg ") && qr.ends_with("</svg>"), "{qr}");
    let code = qrcode::QrCode::with_error_correction_level(invite_code.as_bytes(), qrcode::EcLevel::L).unwrap();
    let size = code.width() + 8;
    assert!(qr.contains(&format!("viewBox=\"0 0 {size} {size}\"")), "{qr}");
    assert!(qr.contains("fill=\"white\"") && qr.contains("fill=\"black\""), "{qr}");
    assert!(!cloud.saw_substring(&parsed_invite.join_token), "join_token must never be sent to herdr-cloud");
    assert!(!cloud.saw_substring(&invite_code), "raw invite token must never be sent to herdr-cloud");
    let expected_hash = sha256_hex(parsed_invite.bootstrap_secret.as_bytes());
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
    let admin = &b.json(&["machine", "ls"])["machines"][0];
    assert_eq!(admin["route_id"], admin["target"]);
    b.err(&["--json", "exec", "--on", admin["route_id"].as_str().unwrap(), "true"]);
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
    let machines = a.json(&["machine", "ls"]);
    let worker = machines["machines"].as_array().unwrap().iter().find(|m| m["name"] == "worker").unwrap();
    assert_eq!(worker["temporary"], true, "{worker}");
    assert_eq!(worker["state"], "inbound_only");
    assert_eq!(worker["route_id"], worker["target"]);
    let from_worker = b.json(&["machine", "ls"]);
    let admin = from_worker["machines"].as_array().unwrap().iter().find(|m| m["name"] == "admin").unwrap();
    assert_eq!(admin["temporary"], false, "{admin}");
    let status = a.json(&["network", "status"]);
    assert!(status["members"].as_array().unwrap().iter().any(|m| m["name"] == "worker" && m["inbound"] == "nobody"));
    assert!(machine_state(&a, "worker").as_deref() != Some("connected"));
    let _ = a.err(&["--json", "exec", "--on", "worker", "--", "echo", "blocked-by-policy"]);

    // 7. Restore `--inbound everyone`, invite a third peer C and take C offline before revoking B,
    //    then break mirror `/head` & `/chain` (503) and verify:
    //    (a) live B gets immediate P2P revocation push,
    //    (b) returning offline C catches up on B's revocation via P2P Hello even with mirror 503.
    let restored = a.json(&["machine", "access", "worker", "--inbound", "everyone"]);
    assert_eq!(restored["inbound"], "everyone");
    wait_connected(&a, "worker");
    assert_eq!(exec_stdout(&a, "worker", &["echo", "restored-ok"]).trim(), "restored-ok");

    let inv_c = a.json(&["invite", "--no-admin"]);
    let _ = join_via_stdin(&c, inv_c["token"].as_str().unwrap(), "watcher");
    wait_connected(&a, "watcher");
    let _ = c.json(&["server", "stop"]);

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

    // Restart C while mirror still returns 503 -> C hellos A and catches up to revoke_rev via P2P.
    let _ = c.json(&["server", "status"]);
    wait_until_for(
        "offline watcher catches up on revocation via P2P Hello while mirror is 503",
        Duration::from_secs(15),
        || {
            let st = c.json(&["network", "status"]);
            st["rev"] == revoke_rev
                && !st["members"].as_array().is_some_and(|ms| ms.iter().any(|m| m["name"] == "worker"))
        },
    );
}

#[test]
fn mutual_peer_names_survive_network_restart() {
    let rt = TestRuntime::new();
    let relay = SelfHostedRelay::start(&rt.handle());
    let linux = common::named_core("linux");
    let mac = common::named_core("mac");
    linux.json(&[
        "network",
        "new",
        "--relay",
        &relay.url,
        "--ca-sha256",
        &relay.ca_sha256,
        "--claim",
        &relay.claim_token,
        "--name",
        "linux",
    ]);
    linux.json(&["server", "status"]);
    wait_until("linux connected to relay", || linux.json(&["network", "status"])["sync_state"] == "connected");
    mac.json(&["join", linux.json(&["invite"])["token"].as_str().unwrap(), "--name", "mac"]);
    wait_connected(&mac, "linux");
    wait_connected(&linux, "mac");
    mac.json(&["server", "stop"]);
    assert!(linux.hc(&["server", "restart"]).status.success());
    assert!(machine_state(&linux, "mac").is_some(), "{}", linux.json(&["machine", "ls"]));
    mac.json(&["server", "status"]);
    wait_connected(&mac, "linux");
    wait_connected(&linux, "mac");
}

#[test]
fn mutual_peer_names_track_network_members() {
    use common::{as_parent, get, named_core, run, script, text};
    let rt = TestRuntime::new();
    let relay = SelfHostedRelay::start(&rt.handle());
    let b = named_core("linux");
    std::fs::write(b.root.join("state/herdr-core/test/peers.json"), r#"{"old":{"name":"mac","calls_me":"linux"}}"#)
        .unwrap();
    b.json(&[
        "network",
        "new",
        "--relay",
        &relay.url,
        "--ca-sha256",
        &relay.ca_sha256,
        "--claim",
        &relay.claim_token,
        "--name",
        "linux",
    ]);
    run(&b, &["sh", "-c", &script(&b, "r state=idle; cat")]);
    let join = |name: &str| {
        let s = named_core(name);
        s.json(&["join", b.json(&["invite"])["token"].as_str().unwrap(), "--name", name]);
        wait_connected(&s, "linux");
        run(&s, &["sleep", "100"]);
        s
    };
    let a = join("mac");
    wait_connected(&b, "mac");
    let spawn = |s: &Session| as_parent(s, "t1", &["run", "--bg", "--on", "linux", "sleep", "100"]);
    let first = spawn(&a);
    let before = get(&b, "t2")["parent"].clone();
    as_parent(&a, "t1", &["send", "linux/t1", "hello"]);
    wait_until("message", || text(&b, "t1").contains("hello"));
    let message = text(&b, "t1");
    let wait = as_parent(&a, "t1", &["wait", "--children", "all", "--timeout", "0.2"]);
    let c = join("mac");
    let members = || {
        b.json(&["machine", "ls"])["machines"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["name"].as_str().filter(|n| n.starts_with("mac~")).map(str::to_owned))
            .collect::<Vec<_>>()
    };
    wait_until("two distinct members", || members().len() == 2);
    let second = spawn(&c);
    let parents = [get(&b, "t2")["parent"].clone(), get(&b, "t3")["parent"].clone()];
    let local = get(&a, "linux/t2")["parent"].clone();
    assert_eq!(before, "mac/t1");
    assert!(message.contains("<hc from=\"mac/t1\">hello</hc>"));
    assert_eq!(wait["ended"], false);
    assert_eq!(wait["children"][0]["terminal"], "linux/t2");
    assert_ne!(parents[0], parents[1]);
    for name in members() {
        assert!(parents.contains(&json!(format!("{name}/t1"))));
    }
    for p in [&first["parent"], &local, &second["parent"]] {
        assert_eq!(p, "t1");
    }

    // An existing SSH parent's name remains its own when a namesake joins.
    let mut ssh = named_core("desk");
    ssh.env.push(common::fake_ssh(&ssh, &[("linux", &b)]));
    run(&ssh, &["sleep", "100"]);
    ssh.json(&["machine", "add", "linux"]);
    spawn(&ssh);
    let guest = join("desk");
    let guest_child = spawn(&guest);
    assert_eq!(guest_child["parent"], "t1");
    assert_eq!(get(&b, "t4")["parent"], "desk/t1");
    assert!(get(&b, "t5")["parent"].as_str().unwrap().starts_with("desk~"));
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

    // 2. Invite + join (positional arg) over pinned-CA PQ TLS relay with a bootstrap ticket.
    let inv = a.json(&["invite"]);
    let invite_code = inv["token"].as_str().unwrap().to_string();
    // Losing an answer leaves the invite usable for this device, and only for it.
    relay.lose_next_ticket();
    b.err(&["--json", "join", &invite_code, "--name", "box-b"]);
    let (_, taken) = Session::new().err(&["--json", "join", &invite_code, "--name", "box-c"]);
    assert!(taken["error"]["message"].as_str().unwrap().contains("already used"), "{taken}");
    let joined = b.json(&["join", &invite_code, "--name", "box-b"]);
    assert_eq!(joined["mode"], "self_hosted");
    let _ = b.json(&["server", "status"]);
    wait_connected(&a, "box-b");
    wait_connected(&b, "box-a");
    assert!(relay.bootstrap_admitted.load(Ordering::Relaxed) >= 1, "box-b must join with a bootstrap ticket");
    assert_eq!(relay.member_admitted.lock().unwrap().len(), 2, "both live members must be admitted by relay");

    // 3. Remote exec over pinned-CA PQ relay.
    assert_eq!(exec_stdout(&a, "box-b", &["echo", "self-hosted-ok"]).trim(), "self-hosted-ok");

    // 4. Revoke box-b -> immediate cutoff & removal; revoking self is refused.
    let (_, self_rm) = a.err(&["--json", "machine", "rm", "box-a"]);
    assert_eq!(self_rm["error"]["kind"], "invalid_params");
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
fn a_full_mirror_still_takes_a_revocation_and_the_removed_peer_learns_it_directly() {
    let rt = TestRuntime::new();
    let relay = SelfHostedRelay::start(&rt.handle());
    let (a, b, late) = (Session::new(), Session::new(), Session::new());
    let (url, pin, claim) = (&relay.url, &relay.ca_sha256, &relay.claim_token);
    a.json(&["network", "new", "--relay", url, "--ca-sha256", pin, "--claim", claim, "--name", "box-a"]);
    a.json(&["server", "status"]);
    wait_until("box-a connected", || a.json(&["network", "status"])["sync_state"] == "connected");
    b.json(&["join", a.json(&["invite"])["token"].as_str().unwrap(), "--name", "box-b"]);
    wait_connected(&a, "box-b");
    wait_connected(&b, "box-a");

    relay.fill_chain();
    let invite = a.json(&["invite"]);
    let (_, full) = late.err(&["--json", "join", invite["token"].as_str().unwrap(), "--name", "late"]);
    assert!(full["error"]["message"].as_str().unwrap().contains("exceeds max size"), "{full}");
    assert_eq!(a.json(&["network", "status"])["members"].as_array().unwrap().len(), 2);

    relay.set_chain_down();
    a.json(&["machine", "rm", "box-b"]);
    let rev = a.json(&["network", "status"])["rev"].as_u64().unwrap();
    wait_until("box-b learns it was removed", || {
        let status = b.json(&["network", "status"]);
        status["sync_state"] == "removed" && status["rev"] == rev
    });
    b.err(&["--json", "exec", "--on", "box-a", "--", "true"]);
}

#[test]
fn hosted_ticket_refresh_and_revoked_403() {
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
    assert_eq!(cloud.ticket_name(login["own_key"].as_str().unwrap()).as_deref(), Some("admin"));

    let b = Session::new();
    let inv = a.json(&["invite", "--no-admin"]);
    join_via_stdin(&b, inv["token"].as_str().unwrap(), "worker");
    wait_connected(&b, "admin");

    cloud.set_force_403_not_live(true, 1);
    b.connect().call(1, "network.reload", json!({}));
    wait_until("cloud refusal parks relays", || {
        let st = b.json(&["network", "status"]);
        st["relay_state"] == "cut" && st["sync_state"] == "offline"
    });
    wait_connected(&b, "admin");
    assert_eq!(exec_stdout(&b, "admin", &["echo", "direct"]).trim(), "direct");

    a.json(&["machine", "rm", "worker"]);
    let rev = a.json(&["network", "status"])["rev"].as_u64().unwrap();
    wait_until("signed revocation removes worker", || {
        let st = b.json(&["network", "status"]);
        st["sync_state"] == "removed" && st["rev"] == rev
    });
}

#[test]
fn offline_worker_learns_signed_revocation_from_cloud() {
    let rt = TestRuntime::new();
    let signer = SecretKey::generate();
    let relay = HostedRelay::start(&rt.handle(), signer.public());
    let cloud = MockCloud::start(&rt.handle(), relay.url.clone(), signer);
    let admin = Session::new();
    let worker = Session::new();
    admin.json(&["login", "--cloud", &cloud.url, "--name", "admin"]);
    wait_until("admin connected", || admin.json(&["network", "status"])["sync_state"] == "connected");
    let invite = admin.json(&["invite", "--no-admin"]);
    join_via_stdin(&worker, invite["token"].as_str().unwrap(), "worker");
    wait_connected(&worker, "admin");
    worker.json(&["server", "stop"]);

    admin.json(&["machine", "rm", "worker"]);
    let rev = admin.json(&["network", "status"])["rev"].as_u64().unwrap();
    // With the only peer offline, the signed entry must come from the mirror.
    admin.json(&["server", "stop"]);
    worker.json(&["server", "status"]);
    wait_until("offline worker fetches signed revocation", || {
        let status = worker.json(&["network", "status"]);
        status["sync_state"] == "removed" && status["rev"] == rev
    });
    worker.json(&["server", "stop"]);
    let left = worker.json(&["network", "leave"]);
    assert_eq!(left["revoked"], false);
    assert!(left["note"].is_null());
}

#[test]
fn invited_admin_hosted_relogin_succeeds() {
    let rt = TestRuntime::new();
    let ticket_signer = SecretKey::generate();
    let relay = HostedRelay::start(&rt.handle(), ticket_signer.public());
    let cloud = MockCloud::start(&rt.handle(), relay.url.clone(), ticket_signer);

    let a = Session::new();
    let b = Session::new();

    let login = |s: &Session, name: &str, repeat: bool| -> Value {
        let out = s.hc(&["--json", "login", "--cloud", &cloud.url, "--name", name]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{stderr}");
        let warning = stderr.find("already logged in");
        assert_eq!(warning.is_some(), repeat, "{stderr}");
        if let Some(pos) = warning {
            assert!(pos < stderr.find("Open this URL").unwrap(), "{stderr}");
        }
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let login_a = login(&a, "founder", false);
    assert_eq!(login_a["admin"], true);
    let _ = a.json(&["server", "status"]);
    wait_until("founder connected", || a.json(&["network", "status"])["sync_state"] == "connected");

    // Invite device B as an admin (non-founder).
    let inv = a.json(&["invite", "--admin"]);
    let joined_b = join_via_stdin(&b, inv["token"].as_str().unwrap(), "admin-b");
    assert_eq!(joined_b["admin"], true);
    assert_eq!(cloud.ticket_name(joined_b["key"].as_str().unwrap()).as_deref(), Some("admin-b"));
    let listed = a.json(&["invite", "--list"]);
    let matched = listed["invites"].as_array().unwrap().iter().find(|i| i["id"] == inv["id"]).unwrap();
    assert_eq!(matched["joined"], joined_b["key"]);
    let _ = b.json(&["server", "status"]);
    wait_connected(&a, "admin-b");
    wait_connected(&b, "founder");

    // Give the new tickets a distinct expiry so we can tell when both cores have reloaded.
    cloud.set_first_login_ttl(7200);

    // Invited (non-founder) admin runs `hc login` to re-attach (must send genesis: None).
    let relogin_b = login(&b, "admin-b", true);
    assert_eq!(relogin_b["admin"], true);
    assert_eq!(relogin_b["network_id"], login_a["network_id"]);
    assert_eq!(relogin_b["own_key"], joined_b["key"]);

    // Founding admin can also re-login cleanly without hitting genesis conflicts.
    let relogin_a = login(&a, "founder", true);
    assert_eq!(relogin_a["admin"], true);
    assert_eq!(relogin_a["network_id"], login_a["network_id"]);

    for (session, result) in [(&a, &relogin_a), (&b, &relogin_b)] {
        wait_until("connected with the new login ticket", || {
            let status = session.json(&["network", "status"]);
            status["sync_state"] == "connected" && status["ticket_exp"] == result["ticket_exp"]
        });
    }
    wait_connected(&a, "admin-b");
    assert_eq!(exec_stdout(&a, "admin-b", &["echo", "relogin-ok"]).trim(), "relogin-ok");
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

    // 3. Migrate with --claim -> claims & seeds relay2, commits SetRelays, moves both peers. The invited
    //    admin does it: relay2 only learns about that admin from the entries it is seeded with.
    let moved = b.json(&[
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

    wait_until_for("box-a moved to relay2 via P2P SetRelays", Duration::from_secs(15), || {
        let st = a.json(&["network", "status"]);
        st["sync_state"] == "connected" && st["relays"][0] == relay2.url
    });
    wait_until_for("box-b moved to relay2", Duration::from_secs(15), || {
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

    assert_eq!(a.json(&["invite", "--inbound", "admin"])["admin"], false);
    assert_eq!(a.json(&["invite", "--inbound", "nobody", "--admin"])["admin"], true);
    assert_eq!(a.json(&["invite"])["admin"], true);

    for (flag, value) in [("--ttl", "2h"), ("--outbound", "off")] {
        let (_, err) = a.err(&["--json", "invite", "--admin", flag, value]);
        assert_eq!(err["error"]["kind"], "invalid_params");
    }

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
