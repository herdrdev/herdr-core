use super::*;
use clap::CommandFactory;

fn parsed(args: &[&str]) -> Cmd {
    Cli::try_parse_from([&["hc"], args].concat()).unwrap().cmd.unwrap()
}

#[test]
fn home_output_shows_member_names_access_online_and_linger_warning() {
    let list = json!({"members": [
        {"name": "boat", "core": {"id": "boat"}, "online": true},
        {"name": "phone", "core": null, "online": false},
        {"name": "sandbox", "core": {"id": "sandbox"}, "online": false,
         "policy": {"inbound": {"selected": ["hex"]}, "expires_at": 100, "outbound_off": true},
         "inbound_names": ["boat"]}
    ]});
    let shown = home_output(&list, true, None);
    assert!(
        shown.contains("boat")
            && shown.contains("(core)")
            && shown.contains("online")
            && shown.contains("in: everyone, out: on"),
        "{shown}"
    );
    assert!(shown.contains("phone") && shown.contains("(client)") && shown.contains("offline"), "{shown}");
    assert!(
        shown.contains("sandbox") && shown.contains("(sandbox)") && shown.contains("in: boat, out: off"),
        "{shown}"
    );
    let access_nobody = json!({"member": {"name": "sandbox"}, "policy": {"inbound": "nobody", "outbound_off": true}});
    assert_eq!(
        home_output(&access_nobody, true, None),
        "sandbox can receive connections from nobody. Outbound access is off (parent-terminal reports only)."
    );
    let access_names = home_output(
        &json!({
            "member": {"name": "box"},
            "policy": {"inbound": {"selected": ["0000000000000000000000000000000000000000000000000000000000000000"]}, "outbound_off": true},
            "inbound_names": ["desk", "phone"],
        }),
        true,
        None,
    );
    assert_eq!(
        access_names,
        "box can receive connections from desk, phone. Outbound access is off (parent-terminal reports only)."
    );
    let init = home_output(
        &json!({
            "listening": "1.2.3.4:8443",
            "keeps_running_after_logout": false,
            "logout_linger_user": "alice",
        }),
        true,
        None,
    );
    assert!(init.contains("warning:") && init.contains("sudo loginctl enable-linger -- alice"), "{init}");
    let host = "my-home";
    let invite_val = json!({"token": "herdr-home/0:abc", "expires_in_secs": 600, "ssh_host": host});
    let piped = home_output(&invite_val, true, None);
    assert!(
        piped.contains("Run 'hc join'")
            && piped.contains("  herdr-home/0:abc")
            && !piped.contains("hc join herdr-home/0:abc")
            && piped.contains(&format!("hc join {host}")),
        "{piped}"
    );
    assert!(!piped.contains('▀') && !piped.contains('▄') && !piped.contains('█'), "piped invite must not draw QR");
    let tty = home_output(&invite_val, true, Some((100, 50)));
    assert!(
        tty.contains("Run 'hc join'") && tty.contains("  herdr-home/0:abc") && tty.contains(&format!("hc join {host}"))
    );
    assert!(tty.contains('▀') || tty.contains('▄') || tty.contains('█'), "tty invite must include QR");
    let small = home_output(&invite_val, true, Some((20, 10)));
    assert!(small.contains("  herdr-home/0:abc"), "small tty must still print the invite code: {small}");
    assert!(small.contains("make the window bigger to scan"), "{small}");
    assert!(!small.contains('▀') && !small.contains('▄') && !small.contains('█'), "small tty must omit broken QR");
    let temp_invite = home_output(&invite_val, false, Some((100, 50)));
    assert!(temp_invite.contains("  herdr-home/0:abc") && !temp_invite.contains("Or over SSH"));
    assert!(temp_invite.contains('▀') || temp_invite.contains('▄') || temp_invite.contains('█'));

    assert_eq!(home_output(&json!({"invites": []}), true, None), "No pending invitations.");
    let inv_list = home_output(
        &json!({"invites": [{"id": "deadbeef", "expires_in_secs": 500, "temp": true, "ttl": 1800, "inbound": "nobody"}]}),
        true,
        None,
    );
    assert!(
        inv_list.contains("deadbeef") && inv_list.contains("sandbox (1800s)") && inv_list.contains("in: nobody"),
        "{inv_list}"
    );
    assert_eq!(home_output(&json!({"cancelled": 2}), true, None), "Cancelled 2 pending invitations.");

    let qr = render_qr("herdr-home/0:abc").unwrap();
    let lines: Vec<_> = qr.text.lines().collect();
    assert_eq!(qr.rows, lines.len());
    // 2-module quiet zone: top half-block line is all light spaces inside black-on-white ANSI.
    let top = lines[0].strip_prefix("\x1b[30;107m").unwrap().strip_suffix("\x1b[0m").unwrap();
    assert_eq!(top.chars().count(), qr.cols);
    assert!(top.chars().all(|c| c == ' '));
    assert!(lines[1].contains('█') || lines[1].contains('▀') || lines[1].contains('▄'));
    assert!(lines.iter().all(|l| {
        let inner = l.strip_prefix("\x1b[30;107m").unwrap().strip_suffix("\x1b[0m").unwrap();
        inner.chars().count() == qr.cols
    }));
}

#[test]
fn the_picker_orders_by_last_change_by_what_needs_you_and_by_name() {
    let t = |address: &str, name: &str, state: Option<&str>, ms: u64| {
        let status = state.map(|s| serde_json::json!({"state": s}));
        serde_json::json!({"address": address, "name": name, "state": "live", "created_ms": 1,
            "status": status, "status_ms": state.map(|_| ms)})
    };
    let all = [
        t("t1", "web", Some("working"), 30),
        t("t2", "api", Some("done"), 20),
        t("t3", "shell", None, 0),
        t("t4", "Docs", Some("blocked"), 10),
        t("t5", "cli", Some("idle"), 40),
    ];
    let orders: Vec<(&str, String)> = orders(&all)
        .into_iter()
        .map(|(name, ts)| (name, ts.iter().map(|t| t["address"].as_str().unwrap()).collect::<Vec<_>>().join(" ")))
        .collect();
    assert_eq!(
        orders,
        [("recent", "t5 t1 t2 t4 t3".into()), ("status", "t4 t1 t5 t2 t3".into()), ("name", "t2 t5 t4 t3 t1".into())]
    );
}

#[test]
fn picker_rows_narrower_than_the_headings_list_without_a_header() {
    let t = serde_json::json!({"address": "t1", "argv": ["pi"], "cwd": "/a"});
    assert_eq!(items(&[t], false).len(), 1);
}

#[test]
fn rows_say_where_a_terminal_lives_else_its_folder_and_no_other_labels() {
    let t = |extra: Value| {
        let mut t = serde_json::json!({"address": "t1", "argv": ["pi"], "cwd": "/a/bliss", "state": "live"});
        t.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        let item = items(&[t], false).remove(0);
        (picker::plain(&item.rest), item.short)
    };
    let labels = serde_json::json!({"where": "herdr-core / review", "herdr.tab": "tab3", "ws": "x9"});
    let (rest, short) = t(serde_json::json!({"labels": labels, "name": "rev"}));
    assert_eq!(short, "rev \u{b7} herdr-core / review");
    assert!(
        rest.contains("herdr-core / review")
            && !rest.contains("bliss")
            && !rest.contains("x9")
            && !rest.contains("tab3"),
        "{rest}"
    );
    assert_eq!(t(serde_json::json!({"labels": {"ws": "x9"}})).1, "pi \u{b7} bliss");
}

#[test]
fn human_folders_follow_the_foreground_but_json_keeps_the_launch_folder() {
    for foreground in [json!({"cwd": "/current/work"}), json!({"cwd": null}), Value::Null] {
        let t = json!({"address": "t1", "argv": ["bash"], "cwd": "/launch/start", "foreground": foreground});
        let original = t.clone();
        let cwd = if foreground["cwd"].is_string() { "/current/work" } else { "/launch/start" };
        assert_eq!(folder(&t), cwd.rsplit('/').next().unwrap());
        assert!(picker::plain(&items(std::slice::from_ref(&t), false)[0].rest).contains(&folder(&t)));
        assert!(describe(&t).contains(&format!("  cwd: {cwd}\n")));
        assert_eq!(short(&t), json!({"address": "t1", "cwd": "/launch/start", "agent": "bash"}));
        assert_eq!(t, original, "formatting must not change the full get record");
    }
}

#[test]
fn get_keeps_an_unsent_first_message_visible_to_people() {
    let mut t = json!({"address": "t1", "argv": ["pi"], "state": "live"});
    assert!(!describe(&t).contains("first message"));
    t["first_message"] = json!({"sent": false, "reason": "output did not settle"});
    assert!(describe(&t).contains("first message NOT sent: output did not settle"));
}

const CLI_ONLY: &[(&str, &str)] = &[
    ("update", "Replaces the CLI binary."),
    ("connect", "Relays the API transport."),
    ("serve", "Serves the API transport."),
    ("hold", "Keeps the API transport open."),
    ("home serve", "Runs the Home service process."),
];

#[test]
fn api_methods_and_cli_commands_cover_each_other() {
    fn leaves(command: &clap::Command, prefix: &str, paths: &mut Vec<String>) {
        for sub in command.get_subcommands() {
            let path = format!("{prefix} {}", sub.get_name()).trim_start().to_owned();
            if sub.has_subcommands() {
                leaves(sub, &path, paths);
            } else {
                paths.push(path);
            }
        }
    }

    Cli::command().debug_assert();
    for method in crate::api::METHOD_NAMES {
        let covered = COMMANDS.iter().any(|(_, m)| m == method) || API_ONLY.contains(method);
        assert!(covered, "{method} has no command and is not marked API-only");
    }
    let mut paths = Vec::new();
    leaves(&Cli::command(), "", &mut paths);
    for (command, method) in COMMANDS {
        assert!(paths.iter().any(|path| path == command), "no leaf command `{command}`");
        assert!(crate::api::METHOD_NAMES.contains(method), "no API method `{method}`");
    }
    for (command, reason) in CLI_ONLY {
        assert!(paths.iter().any(|path| path == command), "no CLI-only leaf command `{command}`");
        assert!(!reason.is_empty() && !COMMANDS.iter().any(|(path, _)| path == command));
    }
    let missing: Vec<_> = paths
        .iter()
        .filter(|path| !COMMANDS.iter().chain(CLI_ONLY.iter()).any(|(covered, _)| path == covered))
        .collect();
    assert!(missing.is_empty(), "commands without an API method: {missing:?}");
}

#[test]
fn a_command_line_becomes_the_api_request() {
    let Cmd::Send(p) = parsed(&["send", "t3", "hi there", "--if", "idle", "--wait", "--timeout", "2.5"]) else {
        panic!()
    };
    let want = json!({"terminal": "t3", "text": "hi there", "if": "idle", "force": false, "wait": true, "timeout": 2.5, "caller": null});
    assert_eq!(to(&p), want);
    assert!(serde_json::from_value::<SendParams>(want).is_ok(), "and the API reads it back");

    let Cmd::Wait(p) = parsed(&["wait", "t3", "--output", "ready"]) else { panic!() };
    assert_eq!(to(&p)["output"], "ready");

    let Cmd::Run(p) = parsed(&["run", "--label", "a=1", "--label", "b=x=y", "--label", "a=2", "sh", "-c", "true"])
    else {
        panic!()
    };
    assert_eq!(to(&p)["labels"], json!({"a": "2", "b": "x=y"}), "an object; values may hold =; the last repeat wins");
    assert_eq!(to(&p)["argv"], json!(["sh", "-c", "true"]));
}

#[test]
fn a_wait_prints_what_happened() {
    let one = |reason: &str| json!({"terminal": "t1", "ended": reason != "timeout", "reason": reason, "status": "working", "turn": 2, "exit_code": 42, "children": []});
    assert!(describe_wait(&one("timeout")).starts_with("t1 still running: working"));
    assert!(describe_wait(&one("exit")).starts_with("t1 exited (exit 42"));
    let all = json!({"terminal": "t0", "reason": "children", "children": [one("exit")]});
    assert!(describe_wait(&all).starts_with("t1 exited"));
    let none = json!({"terminal": "t0", "reason": "children", "children": []});
    assert_eq!(describe_wait(&none), "no children are working");
    let message = json!({"terminal": "t0", "reason": "message", "from": "t2", "children": []});
    assert!(describe_wait(&message).contains("t2"), "{}", describe_wait(&message));
    let mut interrupted = one("message");
    interrupted["ended"] = false.into();
    interrupted["from"] = "t1".into();
    assert_eq!(
        describe_wait(&interrupted),
        "a message from t1 (already in your input)\nt1 still running: working, turn 2 (wait again to keep waiting)"
    );
}

#[test]
fn older_compares_versions_as_numbers() {
    assert!(older("hc 0.1.9", "hc 0.2.0") && older("hc 0.2.0", "hc 0.10.0"));
    assert!(!older("hc 0.2.0", "hc 0.2.0") && !older("hc 0.10.0", "hc 0.9.9") && !older("hc dev", "hc 0.2.0"));
}

#[test]
fn labels_need_a_key() {
    assert!(Cli::try_parse_from(["hc", "label", "t1", "nokey"]).is_err());
    assert!(Cli::try_parse_from(["hc", "label", "t1", "=v"]).is_err());
    let Cmd::Label(p) = parsed(&["label", "t1", "gone="]) else { panic!() };
    assert_eq!(to(&p)["labels"], json!({"gone": ""}), "an empty value removes it");
}

#[test]
fn connect_counts_the_plain_lines_the_core_answers() {
    for (line, answered, last) in [
        (r#"{"jsonrpc":"2.0","id":1,"method":"doc.get"}"#, true, false),
        (r#"{"jsonrpc":"2.0","id":null,"method":"doc.get"}"#, true, false),
        (r#"{"jsonrpc":"2.0","method":"doc.get"}"#, false, false),
        (r#"{"foo":1}"#, true, false),
        ("[1,2]", true, false),
        ("not json", true, false),
        (" \r", false, false),
        (r#"{"id":1,"method":"events.subscribe","params":{}}"#, true, true),
        (r#"{"id":1,"method":"hello","params":{"framed":true}}"#, true, true),
        (r#"{"id":1,"method":"hello","params":{"framed":false}}"#, true, false),
    ] {
        assert_eq!(plain_line(format!("{line}\n").as_bytes()), (answered, last), "{line}");
    }
}
