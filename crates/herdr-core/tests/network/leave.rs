use super::*;

fn with_pair(admin: bool, test: impl FnOnce(&Session, &Session, &MockCloud)) {
    let rt = TestRuntime::new();
    let signer = SecretKey::generate();
    let relay = HostedRelay::start(&rt.handle(), signer.public());
    let cloud = MockCloud::start(&rt.handle(), relay.url.clone(), signer);
    let a = Session::new();
    let b = Session::new();
    a.json(&["login", "--cloud", &cloud.url, "--name", "first"]);
    wait_until("first connected", || a.json(&["network", "status"])["sync_state"] == "connected");
    let invite = a.json(&["invite", if admin { "--admin" } else { "--no-admin" }]);
    join_via_stdin(&b, invite["token"].as_str().unwrap(), "second");
    wait_connected(&a, "second");
    wait_connected(&b, "first");
    test(&a, &b, &cloud);
}

#[test]
fn admin_leave_pushes_removal_without_mirror_reads() {
    with_pair(true, |a, b, cloud| {
        cloud.set_head_and_chain_503(true);
        let left = b.json(&["network", "leave"]);
        assert_eq!(left["left"], true);
        wait_until_for("second removed by push", Duration::from_secs(3), || machine_state(a, "second").is_none());
        assert_eq!(left["revoked"], true);
        assert!(cloud.self_revoked(left["own_key"].as_str().unwrap()));
        assert!(left["note"].is_null());
        assert_eq!(b.json(&["network", "status"])["joined"], false);
    });
}

#[test]
fn admin_leave_recovers_a_lost_commit_reply() {
    with_pair(true, |_, b, cloud| {
        cloud.drop_next_append_reply();
        let left = b.json(&["network", "leave"]);
        assert_eq!(left["revoked"], true);
        assert!(cloud.self_revoked(left["own_key"].as_str().unwrap()));
    });
}

#[test]
fn leave_after_concurrent_demotion_forgets_only_local_credentials() {
    with_pair(true, |a, b, cloud| {
        let saved = std::fs::read(a.root.join("state/herdr-core/test/network.json")).unwrap();
        let local: Value = serde_json::from_slice(&saved).unwrap();
        cloud.demote_on_next_append(serde_json::from_value(local["identity"].clone()).unwrap());
        let left = b.json(&["network", "leave"]);
        assert_eq!(left["left"], true);
        assert_eq!(left["revoked"], false);
        assert!(left["note"].as_str().unwrap().contains("stays listed"));
    });
}

fn leave_locally(s: &Session) {
    let left = s.json(&["network", "leave", "--local-only"]);
    assert_eq!(left["left"], true);
    assert_eq!(left["revoked"], false);
    assert!(left["note"].as_str().unwrap().contains("unchanged"));
    assert_eq!(s.json(&["network", "status"])["joined"], false);
}

#[test]
fn unavailable_mirror_keeps_credentials_until_local_leave() {
    with_pair(true, |a, b, cloud| {
        cloud.stop();
        let (_, err) = b.err(&["--json", "network", "leave"]);
        assert_eq!(err["error"]["kind"], "unavailable");
        assert_eq!(b.json(&["network", "status"])["joined"], true);
        assert!(machine_state(a, "second").is_some());
        leave_locally(b);
    });
}

#[test]
fn last_admin_needs_override_but_member_can_leave_locally() {
    with_pair(false, |a, b, _| {
        let (_, err) = a.err(&["--json", "network", "leave"]);
        assert_eq!(err["error"]["kind"], "conflict");
        assert_eq!(a.json(&["network", "status"])["joined"], true);
        let left = b.json(&["network", "leave"]);
        assert_eq!(left["left"], true);
        assert_eq!(left["revoked"], false);
        assert!(left["note"].as_str().unwrap().contains("stays listed"));
        leave_locally(a);
    });
}
