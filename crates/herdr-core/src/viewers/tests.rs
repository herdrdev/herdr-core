use super::*;
use crate::wire;
use std::cell::Cell;

thread_local! {
    pub(super) static PAINTS: Cell<usize> = const { Cell::new(0) };
}

/// A core in a scratch dir with one 80x24 terminal and no program behind it.
fn core_with_terminal(name: &str) -> (Arc<Core>, std::path::PathBuf, u32) {
    let root = crate::test_tmp().join(format!("hc-{name}-{}", crate::platform::random_hex()));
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
    (core, root, id)
}

fn size_of(core: &Core, id: u32) -> (u16, u16) {
    let st = core.lock();
    (st.reg.terminals[&id].cols, st.reg.terminals[&id].rows)
}

fn sized(size: (u16, u16), resumed: bool) -> AttachRequest {
    AttachRequest {
        observe: false,
        resize_notifications: false,
        history: 0,
        size,
        display: Display::default(),
        resumed,
    }
}

#[test]
fn resize_drags_serialize_nothing_without_observers_and_only_latest_when_stalled() {
    let (core, root, id) = core_with_terminal("resize");
    let leader = Arc::new(Conn::default());
    let request = |observe, resize_notifications| AttachRequest {
        observe,
        resize_notifications,
        history: 0,
        size: (80, 24),
        display: Display::default(),
        resumed: false,
    };
    let channel = core.attach(&leader, id, request(false, false)).unwrap();
    PAINTS.set(0);
    for cols in 81..100 {
        core.viewer_resize(&leader, channel, cols, 24);
    }
    assert_eq!(PAINTS.get(), 0, "desktop-only drags must not serialize paints");
    let observer = Arc::new(Conn::default());
    let observed = core.attach(&observer, id, request(true, true)).unwrap();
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
fn a_resumed_viewer_resizing_claims_no_size_from_a_viewer_active_since() {
    let (core, root, id) = core_with_terminal("resumed-resize");
    let (watching, in_use) = (Arc::new(Conn::default()), Arc::new(Conn::default()));
    let back = core.attach(&watching, id, sized((40, 30), true)).unwrap();
    core.attach(&in_use, id, sized((120, 30), false)).unwrap();
    // Its box changed (a font loaded, a rotation): it was sent before it knew of the viewer in use.
    core.viewer_resize(&watching, back, 84, 14);
    assert_eq!(size_of(&core, id), (120, 30));
    core.viewer_focus(&watching, back, true);
    assert_eq!(size_of(&core, id), (84, 14), "focusing is activity, and its latest size applies");
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_resumed_viewer_resizing_still_sizes_the_terminal_while_it_leads() {
    let (core, root, id) = core_with_terminal("resumed-leads");
    let (watching, in_use) = (Arc::new(Conn::default()), Arc::new(Conn::default()));
    let back = core.attach(&watching, id, sized((40, 30), true)).unwrap();
    core.viewer_resize(&watching, back, 38, 31);
    assert_eq!(size_of(&core, id), (38, 31), "alone, it leads");
    core.attach(&in_use, id, sized((120, 30), false)).unwrap();
    core.viewer_resize(&watching, back, 84, 14);
    core.detach(&in_use, None);
    assert_eq!(size_of(&core, id), (84, 14), "the viewer in use left: the latest size applies");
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
