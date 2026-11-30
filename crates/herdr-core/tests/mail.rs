#![cfg(unix)]
//! Mail end to end, with real terminals and fake agents that report status.
mod common;

use common::*;
use serde_json::Value;

/// A fake agent: reports idle, prints each line it gets, working while it does.
const AGENT: &str =
    "stty -echo; r state=idle; while read -r l; do r state=working; echo \"got:$l\"; r state=idle; done";

fn session() -> Session {
    let mut s = Session::new();
    s.env.push(("HC_QUIET_MS".into(), "100".into()));
    s.env.push(("HC_STARTED_MS".into(), "1000".into()));
    s
}

fn agent(s: &Session, extra: &[&str]) -> String {
    let t = run(s, &[extra, &["sh", "-c", &script(s, AGENT)]].concat());
    wait_until("agent reports", || get(s, &t)["status"]["state"] == "idle");
    t
}

/// `hc --json <args>` as the program in terminal `t` would call it.
fn as_(s: &Session, t: &str, args: &[&str]) -> Value {
    let out = s.cmd().env("HC_TERMINAL_ID", t).args([&["--json"], args].concat()).output().unwrap();
    assert!(out.status.success(), "{t}: hc {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap()
}

fn as_err(s: &Session, t: &str, args: &[&str]) -> Value {
    let out = s.cmd().env("HC_TERMINAL_ID", t).args([&["--json"], args].concat()).output().unwrap();
    assert!(!out.status.success(), "{t}: hc {args:?} unexpectedly succeeded");
    serde_json::from_slice(&out.stderr).unwrap()
}

/// `hc --json <args>` in terminal `t`, with `input` piped in.
fn as_piped(s: &Session, t: &str, args: &[&str], input: &str) -> Value {
    use std::io::Write;
    let mut cmd = s.cmd();
    cmd.env("HC_TERMINAL_ID", t).args([&["--json"], args].concat());
    cmd.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{t}: hc {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap()
}

fn message(s: &Session, id: &str) -> Value {
    s.json(&["mail", "ls", "--id", id])["messages"][0].clone()
}

fn state(s: &Session, id: &str) -> String {
    message(s, id)["state"].as_str().unwrap().to_string()
}

fn wait_state(s: &Session, id: &str, want: &str) {
    wait_until(&format!("{id} {want}"), || state(s, id) == want);
}

/// How many times message `id` was typed into what `t` shows now.
fn typed(s: &Session, t: &str, id: &str) -> usize {
    text(s, t).matches(&format!("got:<hc mail=\"{id}\"")).count()
}

fn pause() {
    std::thread::sleep(std::time::Duration::from_millis(1500));
}

#[test]
fn a_message_is_queued_delivered_read_and_answered() {
    let s = session();
    s.json(&["server", "status"]);
    let mut events = s.connect();
    assert!(events.call(1, "events.subscribe", serde_json::json!({}))["result"].is_object());
    let t = run(&s, &["sh", "-c", &script(&s, &format!("w go; {AGENT}"))]);
    // From a plain shell or script: the owner.
    let m = s.json(&["mail", "send", &t, "hello there"]);
    assert_eq!(
        (m["id"].as_str(), m["from"].as_str(), m["state"].as_str()),
        (Some("m1"), Some("owner"), Some("queued"))
    );
    let ev = next_event(&mut events, |e| e["params"]["type"] == "mail");
    assert_eq!(
        (ev["params"]["data"]["id"].as_str(), ev["params"]["data"]["state"].as_str()),
        (Some("m1"), Some("queued"))
    );
    pause();
    assert_eq!(state(&s, "m1"), "queued", "not an agent yet");
    touch(&s, "go");
    wait_state(&s, "m1", "delivered");
    let shown = text(&s, &t);
    assert!(
        shown.contains("got:<hc mail=\"m1\" from=\"owner\" thread=\"th1\" reply=\"hc mail reply m1\" forward=\"hc mail send AGENT TEXT --in m1\">hello there</hc>"),
        "{shown}"
    );
    assert_eq!(message(&s, "m1")["attempts"], 1);
    as_(&s, &t, &["mail", "ack", "m1"]);
    assert_eq!(state(&s, "m1"), "read");
    s.json(&["mail", "send", &t, "a question", "--in", "m1"]);
    wait_state(&s, "m2", "delivered");
    // An id alone takes its answer from what is piped in (`reply m2 <<EOF`).
    let answer = as_piped(&s, &t, &["mail", "reply", "m2"], "the answer\n");
    assert_eq!(answer["message"]["text"], "the answer", "the heredoc's last newline goes");
    assert_eq!(answer["duplicate"], false);
    assert_eq!(
        (answer["message"]["to"].as_str(), answer["message"]["thread"].as_str(), answer["message"]["state"].as_str()),
        (Some("owner"), Some("th1"), Some("delivered"))
    );
    assert_eq!(state(&s, "m2"), "answered");
    let owner = s.json(&["mail", "ls", "--mailbox", "owner"]);
    let ids: Vec<&str> = owner["messages"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["m1", "m2", "m3"]);
    // The owner answers too, from anywhere outside an agent.
    let back = s.json(&["mail", "reply", "m3", "thanks"]);
    assert_eq!((back["message"]["to"].as_str(), back["message"]["thread"].as_str()), (Some(t.as_str()), Some("th1")));
}

#[test]
fn an_agent_restarted_before_its_ack_gets_the_message_once_more_and_never_after() {
    let s = session();
    let program = executable(&s, &format!("#!/bin/sh\n{}", script(&s, AGENT)));
    let config = s.root.join("config/herdr-core/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, format!("shell = [{program:?}]")).unwrap();
    let t = agent(&s, &["--keep"]);
    s.json(&["mail", "send", &t, "do the thing"]);
    wait_state(&s, "m1", "delivered");
    assert_eq!(typed(&s, &t, "m1"), 1);
    let restart = |s: &Session| {
        let old = get(s, &t)["pid"].as_i64().unwrap();
        unsafe { libc::kill(old as i32, libc::SIGKILL) };
        wait_until("its next program reports", || {
            let now = get(s, &t);
            now["pid"].as_i64().is_some_and(|p| p != old) && now["status"]["state"] == "idle"
        });
    };
    restart(&s);
    wait_until("typed into the new program", || typed(&s, &t, "m1") == 1);
    assert!(text(&s, &t).contains("again=\"2\""));
    let m = message(&s, "m1");
    assert_eq!((m["state"].as_str(), m["attempts"].as_u64()), (Some("delivered"), Some(2)));
    pause();
    assert_eq!(typed(&s, &t, "m1"), 1, "exactly once into the new program");
    as_(&s, &t, &["mail", "ack", "m1"]);
    restart(&s);
    pause();
    assert_eq!(typed(&s, &t, "m1"), 0, "read: not again");
    assert_eq!(message(&s, "m1")["attempts"], 2);
}

#[test]
fn a_core_killed_before_delivery_delivers_after_it_starts() {
    let s = session();
    let t = run(&s, &["sh", "-c", &script(&s, &format!("w go; {AGENT}"))]);
    s.json(&["mail", "send", &t, "survive this"]);
    let core = s.json(&["server", "status"])["pid"].as_i64().unwrap();
    unsafe { libc::kill(core as i32, libc::SIGKILL) };
    wait_until("core gone", || !pid_alive(core));
    assert_ne!(s.json(&["server", "status"])["pid"].as_i64().unwrap(), core);
    assert_eq!(state(&s, "m1"), "queued");
    touch(&s, "go");
    wait_state(&s, "m1", "delivered");
    assert_eq!(typed(&s, &t, "m1"), 1);
}

#[test]
fn a_crash_between_typing_and_recording_types_it_once_again() {
    let mut s = session();
    let trigger = s.root.join("crash");
    s.env.push(("HC_MAIL_CRASH_AFTER_TYPING".into(), trigger.display().to_string()));
    let t = agent(&s, &[]);
    let core = s.json(&["server", "status"])["pid"].as_i64().unwrap();
    std::fs::write(&trigger, "").unwrap();
    s.json(&["mail", "send", &t, "maybe twice"]);
    wait_until("core died after typing", || !pid_alive(core));
    assert_eq!(typed(&s, &t, "m1"), 1);
    wait_state(&s, "m1", "delivered");
    assert_eq!(typed(&s, &t, "m1"), 2);
    assert_eq!(text(&s, &t).matches("again=\"2\"").count(), 1);
    pause();
    assert_eq!(typed(&s, &t, "m1"), 2, "one repeat, no more");
    assert_eq!(message(&s, "m1")["attempts"], 2);
}

#[test]
fn a_shell_without_status_gets_no_mail() {
    let s = session();
    let shell = run(&s, &["cat"]);
    s.json(&["mail", "send", &shell, "not for a shell"]);
    pause();
    let m = message(&s, "m1");
    assert_eq!((m["state"].as_str(), m["attempts"].as_u64()), (Some("queued"), Some(0)));
    assert_eq!(m["why"], "waiting for an agent that reports status");
    assert!(!text(&s, &shell).contains("not for a shell"));
}

#[test]
fn mail_for_a_removed_terminal_bounces_and_goes_nowhere_else() {
    let s = session();
    let sender = agent(&s, &[]);
    let gone = run(&s, &["cat"]);
    let m = as_(&s, &sender, &["mail", "send", &gone, "you will never read this"]);
    assert_eq!(m["from"], sender.as_str());
    s.json(&["kill", &gone]);
    s.json(&["rm", &gone]);
    wait_state(&s, "m1", "bounced");
    let m = message(&s, "m1");
    // Seen finished or already removed, depending on timing: gone either way.
    let why = m["why"].as_str().unwrap();
    assert!([format!("{gone} has finished"), format!("{gone} was removed")].iter().any(|w| w == why), "{why}");
    assert_eq!(m["attempts"], 0, "never typed");
    wait_state(&s, "m2", "delivered");
    let notice = message(&s, "m2");
    assert_eq!((notice["from"].as_str(), notice["to"].as_str()), (Some("mail"), Some(sender.as_str())));
    assert!(text(&s, &sender).contains("got:<hc mail=\"m2\" from=\"mail\""));
    let all = s.json(&["mail", "ls", "--all"])["messages"].as_array().unwrap().len();
    assert_eq!(all, 2, "nothing else was sent anywhere");
    assert_eq!(s.err(&["mail", "send", &gone, "again"]).1["error"]["kind"], "not_found");
}

#[test]
fn answers_come_back_to_their_own_thread_among_parallel_ones() {
    let s = session();
    let lead = agent(&s, &["--name", "lead"]);
    let worker = agent(&s, &["--name", "worker"]);
    for q in ["first", "second", "third"] {
        s.json(&["mail", "send", "lead", &format!("{q} question")]);
    }
    let card = s.json(&["mail", "send", "lead", "about the card", "--label", "card=7"]);
    for id in ["m1", "m2", "m3", "m4"] {
        wait_state(&s, id, "delivered");
    }
    // Owing the owner answers, a new conversation needs --new.
    let refused = as_err(&s, &lead, &["mail", "send", "owner", "unrelated"]);
    assert_eq!(refused["error"]["kind"], "unanswered");
    assert!(refused["error"]["hint"].as_str().unwrap().contains("hc mail reply m1"));
    as_(&s, &lead, &["mail", "send", "owner", "unrelated", "--new"]);
    // The second question goes to a worker inside its conversation.
    let help = as_(&s, &lead, &["mail", "send", "worker", "help with the second", "--in", "m2"]);
    assert_eq!(help["thread"], "th2");
    wait_state(&s, help["id"].as_str().unwrap(), "delivered");
    let back = as_(&s, &worker, &["mail", "reply", help["id"].as_str().unwrap(), "here is help"]);
    assert_eq!(
        (back["message"]["to"].as_str(), back["message"]["thread"].as_str()),
        (Some(lead.as_str()), Some("th2"))
    );
    // Answers in another order than asked.
    for (q, a) in [("m3", "third answer"), ("m1", "first answer"), ("m2", "second answer")] {
        as_(&s, &lead, &["mail", "reply", q, a]);
    }
    let dup = as_(&s, &lead, &["mail", "reply", "m1", "first answer, again"]);
    assert_eq!(dup["duplicate"], true);
    let all = s.json(&["mail", "ls", "--all"])["messages"].as_array().unwrap().clone();
    let by_id = |id: &str| all.iter().find(|m| m["id"] == id).unwrap().clone();
    let answers: Vec<&Value> = all.iter().filter(|m| m["in_reply_to"].is_string()).collect();
    assert_eq!(answers.len(), 4, "worker's answer and three to the owner, no duplicate");
    for a in answers {
        let q = by_id(a["in_reply_to"].as_str().unwrap());
        assert_eq!((&a["thread"], &a["to"]), (&q["thread"], &q["from"]), "{a} answers {q}");
    }
    let labelled = s.json(&["mail", "ls", "--all", "--label", "card=7"]);
    assert_eq!(labelled["messages"][0]["id"], card["id"]);
    assert_eq!(labelled["threads"][0]["labels"]["card"], "7");
    assert_eq!(s.json(&["mail", "label", "th1", "card=9"])["labels"]["card"], "9");
    assert_eq!(s.json(&["mail", "ls", "--all", "--label", "card=9"])["threads"][0]["id"], "th1");
}

#[test]
fn an_agent_under_a_shell_restarted_before_its_ack_gets_it_once_more() {
    let mut s = session();
    s.env.push(("HC_FOREGROUND_MS".into(), "50".into()));
    let program = executable(&s, &format!("#!/bin/sh\n{}", script(&s, AGENT)));
    // An interactive shell is the terminal's program; the agent is its child.
    let t = run(&s, &["sh"]);
    let root = get(&s, &t)["pid"].as_i64().unwrap();
    s.json(&["send", &t, &program]);
    wait_until("agent reports", || get(&s, &t)["status"]["state"] == "idle");
    s.json(&["mail", "send", &t, "do the thing"]);
    wait_state(&s, "m1", "delivered");
    assert_eq!(typed(&s, &t, "m1"), 1);
    let mut agent = 0;
    wait_until("the agent seen in front", || {
        agent = get(&s, &t)["foreground"]["pid"].as_i64().unwrap_or(0);
        agent > 0 && agent != root
    });
    unsafe { libc::kill(agent as i32, libc::SIGKILL) };
    wait_until("the shell is back in front", || get(&s, &t)["status"].is_null());
    // No agent there now: its terminal has no mailbox, and nothing is typed into the shell.
    assert_eq!(as_err(&s, &t, &["mail", "ack", "m1"])["error"]["kind"], "not_an_agent");
    pause();
    assert_eq!((state(&s, "m1"), typed(&s, &t, "m1")), ("delivered".into(), 1));
    s.json(&["send", &t, &program]);
    wait_until("typed into the next agent", || typed(&s, &t, "m1") == 2);
    assert_eq!(get(&s, &t)["pid"].as_i64(), Some(root), "the same shell all along");
    assert_eq!(text(&s, &t).matches("again=\"2\"").count(), 1);
    let m = message(&s, "m1");
    assert_eq!((m["state"].as_str(), m["attempts"].as_u64()), (Some("delivered"), Some(2)));
    pause();
    assert_eq!(typed(&s, &t, "m1"), 2, "once into the next agent");
    as_(&s, &t, &["mail", "ack", "m1"]);
    pause();
    assert_eq!(typed(&s, &t, "m1"), 2, "read: never again");
}

#[test]
fn a_terminal_without_an_agent_is_never_the_owner() {
    let s = session();
    let bot = agent(&s, &[]);
    as_(&s, &bot, &["mail", "send", "owner", "a note"]);
    let shell = run(&s, &["cat"]);
    for args in
        [&["mail", "send", "owner", "hi"][..], &["mail", "ls"], &["mail", "reply", "m1", "x"], &["mail", "ack", "m1"]]
    {
        let err = as_err(&s, &shell, args);
        assert_eq!(err["error"]["kind"], "not_an_agent", "{args:?}");
        assert!(err["error"]["hint"].as_str().unwrap().contains("outside"), "{err}");
    }
    // Reading the owner's mailbox by name works from anywhere.
    assert_eq!(as_(&s, &shell, &["mail", "ls", "--mailbox", "owner"])["messages"][0]["id"], "m1");
    // Outside every terminal: the owner.
    assert_eq!(s.json(&["mail", "ack", "m1"])["messages"][0]["state"], "read");
}

#[test]
fn mail_survives_a_planned_restart_and_is_not_typed_twice() {
    let s = session();
    let waiting = run(&s, &["sh", "-c", &script(&s, &format!("w go; {AGENT}"))]);
    let ready = agent(&s, &[]);
    s.json(&["mail", "send", &waiting, "later"]);
    s.json(&["mail", "send", &ready, "now"]);
    wait_state(&s, "m2", "delivered");
    let core = s.json(&["server", "status"])["pid"].clone();
    assert_ne!(s.json(&["server", "restart"])["pid"], core);
    assert_eq!((state(&s, "m1"), state(&s, "m2")), ("queued".into(), "delivered".into()));
    pause();
    assert_eq!(typed(&s, &ready, "m2"), 1);
    touch(&s, "go");
    wait_state(&s, "m1", "delivered");
    assert_eq!(typed(&s, &waiting, "m1"), 1);
}

/// A shell running `while :; do <agent>; sleep <pause>; done`: the agent comes
/// back without its shell ever coming back in front.
fn looped(s: &Session, pause: &str) -> String {
    let program = executable(s, &format!("#!/bin/sh\n{}", script(s, AGENT)));
    let t = run(s, &["sh"]);
    s.json(&["send", &t, &format!("while :; do {program}; sleep {pause}; done")]);
    wait_until("agent reports", || get(s, &t)["status"]["state"] == "idle");
    // The core sees the agent in front, not still the shell that started it.
    let root = get(s, &t)["pid"].as_i64().unwrap();
    wait_until_for("the agent in front", std::time::Duration::from_secs(20), || {
        let (pid, name) = front(s, &t);
        pid > 0 && pid != root && name != "sleep"
    });
    t
}

fn front(s: &Session, t: &str) -> (i64, String) {
    let f = get(s, t)["foreground"].clone();
    (f["pid"].as_i64().unwrap_or(0), f["name"].as_str().unwrap_or("").to_string())
}

/// A person at `t`'s keyboard: typing then erasing a space leaves no draft but
/// holds any delivery for `HC_QUIET_MS` after it.
fn hold(person: &mut common::framed::Viewer) {
    person.typed(b" \x7f");
    std::thread::sleep(std::time::Duration::from_millis(150));
}

#[test]
fn an_agent_restarted_by_a_loop_in_its_shell_gets_it_once_more_and_nothing_goes_to_the_pause() {
    let mut s = session();
    // Rare enough looks that the shell, in front for an instant between two
    // commands, is seldom caught: the status stays a stale idle, as in real use.
    s.env.push(("HC_FOREGROUND_MS".into(), "300".into()));
    s.env.push(("HC_QUIET_MS".into(), "1500".into()));
    let t = looped(&s, "2");
    let first = front(&s, &t).0;
    s.json(&["mail", "send", &t, "loop mail"]);
    wait_state(&s, "m1", "delivered");
    assert_eq!(typed(&s, &t, "m1"), 1);
    let mut person = common::framed::Viewer::attach(&s, &t, 200, 50, serde_json::json!({}));
    unsafe { libc::kill(first as i32, libc::SIGKILL) };
    wait_until_for("the pause in front", std::time::Duration::from_secs(20), || front(&s, &t).1 == "sleep");
    // A stale idle and no shell in front: still nothing goes to the `sleep`.
    s.json(&["mail", "send", &t, "during the pause"]);
    pause();
    assert_eq!(front(&s, &t).1, "sleep");
    let m2 = message(&s, "m2");
    assert_eq!((m2["state"].as_str(), m2["attempts"].as_u64()), (Some("queued"), Some(0)));
    // A stale idle (usual), or a status cleared if a look caught the shell in between.
    let why = m2["why"].as_str().unwrap();
    assert!(["its agent is not in front", "waiting for an agent that reports status"].contains(&why), "{why}");
    // The loop's next agent reports; a person typing holds the delivery while we look.
    let start = std::time::Instant::now();
    while state(&s, "m1") == "delivered" {
        assert!(start.elapsed().as_secs() < 20, "m1 never taken back from the agent that ended");
        hold(&mut person);
    }
    hold(&mut person);
    assert_ne!(front(&s, &t).0, first);
    // The new agent never saw m1: an answer without an id has nothing to go to.
    assert_eq!(as_err(&s, &t, &["mail", "reply", "an answer"])["error"]["kind"], "not_found");
    wait_until("both typed into the new agent", || typed(&s, &t, "m1") == 2 && typed(&s, &t, "m2") == 1);
    assert_eq!(text(&s, &t).matches("again=\"2\"").count(), 1);
    let (m1, m2) = (message(&s, "m1"), message(&s, "m2"));
    assert_eq!((m1["state"].as_str(), m1["attempts"].as_u64()), (Some("delivered"), Some(2)));
    assert_eq!((m2["state"].as_str(), m2["attempts"].as_u64()), (Some("delivered"), Some(1)));
    as_(&s, &t, &["mail", "ack", "m1", "m2"]);
    pause();
    assert_eq!((typed(&s, &t, "m1"), typed(&s, &t, "m2")), (2, 1), "read: never again");
}

#[test]
fn mail_planned_for_an_agent_that_ends_before_typing_waits_for_the_next() {
    let mut s = session();
    s.env.push(("HC_FOREGROUND_MS".into(), "50".into()));
    s.env.push(("HC_QUIET_MS".into(), "1500".into()));
    let t = looped(&s, "3");
    let first = front(&s, &t).0;
    let mut person = common::framed::Viewer::attach(&s, &t, 200, 50, serde_json::json!({}));
    hold(&mut person);
    s.json(&["mail", "send", &t, "almost typed"]);
    // Planned for this agent, its typing held by the person: the agent ends meanwhile.
    for _ in 0..5 {
        hold(&mut person);
    }
    assert_eq!((state(&s, "m1"), typed(&s, &t, "m1")), ("delivering".into(), 0));
    unsafe { libc::kill(first as i32, libc::SIGKILL) };
    let start = std::time::Instant::now();
    while front(&s, &t).1 != "sleep" {
        assert!(start.elapsed().as_secs() < 20, "the pause never seen in front");
        hold(&mut person);
    }
    // The hold ends while the wrapper's `sleep` is in front: the check before typing refuses.
    let start = std::time::Instant::now();
    while front(&s, &t).1 == "sleep" {
        assert!(start.elapsed().as_secs() < 20, "the pause never ended");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    wait_state(&s, "m1", "delivered");
    pause();
    assert_eq!(typed(&s, &t, "m1"), 1, "typed once, into the next agent, nothing into the pause");
    let m = message(&s, "m1");
    assert_eq!(m["attempts"], 1, "the try that found its agent gone typed nothing");
    assert_eq!(m["into"]["front"].as_i64(), Some(front(&s, &t).0));
}

#[test]
fn typing_asks_the_terminal_who_is_in_front_not_the_last_look() {
    let mut s = session();
    // The core looks at the foreground rarely here: right after a death it still has the agent.
    s.env.push(("HC_FOREGROUND_MS".into(), "4000".into()));
    let t = looped(&s, "3");
    let first = front(&s, &t).0;
    unsafe { libc::kill(first as i32, libc::SIGKILL) };
    s.json(&["mail", "send", &t, "not for the pause"]);
    wait_until_for("the loop's next agent seen in front", std::time::Duration::from_secs(20), || {
        let (pid, name) = front(&s, &t);
        pid != first && name != "sleep" && pid > 0
    });
    wait_state(&s, "m1", "delivered");
    pause();
    assert_eq!(typed(&s, &t, "m1"), 1, "typed once, into the next agent, nothing into the pause");
    assert_eq!(message(&s, "m1")["attempts"], 1);
}

#[test]
fn a_planned_restart_while_mail_is_typed_finishes_it_and_never_types_it_again() {
    let s = session();
    // An agent that echoes what is typed, with a long pause between the paste and its Enter.
    let program = executable(&s, &format!("#!/bin/sh\n{}", script(&s, &AGENT.replace("stty -echo; ", ""))));
    let templates = s.root.join("config/herdr-core/templates");
    std::fs::create_dir_all(&templates).unwrap();
    std::fs::write(templates.join("slow.md"), format!("---\npaste_gap_ms: 2000\ncommand: {program}\n---\n")).unwrap();
    let t = run(&s, &["slow"]);
    wait_until("agent reports", || get(&s, &t)["status"]["state"] == "idle");
    s.json(&["mail", "send", &t, "typed across a restart"]);
    wait_until("pasted, its Enter not yet", || text(&s, &t).contains("<hc mail=\"m1\""));
    assert_eq!(state(&s, "m1"), "delivering");
    let core = s.json(&["server", "status"])["pid"].clone();
    assert_ne!(s.json(&["server", "restart"])["pid"], core);
    wait_state(&s, "m1", "delivered");
    pause();
    let shown = text(&s, &t);
    assert_eq!(typed(&s, &t, "m1"), 1, "{shown}");
    assert_eq!(shown.matches("mail=\"m1\"").count(), 2, "its echo and the line the agent got, once each: {shown}");
    assert!(!shown.contains("again="), "{shown}");
    assert_eq!(message(&s, "m1")["attempts"], 1);
}

/// `sh loop.sh` running `while :; do <agent>; sleep 3; done`: no job control,
/// so each agent runs in the loop's own process group. Returns the terminal
/// and the agents' pids so far, oldest first.
fn unjobbed(s: &mut Session) -> (String, impl Fn() -> Vec<i32> + use<>) {
    s.env.push(("HC_FOREGROUND_MS".into(), "50".into()));
    let pids = s.root.join("pids");
    let program = executable(s, &format!("#!/bin/sh\necho $$ >> {}\n{}", pids.display(), script(s, AGENT)));
    let looped = executable(s, &format!("while :; do {program}; sleep 3; done\n"));
    let t = run(s, &["sh", &looped]);
    wait_until("agent reports", || get(s, &t)["status"]["state"] == "idle");
    let root = get(s, &t)["pid"].as_i64().unwrap();
    // The loop leads the group the agent runs in.
    wait_until("the loop in front", || front(s, &t).0 == root);
    let agents =
        move || std::fs::read_to_string(&pids).unwrap_or_default().lines().filter_map(|l| l.parse().ok()).collect();
    (t, agents)
}

#[test]
fn an_agent_restarted_by_a_loop_without_job_control_gets_it_once_more_and_nothing_goes_to_the_pause() {
    let mut s = session();
    let (t, agents) = unjobbed(&mut s);
    s.json(&["mail", "send", &t, "loop mail"]);
    wait_state(&s, "m1", "delivered");
    assert_eq!(typed(&s, &t, "m1"), 1);
    unsafe { libc::kill(agents()[0], libc::SIGKILL) };
    std::thread::sleep(std::time::Duration::from_millis(500));
    // The pause: the agent's status is a stale idle, the loop still leads the group.
    s.json(&["mail", "send", &t, "during the pause"]);
    pause();
    assert_eq!(agents().len(), 1, "still the pause");
    let m2 = message(&s, "m2");
    assert_eq!((m2["state"].as_str(), m2["attempts"].as_u64()), (Some("queued"), Some(0)), "nothing into the pause");
    assert_eq!(m2["why"], "its agent is not in front");
    wait_until_for("both typed into the next agent", std::time::Duration::from_secs(20), || {
        typed(&s, &t, "m1") == 2 && typed(&s, &t, "m2") == 1
    });
    assert_eq!(agents().len(), 2);
    assert_eq!(text(&s, &t).matches("again=\"2\"").count(), 1);
    let (m1, m2) = (message(&s, "m1"), message(&s, "m2"));
    assert_eq!((m1["state"].as_str(), m1["attempts"].as_u64()), (Some("delivered"), Some(2)));
    assert_eq!((m2["state"].as_str(), m2["attempts"].as_u64()), (Some("delivered"), Some(1)));
    as_(&s, &t, &["mail", "ack", "m1", "m2"]);
    pause();
    assert_eq!((typed(&s, &t, "m1"), typed(&s, &t, "m2")), (2, 1), "read: never again");
}

#[test]
fn after_a_core_restart_the_next_agent_of_a_loop_without_job_control_still_gets_mail_again() {
    let mut s = session();
    let (t, agents) = unjobbed(&mut s);
    // The agent idles through a planned restart: the new core never saw it report.
    s.json(&["server", "restart"]);
    pause();
    s.json(&["mail", "send", &t, "after the restart"]);
    wait_state(&s, "m1", "delivered");
    assert_eq!(message(&s, "m1")["into"]["agent"].as_i64(), Some(i64::from(agents()[0])));
    unsafe { libc::kill(agents()[0], libc::SIGKILL) };
    wait_until_for("typed again into the next agent", std::time::Duration::from_secs(20), || typed(&s, &t, "m1") == 2);
    assert_eq!(text(&s, &t).matches("again=\"2\"").count(), 1);
    let m = message(&s, "m1");
    assert_eq!((m["attempts"].as_u64(), m["into"]["agent"].as_i64()), (Some(2), Some(i64::from(agents()[1]))));
}

#[test]
fn after_a_core_restart_nothing_goes_to_the_pause_of_a_loop_without_job_control() {
    let mut s = session();
    let (t, agents) = unjobbed(&mut s);
    s.json(&["server", "restart"]);
    // The agent dies right after: a stale idle, the loop's `sleep` reads the terminal.
    unsafe { libc::kill(agents()[0], libc::SIGKILL) };
    s.json(&["mail", "send", &t, "during the pause"]);
    pause();
    assert_eq!(agents().len(), 1, "still the pause");
    let m = message(&s, "m1");
    assert_eq!((m["state"].as_str(), m["attempts"].as_u64()), (Some("queued"), Some(0)), "nothing into the pause");
    wait_state(&s, "m1", "delivered");
    pause();
    let m = message(&s, "m1");
    assert_eq!((m["attempts"].as_u64(), m["into"]["agent"].as_i64()), (Some(1), Some(i64::from(agents()[1]))));
    assert_eq!(typed(&s, &t, "m1"), 1, "typed once, into the next agent");
}

#[test]
fn a_planned_restart_puts_back_mail_waiting_behind_another_send_without_waiting_for_it() {
    let s = session();
    let t = agent(&s, &[]);
    // A person's unsent draft holds an `hc send` (up to the 60 s draft wait), and the mail behind it.
    let mut person = common::framed::Viewer::attach(&s, &t, 200, 50, serde_json::json!({}));
    person.typed(b"x");
    let mut held = s.cmd();
    held.args(["send", &t, "someone else's send"]);
    let held = std::thread::spawn(move || held.output());
    std::thread::sleep(std::time::Duration::from_millis(500));
    s.json(&["mail", "send", &t, "behind the send"]);
    wait_state(&s, "m1", "delivering");
    pause();
    let core = s.json(&["server", "status"])["pid"].clone();
    let start = std::time::Instant::now();
    assert_ne!(s.json(&["server", "restart"])["pid"], core);
    assert!(start.elapsed().as_secs() < 5, "the restart waited {:?} for a send that never began", start.elapsed());
    let _ = held.join();
    // Back in the queue, nothing typed, not counted; the person clears the draft and it goes, once.
    let mut person = common::framed::Viewer::attach(&s, &t, 200, 50, serde_json::json!({}));
    person.typed(b"\x7f");
    wait_state(&s, "m1", "delivered");
    pause();
    assert_eq!((typed(&s, &t, "m1"), message(&s, "m1")["attempts"].as_u64()), (1, Some(1)));
    assert!(!text(&s, &t).contains("again="));
}

/// Kills the core outright, as a crash would; the next `hc` starts another.
fn crash(s: &Session) {
    let core = s.json(&["server", "status"])["pid"].as_i64().unwrap();
    unsafe { libc::kill(core as i32, libc::SIGKILL) };
    wait_until("core gone", || !pid_alive(core));
}

#[test]
fn after_a_core_crash_right_after_another_agent_reported_its_mail_goes_to_that_agent() {
    let mut s = session();
    let (t, agents) = unjobbed(&mut s);
    unsafe { libc::kill(agents()[0], libc::SIGKILL) };
    wait_until_for("the loop's next agent", std::time::Duration::from_secs(20), || agents().len() == 2);
    // It reports at once; the core dies a moment later.
    std::thread::sleep(std::time::Duration::from_millis(400));
    crash(&s);
    s.json(&["mail", "send", &t, "after the crash"]);
    wait_state(&s, "m1", "delivered");
    let m = message(&s, "m1");
    assert_eq!((m["attempts"].as_u64(), m["into"]["agent"].as_i64()), (Some(1), Some(i64::from(agents()[1]))));
    assert_eq!(typed(&s, &t, "m1"), 1);
}

#[test]
fn after_a_core_crash_right_after_another_agent_reported_under_a_shell_its_mail_goes_to_that_agent() {
    let mut s = session();
    s.env.push(("HC_FOREGROUND_MS".into(), "50".into()));
    let t = looped(&s, "2");
    let first = front(&s, &t).0;
    unsafe { libc::kill(first as i32, libc::SIGKILL) };
    wait_until_for("the loop's next agent in front", std::time::Duration::from_secs(20), || {
        let (pid, name) = front(&s, &t);
        pid > 0 && pid != first && name != "sleep"
    });
    let next = front(&s, &t).0;
    std::thread::sleep(std::time::Duration::from_millis(400));
    crash(&s);
    s.json(&["mail", "send", &t, "after the crash"]);
    wait_state(&s, "m1", "delivered");
    let m = message(&s, "m1");
    assert_eq!((m["attempts"].as_u64(), m["into"]["front"].as_i64()), (Some(1), Some(next)));
    assert_eq!(typed(&s, &t, "m1"), 1);
}

#[test]
fn an_agent_that_died_while_no_core_ran_is_not_mistaken_for_its_loop_pause() {
    let mut s = session();
    let (t, agents) = unjobbed(&mut s);
    // Who reported is on disk; the agent dies while no core runs, its loop pauses.
    crash(&s);
    unsafe { libc::kill(agents()[0], libc::SIGKILL) };
    s.json(&["mail", "send", &t, "during the pause"]);
    pause();
    assert_eq!(agents().len(), 1, "still the pause");
    let m = message(&s, "m1");
    assert_eq!((m["state"].as_str(), m["attempts"].as_u64()), (Some("queued"), Some(0)), "nothing into the pause");
    wait_state(&s, "m1", "delivered");
    let m = message(&s, "m1");
    assert_eq!((m["attempts"].as_u64(), m["into"]["agent"].as_i64()), (Some(1), Some(i64::from(agents()[1]))));
    assert_eq!(typed(&s, &t, "m1"), 1);
}
