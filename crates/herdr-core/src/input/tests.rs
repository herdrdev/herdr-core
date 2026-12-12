use super::*;

#[test]
fn automatic_replies_preserve_the_human_quiet_gate() {
    let mut gate = Gate::default();
    assert_eq!(gate.viewer(b"reply", false), b"reply");
    assert!(gate.last_human.is_none());
    gate.viewer(b"x", true);
    let human = gate.last_human;
    gate.set_busy(true);
    assert!(gate.viewer(b"automatic", false).is_empty());
    assert!(!gate.has_held(), "automatic replies are not a person interrupting a scroll");
    assert_eq!(gate.last_human, human);
    gate.viewer(b"typed", true);
    assert!(gate.has_held());
    assert_eq!(gate.set_busy(false), b"automatictyped");
    assert!(!gate.has_held());
}

#[test]
fn a_draft_lasts_until_sent_or_cleared_in_legacy_and_kitty_modes() {
    let draft = |chunks: &[&[u8]]| {
        let mut g = Gate::default();
        for chunk in chunks {
            g.viewer(chunk, true);
        }
        g.draft
    };
    assert_eq!(draft(&[b"hey", "é".as_bytes()]), 4);
    for clear in [b"\r".as_slice(), b"\x03", b"\x15", b"\x1b[13u", b"\x1b[99;5u", b"\x1b[117;5:1u"] {
        assert_eq!(draft(&[b"hey", clear]), 0, "{clear:?}");
    }
    assert_eq!(draft(&[b"hi\x7f\x08\x7f"]), 0);
    assert_eq!(draft(&[b"\x1b[97u\x1b[98;;98u\x1b[127u"]), 1);
    assert_eq!(draft(&[b"\x1b[97;1:1u\x1b[97;1:2u\x1b[97;1:3u"]), 2);
    assert_eq!(draft(&[b"\x1b[97;129u\x1b[97;129:2u\x7f"]), 1);
    assert_eq!(draft(&[b"hey\x1b[99;133u"]), 0);
    assert_eq!(draft(&[b"hey\x1b", b"\r"]), 0);
    assert_eq!(draft(&[b"hey\x1b\r"]), 3, "legacy shift+enter does not submit");
    assert_eq!(draft(&[b"\x1b", b"\x1b[200~a\r\x1b[201~"]), 2);
    assert_eq!(draft(&[b"hey\x1b[13;1:3u\x1b[99;5:3u"]), 3);
    assert_eq!(draft(&[b"\x1b[A\x1bOB\x1bb\x1b[120;3u\x1b[13;2u\x1b[I\x1b[<0;1;1M"]), 0);
    assert_eq!(draft(&[b"\x1b[M !!"]), 0, "legacy mouse report");
    assert_eq!(draft(&[b"\x1b[200~a\rb\x1b[201~"]), 3, "pasted Enter does not submit");
    assert_eq!(draft(&[b"\x1b[200~a\x1b\x1b[201~\r"]), 0, "pasted Esc before end");
    assert_eq!(draft(&[b"\x1b[20", b"0~ab\x1b[20", b"1~\x1b[13", b"u"]), 0, "fragmented sequences");
    let mut g = Gate::default();
    g.viewer(b"automatic", false);
    assert_eq!(g.draft, 0);
    g.viewer(b"x", true);
    g.viewer(b"\r", false);
    assert_eq!(g.draft, 1);
    assert!(!g.wait(Duration::ZERO, true, Duration::from_secs(60)).is_zero());
    g.viewer(b"\x1b[99;5u", true);
    assert!(!g.wait(Duration::from_secs(3), true, Duration::from_secs(60)).is_zero());
    g.last_human = Some(Instant::now() - PASTE_GAP);
    assert!(g.wait(Duration::from_secs(3), true, Duration::from_secs(60)).is_zero());
    assert!(!g.wait(Duration::from_secs(3), false, Duration::from_secs(60)).is_zero(), "keys keep their quiet wait");
    g.viewer(b"\x1b[A", true);
    assert!(!g.wait(Duration::from_secs(3), true, Duration::from_secs(60)).is_zero(), "other keys keep the quiet wait");
    g.viewer(b"x", true);
    g.last_human = Some(Instant::now() - Duration::from_secs(61));
    assert!(
        g.wait(Duration::from_secs(3), true, Duration::from_secs(60)).is_zero(),
        "a draft expires after the last key"
    );
}

#[test]
fn terminal_reply_strings_sent_as_typing_leave_no_draft() {
    let draft = |chunks: &[&[u8]]| {
        let mut g = Gate::default();
        for chunk in chunks {
            g.viewer(chunk, true);
        }
        g.draft
    };
    let mut g = Gate::default();
    g.viewer(b"\x1b_Gi=31;OK\x1b\\", true);
    g.last_human = Some(Instant::now() - Duration::from_secs(3));
    assert!(g.wait(Duration::from_secs(3), true, Duration::from_secs(60)).is_zero(), "a reply holds no send");
    for reply in
        [b"\x1b]11;rgb:1e1e/1e1e/2e2e\x07".as_slice(), b"\x1b]11;rgb:1e1e/1e1e/2e2e\x1b\\", b"\x1bP1+r544e=78\x1b\\"]
    {
        assert_eq!(draft(&[reply]), 0, "{reply:?}");
    }
    assert_eq!(draft(&[b"\x1b_Gi=3", b"1;OK\x1b", b"\\hi"]), 2, "a fragmented reply, then typing");
    assert_eq!(draft(&[&[b"\x1b]52;c;".as_slice(), &[b'A'; 300], b"\x07"].concat()]), 0, "a long reply");
    assert_eq!(draft(&[b"\x1b]0;x\x1b[97u"]), 4, "another escape leaves ordinary typing counted");
    assert_eq!(draft(&[b"\x1b]", b"hi"]), 2, "alone it is Alt+]: what follows is typing");
}

#[test]
fn incomplete_reply_strings_keep_draft_protection() {
    let mut g = Gate::default();
    g.viewer(b"\x1b]hi", true);
    g.viewer(b"there", true);
    g.viewer(b"\x07", true);
    assert_eq!(g.draft, 7);
    g.viewer(b"\x15", true);
    assert_eq!(g.draft, 0);
    assert!(g.draft_ended);
}

#[test]
fn a_reply_can_be_split_after_the_opener() {
    let mut g = Gate::default();
    g.viewer(b"hi", true);
    for byte in b"\x1b_Gi=31;OK\x1b\\" {
        g.viewer(std::slice::from_ref(byte), true);
    }
    assert_eq!(g.draft, 2);
}

#[test]
fn a_different_viewer_cannot_finish_a_reply_string() {
    let first = Arc::new(Conn::default());
    let second = Arc::new(Conn::default());
    let mut g = Gate::default();
    g.viewer_from(b"\x1b]11;hi", true, Some((&first, 1)));
    g.viewer_from(b"there\x1b\\", true, Some((&second, 1)));
    assert_eq!(g.draft, 10);

    let mut g = Gate::default();
    g.viewer_from(b"\x1b", true, Some((&first, 1)));
    g.viewer_from(b"]11;hi\x07", true, Some((&second, 1)));
    assert_eq!(g.draft, 5);
}

#[test]
fn handover_restores_partial_input_and_elapsed_quiet() {
    let mut g = Gate::default();
    g.viewer(b"\x1b[200~draft\x1b[20", true);
    g.last_human = Some(Instant::now() - Duration::from_secs(20));
    let saved = serde_json::to_vec(&g.snapshot().unwrap()).unwrap();
    let mut restored = Gate::restore(serde_json::from_slice(&saved).unwrap());
    let left = restored.wait(Duration::ZERO, true, Duration::from_secs(60));
    assert!(left > Duration::from_secs(39) && left <= Duration::from_secs(40));
    restored.viewer(b"1~\r", true);
    assert_eq!(restored.draft, 0);
    assert!(!restored.pasting);
    assert!(restored.draft_ended);
}

#[test]
fn win32_key_events_track_text_repeats_and_clear_controls() {
    let mut g = Gate::default();
    for chunk in [b"\x1b[65;30;97;1;0;1_\x1b[0;0;".as_slice(), b"233;1;0;3_\x1b[65;30;97;0;0;1_"] {
        g.viewer(chunk, true);
    }
    assert_eq!(g.draft, 4);
    g.viewer(b"\x1b[0;0;55357;1;0;1_\x1b[0;0;56832;1;0;1_", true);
    assert_eq!(g.draft, 5, "a UTF-16 surrogate pair types one character");
    g.viewer(b"\x1b[8;14;8;1;0;3_", true);
    assert_eq!(g.draft, 2);
    for clear in [b"\x1b[13;28;13;1;0;1_".as_slice(), b"\x1b[67;46;3;1;8;1_", b"\x1b[85;22;21;1;4;1_"] {
        g.viewer(b"x", true);
        g.viewer(clear, true);
        assert_eq!(g.draft, 0);
        assert!(g.draft_ended);
    }
    g.viewer(b"\x1b[13;28;13;0;0;1_", true);
    assert!(g.draft_ended, "key-up preserves the submit");
    g.viewer(b"\x1b[81;16;64;1;9;1_x\x7f", true);
    assert_eq!(g.draft, 1, "AltGr types its character");
    g.viewer(b"\x1b[;;100;1_", true);
    assert_eq!(g.draft, 2, "omitted fields take their defaults");
    g.viewer(b"\x1b[;;13;1_", true);
    assert!(g.draft_ended);
}

#[test]
fn pastes_are_bracketed_only_when_asked_and_cannot_end_early() {
    assert_eq!(paste(true, "hi"), b"\x1b[200~hi\x1b[201~");
    assert_eq!(paste(false, "hi"), b"hi");
    assert_eq!(paste(true, "a\x1b[201~b"), b"\x1b[200~ab\x1b[201~");
}

#[test]
fn busy_guard_clears_busy_on_drop() {
    let dir = crate::test_tmp().join(format!("hc-busy-guard-{}", crate::platform::random_hex()));
    let paths = crate::paths::Paths {
        socket: dir.join("core.sock"),
        holder_socket: dir.join("holder.sock"),
        state: dir.join("state"),
        config: dir.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, crate::api::CoreInfo { id: "0".repeat(32), name: "test".into() }).unwrap();
    {
        let mut st = core.lock();
        let gate = st.gates.entry(1).or_default();
        gate.set_busy(true);
        assert!(gate.viewer(b"held-keys", true).is_empty());
    }
    {
        let _guard = BusyGuard { core: &core, id: 1 };
    }
    // Dropping BusyGuard must immediately clear `busy` so subsequent human typing passes through.
    {
        let mut st = core.lock();
        let gate = st.gates.entry(1).or_default();
        assert_eq!(gate.viewer(b"live-keys", true), b"live-keys");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn send_fixture() -> (Arc<Core>, u32, std::sync::mpsc::Receiver<Vec<u8>>, std::path::PathBuf) {
    let dir = crate::test_tmp().join(format!("hc-send-guard-{}", crate::platform::random_hex()));
    let paths = crate::paths::Paths {
        socket: dir.join("core.sock"),
        holder_socket: dir.join("holder.sock"),
        state: dir.join("state"),
        config: dir.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, crate::api::CoreInfo { id: "0".repeat(32), name: "test".into() }).unwrap();
    let (link, frames) = crate::runtime::Link::fake("fake");
    let id = {
        let mut st = core.lock();
        let id =
            st.reg.create(crate::terminals::NewTerminal { argv: vec!["sh".into()], ..Default::default() }, 0).unwrap();
        st.reg.terminals.get_mut(&id).unwrap().holder = Some("fake".into());
        st.screens.insert(id, ghostty_vt::Terminal::new(80, 24, 1 << 20));
        st.holders.push(link);
        id
    };
    core.output(&mut core.lock(), id, b"\x1b[?2004h\x1b]7501;state=working\x1b\\");
    while frames.try_recv().is_ok() {}
    (core, id, frames, dir)
}

#[tokio::test(start_paused = true)]
async fn send_skips_submit_when_terminal_becomes_blocked_during_paste_gap() {
    let (core, id, frames, dir) = send_fixture();
    let send = {
        let core = core.clone();
        tokio::spawn(async move { core.send(id, "no thanks", false, None).await })
    };
    tokio::task::yield_now().await;
    assert_eq!(frames.try_recv().unwrap(), proto::frame(proto::INPUT, id, b"\x1b[200~no thanks\x1b[201~"));
    assert!(frames.try_recv().is_err());

    // Viewer bytes typed during the paste gap must be held while busy and flushed when submit fails.
    assert!(core.lock().gates.get_mut(&id).unwrap().viewer(b"v", true).is_empty());
    core.output(&mut core.lock(), id, b"\x1b]7501;state=blocked:kind=permission\x1b\\");

    tokio::time::advance(PASTE_GAP + Duration::from_millis(1)).await;
    let err = send.await.unwrap().err().expect("submit must be refused after becoming blocked");
    assert_eq!(err.kind, "blocked");
    assert!(err.message.contains("permission") && err.message.contains("before submit"), "{}", err.message);
    assert!(err.hint.contains("pasted") && err.hint.contains("not submitted"), "{}", err.hint);

    // Only the flushed viewer byte was written after the paste; no submit Enter was sent.
    assert_eq!(frames.try_recv().unwrap(), proto::frame(proto::INPUT, id, b"v"));
    assert!(frames.try_recv().is_err());
    assert_eq!(core.lock().gates.get_mut(&id).unwrap().viewer(b"after", true), b"after");

    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(start_paused = true)]
async fn send_skips_submit_when_status_leaves_only_if_during_paste_gap() {
    let (core, id, frames, dir) = send_fixture();
    let send = {
        let core = core.clone();
        tokio::spawn(async move { core.send(id, "hello", false, Some("working")).await })
    };
    tokio::task::yield_now().await;
    assert_eq!(frames.try_recv().unwrap(), proto::frame(proto::INPUT, id, b"\x1b[200~hello\x1b[201~"));
    assert!(frames.try_recv().is_err());

    core.output(&mut core.lock(), id, b"\x1b]7501;state=idle\x1b\\");
    tokio::time::advance(PASTE_GAP + Duration::from_millis(1)).await;
    let err = send.await.unwrap().err().expect("submit must be refused after leaving --if status");
    assert_eq!(err.kind, "status_mismatch");
    assert!(err.message.contains("idle") && err.message.contains("working"), "{}", err.message);
    assert!(err.hint.contains("pasted") && err.hint.contains("not submitted"), "{}", err.hint);
    assert!(frames.try_recv().is_err(), "submit Enter must not be written");

    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(start_paused = true)]
async fn send_with_force_still_submits_when_blocked_during_paste_gap() {
    let (core, id, frames, dir) = send_fixture();
    let send = {
        let core = core.clone();
        tokio::spawn(async move { core.send(id, "yes", true, None).await })
    };
    tokio::task::yield_now().await;
    assert_eq!(frames.try_recv().unwrap(), proto::frame(proto::INPUT, id, b"\x1b[200~yes\x1b[201~"));
    assert!(frames.try_recv().is_err());

    core.output(&mut core.lock(), id, b"\x1b]7501;state=blocked:kind=permission\x1b\\");
    tokio::time::advance(PASTE_GAP + Duration::from_millis(1)).await;
    tokio::task::yield_now().await;
    assert_eq!(frames.try_recv().unwrap(), proto::frame(proto::INPUT, id, b"\r"));

    core.output(&mut core.lock(), id, b"\x1b]7501;state=working\x1b\\");
    let sent = send.await.unwrap().expect("force send must still submit");
    assert_eq!(sent.started, Some(true));

    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(start_paused = true)]
async fn send_skips_submit_when_terminal_finishes_during_paste_gap() {
    let (core, id, frames, dir) = send_fixture();
    let send = {
        let core = core.clone();
        tokio::spawn(async move { core.send(id, "hello", false, None).await })
    };
    tokio::task::yield_now().await;
    assert_eq!(frames.try_recv().unwrap(), proto::frame(proto::INPUT, id, b"\x1b[200~hello\x1b[201~"));
    assert!(frames.try_recv().is_err());

    {
        let mut st = core.lock();
        core.record_finish(&mut st, id, proto::Exit { code: Some(0), signal: None }, "exit");
    }
    tokio::time::advance(PASTE_GAP + Duration::from_millis(1)).await;
    let err = send.await.unwrap().err().expect("submit must be refused after terminal finishes");
    assert_eq!(err.kind, "finished");
    assert!(err.hint.contains("pasted") && err.hint.contains("not submitted"), "{}", err.hint);
    assert!(frames.try_recv().is_err(), "submit Enter must not be written");

    drop(core);
    let _ = std::fs::remove_dir_all(&dir);
}
