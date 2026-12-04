use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::Path;
use std::process::Command;

fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

#[test]
fn linger_marker_is_rechecked_after_admin_changes() {
    let root = std::env::temp_dir().join(format!("hc-linger-{}", super::super::random_hex()));
    std::fs::create_dir_all(&root).unwrap();
    assert_eq!(super::linger_enabled(&root, "test"), Some(false));
    std::fs::write(root.join("test"), "").unwrap();
    assert_eq!(super::linger_enabled(&root, "test"), Some(true));
    std::fs::remove_file(root.join("test")).unwrap();
    assert_eq!(super::linger_enabled(&root, "test"), Some(false));
    std::fs::remove_dir(root).unwrap();
}

#[test]
fn escaped_account_marker_is_rechecked() {
    let root = std::env::temp_dir().join(format!("hc-linger-{}", super::super::random_hex()));
    std::fs::create_dir_all(&root).unwrap();
    let user = "DOMAIN\\o'né";
    let marker = root.join(r"DOMAIN\\o\'n\303\251");
    assert_eq!(super::linger_enabled(&root, user), Some(false));
    std::fs::write(&marker, "").unwrap();
    assert_eq!(super::linger_enabled(&root, user), Some(true));
    std::fs::remove_file(marker).unwrap();
    assert_eq!(super::linger_enabled(&root, user), Some(false));
    std::fs::remove_dir(root).unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn stalled_policy_query_does_not_block_and_is_reaped() {
    let directory = Path::new("/var/tmp").join(format!("hc-policy-{}", super::super::random_hex()));
    std::fs::create_dir(&directory).unwrap();
    let pid_file = directory.join("pid");
    use std::os::unix::fs::PermissionsExt;
    let fake_busctl = directory.join("busctl");
    std::fs::write(&fake_busctl, "#!/bin/sh\necho $$ > \"$1\"\nexec /bin/sleep 30\n").unwrap();
    std::fs::set_permissions(&fake_busctl, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut command = tokio::process::Command::new("busctl");
    command.env("PATH", &directory).arg(&pid_file);
    let query = tokio::spawn(super::stop_delay_command(command));
    tokio::time::timeout(std::time::Duration::from_millis(250), async {
        while !pid_file.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("query blocked the executor");
    let start = std::time::Instant::now();
    for _ in 0..100 {
        super::logout_linger();
        tokio::task::yield_now().await;
    }
    assert!(start.elapsed() < std::time::Duration::from_millis(250));
    let pid: i32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
    assert_eq!(query.await.unwrap(), None);
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1, "policy child leaked");
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn missing_linger_warns_only_with_a_known_finite_stop_delay() {
    for (delay, expected) in [
        (Some("t 10000000\n"), Some(false)),
        (Some("t 0\n"), Some(false)),
        (Some("t 18446744073709551615\n"), None),
        (Some("not a property"), None),
        (None, None),
    ] {
        assert_eq!(super::logout_survival(Some(false), delay), expected);
        assert_eq!(super::logout_survival(Some(true), delay), Some(true));
        assert_eq!(super::logout_survival(None, delay), None);
    }
}

#[test]
fn linger_does_not_wait_for_loginctl() {
    let mut command = Command::new("/bin/sh");
    command.args(["-c", "sleep 1"]);
    let start = std::time::Instant::now();
    let worker = super::enable_linger(command, "hc-test".into()).unwrap();
    let elapsed = start.elapsed();
    worker.join().unwrap();
    assert!(elapsed < std::time::Duration::from_millis(500), "loginctl blocked startup");
}

#[test]
fn missing_loginctl_is_best_effort() {
    let worker = super::enable_linger(Command::new("/no-such-hc-test-loginctl"), "hc-test".into()).unwrap();
    worker.join().unwrap();
}

#[test]
fn a_service_keeps_the_callers_paths_but_not_its_ssh_login() {
    let ssh = super::service_env(map(&[
        ("HC_SESSION", "dev"),
        ("PATH", "/home/u/.local/bin"),
        ("SSH_CONNECTION", "100.1.1.1 1 100.2.2.2 22"),
        ("SSH_AUTH_SOCK", "/tmp/ssh-x/agent.1"),
        ("INVOCATION_ID", "abc"),
        ("RUNTIME_DIRECTORY", "/run/user/1/hc-serve-12345678"),
        ("BASH_FUNC_f%%", "() { :; }"),
    ]));
    assert_eq!(ssh.keys().collect::<Vec<_>>(), ["HC_SESSION", "PATH"]);
    let desktop = super::service_env(map(&[("DISPLAY", ":0"), ("PATH", "/usr/bin")]));
    assert!(desktop.contains_key("DISPLAY"), "a desktop that doesn't tell systemd keeps its display");
}

#[test]
fn a_service_command_line_holds_no_values_and_no_expansions() {
    let socket = OsStr::new("/run/${USER}.sock");
    let args = super::unit_args(
        "hc-hold-1",
        Path::new("/run/user/1/hc-hold-1/environment"),
        &["HC_SCOPE"],
        Path::new("/s/x.log"),
        Path::new("/"),
        259,
    );
    let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    assert!(!args.iter().any(|a| a.contains("secret-canary")), "{args:?}");
    for want in [
        "EnvironmentFile=/run/user/1/hc-hold-1/environment",
        "RuntimeDirectory=hc-hold-1",
        "RuntimeDirectoryMode=0700",
        "RuntimeDirectoryPreserve=restart",
        "UnsetEnvironment=HC_SCOPE",
        "OOMPolicy=continue",
        "WorkingDirectory=/",
        "--service-type=exec",
        "StandardError=append:/s/x.log",
    ] {
        assert!(args.iter().any(|a| a == want), "{want} missing from {args:?}");
    }
    assert_eq!(super::literal(socket), "/run/$${USER}.sock");
    assert!(!args.iter().any(|a| a.starts_with("ManagedOOM")), "uresourced loops on oomd's xattr: {args:?}");
}

#[test]
fn el8_services_keep_the_callers_directory_without_newer_options() {
    let args = super::unit_args(
        "hc-serve-1",
        Path::new("/run/user/1/hc-serve-1/environment"),
        &[],
        Path::new("/s/x.log"),
        Path::new("/home/user/my project/a%hb"),
        239,
    );
    assert!(args.contains(&"WorkingDirectory=/home/user/my project/a%hb".into()));
    assert!(!args.iter().any(|a| a.to_string_lossy().contains("OOMPolicy")));
    assert!(!args.iter().any(|a| a == "--same-dir" || a.to_string_lossy().starts_with("--working-directory")));
    assert!(args.contains(&"--service-type=simple".into()));
    assert!(args.contains(&"StandardError=journal".into()));
    assert!(
        !args.iter().any(|a| a == "--service-type=exec" || a.to_string_lossy().starts_with("StandardError=append:"))
    );
}

#[test]
fn restart_unsets_each_environment_name_only_once() {
    for systemd_version in [239, 252] {
        let unit_arguments = super::unit_args(
            "hc-serve-1",
            Path::new("/run/user/1/hc-serve-1/environment"),
            &["SSH_CONNECTION", "HC_SCOPE", "SSH_CONNECTION", "HC_SCOPE"],
            Path::new("/s/x.log"),
            Path::new("/"),
            systemd_version,
        );
        assert!(unit_arguments.contains(&"UnsetEnvironment=HC_SCOPE SSH_CONNECTION".into()));
    }
}

#[test]
fn newer_systemd_keeps_direct_exec_and_append_logging() {
    let mut core_command = Command::new("/bin/hc");
    core_command.args(["serve", "--socket", "/run/${USER}.sock"]);
    for systemd_version in [240, 243, 259] {
        let unit_arguments = super::unit_args(
            "hc-serve-1",
            Path::new("/run/user/1/hc-serve-1/environment"),
            &[],
            Path::new("/s/x.log"),
            Path::new("/"),
            systemd_version,
        );
        assert!(unit_arguments.contains(&"--service-type=exec".into()));
        assert!(unit_arguments.contains(&"StandardError=append:/s/x.log".into()));
        assert_eq!(unit_arguments.contains(&"OOMPolicy=continue".into()), systemd_version >= 243);
        assert_eq!(
            super::service_command_args(&core_command, Path::new("/s/x.log"), systemd_version),
            ["/bin/hc", "serve", "--socket", "/run/${USER}.sock"].map(std::ffi::OsString::from),
        );
    }
}

#[test]
fn older_systemd_appends_logs_without_changing_the_main_pid() {
    use std::os::unix::fs::DirBuilderExt;
    let test_directory = crate::test_tmp().join(format!("hc-legacy-log-{}", super::super::random_hex()));
    std::fs::DirBuilder::new().mode(0o700).create(&test_directory).unwrap();
    let log_path = test_directory.join("a '$dollar`tick` %h.log");
    std::fs::write(&log_path, "previous log\n").unwrap();
    let literal_argument = "literal '$value`command` %h and spaces";
    let mut terminal_command = Command::new("/bin/sh");
    terminal_command.args(["-c", "printf '%s\\n%s\\n' \"$$\" \"$1\" >&2", "sh", literal_argument]);
    let command_arguments = super::service_command_args(&terminal_command, &log_path, 239);
    let terminal_process = Command::new(&command_arguments[0])
        .args(&command_arguments[1..])
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let terminal_pid = terminal_process.id();
    let process_output = terminal_process.wait_with_output().unwrap();
    let log_contents = std::fs::read_to_string(&log_path).unwrap();
    std::fs::remove_file(&log_path).unwrap();
    std::fs::remove_dir(&test_directory).unwrap();
    assert!(process_output.status.success(), "{process_output:?}");
    assert!(process_output.stderr.is_empty(), "stderr must go to the log: {process_output:?}");
    assert_eq!(log_contents, format!("previous log\n{terminal_pid}\n{literal_argument}\n"));
}

#[test]
fn only_holders_get_their_cgroup_delegated() {
    let delegation = |command: &str| super::delegation(Command::new("/bin/hc").arg(command));
    assert_eq!(delegation("hold"), ["Delegate=yes", "Environment=HC_CGROUP_DELEGATED=1"]);
    assert!(delegation("serve").is_empty());
}

#[test]
fn shutdown_stops_every_core_before_its_holders_even_after_a_restart() {
    let order = |command: &str, log: &str| super::shutdown_order(Command::new("/bin/hc").arg(command), Path::new(log));
    let first = order("serve", "/state/session/core.log");
    let next = order("serve", "/state/session/core.log");
    let holder = order("hold", "/state/session/holder.log");
    let guard = first.to_str().unwrap().strip_prefix("After=hc-shutdown-").expect("core after guard");
    assert_eq!(next, first, "new cores reuse the guard");
    assert_eq!(holder, OsStr::new(&format!("Before=hc-shutdown-{guard}")), "holder stops last");
    assert_ne!(order("serve", "/state/other/core.log"), first, "sessions stay separate");
}

#[test]
fn environment_file_quotes_values_without_shell_expansion() {
    let env =
        map(&[("EMPTY", ""), ("SECRET", " leading\tspaces\n\"quotes\" 'single' \\slash $dollar `ticks`\r\ntrailing ")]);
    assert_eq!(
        super::environment_file(&env),
        "EMPTY=\"\"\nSECRET=\" leading\tspaces\n\\\"quotes\\\" 'single' \\\\slash \\$dollar \\`ticks\\`\r\ntrailing \"\n"
    );
}

#[test]
fn environment_file_and_directory_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let name = format!("hc-env-test-{}", super::super::random_hex());
    let dir = super::write_environment(&crate::test_tmp(), &name, &map(&[("API_KEY", "secret-canary")])).unwrap();
    let file = dir.join("environment");
    assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "API_KEY=\"secret-canary\"\n");
    assert!(super::write_environment(&crate::test_tmp(), &name, &BTreeMap::new()).is_err());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "API_KEY=\"secret-canary\"\n");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn manager_environment_decodes_busctl_strings_without_evaluating_values() {
    let busctl_reply = br#"as 6 "EMPTY=" "PATH=/home/u/my tools" "SPECIAL=\"double\" \'single\' \\slash $dollar `ticks`=tail" "LINES=one\ntwo\r\tend" "UTF8=\303\251\342\230\203" "CONTROLS=\a\b\f\v\177""#;
    let expected_environment = map(&[
        ("EMPTY", ""),
        ("PATH", "/home/u/my tools"),
        ("SPECIAL", "\"double\" 'single' \\slash $dollar `ticks`=tail"),
        ("LINES", "one\ntwo\r\tend"),
        ("UTF8", "é☃"),
        ("CONTROLS", "\x07\x08\x0c\x0b\x7f"),
    ]);
    let parsed_environment = super::parse_busctl_environment(busctl_reply);
    assert_eq!(parsed_environment, Some(expected_environment));
    assert_eq!(super::parse_busctl_environment(b"as 0\n"), Some(BTreeMap::new()));
    let raw_utf8_reply = "as 1 \"UTF8=é☃\"".as_bytes();
    assert_eq!(super::parse_busctl_environment(raw_utf8_reply), Some(map(&[("UTF8", "é☃")])));
}

#[test]
fn manager_environment_rejects_malformed_or_partial_replies() {
    for malformed_reply in [
        &b"s \"KEY=value\""[..],
        b"as nope",
        b"as 1",
        b"as 1 \"KEY=unterminated",
        b"as 2 \"KEY=only-one\"",
        b"as 0 \"KEY=extra\"",
        b"as 2 \"A=1\"\"B=2\"",
        b"as 1 \"KEY=\\q\"",
        b"as 1 \"KEY=\\40\"",
        b"as 1 \"KEY=\\400\"",
        b"as 1 \"KEY=\\300\"",
        b"as 1 \"KEY=\\000\"",
    ] {
        assert_eq!(super::parse_busctl_environment(malformed_reply), None, "{malformed_reply:?}");
    }
}

#[test]
fn programs_get_the_desktop_the_manager_has_now() {
    let mut env = map(&[("SSH_AUTH_SOCK", "/tmp/ssh-x/agent.1"), ("DISPLAY", ":1"), ("PATH", "/usr/bin")]);
    super::apply_session(&mut env, &map(&[("PATH", "/x"), ("SSH_AUTH_SOCK", "/run/user/1/my keys/ssh")]));
    assert_eq!(env["SSH_AUTH_SOCK"], "/run/user/1/my keys/ssh");
    assert_eq!((env["PATH"].as_str(), env["DISPLAY"].as_str()), ("/usr/bin", ":1"), "only what the manager has");
}
