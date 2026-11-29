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
    text(s, t).matches(&format!("got:<qc mail=\"{id}\"")).count()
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
        shown.contains("got:<qc mail=\"m1\" from=\"owner\" thread=\"th1\" reply=\"qc mail reply m1\">hello there</qc>"),
        "{shown}"
    );
    assert_eq!(message(&s, "m1")["attempts"], 1);
    as_(&s, &t, &["mail", "ack", "m1"]);
    assert_eq!(state(&s, "m1"), "read");
    s.json(&["mail", "send", &t, "a question", "--in", "m1"]);
    wait_state(&s, "m2", "delivered");
    let answer = as_(&s, &t, &["mail", "reply", "m2", "the answer"]);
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
    assert!(text(&s, &sender).contains("got:<qc mail=\"m2\" from=\"mail\""));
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
    assert!(refused["error"]["hint"].as_str().unwrap().contains("qc mail reply m1"));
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
