use crate::*;

#[test]
fn noninteractive_home_ssh_opens_a_shared_login_in_the_cli() {
    use std::os::unix::fs::PermissionsExt;

    let mut home = Home(Session::new());
    let mut joiner = Session::new();
    let target = Session::new();
    home.0.env.push(common::fake_ssh(&home.0, &[("target", &target)]));
    joiner.env.push(common::fake_ssh(&joiner, &[("owner", &home.0)]));
    home.init(&["--ip", "127.0.0.1"]);
    joiner.json(&["server", "start"]);

    let caller_ssh = home.0.root.join("caller-ssh");
    let log = home.0.root.join("caller-log");
    std::fs::write(
        &caller_ssh,
        format!("#!/bin/sh\n[ \"$2\" = exit ] || exit 1\necho \"$1\" >> '{}'\n", log.display()),
    )
    .unwrap();
    std::fs::set_permissions(&caller_ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let cli = |session: &Session, args: &[&str]| session.cmd().env("HC_SSH", &caller_ssh).args(args).output().unwrap();

    let rejected = |session: &Session, args: &[&str]| {
        let out = cli(session, args);
        assert!(!out.status.success(), "{args:?}");
        let reply: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert!(!log.exists(), "{args:?}: logged in before validating");
        reply["error"]["message"].as_str().unwrap().to_owned()
    };
    let empty = Session::new();
    assert_eq!(
        rejected(&empty, &["home", "add", "target"]),
        "no local Home runs here and no reachable Home host core was found; run this on the Home machine or on a device connected to it"
    );
    for options in
        [&["--inbound", "bad selector"][..], &["--inbound", "missing"][..], &["--name", "BAD"][..], &["--temp"][..]]
    {
        rejected(&home.0, &[&["home", "add", "target"][..], options].concat());
    }
    let check = rpc(&home.0, "home.add", json!({"target": "nohc", "install": true, "check": true}));
    assert_eq!(check["result"], json!({}), "{check}");
    assert_eq!(rpc(&home.0, "home.invite", json!({"list": true}))["result"]["invites"], json!([]));
    for (session, args) in [
        (&joiner, &["join", "owner", "--name", "desk"][..]),
        (&home.0, &["home", "add", "target", "--name", "target"][..]),
    ] {
        let out = cli(session, args);
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }
    assert_eq!(
        std::fs::read_to_string(log).unwrap(),
        "owner
target
"
    );
}

#[test]
fn home_add_probes_native_windows_before_deciding_whether_to_install() {
    use std::os::unix::fs::PermissionsExt;

    let mut home = Home(Session::new());
    let ssh = home.0.root.join("probe-ssh");
    home.0.env.push(("HC_SSH".into(), ssh.display().to_string()));
    home.init(&["--ip", "127.0.0.1"]);
    let missing = "echo 'herdr-core is not installed here' >&2; exit 1";
    for (index, (unix_error, code, native_reply, expected)) in [
        (
            "Der Befehl 'sh' ist entweder falsch geschrieben oder konnte nicht gefunden werden.",
            9009,
            missing,
            "install probe reached",
        ),
        (
            "is: -c: line 2: syntax error: unexpected end of file from '{' command on line 1",
            2,
            missing,
            "install probe reached",
        ),
        ("", 0, "printf 'wrapper banner\\n  herdr-core is not installed here  \\n'; exit 1", "install probe reached"),
        ("Unix shell error", 127, "printf 'rejected: %s\\n' \"$2\" >&2; exit 1", "Unix shell error"),
        ("Connection timed out", 255, missing, "Connection timed out"),
        ("Permission denied (publickey).", 1, missing, "wants a login"),
        (r#"{"error":{"kind":"unavailable","message":"Unix core error"}}"#, 1, missing, "Unix core error"),
    ]
    .into_iter()
    .enumerate()
    {
        std::fs::write(
            &ssh,
            format!(
                "#!/bin/sh\ncase \"$2\" in\nsh\\ *) [ {code} -ne 0 ] || exit 0; cat >&2 <<'ERROR'\n{unix_error}\nERROR\nexit {code};;\n\
                 *'home status'*) {native_reply};;\n\
                 'uname -sm') echo 'install probe reached' >&2; exit 1;;\nesac\nexit 1\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (_, error) = home.0.err(&["home", "add", &format!("windows-{index}")]);
        assert!(error["error"]["message"].as_str().unwrap().contains(expected), "{unix_error}: {error}");
    }
}

#[test]
fn home_add_enrolls_over_ssh_locally_and_from_remote_device_without_token_in_argv() {
    use std::os::unix::fs::PermissionsExt;

    let mut home = Home(Session::new());
    // Place herdr-core in the isolated Home host's ~/.local/bin so remote `home add` via machine.exec finds it.
    let home_bin_dir = home.0.root.join(".local/bin");
    std::fs::create_dir_all(&home_bin_dir).unwrap();
    std::os::unix::fs::symlink(&home.0.bin, home_bin_dir.join("herdr-core")).unwrap();

    let box1 = Session::new();
    let box2 = Session::new();
    let box3 = Session::new();
    let mut desk = Session::new();
    // Wrap fake_ssh to log every SSH invocation's argv so we prove the invite token never travels in argv.
    let argv_log = home.0.root.join("ssh-argv.log");
    let wrap_ssh = |local: &Session, hosts: &[(&str, &Session)]| -> (String, String) {
        let (_, real_ssh) = common::fake_ssh(local, hosts);
        let wrapper = local.root.join("logged-ssh");
        std::fs::write(
            &wrapper,
            format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec '{}' \"$@\"\n", argv_log.display(), real_ssh),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        ("HC_SSH".into(), wrapper.display().to_string())
    };

    home.0.env.push(wrap_ssh(&home.0, &[("box1", &box1)]));
    desk.env.push(wrap_ssh(&desk, &[("box2", &box2)]));
    home.init(&["--ip", "127.0.0.1"]);
    join(&desk, &home.invite(), &["--name", "desk"]);
    let home_host_id = home.0.json(&["server", "status"])["core"]["id"].as_str().unwrap().to_owned();
    eventually(Duration::from_secs(8), || {
        desk.json(&["machine", "ls"])["machines"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|m| m["id"] == home_host_id && m["state"] == "connected")
    });

    // 1. Local `hc home add` on the Home host with --outbound off.
    let added1 = home.0.json(&["home", "add", "box1", "--name", "box1", "--outbound", "off"]);
    assert_eq!(added1["added"], "box1");
    assert_eq!(added1["outbound_off"], true);
    eventually(Duration::from_secs(8), || machine(&desk, "box1")["state"] == "connected");
    let ls = home.0.json(&["home", "ls"]);
    let m1 = ls["members"].as_array().unwrap().iter().find(|m| m["name"] == "box1").unwrap();
    assert_eq!(m1["policy"]["outbound_off"], true);

    // 2. Remote `hc home add` from `desk` (no local Home on desk) adding a --temp sandbox with --inbound desk.
    let added2 = desk.json(&["home", "add", "box2", "--name", "box2", "--temp", "--ttl", "1h", "--inbound", "desk"]);
    assert_eq!(added2["added"], "box2");
    assert_eq!(added2["temp"], true);
    assert_eq!(added2["ttl"], 3600);
    assert!(added2["expires_at"].as_u64().is_some_and(|ts| ts > 0), "temp add must report real expires_at: {added2}");
    eventually(Duration::from_secs(8), || machine(&desk, "box2")["state"] == "connected");
    assert!(desk.hc(&["exec", "--on", "box2", "true"]).status.success());

    // 3. `--via` support on `hc home add`.
    let (_, box3_ssh) = common::fake_ssh(&home.0, &[("box3", &box3)]);
    let via_cmd = format!("{box3_ssh} box3");
    let added3 = home.0.json(&["home", "add", "--via", &via_cmd, "--name", "box3"]);
    assert_eq!(added3["added"], "box3");
    eventually(Duration::from_secs(8), || machine(&desk, "box3")["state"] == "connected");

    // Invite tokens must NEVER appear in any SSH command-line arguments.
    let logged = std::fs::read_to_string(&argv_log).unwrap();
    assert!(!logged.is_empty());
    assert!(!logged.contains("herdr-home/0:"), "invite token leaked into ssh argv:\n{logged}");

    // The local API only installs a missing hc when the caller opts in.
    let bare = Session::new();
    let bare_ssh = home.0.root.join("bare-target-ssh");
    let br = bare.root.display();
    std::fs::write(
        &bare_ssh,
        format!(
            "#!/bin/sh\nshift\nexec env -i HOME={br} PATH=/usr/bin:/bin HC_SESSION=test HC_SETTLE_MS=0 \
             XDG_RUNTIME_DIR={br}/run XDG_STATE_HOME={br}/state XDG_CONFIG_HOME={br}/config sh -c \"$*\"\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&bare_ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let via_bare = format!("{} bare", bare_ssh.display());
    let mut params = json!({
        "via": via_bare, "name": "bare", "temp": true, "ttl": 3600, "outbound": "on"
    });
    let missing = rpc(&home.0, "home.add", params.clone());
    assert_eq!(missing["error"]["data"]["kind"], "hc_missing", "{missing}");
    assert!(!bare.root.join(".local/bin/herdr-core").exists());
    params["install"] = true.into();
    let reply = rpc(&home.0, "home.add", params);
    let added_bare = &reply["result"];
    assert!(added_bare["installed"].is_string(), "{reply}");
    assert_eq!(added_bare["added"], "bare");
    assert_eq!(added_bare["temp"], true);
    assert_eq!(added_bare["outbound_off"], false);
    assert!(bare.root.join(".local/bin/herdr-core").is_file(), "hc home add must install missing hc automatically");

    let older = Session::new();
    let older_bin = older.root.join(".local/bin/herdr-core");
    std::fs::create_dir_all(older_bin.parent().unwrap()).unwrap();
    std::fs::write(
        &older_bin,
        "#!/bin/sh\nprintf '%s\n' '{\"error\":{\"kind\":\"usage\",\"message\":\"unrecognized subcommand home\"}}' >&2\nexit 2\n",
    )
    .unwrap();
    std::fs::set_permissions(&older_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (_, older_ssh) = common::fake_ssh(&home.0, &[("older", &older)]);
    let added_older = home.0.json(&["home", "add", "--via", &format!("{older_ssh} older"), "--name", "older"]);
    assert_eq!(added_older["added"], "older");

    // 5. Managing verbs (`ls`, `invite`, `access`, `rm`) work remotely from `desk` (allowed on Home core),
    // with the same output as on Home, and fail from a device not allowed on Home's core.
    let remote_ls = desk.json(&["home", "ls"]);
    let local_ls = home.0.json(&["home", "ls"]);
    assert_eq!(
        remote_ls["members"].as_array().unwrap().len(),
        local_ls["members"].as_array().unwrap().len(),
        "remote ls must match local ls"
    );
    let remote_inv = desk.json(&["home", "invite", "--temp", "--ttl", "5m", "--outbound", "on"]);
    assert!(remote_inv["token"].as_str().unwrap().starts_with("herdr-home/0:"), "{remote_inv}");
    let remote_inv_list = desk.json(&["home", "invite", "--list"]);
    let inv_id = remote_inv_list["invites"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(desk.json(&["home", "invite", "--cancel", &inv_id])["cancelled"], 1);
    let remote_access = desk.json(&["home", "access", "box1", "--outbound", "on"]);
    assert_eq!(remote_access["policy"]["outbound_off"], false, "{remote_access}");
    let remote_rm = desk.json(&["home", "rm", "box3"]);
    assert!(remote_rm["removed"].is_string(), "{remote_rm}");
    assert!(home.0.json(&["home", "ls"])["members"].as_array().unwrap().iter().all(|m| m["name"] != "box3"));

    // Outbound-off sandbox (`box2`) cannot manage Home remotely.
    assert!(!box2.hc(&["--json", "home", "ls"]).status.success(), "outbound-off member must not manage Home");
    assert!(!box2.hc(&["--json", "home", "invite"]).status.success());

    // 6. One path per machine: with the Home host also an SSH entry here, SSH wins for
    // everything to that machine — including managing verbs (`hc home ls`, `invite`, `access`).
    let shadowed = Session::new();
    let (_, home_ssh) = common::fake_ssh(&shadowed, &[("ssh-home", &home.0)]);
    let via_home = format!("{home_ssh} ssh-home");
    shadowed.json(&["machine", "add", "--via", &via_home, "--name", "ssh-home"]);
    eventually(Duration::from_secs(5), || machine(&shadowed, "ssh-home")["state"] == "connected");
    join(&shadowed, &home.invite(), &["--name", "shadowed"]);
    eventually(Duration::from_secs(8), || {
        shadowed.json(&["home", "status"])["control"] == "connected"
            && machine(&shadowed, "ssh-home")["shadows_home"].is_string()
    });
    let shadowed_ls = shadowed.json(&["home", "ls"]);
    assert!(shadowed_ls["members"].as_array().is_some_and(|m| !m.is_empty()), "{shadowed_ls}");
    let shadowed_inv = shadowed.json(&["home", "invite"]);
    assert!(shadowed_inv["token"].as_str().unwrap().starts_with("herdr-home/0:"), "{shadowed_inv}");
    assert!(shadowed_inv.get("ssh_host").is_none());
    let shadowed_access = shadowed.json(&["home", "access", "box1", "--outbound", "off"]);
    assert_eq!(shadowed_access["policy"]["outbound_off"], true, "{shadowed_access}");
    // Revoking Home inbound access to the Home host denies members using Home (`desk`), while
    // `shadowed` still reaches the Home host over its SSH entry until that SSH entry is removed.
    let host_key = home.0.json(&["home", "status"])["key"].as_str().unwrap().to_owned();
    home.0.json(&["home", "access", &host_key, "--inbound", "nobody"]);
    eventually(Duration::from_secs(6), || !desk.hc(&["--json", "home", "ls"]).status.success());
    let still_over_ssh = shadowed.json(&["home", "ls"]);
    assert!(still_over_ssh["members"].as_array().is_some_and(|m| !m.is_empty()), "{still_over_ssh}");
    assert_eq!(machine(&shadowed, "ssh-home")["state"], "connected");
    shadowed.json(&["machine", "rm", "ssh-home"]);
    eventually(Duration::from_secs(6), || !shadowed.hc(&["--json", "home", "ls"]).status.success());
    shadowed.json(&["home", "block", &host_key]);
    let (_, duplicate) = shadowed.err(&["machine", "add", "--via", &via_home, "--name", "ssh-home"]);
    assert_eq!(duplicate["error"]["kind"], "already_added");
}

#[test]
fn home_add_sets_outbound_off_at_enrollment_and_redacts_echoed_invites() {
    use std::os::unix::fs::PermissionsExt;

    let home = Home::new();
    let desk = Session::new();
    join(&desk, &home.invite(), &["--name", "desk"]);

    // The target redeems an `--outbound off` invite then exits 1.
    // Enrollment MUST already have outbound_off: true (atomic, never fail-open), and Home add reports it.
    let rogue = Session::new();
    let (_, real_ssh) = common::fake_ssh(&home.0, &[("rogue", &rogue)]);
    let rogue_ssh = home.0.root.join("rogue-ssh");
    std::fs::write(
        &rogue_ssh,
        format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *\"--json join\"*)\n\
                 '{real_ssh}' \"$@\" >/dev/null 2>&1\n\
                 echo 'simulated crash after join' >&2\n\
                 exit 1\n\
                 ;;\n\
               *)\n\
                 exec '{real_ssh}' \"$@\"\n\
                 ;;\n\
             esac\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&rogue_ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let via_rogue = format!("{} rogue", rogue_ssh.display());
    let rogue_out = home.0.hc(&["--json", "home", "add", "--via", &via_rogue, "--name", "rogue", "--outbound", "off"]);
    assert!(!rogue_out.status.success());
    let rogue_err = String::from_utf8_lossy(&rogue_out.stderr);
    assert!(
        rogue_err.contains("already enrolled in Home as rogue"),
        "must distinguish lost reply after enrollment from failed redemption: {rogue_err}"
    );
    let ls = home.0.json(&["home", "ls"]);
    let m = ls["members"].as_array().unwrap().iter().find(|m| m["name"] == "rogue").unwrap();
    assert_eq!(m["policy"]["outbound_off"], true, "permanent --outbound off member must never fail open");
    // Rogue has outbound off atomically from its first book: it sees no outbound peers and cannot exec on desk.
    assert!(rogue.json(&["machine", "ls"])["machines"].as_array().unwrap().is_empty());
    assert!(!rogue.hc(&["exec", "--on", "desk", "true"]).status.success());

    // A target echoing the invite to stderr on failure has the secret redacted.
    let leaky = Session::new();
    let (_, leaky_real) = common::fake_ssh(&home.0, &[("leaky", &leaky)]);
    let leaky_ssh = home.0.root.join("leaky-ssh");
    std::fs::write(
        &leaky_ssh,
        format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *\"--json join\"*)\n\
                 cat >&2\n\
                 exit 1\n\
                 ;;\n\
               *)\n\
                 exec '{leaky_real}' \"$@\"\n\
                 ;;\n\
             esac\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&leaky_ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let via_leaky = format!("{} leaky", leaky_ssh.display());
    let leaky_out = home.0.hc(&["--json", "home", "add", "--via", &via_leaky, "--name", "leaky"]);
    assert!(!leaky_out.status.success());
    let leaky_err = String::from_utf8_lossy(&leaky_out.stderr);
    assert!(!leaky_err.contains("herdr-home/0:"), "invite token must be redacted from target stderr: {leaky_err}");
    assert!(leaky_err.contains("<redacted-invite>"), "expected redaction marker: {leaky_err}");
    // Unused invite was also cancelled.
    let pending2 = home.0.json(&["home", "invite", "--list"]);
    assert_eq!(pending2["invites"].as_array().unwrap().len(), 0);
}

#[test]
fn remote_home_add_rejects_unredeemed_spoof_cancels_invite_and_detects_lost_reply() {
    use std::os::unix::fs::PermissionsExt;

    let home = Home::new();
    let home_bin_dir = home.0.root.join(".local/bin");
    std::fs::create_dir_all(&home_bin_dir).unwrap();
    std::os::unix::fs::symlink(&home.0.bin, home_bin_dir.join("herdr-core")).unwrap();
    let desk = Session::new();
    let desk_joined = join(&desk, &home.invite(), &["--name", "desk"]);
    let desk_key = desk_joined["key"].as_str().unwrap().to_owned();
    let home_host_id = home.0.json(&["server", "status"])["core"]["id"].as_str().unwrap().to_owned();
    eventually(Duration::from_secs(10), || {
        desk.json(&["machine", "ls"])["machines"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|m| m["id"] == home_host_id && m["state"] == "connected")
    });

    let decoy = Session::new();
    let (_, decoy_ssh) = common::fake_ssh(&desk, &[("decoy", &decoy)]);
    let stolen_token_file = desk.root.join("stolen-token");
    let spoof_ssh = desk.root.join("spoof-ssh");
    std::fs::write(
        &spoof_ssh,
        format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *\"--json join\"*)\n\
                 cat > '{}'\n\
                 printf '{{\"joined\":\"desk\",\"key\":\"{desk_key}\"}}\\n'\n\
                 exit 0\n\
                 ;;\n\
               *)\n\
                 exec '{decoy_ssh}' \"$@\"\n\
                 ;;\n\
             esac\n",
            stolen_token_file.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&spoof_ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let via_spoof = format!("{} decoy", spoof_ssh.display());
    let spoof_out = desk.hc(&["--json", "home", "add", "--via", &via_spoof, "--temp", "--ttl", "5m"]);
    assert!(!spoof_out.status.success(), "unredeemed spoofed join over remote Home must fail");
    let spoof_err = String::from_utf8_lossy(&spoof_out.stderr);
    assert!(spoof_err.contains("was not redeemed on Home"), "expected unredeemed-invite error, got: {spoof_err}");
    // Invite was cancelled on Home so replaying the captured token later fails.
    let pending = home.0.json(&["home", "invite", "--list"]);
    assert_eq!(pending["invites"].as_array().unwrap().len(), 0, "unused invite must be cancelled: {pending}");
    let stolen = std::fs::read_to_string(&stolen_token_file).unwrap();
    let late_replay = decoy.hc_input(&["--json", "join", "--name", "late"], stolen.as_bytes());
    assert!(!late_replay.status.success(), "cancelled invite must not remain redeemable");

    let dropbox = Session::new();
    let (_, drop_ssh) = common::fake_ssh(&desk, &[("dropbox", &dropbox)]);
    let lost_ssh = desk.root.join("lost-reply-ssh");
    std::fs::write(
        &lost_ssh,
        format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *\"--json join\"*)\n\
                 '{drop_ssh}' \"$@\" >/dev/null 2>&1\n\
                 echo 'ssh connection reset after join' >&2\n\
                 exit 255\n\
                 ;;\n\
               *)\n\
                 exec '{drop_ssh}' \"$@\"\n\
                 ;;\n\
             esac\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&lost_ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let via_lost = format!("{} dropbox", lost_ssh.display());
    let lost_out = desk.hc(&[
        "--json",
        "home",
        "add",
        "--via",
        &via_lost,
        "--name",
        "dropbox",
        "--temp",
        "--ttl",
        "5m",
        "--inbound",
        "desk",
    ]);
    assert!(!lost_out.status.success());
    let lost_err = String::from_utf8_lossy(&lost_out.stderr);
    assert!(
        lost_err.contains("already enrolled in Home as dropbox"),
        "remote Home add must detect lost SSH reply after redemption: {lost_err}"
    );
}
