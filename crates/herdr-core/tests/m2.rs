#![cfg(unix)] // Windows: tests/windows.rs

mod common;

use common::framed::{Framed, Viewer};
use common::*;
use herdr_core::wire;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

fn size(s: &Session, t: &str) -> (u64, u64) {
    let r = s.json(&["get", t]);
    (r["cols"].as_u64().unwrap(), r["rows"].as_u64().unwrap())
}

/// A program that waits for `go` before doing `then`.
fn after_go(s: &Session, then: &str) -> String {
    format!("while [ ! -e {} ]; do sleep 0.02; done; {then}", s.root.join("go").display())
}

fn go(s: &Session) {
    std::fs::write(s.root.join("go"), "").unwrap();
}

#[test]
fn first_paint_then_live_bytes_and_typing() {
    let s = Session::new();
    let t = run(&s, &["sh", "-c", "echo first; while read l; do echo got-$l; done"]);
    wait_until("first", || s.json(&["read", &t])["text"].as_str().unwrap().contains("first"));

    let mut v = Viewer::attach(&s, &t, 80, 24, json!({}));
    v.shows("first");
    v.typed(b"hello\r");
    v.shows("got-hello");
}

#[test]
fn a_late_viewer_gets_the_win32_input_request_the_program_made_at_start() {
    // ConPTY asks its viewer for win32-input-mode once, at start; the screen can't hold that.
    let s = Session::new();
    let off = s.root.join("off");
    let program = after_go(
        &s,
        &format!(
            "printf '\\033[?9001h'; echo asked; while [ ! -e {} ]; do sleep 0.02; done; \
             printf '\\033[?9001l'; echo released; sleep 100",
            off.display()
        ),
    );
    let t = run(&s, &["sh", "-c", &program]);
    let mode = |seen: &str| {
        let mut v = Viewer::attach(&s, &t, 80, 24, json!({}));
        v.shows(seen);
        let raw = String::from_utf8_lossy(&v.raw).into_owned();
        raw.rfind("\x1b[?9001").and_then(|at| raw[at + 7..].chars().next())
    };
    go(&s);
    wait_until("asked", || s.json(&["read", &t])["text"].as_str().unwrap().contains("asked"));
    assert_eq!(mode("asked"), Some('h'));
    s.json(&["server", "restart"]);
    assert_eq!(mode("asked"), Some('h'), "a restart keeps it");
    // Turned off while no core runs: the next one learns it from what it missed.
    let core = s.json(&["server", "status"])["pid"].as_i64().unwrap();
    unsafe {
        libc::kill(core as i32, libc::SIGKILL);
    }
    wait_until("core gone", || !s.connect_ok());
    std::fs::write(&off, "").unwrap();
    std::thread::sleep(Duration::from_millis(300));
    wait_until("released", || s.json(&["read", &t])["text"].as_str().unwrap().contains("released"));
    assert_eq!(mode("released"), Some('l'));
}

#[test]
fn queries_are_answered_once_by_the_core_with_the_viewers_colors() {
    let s = Session::new();
    // Prints the raw replies it got to DA1 and a background color query.
    let probe = after_go(
        &s,
        "stty raw -echo min 0 time 2; printf '\\033[c\\033]11;?\\033\\\\'; r=''; \
         for i in 1 2 3 4 5; do r=\"$r$(dd bs=256 count=1 2>/dev/null)\"; done; \
         stty sane; printf '%s' \"$r\" | od -An -c | tr -d ' \\n'; echo; echo END; sleep 100",
    );
    let t = run(&s, &["sh", "-c", &probe]);
    let mut v = Viewer::attach(&s, &t, 100, 30, json!({"display": {"bg": "#ffffff"}}));
    go(&s);
    v.shows("END");
    let text = v.text();
    assert_eq!(text.matches("[?62;22c").count(), 1, "{text}");
    assert_eq!(text.matches("ffff/ffff/ffff").count(), 1, "{text}");
    let raw = String::from_utf8_lossy(&v.raw);
    assert!(!raw.contains("\x1b[c") && !raw.contains("]11;?"), "queries reached the viewer: {raw:?}");

    // Nobody attached: Ghostty's default background.
    let t2 = run(&s, &["sh", "-c", &probe.replace("/go", "/go2")]);
    std::fs::write(s.root.join("go2"), "").unwrap();
    wait_until("headless probe", || s.json(&["read", &t2])["text"].as_str().unwrap().contains("END"));
    assert!(s.json(&["read", &t2])["text"].as_str().unwrap().contains("2828/2c2c/3434"));
}

/// A program that prints `PX rows cols xpixel ypixel` from `TIOCGWINSZ` at each of `marks`.
fn pixel_probe(s: &Session, marks: &[&str]) -> String {
    std::fs::write(
        s.root.join("px.py"),
        "import fcntl, struct, termios\n\
         print('PX', *struct.unpack('4H', fcntl.ioctl(0, termios.TIOCGWINSZ, bytes(8))))\n",
    )
    .unwrap();
    let px = format!("python3 {}", s.root.join("px.py").display());
    let steps: String = marks.iter().map(|m| format!("w {m}; {px}; ")).collect();
    script(s, &format!("{steps}sleep 100"))
}

#[test]
fn the_pty_size_carries_the_leading_viewers_cell_pixels() {
    let s = Session::new();
    let t = run(&s, &["sh", "-c", &pixel_probe(&s, &["go", "cell", "size"])]);
    let mut v = Viewer::attach(&s, &t, 80, 24, json!({"display": {"cell": [9, 18]}}));
    go(&s);
    v.shows("PX 24 80 720 432");
    // A new cell alone (e.g. a font size change) reaches the program too.
    v.conn.send(v.channel, wire::FACTS, br#"{"cell":[10,20]}"#);
    v.conn.call("terminal.get", json!({"terminal": t}));
    touch(&s, "cell");
    v.shows("PX 24 80 800 480");
    v.conn.send(v.channel, wire::RESIZE, &[90, 0, 20, 0]);
    v.conn.call("terminal.get", json!({"terminal": t}));
    touch(&s, "size");
    v.shows("PX 20 90 900 400");
}

#[test]
fn a_terminal_run_at_the_viewers_size_and_cell_gets_its_pixels_on_attach() {
    // As the app starts one in a pane: nothing about the grid changes on attach.
    let s = Session::new();
    s.json(&["server", "start"]);
    let params = json!({
        "argv": ["sh", "-c", pixel_probe(&s, &["go"])],
        "size": {"cols": 80, "rows": 24},
        "display": {"cell": [9, 18]},
    });
    let t = s.connect().call(1, "terminal.run", params)["result"]["address"].as_str().unwrap().to_string();
    let mut v = Viewer::attach(&s, &t, 80, 24, json!({"display": {"cell": [9, 18]}}));
    v.conn.call("terminal.get", json!({"terminal": t}));
    go(&s);
    v.shows("PX 24 80 720 432");
}

#[test]
fn display_changes_notify_an_idle_subscribed_program() {
    let s = Session::new();
    let received = s.root.join("replies");
    let probe = script(
        &s,
        &format!(
            "w go; stty raw -echo; (w query; printf '\\033]10;?\\007\\033]11;?\\007\\033[?996n') & \
             printf '\\033[?2031h'; echo READY; cat > {}",
            received.display()
        ),
    );
    let t = run(&s, &["sh", "-c", &probe]);
    let mut v = Viewer::attach(&s, &t, 80, 24, json!({"display": {"fg": "#eeeeee", "bg": "#000000", "cell": [9, 18]}}));
    go(&s);
    v.shows("READY");
    let replies = || std::fs::read(&received).unwrap_or_default();
    // Do not print anything from the program to flush the notification.
    v.conn.send(v.channel, wire::FACTS, br##"{"fg":"#010203","bg":"#ffffff"}"##);
    wait_until("light notification at the PTY", || replies() == b"\x1b[?997;2n");
    v.conn.send(v.channel, wire::FACTS, br##"{"bg":"#000000"}"##);
    wait_until("dark notification at the PTY", || replies() == b"\x1b[?997;2n\x1b[?997;1n");

    v.conn.send(v.channel, wire::FACTS, br##"{"bg":"#000000"}"##);
    v.conn.send(v.channel, wire::FACTS, b"{}");
    v.conn.call("terminal.get", json!({"terminal": t}));

    // Omitted foreground facts survive both the update and a leadership change.
    let other = Viewer::attach(&s, &t, 80, 24, json!({"display": {"fg": "#abcdef"}}));
    v.conn.send(v.channel, wire::FOCUS, &[1]);
    v.conn.call("terminal.get", json!({"terminal": t}));
    touch(&s, "query");
    let expected = b"\x1b[?997;2n\x1b[?997;1n\x1b[?997;1n\x1b[?997;1n\x1b]10;rgb:0101/0202/0303\x07\x1b]11;rgb:0000/0000/0000\x07\x1b[?997;1n";
    wait_until("queries answered at the PTY without extra notifications", || replies() == expected);
    drop(other);
}

#[test]
fn in_band_resize_reports_belong_to_the_viewer_not_the_core() {
    let s = Session::new();
    let probe = script(
        &s,
        "stty raw -echo min 0 time 2; printf '\\033[?2048h'; echo READY; w resized; \
         echo OUTPUT; r=''; for i in 1 2 3; do r=\"$r$(dd bs=256 count=1 2>/dev/null)\"; done; \
         printf '%s' \"$r\" | od -An -tx1; echo END; sleep 100",
    );
    let t = run(&s, &["sh", "-c", &probe]);
    wait_until("2048 enabled", || text(&s, &t).contains("READY"));
    let mut v = Viewer::attach(&s, &t, 100, 30, json!({}));
    v.conn.send(v.channel, wire::RESIZE, &[90, 0, 20, 0]);
    wait_until("resized", || size(&s, &t) == (90, 20));
    touch(&s, "resized");
    v.shows("END");
    assert!(!v.text().contains("1b"), "core injected a resize report: {}", v.text());
}

#[test]
fn size_stays_at_the_last_active_viewers_grid() {
    let s = Session::new();
    let t = run(&s, &["sh", "-c", "trap 'stty size' WINCH; while :; do sleep 0.05; done"]);
    assert_eq!(size(&s, &t), (200, 120));

    let mut a = Viewer::attach(&s, &t, 100, 30, json!({}));
    assert_eq!(size(&s, &t), (100, 30));
    a.shows("30 100");
    let mut b = Viewer::attach(&s, &t, 80, 24, json!({}));
    assert_eq!(size(&s, &t), (80, 24));
    a.conn.send(a.channel, wire::FOCUS, &[1]);
    wait_until("a leads again", || size(&s, &t) == (100, 30));

    let observer = Viewer::attach(&s, &t, 50, 10, json!({"observe": true}));
    assert_eq!(size(&s, &t), (100, 30));
    b.conn.send(b.channel, wire::RESIZE, &[90, 0, 20, 0]);
    wait_until("b resized", || size(&s, &t) == (90, 20));

    a.conn.send(a.channel, wire::CLOSE, b"");
    a.until("the follower detached", |v| v.closed.is_some());
    assert_eq!(size(&s, &t), (90, 20));
    b.conn.send(b.channel, wire::CLOSE, b"");
    b.until("the leader detached", |v| v.closed.is_some());
    assert_eq!(size(&s, &t), (90, 20));
    drop(observer);
}

#[test]
fn passive_fit_and_same_size_handoff_on_a_silent_terminal() {
    let s = Session::new();
    let t = run(&s, &["sh", "-c", "stty -echo; printf ready; exec sleep 100"]);
    let negotiated = json!({"size_control": true, "resumed": true});
    let mut a = Viewer::attach(&s, &t, 100, 30, negotiated.clone());
    a.shows("ready");
    assert_eq!(a.leads, Some(true), "first notice precedes paint");
    let mut b = Viewer::attach(&s, &t, 45, 15, negotiated);
    b.shows("ready");
    assert_eq!((b.leads, b.screen.size()), (Some(false), (100, 30)));

    b.conn.send(b.channel, wire::FACTS, br#"{"size":{"cols":90,"rows":20}}"#);
    b.conn.call("terminal.get", json!({"terminal": t}));
    assert_eq!(size(&s, &t), (100, 30), "a background layout must not take control");

    let paint_bytes = a.received;
    a.conn.send(a.channel, wire::FACTS, br#"{"size":{"cols":90,"rows":20}}"#);
    a.until("silent resize", |v| v.screen.size() == (90, 20));
    b.until("follower resized", |v| v.screen.size() == (90, 20));
    b.conn.send(b.channel, wire::FOCUS, &[1]);
    b.until("b leads at the same size", |v| v.leads == Some(true));
    a.until("a follows at the same size", |v| v.leads == Some(false));
    assert_eq!(a.screen.size(), (90, 20));

    a.conn.send(a.channel, wire::FACTS, br#"{"size":{"cols":105,"rows":28}}"#);
    assert_eq!(a.conn.call("terminal.get", json!({"terminal": t}))["result"]["cols"], 90);
    a.typed(b"x");
    a.until("typing claimed the preferred grid", |v| v.leads == Some(true) && v.screen.size() == (105, 28));
    assert_eq!(a.received, paint_bytes, "ordinary resizes and handoffs did not repaint");
}

#[test]
fn size_control_and_passive_preferences_cross_two_relays() {
    let end = Session::new();
    let mut middle = Session::new();
    middle.env.push(fake_ssh(&middle, &[("end", &end)]));
    middle.json(&["machine", "add", "end"]);
    let mut front = Session::new();
    front.env.push(fake_ssh(&front, &[("middle", &middle)]));
    front.json(&["machine", "add", "middle"]);
    let t = run(&end, &["sh", "-c", "printf ready; exec sleep 100"]);
    let mut local = Viewer::attach(&end, &t, 80, 24, json!({"size_control":true}));
    let address = format!("middle/end/{t}");
    let mut remote = Viewer::attach(&front, &address, 50, 15, json!({"size_control":true, "resumed":true}));
    remote.shows("ready");
    assert_eq!((remote.leads, remote.screen.size()), (Some(false), (80, 24)));

    remote.conn.send(remote.channel, wire::FACTS, br#"{"size":{"cols":90,"rows":20}}"#);
    assert_eq!(remote.conn.call("terminal.get", json!({"terminal":address}))["result"]["cols"], 80);
    remote.conn.send(remote.channel, wire::FOCUS, &[1]);
    remote.until("relayed claim", |v| v.leads == Some(true) && v.screen.size() == (90, 20));
    local.until("local viewer follows", |v| v.leads == Some(false) && v.screen.size() == (90, 20));
    local.conn.send(local.channel, wire::FOCUS, &[1]);
    remote.until("relayed follower", |v| v.leads == Some(false) && v.screen.size() == (80, 24));

    middle.json(&["server", "restart"]);
    // The remote stream stays open and receives a notice before its new paint.
    remote.raw.clear();
    remote.until("recovery paint", |v| v.raw.windows(5).any(|w| w == b"ready"));
    assert_eq!((remote.leads, remote.screen.size()), (Some(false), (80, 24)));
    remote.conn.send(remote.channel, wire::FOCUS, &[1]);
    remote.until("same preference after resume", |v| v.leads == Some(true) && v.screen.size() == (90, 20));
}

#[test]
fn negotiated_mode_2048_reports_the_leaders_geometry() {
    let s = Session::new();
    let received = s.root.join("geometry");
    let t = run(
        &s,
        &[
            "sh",
            "-c",
            &script(&s, &format!("w go; stty raw -echo; printf '\\033[?2048hready'; cat > {}", received.display())),
        ],
    );
    let attach = |cell| {
        Viewer::attach(
            &s,
            &t,
            80,
            24,
            json!({
                "size_control": true, "resumed": true, "display": {"cell": cell}
            }),
        )
    };
    let mut a = attach([9, 18]);
    let mut b = attach([7, 14]);
    go(&s);
    a.shows("ready");
    let replies = || std::fs::read(&received).unwrap_or_default();
    wait_until("initial geometry", || replies() == b"\x1b[48;24;80;432;720t");
    b.conn.send(b.channel, wire::AUTOMATIC_INPUT, b"\x1b[48;24;80;336;560t");
    b.conn.send(b.channel, wire::FOCUS, &[1]);
    wait_until("same-grid handoff updates geometry", || replies() == b"\x1b[48;24;80;432;720t\x1b[48;24;80;336;560t");
    b.conn.send(b.channel, wire::FACTS, br#"{"size":{"cols":90,"rows":20}}"#);
    wait_until("new grid reports once", || {
        replies() == b"\x1b[48;24;80;432;720t\x1b[48;24;80;336;560t\x1b[48;20;90;280;630t"
    });
    b.until("new grid", |v| v.leads == Some(true) && v.screen.size() == (90, 20));
    b.conn.send(b.channel, wire::FACTS, br#"{"cell":[8,16]}"#);
    wait_until("cell-only geometry report", || replies().ends_with(b"\x1b[48;20;90;320;720t"));
    assert!(b.conn.read(Duration::from_millis(100)).is_none(), "the viewer's grid and leadership stayed the same");
}

#[test]
fn mode_2048_stays_quiet_on_same_geometry_handoffs() {
    let s = Session::new();
    let received = s.root.join("geometry");
    let probe = script(
        &s,
        &format!(
            r"stty raw -echo; printf ready; (w go; printf '\033[?2048hsubscribed') & cat > {}",
            received.display()
        ),
    );
    let t = run(&s, &["sh", "-c", &probe]);
    let negotiating = |resumed| json!({"size_control": true, "resumed": resumed, "display": {"cell": [8, 16]}});
    let mut leader = Viewer::attach(&s, &t, 52, 38, negotiating(false));
    leader.shows("ready");
    let mut desktop = Viewer::attach(&s, &t, 140, 45, negotiating(true));
    desktop.shows("ready");
    assert_eq!(desktop.leads, Some(false));
    desktop.conn.send(desktop.channel, wire::FACTS, br#"{"cell":[9,18]}"#);
    desktop.conn.call("terminal.get", json!({"terminal": t}));

    leader.conn.send(leader.channel, wire::CLOSE, b"");
    leader.until("leader closed", |v| v.closed.is_some());
    go(&s);
    desktop.shows("subscribed");
    assert_eq!((desktop.leads, desktop.screen.size()), (Some(false), (52, 38)));
    let geometry = b"\x1b[48;38;52;608;416t";
    wait_until("initial mode 2048 report while ownership is vacant", || {
        std::fs::read(&received).is_ok_and(|bytes| bytes == geometry)
    });

    let mut phone = Viewer::attach(&s, &t, 52, 38, negotiating(true));
    phone.shows("subscribed");
    assert_eq!((phone.leads, phone.screen.size()), (Some(true), (52, 38)));
    let mut replacement = Viewer::attach(&s, &t, 52, 38, negotiating(false));
    phone.until("same-size active handoff", |v| v.leads == Some(false));

    desktop.conn.send(desktop.channel, wire::FOCUS, &[1]);
    desktop.until("desktop claims its grid", |v| v.leads == Some(true) && v.screen.size() == (140, 45));
    replacement.until("replacement follows the new grid", |v| v.leads == Some(false) && v.screen.size() == (140, 45));
    replacement.conn.send(replacement.channel, wire::AUTOMATIC_INPUT, b"done");
    wait_until("program received input", || std::fs::read(&received).is_ok_and(|bytes| bytes.ends_with(b"done")));
    assert_eq!(std::fs::read(&received).unwrap(), b"\x1b[48;38;52;608;416t\x1b[48;45;140;810;1260tdone");
}

#[test]
fn mode_2048_reports_once_after_enabling_with_no_viewers() {
    let s = Session::new();
    let received = s.root.join("geometry");
    let probe = script(
        &s,
        &format!(
            r"stty raw -echo; printf ready; (w go; printf '\033[?2048hsubscribed') & cat > {}",
            received.display()
        ),
    );
    let t = run(&s, &["sh", "-c", &probe]);
    let phone = |resumed| {
        Viewer::attach(&s, &t, 52, 38, json!({"size_control": true, "resumed": resumed, "display": {"cell": [8,16]}}))
    };
    let close = |viewer: &mut Viewer| {
        viewer.conn.send(viewer.channel, wire::CLOSE, b"");
        viewer.until("viewer detached", |v| v.closed.is_some());
    };
    let mut initial = phone(false);
    initial.shows("ready");
    close(&mut initial);
    go(&s);
    wait_until("program subscribed while nobody was attached", || text(&s, &t).contains("subscribed"));
    assert!(std::fs::read(&received).unwrap_or_default().is_empty());

    let mut first = phone(true);
    first.shows("subscribed");
    assert_eq!(first.leads, Some(true));
    first.conn.send(first.channel, wire::AUTOMATIC_INPUT, b"first");
    let replies = || std::fs::read(&received).unwrap_or_default();
    wait_until("first viewer's input", || replies().ends_with(b"first"));
    assert_eq!(replies(), b"\x1b[48;38;52;608;416tfirst");
    close(&mut first);

    let mut second = phone(true);
    second.shows("subscribed");
    assert_eq!(second.leads, Some(true));
    second.conn.send(second.channel, wire::AUTOMATIC_INPUT, b"second");
    wait_until("second viewer's input", || replies().ends_with(b"second"));
    assert_eq!(replies(), b"\x1b[48;38;52;608;416tfirstsecond");
}

#[test]
fn invalid_attach_sizes_do_not_lock_the_initial_grid() {
    let s = Session::new();
    for resumed in [true, false] {
        let t = run(&s, &["sh", "-c", "printf ready; exec sleep 100"]);
        let mut invalid = Viewer::attach(&s, &t, 0, 0, json!({"size_control": true, "resumed": resumed}));
        invalid.shows("ready");
        assert_eq!((invalid.leads, invalid.screen.size()), (Some(!resumed), (200, 120)));
        invalid.conn.send(invalid.channel, wire::CLOSE, b"");
        invalid.until("invalid viewer detached", |v| v.closed.is_some());

        let mut desktop = Viewer::attach(&s, &t, 140, 45, json!({"size_control": true, "resumed": true}));
        desktop.shows("ready");
        assert_eq!((desktop.leads, desktop.screen.size()), (Some(true), (140, 45)));
    }
}

#[test]
fn a_passive_viewer_preserves_explicit_and_previously_claimed_grids_after_restart() {
    let s = Session::new();
    s.json(&["server", "start"]);
    let explicit = s.connect().call(
        1,
        "terminal.run",
        json!({
            "argv": ["sh", "-c", "printf ready; exec sleep 100"], "size": {"cols": 200, "rows": 120}
        }),
    );
    let explicit = explicit["result"]["address"].as_str().unwrap();
    let claimed = run(&s, &["sh", "-c", "printf ready; exec sleep 100"]);
    let virgin = run(&s, &["sh", "-c", "printf ready; exec sleep 100"]);
    let mut initial = Viewer::attach(&s, &claimed, 200, 120, json!({"size_control": true}));
    initial.shows("ready");
    assert_eq!(initial.leads, Some(true));

    s.json(&["server", "restart"]);
    for (t, leads) in [(explicit, false), (&claimed, false), (&virgin, true)] {
        let mut viewer = Viewer::attach(&s, t, 140, 45, json!({"size_control": true, "resumed": true}));
        viewer.shows("ready");
        assert_eq!((viewer.leads, viewer.screen.size()), (Some(leads), if leads { (140, 45) } else { (200, 120) }));
    }
}

#[test]
fn an_observer_keeps_the_size_a_terminal_started_with() {
    let s = Session::new();
    s.json(&["server", "start"]);
    let params = json!({"argv": ["sleep", "100"], "size": {"cols": 73, "rows": 19}});
    let t = s.connect().call(1, "terminal.run", params)["result"]["address"].as_str().unwrap().to_string();

    let mut observer = Viewer::attach(&s, &t, 40, 10, json!({"observe": true}));
    assert_eq!(size(&s, &t), (73, 19), "attaching to watch");
    observer.conn.send(observer.channel, wire::CLOSE, &[]);
    observer.until("detached", |v| v.closed.is_some());
    assert_eq!(size(&s, &t), (73, 19), "done watching");
}

#[test]
fn observers_receive_the_terminal_grid_and_a_repaint_when_it_changes() {
    let s = Session::new();
    let t = run(&s, &["sh", "-c", "echo retained; exec sleep 100"]);
    wait_until("retained", || text(&s, &t).contains("retained"));
    let mut observer = Viewer::attach(&s, &t, 40, 10, json!({"observe": true, "resize_notifications": true}));
    let mut initial: Vec<_> = observer.conn.stash.drain(..).collect();
    while let Some(frame) = observer.conn.read(Duration::from_millis(200)) {
        initial.push(frame);
    }
    let mut active = Viewer::attach(&s, &t, 60, 20, json!({}));

    let mut check = |cols: u16, rows: u16| {
        wait_until("terminal resized", || size(&s, &t) == (cols.into(), rows.into()));
        let mut frames = Vec::new();
        while let Some(frame) = observer.conn.read(Duration::from_millis(200)) {
            frames.push(frame);
        }
        let payload = [cols.to_le_bytes(), rows.to_le_bytes()].concat();
        eprintln!(
            "terminal {cols}x{rows}; observer frames: {:?}",
            frames.iter().map(|(_, k, p)| (*k, p.len())).collect::<Vec<_>>()
        );
        let resize = frames
            .iter()
            .position(|(ch, kind, p)| *ch == observer.channel && *kind == wire::RESIZE && *p == payload)
            .expect("observer must learn the terminal's size");
        let paint: Vec<_> = frames[resize + 1..]
            .iter()
            .filter(|(ch, kind, _)| *ch == observer.channel && *kind == wire::DATA)
            .flat_map(|(_, _, p)| p.iter().copied())
            .collect();
        let mut screen = ghostty_vt::Terminal::new(cols, rows, 1 << 20);
        screen.write(&paint);
        assert!(screen.plain_text().contains("retained"), "observer needs a fresh paint");
    };
    check(60, 20);
    active.conn.send(active.channel, wire::RESIZE, &[100, 0, 30, 0]);
    check(100, 30);
    active.conn.send(active.channel, wire::CLOSE, b"");
    active.until("the last typing viewer detached", |v| v.closed.is_some());
    assert_eq!(size(&s, &t), (100, 30));
    assert!(observer.conn.read(Duration::from_millis(100)).is_none());
    assert!(
        initial.iter().any(|(_, kind, p)| *kind == wire::RESIZE && p == &[200, 0, 120, 0]),
        "first paint must also announce the actual grid"
    );
}

#[test]
fn legacy_observers_do_not_receive_unsolicited_resize_paints() {
    let s = Session::new();
    let t = run(&s, &["sh", "-c", "echo retained; exec sleep 100"]);
    wait_until("retained", || text(&s, &t).contains("retained"));
    let mut observer = Viewer::attach(&s, &t, 40, 10, json!({"observe": true}));
    observer.conn.stash.clear();
    while observer.conn.read(Duration::from_millis(100)).is_some() {}
    let _active = Viewer::attach(&s, &t, 60, 20, json!({}));
    wait_until("terminal resized", || size(&s, &t) == (60, 20));
    assert!(
        observer.conn.read(Duration::from_millis(200)).is_none(),
        "legacy mobile ignores RESIZE and must not paint before its size event"
    );
}

#[test]
fn display_facts_do_not_take_size_leadership_from_an_active_viewer() {
    let s = Session::new();
    let t = run(&s, &["sleep", "100"]);
    let mut a = Viewer::attach(&s, &t, 100, 30, json!({}));
    let mut b = Viewer::attach(&s, &t, 80, 24, json!({}));
    b.typed(b"typing");
    b.conn.call("terminal.get", json!({"terminal": t}));
    assert_eq!(size(&s, &t), (80, 24));

    a.conn.send(a.channel, wire::FACTS, br##"{"bg":"#ffffff"}"##);
    let record = a.conn.call("terminal.get", json!({"terminal": t}));
    assert_eq!((record["result"]["cols"].as_u64(), record["result"]["rows"].as_u64()), (Some(80), Some(24)));
    assert_eq!(size(&s, &t), (80, 24));
}

#[test]
fn a_stalled_viewer_blocks_nobody_and_catches_up_with_a_repaint() {
    let s = Session::new();
    let flood = after_go(&s, "head -c 8000000 /dev/zero | tr '\\0' x; echo; echo DONE; sleep 100");
    let t = run(&s, &["sh", "-c", &flood]);
    let mut stalled = Viewer::attach(&s, &t, 80, 24, json!({"size_control": true}));
    stalled.credit = false;
    let mut live = Viewer::attach(&s, &t, 88, 24, json!({}));
    go(&s);
    live.shows("DONE");

    // It never gets more than the credit it gave.
    stalled.drain(Duration::from_millis(300));
    assert!(stalled.received <= wire::WINDOW, "sent past credit: {}", stalled.received);

    // Its stream is stuck, but calls on its own connection still answer at once.
    let started = Instant::now();
    assert!(stalled.conn.call("server.status", json!({}))["result"]["pid"].is_number());
    assert!(started.elapsed() < Duration::from_secs(1));

    stalled.credit = true;
    stalled.conn.send(stalled.channel, wire::CREDIT, &(64u32 << 20).to_le_bytes());
    stalled.shows("DONE");
    assert_eq!((stalled.leads, stalled.screen.size()), (Some(false), (88, 24)));
    assert!(stalled.received < 6 << 20, "replayed the whole backlog: {} bytes", stalled.received);
}

#[test]
fn a_stalled_viewer_never_prints_the_tail_of_dropped_image_data() {
    let s = Session::new();
    let flood = after_go(
        &s,
        "printf 'before\\r\\n\\033_Gm=1;'; head -c 8000000 /dev/zero | tr '\\0' A; \
         printf '\\033\\\\\\r\\nafter\\r\\n'; sleep 100",
    );
    let t = run(&s, &["sh", "-c", &flood]);
    let mut stalled = Viewer::attach(&s, &t, 80, 24, json!({}));
    stalled.credit = false;
    let mut live = Viewer::attach(&s, &t, 80, 24, json!({"observe": true}));
    go(&s);
    live.shows("after");
    stalled.drain(Duration::from_millis(100));
    stalled.credit = true;
    stalled.conn.send(stalled.channel, wire::CREDIT, &(64u32 << 20).to_le_bytes());
    stalled.shows("after");
    for viewer in [&live, &stalled] {
        let text = viewer.text();
        assert!(!text.contains("AAAA"), "image payload leaked: {text:?}");
    }
}

#[test]
fn attaching_and_resizing_mid_image_never_turns_its_tail_into_text() {
    for bytes in [4000, 100_000] {
        let s = Session::new();
        let ready = s.root.join("ready");
        let finish = s.root.join("finish");
        let program = after_go(
            &s,
            &format!(
                "printf 'before\\r\\n\\033_Gm=1;'; head -c {bytes} /dev/zero | tr '\\0' A; \
             touch {}; while [ ! -e {} ]; do sleep 0.02; done; \
             printf 'AAAAAAAA\\033\\\\\\r\\nafter\\r\\n'; sleep 100",
                ready.display(),
                finish.display()
            ),
        );
        let t = run(&s, &["sh", "-c", &program]);
        let mut original = Viewer::attach(&s, &t, 80, 24, json!({}));
        go(&s);
        wait_until("image prefix written", || ready.exists());
        original.drain(Duration::from_millis(100));
        let mut late = Viewer::attach(&s, &t, 80, 24, json!({}));
        late.shows("before");
        late.conn.send(late.channel, wire::RESIZE, &[90, 0, 25, 0]);
        std::fs::write(&finish, "").unwrap();
        late.shows("after");
        original.shows("after");
        for viewer in [&original, &late] {
            let text = viewer.text();
            assert!(!text.contains("AAAA"), "image payload leaked after attach/resize: {text:?}");
        }
    }
}

#[test]
fn viewers_learn_when_the_program_ends() {
    let s = Session::new();
    let t = run(&s, &["sh", "-c", "read x; exit 7"]);
    let mut v = Viewer::attach(&s, &t, 80, 24, json!({}));
    v.typed(b"\r");
    v.until("close", |v| v.closed.is_some());
    assert_eq!(v.closed.as_ref().unwrap()["exit_code"], 7);

    let reply = Framed::open(&s).call("terminal.attach", json!({"terminal": t, "cols": 80, "rows": 24}));
    assert_eq!(reply["error"]["data"]["kind"], "finished");
    let plain = s.connect().call(1, "terminal.attach", json!({"terminal": t, "cols": 80, "rows": 24}));
    assert_eq!(plain["error"]["data"]["kind"], "needs_framed");
}

#[test]
fn rm_without_a_target_offers_what_can_be_removed() {
    let s = Session::new();
    run(&s, &["--name", "alive", "sleep", "100"]);
    let done = run(&s, &["--name", "over", "true"]);
    wait_until("finished", || s.json(&["get", &done])["state"] == "finished");
    let (_, err) = s.err(&["rm"]);
    let message = err["error"]["message"].as_str().unwrap();
    assert!(message.contains("over") && !message.contains("alive"), "{message}");
}

#[test]
fn without_a_target_pipes_get_candidates_and_terminals_get_a_picker() {
    let s = Session::new();
    let a = run(&s, &["--name", "alpha", "sh", "-c", "echo i-am-alpha; sleep 100"]);
    let b = run(&s, &["--name", "beta", "sh", "-c", "echo i-am-beta; sleep 100"]);
    let (code, err) = s.err(&["get"]);
    assert_eq!((code, err["error"]["kind"].as_str()), (7, Some("needs_target")));
    let message = err["error"]["message"].as_str().unwrap();
    assert!(message.contains(&a) && message.contains("beta"), "{message}");
    assert_eq!(s.json(&[]).get("terminals").unwrap().as_array().unwrap().len(), 2);

    let bin = s.bin.display().to_string();
    let picker = run(&s, &[&bin, "attach"]);
    let mut v = Viewer::attach(&s, &picker, 80, 24, json!({}));
    v.shows("alpha");
    v.typed(b"bet");
    v.until("filtered", |v| !v.text().contains("alpha"));
    v.typed(b"\r");
    v.until("attached", |v| !v.text().contains("which terminal?"));
    v.shows("i-am-beta");
    v.typed(b"\x1c");
    v.until("client exit", |v| v.closed.is_some());
    assert!(s.json(&["read", &picker])["text"].as_str().unwrap().contains(&format!("detached from {b}")));

    let cancelled = run(&s, &[&bin, "kill"]);
    let mut v = Viewer::attach(&s, &cancelled, 80, 24, json!({}));
    v.shows("alpha");
    v.typed(b"\x1b");
    v.until("cancel", |v| v.closed.is_some());
    assert_eq!(v.closed.as_ref().unwrap()["exit_code"], 130);
    assert_eq!(s.json(&["get", "alpha"])["state"], "live");
}

#[test]
fn bare_hc_in_a_terminal_can_start_a_new_shell() {
    let s = Session::new();
    let bin = s.bin.display().to_string();
    let outer = run(&s, &["env", "SHELL=/bin/sh", &bin]);
    let mut v = Viewer::attach(&s, &outer, 80, 24, json!({}));
    v.shows("new");
    v.typed(b"\r");
    wait_until("new shell", || s.json(&["ls"])["terminals"].as_array().unwrap().len() == 2);
    v.typed(b"echo hi-from-$HC_TERMINAL_ID\r");
    v.shows("hi-from-t2");
}

#[test]
fn the_detach_key_comes_from_the_config_file() {
    let s = Session::new();
    let config = s.root.join("config/herdr-core/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, "detach_key = \"ctrl+]\"\n").unwrap();
    let inner = run(&s, &["sh", "-c", BYTES]);
    let bin = s.bin.display().to_string();
    let outer = run(&s, &[&bin, "attach", &inner]);
    let mut v = Viewer::attach(&s, &outer, 80, 24, json!({}));
    v.typed(b"\x1c");
    v.shows("1c");
    v.typed(b"\x1d");
    v.until("client exit", |v| v.closed.is_some());

    std::fs::write(&config, "detach_key = \"alt+x\"\n").unwrap();
    let (code, err) = s.err(&["attach", &inner]);
    assert_eq!((code, err["error"]["kind"].as_str()), (8, Some("config")));
    assert!(err["error"]["message"].as_str().unwrap().contains("detach_key"));
}

#[test]
fn a_detach_key_split_across_reads_still_detaches() {
    if slow_runner() {
        return eprintln!("skipped: the 50 ms to finish a key needs a runner that keeps time");
    }
    let s = Session::new();
    let inner = run(&s, &["sh", "-c", "stty raw -echo; echo inner-ready; cat > /dev/null"]);
    let bin = s.bin.display().to_string();
    let outer = run(&s, &[&bin, "attach", &inner]);
    let mut v = Viewer::attach(&s, &outer, 90, 25, json!({}));
    v.shows("inner-ready");
    // Kitty's ctrl+\ in two reads, the way a slow link can deliver it. The gap
    // stays well inside the 50 ms the rest is waited for: busy CI runners add
    // their own delay on top.
    v.typed(b"\x1b[92;");
    std::thread::sleep(Duration::from_millis(10));
    v.typed(b"5u");
    v.until("client exit", |v| v.closed.is_some());
    assert!(s.json(&["read", &outer])["text"].as_str().unwrap().contains("detached"));
}

#[test]
fn a_terminal_cannot_attach_to_itself() {
    // It would show its own output inside itself, forever.
    let s = Session::new();
    let bin = s.bin.display().to_string();
    let t = run(&s, &["sh", "-c", &format!("{bin} attach $HC_TERMINAL_ID; echo code-$?; sleep 100")]);
    wait_until("refused", || s.json(&["read", &t])["text"].as_str().unwrap().contains("code-"));
    let text = s.json(&["read", &t])["text"].as_str().unwrap().to_string();
    assert!(text.contains("itself") && !text.contains("code-0"), "{text}");
}

#[test]
fn recording_to_a_file_does_not_close_an_attach_loop() {
    for record_first in [true, false] {
        let s = Session::new();
        let bin = s.bin.display();
        let log = s.root.join("recording");
        let a = run(&s, &["sh", "-c", "echo from-a; exec sh"]);
        let b = run(&s, &["sh", "-c", "echo from-b; exec sh"]);
        let record = || {
            s.json(&["send", &a, &format!("{bin} attach --observe {b} > {} </dev/null &", log.display())]);
        };
        let recorded = |marker: &str| std::fs::read_to_string(&log).unwrap_or_default().contains(marker);
        if record_first {
            record();
            wait_until("recording b", || recorded("from-b"));
        }
        s.json(&["send", &b, &format!("{bin} attach {a}")]);
        wait_until("b shows a", || text(&s, &b).contains("from-a"));
        if !record_first {
            record();
        }
        wait_until("recording b showing a", || recorded("from-a"));
    }
}

#[test]
fn a_pipe_can_still_show_the_attached_terminal() {
    let s = Session::new();
    let bin = s.bin.display();
    let a = run(&s, &["sh", "-c", "echo from-a; exec sh"]);
    let b = run(&s, &["sh", "-c", &format!("{bin} attach {a}")]);
    wait_until("b shows a", || text(&s, &b).contains("from-a"));
    s.json(&["send", &a, &format!("{bin} attach --observe {b} | tee /dev/null")]);
    wait_until("loop refused", || text(&s, &a).contains("already shows"));
}

#[test]
fn a_terminal_cannot_attach_to_one_that_shows_it() {
    // c shows b shows a: a showing either would send the same output round forever.
    let s = Session::new();
    let bin = s.bin.display().to_string();
    let attached_to = |t: &str| run(&s, &["sh", "-c", &format!("{bin} attach {t}; sleep 100")]);
    let a = run(&s, &["sh", "-c", "echo from-a; sleep 100"]);
    let b = attached_to(&a);
    let c = attached_to(&b);
    wait_until("the chain", || text(&s, &c).contains("from-a"));

    let mut conn = Framed::open(&s);
    let mut attach =
        |t: &str| conn.call("terminal.attach", json!({"terminal": t, "caller": a, "cols": 80, "rows": 24}));
    for t in [&b, &c] {
        let reply = attach(t);
        assert_eq!(reply["error"]["data"]["kind"], "refused", "{t}: {reply}");
    }
    s.json(&["kill", &b]);
    wait_until("c no longer shows a", || attach(&c)["result"]["channel"].is_u64());
}

#[test]
fn a_late_reply_from_the_viewers_terminal_never_reaches_the_program() {
    let s = Session::new();
    let got = s.root.join("got");
    let inner = run(&s, &["sh", "-c", &format!("stty raw -echo; echo inner-ready; cat > {}", got.display())]);
    let bin = s.bin.display().to_string();
    let outer = run(&s, &[&bin, "attach", &inner]);
    let mut v = Viewer::attach(&s, &outer, 90, 25, json!({}));
    v.shows("inner-ready");
    // A Windows console answers DA1 itself, so the cell size comes after it.
    v.typed(b"\x1b[6;20;10tx");
    wait_until("typed", || std::fs::read(&got).is_ok_and(|g| !g.is_empty()));
    v.typed(b"\x1c");
    v.until("client exit", |v| v.closed.is_some());
    assert_eq!(std::fs::read(&got).unwrap(), b"x");
}

#[test]
fn a_terminated_attach_gives_the_terminal_back() {
    let s = Session::new();
    let inner = run(&s, &["sleep", "100"]);
    let (bin, root) = (s.bin.display().to_string(), s.root.display().to_string());
    let script = format!("sh -c 'echo $$ > {root}/pid; exec {bin} attach {inner}'; stty -a > {root}/after; sleep 100");
    run(&s, &["sh", "-c", &script]);
    wait_until("attached", || std::fs::read_to_string(s.root.join("pid")).is_ok_and(|p| !p.is_empty()));
    std::thread::sleep(Duration::from_millis(500));
    let pid: i32 = std::fs::read_to_string(s.root.join("pid")).unwrap().trim().parse().unwrap();
    unsafe { libc::kill(pid, libc::SIGTERM) };
    wait_until("its shell resumed", || std::fs::read_to_string(s.root.join("after")).is_ok_and(|a| !a.is_empty()));
    let after = std::fs::read_to_string(s.root.join("after")).unwrap();
    assert!(!after.contains("-icanon") && !after.contains("-echo "), "left raw:\n{after}");
}

#[test]
fn the_picker_takes_text_and_enter_in_one_read() {
    let s = Session::new();
    run(&s, &["--name", "alpha", "sleep", "100"]);
    run(&s, &["--name", "beta", "sleep", "100"]);
    let bin = s.bin.display().to_string();
    let picker = run(&s, &[&bin, "get"]);
    let mut v = Viewer::attach(&s, &picker, 80, 24, json!({}));
    v.shows("alpha");
    v.typed(b"beta\r");
    v.until("picked and printed", |v| v.closed.is_some());
    assert!(s.json(&["read", &picker])["text"].as_str().unwrap().contains("name: beta"));
}

#[test]
fn hc_attach_reports_mode_2048_once_even_if_the_outer_terminal_replies() {
    let s = Session::new();
    let got = s.root.join("got");
    let probe = format!("stty raw -echo; printf '\\033[?2048hready'; cat > {}", got.display());
    let inner = run(&s, &["sh", "-c", &probe]);
    wait_until("subscribed", || text(&s, &inner).contains("ready"));
    let attach = after_go(&s, &format!("exec {} attach {inner}", s.bin.display()));
    let outer = run(&s, &["sh", "-c", &attach]);
    let mut v = Viewer::attach(&s, &outer, 90, 25, json!({}));
    go(&s);
    v.shows("ready");
    let received = || std::fs::read(&got).unwrap_or_default();
    wait_until("core reported the new grid", || received().ends_with(b"t"));
    let report = received();
    assert!(report.starts_with(b"\x1b[48;25;90;"));
    v.typed(b"\x1b[48;25;90;450;810tx");
    wait_until("typed", || received().ends_with(b"x"));
    assert_eq!(received(), [report.as_slice(), b"x"].concat());
}

#[test]
fn hc_attach_relays_both_ways_and_detaches_on_ctrl_backslash() {
    let s = Session::new();
    let inner = run(&s, &["sh", "-c", "echo inner-ready; while read l; do echo inner-got-$l; done"]);
    // The attach client runs in a terminal of its own, which our viewer drives like a person.
    let bin = s.bin.display().to_string();
    let outer = run(&s, &[&bin, "attach", &inner]);
    let mut v = Viewer::attach(&s, &outer, 90, 25, json!({}));
    v.shows("inner-ready");
    wait_until("inner follows the client's size", || size(&s, &inner) == (90, 25));
    v.typed(b"abc\r");
    v.shows("inner-got-abc");

    v.typed(b"\x1c");
    v.until("client exit", |v| v.closed.is_some());
    assert_eq!(v.closed.as_ref().unwrap()["exit_code"], 0);
    assert!(s.json(&["read", &outer])["text"].as_str().unwrap().contains("detached"));
    let rec: Value = s.json(&["get", &inner]);
    assert_eq!(rec["state"], "live");
    assert_eq!(size(&s, &inner), (90, 25));
}
