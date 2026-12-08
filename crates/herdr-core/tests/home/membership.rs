use crate::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

#[test]
fn an_expired_sandbox_with_only_its_cached_book_can_join_again() {
    let home = Home::new();
    let sandbox = Session::new();
    let token = home.invite_with(&["--temp", "--ttl", "2s"]);
    let first = join(&sandbox, &token, &["--name", "sandbox"]);
    let path = sandbox.root.join("state/herdr-core/test/home-member.json");
    let stale = std::fs::read(&path).unwrap();
    sandbox.json(&["server", "stop"]);
    eventually(Duration::from_secs(5), || {
        home.0.json(&["home", "ls"])["members"].as_array().unwrap().iter().all(|m| m["key"] != first["key"])
    });
    assert_eq!(std::fs::read(&path).unwrap(), stale);
    let second = join(&sandbox, &home.invite(), &["--name", "sandbox"]);
    assert_ne!(second["key"], first["key"]);
}

#[test]
fn joins_are_key_bound_and_use_the_pinned_ca() {
    let home = Home::new();
    let token = home.invite();
    let encoded = token.strip_prefix("herdr-home/0:").unwrap();
    let raw = URL_SAFE_NO_PAD.decode(encoded).unwrap();
    let mut forged: Value = serde_json::from_slice(&raw).unwrap();
    let wrong = Session::new();
    let ca_hex = forged["home"]["ca_sha256"].as_str().unwrap().to_owned();
    let flipped = format!("{}{}", if ca_hex.starts_with('0') { '1' } else { '0' }, &ca_hex[1..]);
    forged["home"]["ca_sha256"] = flipped.into();
    let forged = format!("herdr-home/0:{}", URL_SAFE_NO_PAD.encode(serde_json::to_vec(&forged).unwrap()));
    assert!(try_join_client(&wrong, &forged, None).is_err(), "accepted wrong CA pin");
    assert_eq!(home.0.json(&["home", "ls"])["members"].as_array().unwrap().len(), 1);

    let a = Session::new();
    let first = join_client(&a, &token, Some("phone"));
    let file = a.root.join("state/herdr-core/test/home-member.json");
    let mut local: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    // Reproduce the local state after the server committed and its response was lost.
    local["snapshot"] = Value::Null;
    herdr_core::paths::write_atomic(&file, &serde_json::to_vec(&local).unwrap()).unwrap();
    let retry = join_client(&a, &token, Some("new-name"));
    assert_eq!(retry, first);
    assert!(try_join_client(&wrong, &token, Some("another")).is_err());
    let members = home.0.json(&["home", "ls"]);
    assert_eq!(members["members"].as_array().unwrap().len(), 2);
    assert!(
        members["members"]
            .as_array()
            .unwrap()
            .iter()
            .any(|member| member["name"] == "phone" && member["core"].is_null())
    );
}

#[test]
fn home_cli_reports_friendly_missing_error_online_state_and_access_names() {
    let empty = Session::new();
    let (_, missing) = empty.err(&["home", "ls"]);
    assert_eq!(missing["error"]["message"], "no Home runs here; start one with hc home init");

    let home = Home::new();
    let desk = Session::new();
    let box_core = Session::new();
    join(&desk, &home.invite(), &["--name", "desk"]);
    join(&box_core, &home.invite(), &["--name", "box"]);
    let access = home.0.json(&["home", "access", "box", "--inbound", "desk", "--outbound", "off"]);
    assert_eq!(access["inbound_names"], json!(["desk"]));
    eventually(Duration::from_secs(8), || {
        home.0.json(&["home", "ls"])["members"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["name"] == "box" && m["online"] == true && m["inbound_names"] == json!(["desk"]))
    });
}

#[test]
fn home_status_reports_socket_errors_but_can_fall_back_when_the_core_is_absent() {
    let session = Session::new();
    let socket = session.socket();
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    assert_eq!(session.json(&["home", "status"])["joined"], false);

    std::fs::remove_file(&socket).unwrap();
    std::os::unix::fs::symlink(&socket, &socket).unwrap();
    let (_, error) = session.err(&["home", "status"]);
    assert_eq!(error["error"]["kind"], "unavailable");
    assert!(socket.is_symlink());
}

#[test]
fn home_status_and_leave_report_when_the_core_listens_on_another_socket() {
    let home = Home::new();
    let desk = Session::new();
    join(&desk, &home.invite(), &["--name", "desk"]);

    for verb in ["status", "leave"] {
        let out =
            desk.cmd().env("HC_SOCKET", desk.root.join("wrong.sock")).args(["--json", "home", verb]).output().unwrap();
        assert!(!out.status.success(), "home {verb}: {}", String::from_utf8_lossy(&out.stdout));
        let error: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(error["error"]["kind"], "unavailable", "{error}");
        assert!(error["error"]["hint"].as_str().unwrap().contains("set HC_SOCKET"), "{error}");
    }
    assert_eq!(desk.json(&["home", "status"])["joined"], true);
}

#[test]
fn home_status_and_leave_track_membership_and_keep_local_terminals() {
    let home1 = Home::new();
    let desk = Session::new();
    let boat = Session::new();
    let initial = desk.json(&["home", "status"]);
    assert!(!desk.socket().exists(), "checking Home status started a core");
    let (_, error) = desk.err(&["home", "block", "boat"]);
    assert_eq!(error["error"]["kind"], "unavailable");
    assert_eq!(error["error"]["hint"], "hc join");
    assert_eq!(initial["joined"], false);
    assert_eq!(initial["control"], Value::Null);
    assert_eq!(initial["blocked"], json!([]));

    let desk_joined = join(&desk, &home1.invite(), &["--name", "desk"]);
    let boat_joined = join(&boat, &home1.invite(), &["--name", "boat"]);
    eventually(Duration::from_secs(10), || {
        let st = desk.json(&["home", "status"]);
        st["joined"] == true && st["control"] == "connected" && machine(&desk, "boat")["state"] == "connected"
    });
    let connected = desk.json(&["home", "status"]);
    assert_eq!(connected["home_id"], home1.state()["addr"]["key"]);
    assert_eq!(connected["address"], home1.state()["addr"]["server"]);
    assert_eq!(connected["name"], "desk");
    assert_eq!(connected["key"], desk_joined["key"]);
    assert_eq!(connected["control"], "connected");

    // Local blocks show up with names in home.status.
    desk.json(&["home", "block", "boat"]);
    let blocked = desk.json(&["home", "status"]);
    assert_eq!(blocked["blocked"], json!([{"key": boat_joined["key"], "name": "boat"}]));

    // Start a local terminal, then leave the Home: terminal stays live, Home machines vanish.
    let term = desk.json(&["run", "--bg", "sleep 60"]);
    let addr = term["address"].as_str().unwrap();
    let left = desk.json(&["home", "leave"]);
    assert_eq!(left["left"], true);
    let after_leave = desk.json(&["home", "status"]);
    assert_eq!(after_leave["joined"], false);
    assert_eq!(desk.json(&["machine", "ls"])["machines"], json!([]));
    assert_eq!(desk.json(&["get", addr])["state"], "live", "leaving Home must not disturb local terminals");
    desk.json(&["kill", addr]);

    // Joining a completely new Home works directly after leaving, with no manual file deletion.
    let home2 = Home::new();
    let rejoined = join(&desk, &home2.invite(), &["--name", "desk"]);
    assert_ne!(rejoined["key"], desk_joined["key"]);
    eventually(Duration::from_secs(10), || {
        let st = desk.json(&["home", "status"]);
        st["home_id"] == home2.state()["addr"]["key"] && st["control"] == "connected"
    });
}

#[test]
fn leaving_and_rejoining_the_same_home_uses_signed_self_removal() {
    let home = Home::new();
    let desk = Session::new();
    let boat = Session::new();
    let phone = Session::new();
    join(&desk, &home.invite(), &["--name", "desk"]);
    let first = join(&boat, &home.invite(), &["--name", "boat"]);
    let first_phone = join_client(&phone, &home.invite(), Some("phone"));
    eventually(Duration::from_secs(8), || machine(&desk, "boat")["state"] == "connected");

    // Online leave removes both core and --client entries on the Home immediately and revokes their keys.
    let left_boat = boat.json(&["home", "leave"]);
    assert_eq!(left_boat["left"], true);
    assert_eq!(left_boat["home_notified"], true);
    let left_phone = phone.json(&["home", "leave"]);
    assert_eq!(left_phone["left"], true);
    assert_eq!(left_phone["home_notified"], true);
    let members = home.0.json(&["home", "ls"])["members"].as_array().unwrap().clone();
    assert!(!members.iter().any(|m| m["name"] == "boat" || m["name"] == "phone"), "{members:?}");
    assert!(home.state()["revoked"].as_array().unwrap().iter().any(|k| k == &first["key"]));
    assert!(home.state()["revoked"].as_array().unwrap().iter().any(|k| k == &first_phone["key"]));

    // Colliding with another live member's name is rejected.
    let collide = boat.hc_input(&["join", "--name", "desk"], home.invite().as_bytes());
    assert!(!collide.status.success());

    // Rejoining with fresh invites works for both core and --client.
    let second = join(&boat, &home.invite(), &["--name", "boat"]);
    assert_ne!(second["key"], first["key"]);
    let second_phone = join_client(&phone, &home.invite(), Some("phone"));
    assert_ne!(second_phone["key"], first_phone["key"]);
    eventually(Duration::from_secs(8), || {
        boat.json(&["home", "status"])["control"] == "connected" && machine(&desk, "boat")["state"] == "connected"
    });

    // Leaving while the Home is unreachable works locally, reports home_notified=false, and a later join tells the user to run `hc home rm`.
    home.0.json(&["home", "stop"]);
    let offline_leave = boat.json(&["home", "leave"]);
    assert_eq!(offline_leave["left"], true);
    assert_eq!(offline_leave["home_notified"], false);
    assert_eq!(offline_leave["name"], "boat");
    home.0.json(&["home", "init", "--ip", "127.0.0.1"]);
    let blocked_rejoin = boat.hc_input(&["--json", "join", "--name", "boat"], home.invite().as_bytes());
    assert!(!blocked_rejoin.status.success());
    let err: Value = serde_json::from_slice(&blocked_rejoin.stderr).unwrap();
    let msg = err["error"]["message"].as_str().unwrap();
    assert!(msg.contains("hc home rm boat"), "{err}");
    home.0.json(&["home", "rm", "boat"]);
    let third = join(&boat, &home.invite(), &["--name", "boat"]);
    assert_ne!(third["key"], second["key"]);
}

#[test]
fn a_fresh_invite_cannot_evict_another_member_by_claiming_its_core_id() {
    let home = Home::new();
    let desk = Session::new();
    let boat = Session::new();
    let attacker = Session::new();
    join(&desk, &home.invite(), &["--name", "desk"]);
    let boat_joined = join(&boat, &home.invite(), &["--name", "boat"]);
    eventually(Duration::from_secs(8), || machine(&desk, "boat")["state"] == "connected");

    // Copy boat's non-secret core id into an untrusted sandbox's core.json before starting its core.
    let boat_core_json = std::fs::read(boat.root.join("state/herdr-core/test/core.json")).unwrap();
    let attacker_state = attacker.root.join("state/herdr-core/test");
    std::fs::create_dir_all(&attacker_state).unwrap();
    std::fs::write(attacker_state.join("core.json"), &boat_core_json).unwrap();

    // Even with a fresh sandbox invite, claiming boat's core id (under boat's name or another name) must fail.
    let sandbox_invite = home.invite_with(&["--temp", "--ttl", "1h", "--inbound", "everyone"]);
    let same_name = attacker.hc_input(&["--json", "join", "--name", "boat"], sandbox_invite.as_bytes());
    assert!(!same_name.status.success(), "sandbox must not evict boat by name+core_id");
    let diff_name = attacker.hc_input(&["--json", "join", "--name", "impostor"], sandbox_invite.as_bytes());
    assert!(!diff_name.status.success(), "sandbox must not evict boat by core_id");

    // Real boat stays enrolled, unrevoked, and connected to desk.
    let members = home.0.json(&["home", "ls"])["members"].as_array().unwrap().clone();
    assert!(members.iter().any(|m| m["name"] == "boat" && m["key"] == boat_joined["key"]), "{members:?}");
    assert!(!home.state()["revoked"].as_array().unwrap().iter().any(|k| k == &boat_joined["key"]));
    assert_eq!(boat.json(&["home", "status"])["control"], "connected");
    assert_eq!(machine(&desk, "boat")["state"], "connected");
}

#[test]
fn offline_removed_client_and_stopped_core_can_rejoin_without_deleting_files() {
    let home = Home::new();
    // Case 1: coreless client removed on Home, then re-invited.
    let phone = Session::new();
    let first_phone = join_client(&phone, &home.invite(), Some("phone"));
    home.0.json(&["home", "rm", "phone"]);
    let second_phone = join_client(&phone, &home.invite(), Some("phone"));
    assert_ne!(first_phone["key"], second_phone["key"]);

    // Case 2: stopped core removed on Home, then re-invited while still stopped.
    let box_core = Session::new();
    let first_box = join(&box_core, &home.invite(), &["--name", "box"]);
    box_core.json(&["server", "stop"]);
    home.0.json(&["home", "rm", "box"]);
    let second_box = join(&box_core, &home.invite(), &["--name", "box"]);
    assert_ne!(first_box["key"], second_box["key"]);
    eventually(Duration::from_secs(10), || box_core.json(&["home", "status"])["control"] == "connected");
}

#[test]
fn removal_is_remembered_after_the_device_was_offline() {
    let home = Home::new();
    let member = Session::new();
    let token = home.invite();
    let joined = join(&member, &token, &["--name", "boat"]);
    let path = "state/herdr-core/test/home-member.json";
    let mut stale = load(&member, path);
    member.json(&["server", "stop"]);
    home.0.json(&["home", "rm", "boat"]);
    member.json(&["server", "start"]);
    eventually(Duration::from_secs(20), || {
        let attempt = member.hc_input(&["join", "--name", "boat"], token.as_bytes());
        let problem: Value = serde_json::from_slice(&attempt.stderr).unwrap_or_default();
        !attempt.status.success() && problem["error"]["kind"] == "home_removed"
    });
    let new_token = home.invite();
    let removed = std::fs::read(member.root.join(path)).unwrap();
    let persisted: Value = serde_json::from_slice(&removed).unwrap();
    assert_eq!(persisted["revoked"]["key"], joined["key"]);
    assert_eq!(persisted["snapshot"]["book"], stale["snapshot"]["book"]);
    let invite = URL_SAFE_NO_PAD.decode(new_token.strip_prefix("herdr-home/0:").unwrap()).unwrap();
    let invite: Value = serde_json::from_slice(&invite).unwrap();
    use sha2::{Digest, Sha256};
    let request_id: [u8; 32] = Sha256::digest(invite["token"].as_str().unwrap()).into();
    stale["request_id"] = json!(request_id);
    stale["snapshot"] = Value::Null;
    herdr_core::paths::write_atomic(&member.root.join(path), &serde_json::to_vec(&stale).unwrap()).unwrap();
    let replay = member.hc_input(&["join", "--name", "boat"], new_token.as_bytes());
    assert!(!replay.status.success());
    let error: Value = serde_json::from_slice(&replay.stderr).unwrap();
    assert_eq!(error["error"]["kind"], "home_removed");
    herdr_core::paths::write_atomic(&member.root.join(path), &removed).unwrap();
    let reenrolled = join(&member, &new_token, &["--name", "boat"]);
    assert_ne!(joined["key"], reenrolled["key"]);
}

#[test]
fn a_sandbox_accepts_only_selected_members_and_expires_with_home_offline() {
    let home = Home::new();
    let desk = Session::new();
    let phone = Session::new();
    let box_core = Session::new();
    let desk_joined = join(&desk, &home.invite(), &["--name", "desk"]);
    let phone_joined = join(&phone, &home.invite(), &["--name", "phone"]);
    let token = home.invite_with(&["--temp", "--ttl", "10s", "--inbound", "desk"]);
    let box_joined = join(&box_core, &token, &["--name", "box"]);
    // `--temp` defaults to outbound off, but outbound can be turned on (outbound decides, expiry only expires).
    let widened = home.0.json(&["home", "access", "box", "--outbound", "on"]);
    assert_eq!(widened["policy"]["outbound_off"], false, "{widened}");
    eventually(Duration::from_secs(5), || {
        machine(&box_core, "desk")["state"] == "connected"
            && box_core.hc(&["exec", "--on", "desk", "true"]).status.success()
    });
    // Also verify `--temp --outbound on` works directly on `invite` and still expires at TTL.
    let worker = Session::new();
    let worker_token = home.invite_with(&["--temp", "--ttl", "3s", "--outbound", "on"]);
    join(&worker, &worker_token, &["--name", "worker"]);
    eventually(Duration::from_secs(5), || {
        machine(&worker, "desk")["state"] == "connected"
            && worker.hc(&["exec", "--on", "desk", "true"]).status.success()
    });
    eventually(Duration::from_secs(6), || {
        home.0.json(&["home", "ls"])["members"].as_array().unwrap().iter().all(|m| m["name"] != "worker")
    });

    // Turn box back to outbound off and verify outbound-off isolation and offline expiry.
    home.0.json(&["home", "access", "box", "--outbound", "off"]);
    eventually(Duration::from_secs(5), || {
        machine(&desk, "box")["state"] == "connected" && box_core.json(&["machine", "ls"])["machines"] == json!([])
    });
    assert!(machine(&phone, "box").is_null());
    // Hints are scoped strictly to peers the recipient may dial and stored separately from home-member.json.
    eventually(Duration::from_secs(5), || {
        let Ok(bytes) = std::fs::read(desk.root.join("state/herdr-core/test/home-hints.json")) else {
            return false;
        };
        let hints: Value = serde_json::from_slice(&bytes).unwrap_or_default();
        hints.get(box_joined["key"].as_str().unwrap()).is_some()
    });
    eventually(Duration::from_secs(5), || {
        let Ok(bytes) = std::fs::read(box_core.root.join("state/herdr-core/test/home-hints.json")) else {
            return true;
        };
        let hints = serde_json::from_slice::<Value>(&bytes).unwrap_or_default();
        hints.get(phone_joined["key"].as_str().unwrap()).is_none()
            && hints.get(desk_joined["key"].as_str().unwrap()).is_none()
    });
    let phone_hints = load(&phone, "state/herdr-core/test/home-hints.json");
    assert!(
        phone_hints.get(box_joined["key"].as_str().unwrap()).is_none(),
        "phone got unreachable sandbox hint: {phone_hints}"
    );
    let terminal = box_core.json(&["run", "--bg", "stty raw -echo; printf ready; cat"]);
    let address = format!("box/{}", terminal["address"].as_str().unwrap());
    let mut viewer = Viewer::attach(&desk, &address, 80, 24, json!({}));
    viewer.shows("ready");
    home.0.json(&["home", "stop"]);
    viewer.until("sandbox to expire without Home online", |viewer| viewer.closed.is_some());
    assert!(machine(&desk, "box").is_null());
    assert!(box_core.hc(&["get", terminal["address"].as_str().unwrap()]).status.success());
    // The expired sandbox stops retrying and reports removed even with the Home offline.
    eventually(Duration::from_secs(5), || box_core.json(&["home", "status"])["control"] == "removed");
}

#[test]
fn local_block_survives_restart_and_can_be_cleared_offline() {
    let home = Home::new();
    let desk = Session::new();
    let boat = Session::new();
    let desk_key = join(&desk, &home.invite(), &["--name", "desk"]);
    let boat_key = join(&boat, &home.invite(), &["--name", "boat"]);
    eventually(Duration::from_secs(5), || machine(&desk, "boat")["state"] == "connected");
    eventually(Duration::from_secs(5), || {
        [(&desk, &boat_key), (&boat, &desk_key)].into_iter().all(|(session, joined)| {
            let Ok(bytes) = std::fs::read(session.root.join("state/herdr-core/test/home-hints.json")) else {
                return false;
            };
            let hints: Value = serde_json::from_slice(&bytes).unwrap_or_default();
            hints[joined["key"].as_str().unwrap()].as_array().is_some_and(|addrs| !addrs.is_empty())
        })
    });
    home.0.json(&["home", "stop"]);
    assert_eq!(desk.json(&["home", "block", "boat"])["blocked"], true);
    assert!(machine(&desk, "boat").is_null());
    desk.json(&["server", "restart"]);
    eventually(Duration::from_secs(5), || desk.hc(&["home", "block", "boat", "--off"]).status.success());
    eventually(Duration::from_secs(8), || machine(&desk, "boat")["state"] == "connected");
}

#[test]
fn withdrawing_one_direction_closes_shared_connection_and_reconnects_allowed_direction() {
    let home = Home::new();
    let desk = Session::new();
    let boat = Session::new();
    join(&desk, &home.invite(), &["--name", "desk"]);
    join(&boat, &home.invite(), &["--name", "boat"]);
    eventually(Duration::from_secs(5), || {
        machine(&desk, "boat")["state"] == "connected" && machine(&boat, "desk")["state"] == "connected"
    });
    let desk_terminal = common::run(&desk, &["sh", "-c", "stty raw -echo; printf desk-ready; cat"]);
    let boat_terminal = common::run(&boat, &["sh", "-c", "stty raw -echo; printf boat-ready; cat"]);
    let mut desk_view = Viewer::attach(&desk, &format!("boat/{boat_terminal}"), 80, 24, json!({}));
    let mut boat_view = Viewer::attach(&boat, &format!("desk/{desk_terminal}"), 80, 24, json!({}));
    desk_view.shows("boat-ready");
    boat_view.shows("desk-ready");
    home.0.json(&["home", "access", "desk", "--outbound", "off"]);
    desk_view.until("desk lost outbound access", |viewer| viewer.closed.is_some());
    assert!(machine(&desk, "boat").is_null());
    // Narrowing closes the shared connection (viewer sees reconnect notice) and Boat's still-allowed
    // direction automatically reconnects under the new policy so the same viewer resumes working.
    boat_view.until("shared connection closed on policy narrowing", |viewer| {
        String::from_utf8_lossy(&viewer.raw).contains("line to desk lost")
    });
    eventually(Duration::from_secs(8), || machine(&boat, "desk")["state"] == "connected");
    boat_view.shows("desk-ready");
    boat_view.typed(b"still-allowed");
    boat_view.shows("still-allowed");
}

#[test]
fn join_supports_code_arg_ssh_target_and_tty_enter_prompt() {
    let home = Home::new();
    let empty_host = Session::new();

    // 1. Positional invite code arg with wrapped whitespace/newlines.
    let raw_token = home.invite();
    let wrapped = format!("{} \n  {}\t", &raw_token[..24], &raw_token[24..]);
    let pasted = Session::new();
    let joined = pasted.json(&["join", &wrapped, "--name", "pasted"]);
    assert_eq!(joined["joined"], "pasted");

    // 2. SSH target fetches invite over SSH (even with noisy banner) and passes --name through.
    let mut ssh_joiner = Session::new();
    ssh_joiner.env.push(common::fake_ssh(&ssh_joiner, &[("vps", &home.0), ("emptybox", &empty_host)]));
    let (_, bad_flag) = ssh_joiner.err(&["join", "--", "-oProxyCommand=x"]);
    assert!(bad_flag["error"]["message"].as_str().unwrap().contains("bad ssh target"), "{bad_flag}");
    let (_, no_hc) = ssh_joiner.err(&["join", "nohc"]);
    assert_eq!(no_hc["error"]["message"], "nohc: hc: command not found");
    let (_, no_home) = ssh_joiner.err(&["join", "emptybox"]);
    assert_eq!(no_home["error"]["message"], "emptybox: no Home runs here; start one with hc home init");
    let (_, unreachable) = ssh_joiner.err(&["join", "unknown-host"]);
    let unreachable_msg = unreachable["error"]["message"].as_str().unwrap();
    assert!(
        unreachable_msg.contains("could not fetch an invite from unknown-host over ssh")
            && unreachable_msg.contains("run 'hc home invite' on the Home and paste the code into 'hc join'"),
        "{unreachable}"
    );
    let ssh_joined = ssh_joiner.json(&["join", "noisy-vps", "--name", "mac"]);
    assert_eq!(ssh_joined["joined"], "mac");
    eventually(Duration::from_secs(8), || ssh_joiner.json(&["home", "status"])["control"] == "connected");

    // 3. Bare `hc join` on a TTY prompts and finishes on Enter (no Ctrl+D),
    // including wrapped multi-line pastes without leaking trailing lines to the shell.
    let tty_joiner = Session::new();
    let tty_token = home.invite();
    let wrapped_tty = format!("{}\n{}\n{}", &tty_token[..24], &tty_token[24..60], &tty_token[60..]);
    let cmd = format!("'{}' join --name ttybox && echo JOIN_OK", tty_joiner.bin.display());
    let runner = tty_joiner.json(&["run", "--bg", "--", "sh", "-c", &cmd]);
    let term = runner["address"].as_str().unwrap();
    eventually(Duration::from_secs(5), || common::text(&tty_joiner, term).contains("Invite code"));
    tty_joiner.json(&["send", term, &wrapped_tty]);
    eventually(Duration::from_secs(5), || {
        tty_joiner.json(&["get", term])["state"] == "finished"
            && tty_joiner.json(&["home", "status"])["name"] == "ttybox"
            && common::text(&tty_joiner, term).contains("JOIN_OK")
    });

    // 4. `hc home invite` draws a QR code on a large TTY and emits JSON when piped.
    let piped = home.0.hc(&["home", "invite"]);
    assert!(piped.status.success(), "{}", String::from_utf8_lossy(&piped.stderr));
    let piped_json: Value = serde_json::from_slice(&piped.stdout).unwrap();
    assert!(piped_json["token"].as_str().unwrap().starts_with("herdr-home/0:"), "{piped_json}");
    let piped_text = String::from_utf8_lossy(&piped.stdout);
    assert!(!piped_text.contains('▀') && !piped_text.contains('▄') && !piped_text.contains('█'), "{piped_text}");

    let big_cmd = format!("stty rows 50 cols 100 && exec '{}' home invite", home.0.bin.display());
    let tty_invite = home.0.json(&["run", "--bg", "--", "sh", "-c", &big_cmd]);
    let invite_term = tty_invite["address"].as_str().unwrap();
    eventually(Duration::from_secs(5), || home.0.json(&["get", invite_term])["state"] == "finished");
    let screen = common::text(&home.0, invite_term);
    assert!(
        screen.contains("Run 'hc join'")
            && screen.contains("herdr-home/0:")
            && !screen.contains("hc join herdr-home/0:"),
        "{screen}"
    );
    assert!(screen.contains('▀') || screen.contains('▄') || screen.contains('█'), "expected QR on TTY: {screen}");

    // 5. `hc home invite --list` and `--cancel` manage pending invites without exposing secret tokens,
    // and successful joins are logged and surfaced in `hc home ls`.
    let listed = home.0.json(&["home", "invite", "--list"]);
    let pending = listed["invites"].as_array().unwrap();
    assert!(!pending.is_empty(), "expected pending invites: {listed}");
    let listed_str = listed.to_string();
    assert!(!listed_str.contains("herdr-home/0:"), "invite --list must never print secret codes");
    let first_id = pending[0]["id"].as_str().unwrap().to_owned();
    let cancelled_one = home.0.json(&["home", "invite", "--cancel", &first_id]);
    assert_eq!(cancelled_one["cancelled"], 1);
    let cancelled_rest = home.0.json(&["home", "invite", "--cancel"]);
    assert!(cancelled_rest["cancelled"].as_u64().unwrap() >= 1);
    assert_eq!(home.0.json(&["home", "invite", "--list"])["invites"].as_array().unwrap().len(), 0);

    // Cancelled invite token cannot enroll.
    let stale_token = piped_json["token"].as_str().unwrap();
    let late = Session::new();
    assert!(try_join_client(&late, stale_token, Some("late")).is_err(), "cancelled invite must be rejected");

    // A fresh join records in `home ls` recent_joins and logs without the secret token.
    let fresh_token = home.invite();
    join_client(&late, &fresh_token, Some("late"));
    let ls = home.0.json(&["home", "ls"]);
    let recent = ls["recent_joins"].as_array().unwrap();
    assert!(recent.iter().any(|r| r["name"] == "late" && r["kind"] == "client"), "{ls}");
    let home_log = std::fs::read_to_string(home.0.root.join("state/herdr-home/test/home.log")).unwrap();
    assert!(home_log.contains("enrolled late (client"), "{home_log}");
    assert!(!home_log.contains(&fresh_token), "home.log must never contain invite tokens");
}
