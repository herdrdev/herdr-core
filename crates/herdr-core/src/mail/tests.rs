use super::store::Journal;
use super::*;

fn send(book: &mut Book, from: &str, to: &str, text: &str, within: Option<&str>) -> Message {
    let (m, change) = book.send(Send { from, to, text, within, labels: BTreeMap::new(), new: false }, 1).unwrap();
    book.apply(change);
    m
}

fn reply(book: &mut Book, caller: &str, id: Option<&str>, text: &str) -> (Message, bool) {
    let (m, dup, change) = book.reply(caller, id, text, false, 2).unwrap();
    book.apply(change);
    (m, dup)
}

fn seen(id: u32, pid: u32, ready: bool) -> Seen {
    Seen {
        id,
        address: crate::terminals::address(id),
        live: true,
        program: Some(Program { pid, started_ms: u64::from(pid) }),
        not_ready: (!ready).then_some("waiting for an agent that reports status"),
    }
}

fn plan(book: &mut Book, terminals: &[Seen]) -> Vec<(u32, Message, Program)> {
    let plan = book.plan(terminals, &HashSet::new(), 3);
    book.apply(plan.change);
    plan.to_type
}

fn state(book: &Book, id: &str) -> Stage {
    book.message(id).unwrap().state
}

#[test]
fn a_reply_goes_to_the_sender_in_the_same_thread_whatever_else_is_going_on() {
    let mut book = Book::default();
    let a = send(&mut book, OWNER, "t1", "question a", None);
    let b = send(&mut book, OWNER, "t1", "question b", None);
    let w = send(&mut book, "t1", "t2", "help with b", Some(&b.id));
    assert_ne!(a.thread, b.thread);
    assert_eq!(w.thread, b.thread, "delegation joins the thread");
    let (to_t1, _) = reply(&mut book, "t2", Some(&w.id), "b is fine");
    assert_eq!((to_t1.to.as_str(), to_t1.thread.as_str()), ("t1", b.thread.as_str()));
    let (to_owner_b, _) = reply(&mut book, "t1", Some(&b.id), "answer b");
    let (to_owner_a, _) = reply(&mut book, "t1", Some(&a.id), "answer a");
    assert_eq!((to_owner_b.to.as_str(), to_owner_b.thread.as_str()), (OWNER, b.thread.as_str()));
    assert_eq!((to_owner_a.to.as_str(), to_owner_a.thread.as_str()), (OWNER, a.thread.as_str()));
    assert_eq!(state(&book, &a.id), Stage::Answered);
    assert_eq!(to_owner_a.state, Stage::Delivered, "the owner's mailbox has it at once");
}

#[test]
fn a_second_reply_is_the_first_one_unless_again() {
    let mut book = Book::default();
    let q = send(&mut book, OWNER, "t1", "q", None);
    let (first, dup) = reply(&mut book, "t1", Some(&q.id), "one");
    assert!(!dup);
    let (second, dup) = reply(&mut book, "t1", Some(&q.id), "two");
    assert!(dup);
    assert_eq!(second, first);
    let (_, dup, change) = book.reply("t1", Some(&q.id), "two", true, 2).unwrap();
    assert!(!dup && !change.is_empty());
}

#[test]
fn reply_without_an_id_needs_exactly_one_open_message_and_only_your_own() {
    let mut book = Book::default();
    assert_eq!(book.reply("t1", None, "x", false, 2).unwrap_err().kind, "not_found");
    let q = send(&mut book, OWNER, "t1", "q", None);
    send(&mut book, OWNER, "t1", "q2", None);
    let err = book.reply("t1", None, "x", false, 2).unwrap_err();
    assert_eq!(err.kind, "ambiguous");
    assert!(err.hint.contains("qc mail reply m1"), "{}", err.hint);
    assert_eq!(book.reply("t2", Some(&q.id), "x", false, 2).unwrap_err().kind, "not_yours");
    let (_, change) = book.ack("t1", &["m2".into()], 2).unwrap();
    book.apply(change);
    assert_eq!(reply(&mut book, "t1", None, "x").0.in_reply_to.as_deref(), Some("m1"), "acked mail needs no answer");
}

#[test]
fn mail_to_the_owner_waits_for_the_answer_owed_in_its_thread() {
    let mut book = Book::default();
    let q = send(&mut book, OWNER, "t1", "q", None);
    let s = |book: &Book, within: Option<&str>, new| {
        book.send(Send { from: "t1", to: OWNER, text: "x", within, labels: BTreeMap::new(), new }, 1)
    };
    let err = s(&book, None, false).unwrap_err();
    assert_eq!(err.kind, "unanswered");
    assert!(err.hint.contains("qc mail reply m1") && err.hint.contains("--new"), "{}", err.hint);
    assert!(s(&book, None, true).is_ok(), "--new starts another conversation");
    assert!(s(&book, Some(&q.id), false).is_ok(), "in its thread is fine");
    reply(&mut book, "t1", Some(&q.id), "a");
    assert!(s(&book, None, false).is_ok(), "nothing owed any more");
}

#[test]
fn labels_mark_a_thread_and_filter_finds_it() {
    let mut book = Book::default();
    let (m, change) = book
        .send(
            Send {
                from: OWNER,
                to: "t1",
                text: "x",
                within: None,
                labels: [("card".into(), "12".into())].into(),
                new: false,
            },
            1,
        )
        .unwrap();
    book.apply(change);
    send(&mut book, OWNER, "t1", "other", None);
    reply(&mut book, "t1", Some(&m.id), "a");
    let f = Filter { labels: [("card".into(), "12".into())].into(), ..Default::default() };
    let (messages, threads) = book.list(&f);
    assert_eq!(messages.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["m1", "m3"]);
    assert_eq!(threads.len(), 1);
    let (t, change) = book.label(&m.thread, &[("card".into(), String::new())].into()).unwrap();
    book.apply(change);
    assert!(t.labels.is_empty());
    assert!(book.list(&f).0.is_empty());
}

#[test]
fn delivery_waits_for_a_ready_agent_and_types_one_message_at_a_time() {
    let mut book = Book::default();
    send(&mut book, OWNER, "t1", "a", None);
    send(&mut book, OWNER, "t1", "b", None);
    assert!(plan(&mut book, &[seen(1, 10, false)]).is_empty(), "a shell gets nothing");
    assert_eq!(book.message("m1").unwrap().why.as_deref(), Some("waiting for an agent that reports status"));
    let typed = plan(&mut book, &[seen(1, 10, true)]);
    assert_eq!(typed.len(), 1);
    assert_eq!((typed[0].1.id.as_str(), typed[0].1.attempts), ("m1", 1));
    let busy = book.plan(&[seen(1, 10, true)], &HashSet::from([1]), 3);
    assert!(busy.to_type.is_empty(), "never two at once into one terminal");
    book.apply(book.typed("m1", typed[0].2, 4));
    assert_eq!(state(&book, "m1"), Stage::Delivered);
    assert_eq!(plan(&mut book, &[seen(1, 10, true)])[0].1.id, "m2");
}

#[test]
fn a_restart_before_reading_types_it_again_into_the_new_program_once() {
    let mut book = Book::default();
    send(&mut book, OWNER, "t1", "a", None);
    let typed = plan(&mut book, &[seen(1, 10, true)]);
    book.apply(book.typed("m1", typed[0].2, 4));
    assert!(plan(&mut book, &[seen(1, 10, true)]).is_empty(), "same program: no repeat");
    let lost = Seen { program: None, ..seen(1, 10, true) };
    assert!(plan(&mut book, &[lost]).is_empty(), "lost: wait for its next program");
    assert_eq!(state(&book, "m1"), Stage::Delivered);
    plan(&mut book, &[seen(1, 11, false)]);
    assert_eq!(state(&book, "m1"), Stage::Queued, "another program never read it");
    let again = plan(&mut book, &[seen(1, 11, true)]);
    assert_eq!(again[0].1.attempts, 2);
    assert!(envelope(&again[0].1, "owner").contains("again=\"2\""));
    book.apply(book.typed("m1", again[0].2, 5));
    let (_, change) = book.ack("t1", &["m1".into()], 6).unwrap();
    book.apply(change);
    assert!(plan(&mut book, &[seen(1, 12, true)]).is_empty(), "read: never again");
}

#[test]
fn delivering_after_a_crash_goes_again_and_a_refused_typing_is_not_counted() {
    let mut book = Book::default();
    send(&mut book, OWNER, "t1", "a", None);
    plan(&mut book, &[seen(1, 10, true)]);
    assert_eq!(state(&book, "m1"), Stage::Delivering);
    // The core died while typing: nothing is typing now, so it goes again.
    let again = plan(&mut book, &[seen(1, 10, true)]);
    assert_eq!(again[0].1.attempts, 2);
    book.apply(book.untyped("m1", "it is blocked"));
    assert_eq!((state(&book, "m1"), book.message("m1").unwrap().attempts), (Stage::Queued, 1));
}

#[test]
fn mail_for_a_terminal_that_is_gone_bounces_and_its_sender_hears_once() {
    let mut book = Book::default();
    send(&mut book, "t2", "t1", "a", None);
    let finished = Seen { live: false, ..seen(1, 10, true) };
    plan(&mut book, &[finished, seen(2, 20, true)]);
    let m = book.message("m1").unwrap();
    assert_eq!((m.state, m.why.as_deref()), (Stage::Bounced, Some("t1 has finished")));
    let notice = book.message("m2").unwrap();
    assert_eq!((notice.from.as_str(), notice.to.as_str(), notice.thread.as_str()), (NOTICE, "t2", "th1"));
    assert!(envelope(notice, NOTICE).contains("ack=\"qc mail ack m2\""));
    assert_eq!(book.reply("t2", Some("m2"), "x", false, 2).unwrap_err().kind, "invalid_params");
    // The sender is gone too: its notice bounces without another notice.
    plan(&mut book, &[]);
    assert_eq!(state(&book, "m2"), Stage::Bounced);
    assert_eq!(book.list(&Filter::default()).0.len(), 2);
}

#[test]
fn the_journal_replays_to_the_same_book_and_survives_a_torn_last_line() {
    let dir = std::env::temp_dir().join(format!("hc-mail-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("mail.jsonl");
    let (mut journal, _) = Journal::open(&path).unwrap();
    let mut book = Book::default();
    for text in ["a", "b"] {
        let (_, change) = book
            .send(Send { from: OWNER, to: "t1", text, within: None, labels: BTreeMap::new(), new: false }, 1)
            .unwrap();
        journal.append(&change).unwrap();
        book.apply(change);
    }
    let (_, _, change) = book.reply("t1", Some("m1"), "answer", false, 2).unwrap();
    journal.append(&change).unwrap();
    book.apply(change);
    drop(journal);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.extend_from_slice(b"{\"message\":{\"id\":\"m9\",\"thr");
    std::fs::write(&path, bytes).unwrap();
    let (mut journal, change) = Journal::open(&path).unwrap();
    let mut again = Book::default();
    again.apply(change);
    assert_eq!(again.list(&Filter::default()), book.list(&Filter::default()));
    // What comes after the torn line is whole.
    let (_, change) = again.ack("t1", &["m2".into()], 3).unwrap();
    journal.append(&change).unwrap();
    let (_, change) = Journal::open(&path).unwrap();
    let mut third = Book::default();
    third.apply(change);
    assert_eq!(third.message("m2").unwrap().state, Stage::Read);
    std::fs::remove_dir_all(dir).unwrap();
}
