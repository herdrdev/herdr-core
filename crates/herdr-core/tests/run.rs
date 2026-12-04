//! `hc run` works like a bash tool: it waits until the program is not
//! working (it exits, or says it is idle, done, blocked or error) and hands
//! back the output, the exit code as its own. A timeout leaves it running.

#![cfg(unix)] // Windows: tests/windows.rs

mod common;

use common::*;

fn hc(s: &Session, args: &[&str]) -> (i32, String) {
    let out = s.hc(args);
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned())
}

#[test]
fn initial_size_is_optional_and_applies_before_the_program_starts() {
    use serde_json::{Value, json};
    let s = Session::new();
    s.json(&["server", "start"]);
    let mut conn = s.connect();
    for (id, size, expected) in [(1, Value::Null, "120 200"), (2, json!({"cols": 73, "rows": 19}), "19 73")] {
        let mut params = json!({"argv": ["sh", "-c", "stty size"], "wait": true});
        if !size.is_null() {
            params["size"] = size;
        }
        let reply = conn.call(id, "terminal.run", params);
        assert_eq!(reply["result"]["output"].as_str().unwrap().trim(), expected, "{reply}");
    }
    for size in [json!({"cols": 0, "rows": 19}), json!({"cols": 73, "rows": 0}), json!({"cols": 73})] {
        let reply = conn.call(3, "terminal.run", json!({"argv": ["sh", "-c", "stty size"], "size": size}));
        assert_eq!(reply["error"]["data"]["kind"], "invalid_params", "{reply}");
    }
}

#[test]
fn initial_display_answers_the_programs_first_color_query() {
    use serde_json::json;
    let s = Session::new();
    s.json(&["server", "start"]);
    let mut conn = s.connect();
    // Asks for the background at once, like a TUI at startup, before any viewer attaches.
    let probe = "stty raw -echo min 0 time 10; printf '\\033]11;?\\033\\\\'; r=$(dd bs=256 count=1 2>/dev/null); \
                 stty sane; printf '%s' \"$r\" | od -An -c | tr -d ' \\n'";
    let params = json!({"argv": ["sh", "-c", probe], "wait": true, "display": {"bg": "#fbfcfb"}});
    let reply = conn.call(1, "terminal.run", params);
    assert!(reply["result"]["output"].as_str().unwrap().contains("fbfb/fcfc/fbfb"), "{reply}");
}

#[test]
fn cli_run_passes_the_outer_terminals_colors_before_attach() {
    use serde_json::json;
    let s = Session::new();
    s.json(&["server", "start"]);
    let mut conn = s.connect();
    // Read OSC 10 and 11 separately, just as a program can on its first draw.
    let probe = r#"stty raw -echo min 0 time 10
        for color in 10 11; do
            printf '\033]%s;?\033\\' "$color"
            dd bs=256 count=1 2>/dev/null | od -An -c | tr -d ' \n'
            echo
        done"#;
    for (name, options, fg, bg, expected_fg, expected_bg) in [
        ("light", &[][..], "#1c1c1e", "#fcfcfb", "1c1c/1c1c/1e1e", "fcfc/fcfc/fbfb"),
        ("dark", &["--bg"][..], "#ebe4da", "#191521", "ebeb/e4e4/dada", "1919/1515/2121"),
    ] {
        // The outer PTY models a regular shell, with no Herdr parent to inherit from.
        let mut argv = vec!["env", "-u", "HC_TERMINAL_ID", "-u", "HC_TERMINAL_SOCKET", BIN, "run"];
        argv.extend_from_slice(options);
        argv.extend(["--name", name, "sh", "-c", probe]);
        let params = json!({"argv": argv, "display": {"fg": fg, "bg": bg}, "wait": true});
        let reply = conn.call(1, "terminal.run", params);
        assert_eq!(reply["result"]["wait"]["exit_code"], 0, "{reply}");
        s.json(&["wait", name]);
        let output = text(&s, name);
        assert!(output.contains(expected_fg) && output.contains(expected_bg), "{output}");
    }
    // Piped invocations have no viewer. They keep the documented headless defaults.
    let (code, output) = hc(&s, &["run", "sh", "-c", probe]);
    assert_eq!(code, 0, "{output}");
    assert!(output.contains("ffff/ffff/ffff") && output.contains("2828/2c2c/3434"), "{output}");
}

#[test]
fn cli_run_leaves_queued_input_and_tty_settings_for_the_shell() {
    let s = Session::new();
    let shell = r#"stty -echo; before=$(stty -g); echo ready
        IFS= read -r go
        "$1" run true
        IFS= read -r next
        [ "$before" = "$(stty -g)" ] && echo "shell read <$next>""#;
    let outer = run(&s, &["sh", "-c", shell, "sh", BIN]);
    let mut viewer = framed::Viewer::attach(&s, &outer, 80, 24, serde_json::json!({}));
    viewer.shows("ready");
    viewer.typed(b"go\rnext command\r");
    viewer.shows("shell read <next command>");
}

#[test]
fn xtversion_matches_the_programs_terminal_identity() {
    use serde_json::json;
    let s = Session::new();
    s.json(&["server", "start"]);
    let mut conn = s.connect();
    let probe = r#"
        stty raw -echo min 0 time 10
        printf '\033[>0q'
        reply=$(dd bs=256 count=1 2>/dev/null)
        stty sane
        expected=$(printf '\033P>|%s%s\033\\' "$TERM_PROGRAM" "${TERM_PROGRAM_VERSION:+ $TERM_PROGRAM_VERSION}")
        if [ "$reply" = "$expected" ]; then printf 'matched'; else printf 'unexpected XTVERSION reply'; fi
        printf ' version=%s\n' "$TERM_PROGRAM_VERSION"
    "#;
    for (id, env, version) in [
        (1, json!({}), ghostty_vt::VERSION),
        (2, json!({"TERM_PROGRAM": "client"}), ""),
        (3, json!({"TERM_PROGRAM_VERSION": "custom"}), "custom"),
    ] {
        let params = json!({"argv": ["sh", "-c", probe], "env": env, "wait": true});
        let reply = conn.call(id, "terminal.run", params);
        assert_eq!(reply["result"]["output"].as_str().unwrap().trim(), format!("matched version={version}"), "{reply}");
    }
}

#[test]
fn callers_use_the_cores_terminal_identity() {
    let mut s = Session::new();
    s.env.extend(
        [("TERM", "dumb"), ("COLORTERM", ""), ("TERM_PROGRAM", "agent"), ("TERM_PROGRAM_VERSION", "1")]
            .map(|(k, v)| (k.into(), v.into())),
    );
    let probe =
        r#"sh -c 'printf "identity=%s:%s:%s:%s\n" "$TERM" "$COLORTERM" "$TERM_PROGRAM" "${TERM_PROGRAM_VERSION-}"'"#;
    let expected = format!("identity=xterm-256color:truecolor:ghostty:{}", ghostty_vt::VERSION);
    let (code, out) = hc(&s, &["run", probe]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out.trim(), expected, "{out:?}");

    // The outer pane supplies a real PTY to the nested CLI.
    let command =
        format!("TERM=xterm-kitty COLORTERM=24bit TERM_PROGRAM=kitty TERM_PROGRAM_VERSION=0.40 {BIN} run {probe}");
    let (code, out) = hc(&s, &["run", "sh", "-c", &command]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out.trim(), expected, "{out:?}");

    let reply = s.connect().call(
        1,
        "terminal.run",
        serde_json::json!({
            "argv": ["sh", "-c", "printf '%s:%s:%s:%s' \"$TERM\" \"$COLORTERM\" \"$TERM_PROGRAM\" \"$TERM_PROGRAM_VERSION\""],
            "env": {"TERM": "vt100", "COLORTERM": "24bit", "TERM_PROGRAM": "client", "TERM_PROGRAM_VERSION": "2"},
            "wait": true
        }),
    );
    assert_eq!(reply["result"]["output"].as_str().unwrap().trim(), "vt100:24bit:client:2", "{reply}");
}

#[test]
fn a_quick_command_returns_its_output_and_exit_code_and_leaves_no_note() {
    let mut s = Session::new();
    s.env.push(("HC_QUIET_MS".into(), "0".into()));
    let parent = run(&s, &["sh", "-c", &script(&s, "r state=idle; cat")]);
    let out = s.cmd().env("HC_TERMINAL_ID", &parent).args(["run", "sh", "-c", "echo hi; exit 3"]).output().unwrap();
    assert_eq!(out.status.code(), Some(3), "the program's exit code");
    assert!(String::from_utf8_lossy(&out.stdout).contains("hi"));
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(!text(&s, &parent).contains("<hc>"), "it saw the exit itself: no note\n{}", text(&s, &parent));

    let (code, out) = hc(&s, &["run", "echo a && echo b | tr b c"]);
    assert_eq!(code, 0);
    assert!(out.contains("a\nc"), "one quoted string is a shell line: {out:?}");
}

#[test]
fn pagers_never_hold_a_run_and_huge_output_keeps_its_tail() {
    let s = Session::new();
    let repo = s.root.join("repo");
    std::fs::create_dir(&repo).unwrap();
    let r = repo.display().to_string();
    let setup = format!(
        "cd {r} && git init -q && for i in $(seq 1 150); do git -c user.name=t -c user.email=t@t commit -q --allow-empty -m c$i; done"
    );
    assert!(std::process::Command::new("sh").args(["-c", &setup]).status().unwrap().success());
    // Longer than the 120-row screen: git would open less and wait.
    let (code, out) = hc(&s, &["run", "--timeout", "10", "--cwd", &r, "git", "log", "--oneline"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains(" c1\n") || out.trim_end().ends_with(" c1"), "all of it, no pager");

    let (code, out) = hc(&s, &["run", "awk 'BEGIN{for(i=1;i<=1000;i++) printf \"%0180d\\n\", i}'"]);
    assert_eq!(code, 0);
    assert!(out.len() < 60_000, "capped: {} bytes", out.len());
    assert!(out.starts_with("[hc] earlier output cut: hc read t"), "{}", &out[..100]);
    assert!(out.trim_end().ends_with(&format!("{:0180}", 1000)), "the tail is kept");
}

#[test]
fn a_program_that_says_it_stopped_working_returns_and_a_slow_one_keeps_running() {
    let s = Session::new();
    let (code, out) = hc(
        &s,
        &["run", "sh", "-c", &script(&s, "r state=working; echo busy; sleep 0.4; echo ready; r state=idle; cat")],
    );
    assert_eq!(code, 0);
    assert!(out.contains("ready") && out.contains("idle"), "back once idle, not at working: {out:?}");

    let (code, out) = hc(&s, &["run", "--timeout", "0.5", "sh", "-c", "echo started; sleep 100"]);
    assert_eq!(code, 124, "timed out, like timeout(1)");
    assert!(out.contains("started") && out.contains("still running as t2"), "{out:?}");
    assert_eq!(get(&s, "t2")["state"], "live");

    let started = s.json(&["run", "--bg", "sleep", "100"]);
    assert_eq!((started["address"].as_str(), started["state"].as_str()), (Some("t3"), Some("live")), "--bg: at once");
    let full = s.json(&["run", "sh", "-c", "echo json"]);
    assert_eq!(
        (full["wait"]["exit_code"].as_i64(), full["output"].as_str().map(str::trim)),
        (Some(0), Some("json")),
        "{full}"
    );
}
