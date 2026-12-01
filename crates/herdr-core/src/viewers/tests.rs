use super::*;
use crate::wire;
use std::cell::Cell;

thread_local! {
    pub(super) static PAINTS: Cell<usize> = const { Cell::new(0) };
}

/// A core with one live terminal (no program behind it), and its scratch root.
fn core_with_terminal(name: &str) -> (Arc<Core>, u32, std::path::PathBuf) {
    let root = crate::test_tmp().join(format!("{name}-{}", crate::platform::random_hex()));
    let paths = crate::paths::Paths {
        socket: root.join("core.sock"),
        holder_socket: root.join("holder.sock"),
        state: root.clone(),
        config: root.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, crate::api::CoreInfo { id: "test".into(), name: "test".into() }).unwrap();
    let id = {
        let mut st = core.lock();
        let id = st
            .reg
            .create(
                crate::terminals::NewTerminal { argv: vec!["sh".into()], cols: 80, rows: 24, ..Default::default() },
                0,
            )
            .unwrap();
        st.screens.insert(id, ghostty_vt::Terminal::new(80, 24, 1 << 20));
        id
    };
    (core, id, root)
}

fn request(observe: bool) -> AttachRequest {
    AttachRequest {
        observe,
        resize_notifications: false,
        history: 0,
        size: (80, 24),
        display: Display::default(),
        resumed: false,
        positions: false,
        since: None,
    }
}

/// Everything queued on a stream, given all the credit it needs: (kind, payload).
fn drain(conn: &Conn, channel: u32) -> Vec<(u8, Vec<u8>)> {
    let mut out = conn.outbox();
    out.resume(channel);
    out.credit(channel, usize::MAX / 4);
    std::iter::from_fn(|| out.next_frame()).map(|f| (f[4], f[wire::HEADER..].to_vec())).collect()
}

#[test]
fn resize_drags_serialize_nothing_without_observers_and_only_latest_when_stalled() {
    let (core, id, root) = core_with_terminal("hc-resize");
    let leader = Arc::new(Conn::default());
    let request = |observe, resize_notifications| AttachRequest { resize_notifications, ..request(observe) };
    let channel = core.attach(&leader, id, request(false, false)).unwrap().channel;
    PAINTS.set(0);
    for cols in 81..100 {
        core.viewer_resize(&leader, channel, cols, 24);
    }
    assert_eq!(PAINTS.get(), 0, "desktop-only drags must not serialize paints");
    let observer = Arc::new(Conn::default());
    let observed = core.attach(&observer, id, request(true, true)).unwrap().channel;
    observer.with(|out| {
        out.resume(observed);
        out.data(observed, &vec![b'x'; wire::WINDOW]);
        while out.next_frame().is_some() {}
    });
    PAINTS.set(0);
    for cols in 100..200 {
        core.viewer_resize(&leader, channel, cols, 24);
        core.prepare_repaints(&observer);
    }
    assert_eq!(PAINTS.get(), 0, "no serialization while credit stalled");
    observer.with(|out| {
        assert_eq!(out.queued(observed), 0, "no obsolete paints accumulated");
        assert!(out.next_frame().is_none());
        out.credit(observed, wire::WINDOW);
    });
    core.prepare_repaints(&observer);
    assert_eq!(PAINTS.get(), 1);
    observer.with(|out| {
        let frame = out.next_frame().unwrap();
        assert_eq!(frame[4], wire::RESIZE);
        assert_eq!(&frame[wire::HEADER..], &[199, 0, 24, 0]);
        let frame = out.next_frame().unwrap();
        assert_eq!(frame[4], wire::DATA);
        assert_eq!(frame[wire::HEADER], 0x18, "cancel a partial old-grid sequence");
    });
    core.prepare_repaints(&observer);
    assert_eq!(PAINTS.get(), 1, "unchanged grid is not repainted twice");
    // Exit before the writer next wakes must still deliver the final screen.
    core.viewer_resize(&leader, channel, 200, 24);
    core.record_finish(&mut core.lock(), id, proto::Exit { code: Some(0), signal: None }, "exited");
    observer.with(|out| {
        let size = out.next_frame().expect("final resize");
        assert_eq!(size[4], wire::RESIZE);
        assert_eq!(&size[wire::HEADER..], &[200, 0, 24, 0]);
        assert_eq!(out.next_frame().unwrap()[4], wire::DATA);
        while let Some(frame) = out.next_frame() {
            if frame[4] == wire::CLOSE {
                break;
            }
        }
    });
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_writer_with_no_repaint_waiting_does_not_wait_for_the_state_lock() {
    let root = crate::test_tmp().join(format!("hc-repaint-lock-{}", crate::platform::random_hex()));
    let paths = crate::paths::Paths {
        socket: root.join("core.sock"),
        holder_socket: root.join("holder.sock"),
        state: root.clone(),
        config: root.join("config.toml"),
    };
    paths.create_dirs().unwrap();
    let core = Core::start(paths, crate::api::CoreInfo { id: "test".into(), name: "test".into() }).unwrap();
    let viewer = Arc::new(Conn::default());
    // Stands in for output being parsed.
    let parsing = core.lock();
    let (done, prepared) = std::sync::mpsc::channel();
    let c = core.clone();
    let writer = std::thread::spawn(move || {
        c.prepare_repaints(&viewer);
        done.send(()).unwrap();
    });
    let waited = prepared.recv_timeout(std::time::Duration::from_secs(2));
    drop(parsing);
    writer.join().unwrap();
    assert_eq!(waited, Ok(()));
    drop(core);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_viewer_repainted_after_falling_behind_learns_where_its_output_resumes() {
    let (core, id, root) = core_with_terminal("hc-behind");
    let conn = Arc::new(Conn::default());
    let channel = core.attach(&conn, id, AttachRequest { positions: true, ..request(true) }).unwrap().channel;
    let first = drain(&conn, channel);
    assert_eq!(first.iter().map(|f| f.0).collect::<Vec<_>>(), [wire::DATA, wire::POSITION]);
    let start = Position::read(&first[1].1).unwrap();
    assert_eq!(start.offset, 0);
    // Nothing is read meanwhile: past MAX_PENDING the backlog becomes a repaint.
    let chunk = vec![b'x'; 64 << 10];
    let writes = wire::MAX_PENDING / chunk.len() + 8;
    for _ in 0..writes {
        core.output(&mut core.lock(), id, &chunk);
    }
    let rest = drain(&conn, channel);
    assert_eq!(rest[0].1[0], 0x18, "the repaint");
    assert_eq!(rest[1].0, wire::POSITION, "right after it");
    assert_eq!(rest.iter().filter(|f| f.0 == wire::POSITION).count(), 1);
    let at = Position::read(&rest[1].1).unwrap();
    let after: usize = rest[2..].iter().map(|f| f.1.len()).sum();
    assert_eq!(at.epoch, start.epoch);
    assert_eq!(at.offset + after as u64, (writes * chunk.len()) as u64, "the position counts all output");
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_resize_while_away_turns_an_exact_resume_into_a_repaint() {
    let (core, id, root) = core_with_terminal("hc-resume-resize");
    let attach = |since| {
        let conn = Arc::new(Conn::default());
        let attached = core.attach(&conn, id, AttachRequest { positions: true, since, ..request(true) }).unwrap();
        (conn, attached)
    };
    let (away, first) = attach(None);
    let since = first.position.unwrap();
    core.detach(&away, None);
    core.output(&mut core.lock(), id, b"while away\r\n");
    let (conn, exact) = attach(Some(since));
    assert_eq!(exact.resume, Some(Resume::Exact));
    let frames = drain(&conn, exact.channel);
    assert_eq!(frames[0], (wire::DATA, b"while away\r\n".to_vec()), "the missed bytes, no paint");
    assert_eq!(Position::read(&frames[1].1), exact.position);
    assert_eq!(exact.position.unwrap().offset, since.offset + 12);

    let leader = Arc::new(Conn::default());
    core.attach(&leader, id, AttachRequest { size: (100, 30), ..request(false) }).unwrap();
    let (_, repaint) = attach(Some(since));
    assert_eq!(repaint.resume, Some(Resume::Repaint));
    let (conn, now) = attach(repaint.position);
    assert_eq!(now.resume, Some(Resume::Exact));
    assert_eq!(drain(&conn, now.channel).iter().map(|f| f.0).collect::<Vec<_>>(), [wire::POSITION], "nothing missed");
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}
