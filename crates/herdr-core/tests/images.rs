#![cfg(unix)]

//! Kitty images reach a viewer whenever it arrives, and stay through repaints.

mod common;

use base64::{Engine, engine::general_purpose::STANDARD};
use common::framed::Viewer;
use common::*;
use herdr_core::wire;
use serde_json::json;
use std::time::Duration;

/// Only a PNG's header is read by libghostty-vt as built here.
fn png(size: u32, bytes: usize) -> Vec<u8> {
    let mut file = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    file.extend([size.to_be_bytes(), size.to_be_bytes()].concat());
    file.resize(bytes, 7);
    file
}

fn chunked(keys: &str, data: &[u8]) -> String {
    let chunks: Vec<_> = data.chunks(3072).collect();
    let command = |(i, chunk): (usize, &&[u8])| {
        let keys = if i == 0 { format!("{keys},q=2,") } else { String::new() };
        format!("\x1b_G{keys}m={};{}\x1b\\", u8::from(i + 1 < chunks.len()), STANDARD.encode(chunk))
    };
    chunks.iter().enumerate().map(command).collect()
}

/// Both kinds agents and image viewers use: placeholder cells, and an image at the cursor.
fn pictures() -> String {
    let cells = "\x1b[38;5;7m\u{10EEEE}\u{0305}\u{0305}\u{10EEEE}\u{0305}\u{030D}\x1b[39m\r\n";
    let placeholder = chunked("a=t,f=100,i=7", &png(80, 300_000)) + "\x1b_Ga=p,U=1,i=7,c=2,r=1,q=2\x1b\\" + cells;
    placeholder + &chunked("a=T,f=100,c=4,r=2", &png(40, 9_000)) + "\r\n"
}

/// Prints each part once `next` was called often enough, then waits.
fn program(s: &Session, parts: &[&str]) -> String {
    let dir = s.root.display();
    let mut script = String::from("stty raw -echo; ");
    for (i, part) in parts.iter().enumerate() {
        std::fs::write(s.root.join(format!("part{i}")), part).unwrap();
        script += &format!("while [ ! -e {dir}/go{i} ]; do sleep 0.02; done; cat {dir}/part{i}; ");
    }
    run(s, &["sh", "-c", &(script + "sleep 100")])
}

fn next(s: &Session, part: usize) {
    std::fs::write(s.root.join(format!("go{part}")), "").unwrap();
}

fn printed(s: &Session, terminal: &str, needle: &str) {
    wait_until(needle, || s.json(&["read", terminal])["text"].as_str().unwrap_or("").contains(needle));
}

fn images(v: &Viewer) -> Vec<Vec<u8>> {
    let mut age = u64::MAX;
    let mut images: Vec<_> = std::iter::from_fn(|| {
        let (at, image) = v.screen.image_before(age)?;
        age = at;
        Some(image)
    })
    .collect();
    images.sort();
    images
}

fn same_screen(a: &Viewer, b: &Viewer) {
    assert!(images(a) == images(b), "different images");
    assert_eq!(a.screen.screen_rows(), b.screen.screen_rows());
}

#[test]
fn a_viewer_that_attaches_late_sees_what_an_early_one_sees() {
    let s = Session::new();
    let full_screen = format!("\x1b[?1049h{}FULL", chunked("a=T,f=100,i=9,c=4,r=2", &png(10, 5_000)));
    let t = program(&s, &[&(pictures() + "FIRST"), &full_screen, "\x1b[?1049lBACK"]);
    let mut early = Viewer::attach(&s, &t, 80, 24, json!({}));
    next(&s, 0);
    early.shows("FIRST");
    assert_eq!(images(&early).len(), 2);
    let mut late = Viewer::attach(&s, &t, 80, 24, json!({}));
    late.until("both images", |v| images(v).len() == 2);
    same_screen(&early, &late);

    next(&s, 1);
    early.shows("FULL");
    let mut during = Viewer::attach(&s, &t, 80, 24, json!({"size_control": true}));
    during.until("the full screen program's image", |v| images(v).len() == 1);
    same_screen(&early, &during);
    next(&s, 2);
    early.shows("BACK");
    during.until("the images it had hidden", |v| v.text().contains("BACK") && images(v).len() == 2);
    same_screen(&early, &during);
}

#[test]
fn a_viewer_that_attaches_during_an_upload_gets_the_image_when_it_is_complete() {
    let s = Session::new();
    let pictures = pictures();
    // Between two chunks: nothing in the bytes themselves says that more follows.
    let (start, rest) = pictures.split_at(pictures[..100_000].rfind("\x1b_G").unwrap());
    let t = program(&s, &[&format!("START{start}"), &format!("{rest}END")]);
    next(&s, 0);
    printed(&s, &t, "START");
    std::thread::sleep(Duration::from_millis(200));
    let mut v = Viewer::attach(&s, &t, 80, 24, json!({}));
    v.shows("START");
    v.drain(Duration::from_millis(200));
    next(&s, 1);
    v.until("both images", |v| v.text().contains("END") && images(v).len() == 2);
}

#[test]
fn a_viewer_that_fell_behind_gets_the_images_after_its_repaint() {
    let s = Session::new();
    // On one line: scrolling would take the image at the cursor away.
    let flood = "flood\r".repeat(wire::MAX_PENDING / 4);
    let t = program(&s, &["READY", &format!("{}{flood}DONE", pictures())]);
    let mut v = Viewer::attach(&s, &t, 80, 24, json!({"size_control": true}));
    next(&s, 0);
    v.shows("READY");
    v.credit = false;
    next(&s, 1);
    printed(&s, &t, "DONE");
    v.credit = true;
    v.conn.send(v.channel, wire::CREDIT, &(64u32 << 20).to_le_bytes());
    v.until("both images", |v| v.text().contains("DONE") && images(v).len() == 2);
    assert!(v.received < flood.len(), "it fell behind");
}

#[test]
fn a_window_drag_keeps_the_images_without_sending_them_again() {
    let s = Session::new();
    let t = program(&s, &[&(pictures() + "DONE")]);
    let mut leader = Viewer::attach(&s, &t, 80, 24, json!({}));
    let mut observer = Viewer::attach(&s, &t, 80, 24, json!({"observe": true, "resize_notifications": true}));
    next(&s, 0);
    leader.shows("DONE");
    observer.shows("DONE");
    observer.drain(Duration::from_millis(200));
    let before = images(&observer);
    assert_eq!(before.len(), 2);
    observer.received = 0;
    for cols in 81u16..100 {
        leader.conn.send(leader.channel, wire::RESIZE, &[cols.to_le_bytes(), 24u16.to_le_bytes()].concat());
        observer.drain(Duration::from_millis(20));
    }
    observer.drain(Duration::from_millis(200));
    assert!(images(&observer) == before, "the same images, in the same places");
    assert!(observer.received < 100_000, "{} bytes for 19 steps", observer.received);
}

#[test]
fn reading_a_full_screen_program_does_not_send_its_viewers_the_images_again() {
    let s = Session::new();
    let image = chunked("a=T,U=1,f=100,i=7,c=2,r=1", &png(80, 300_000));
    std::fs::write(s.root.join("image"), format!("\x1b[?1049h{image}")).unwrap();
    let app = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake_tui.py");
    let t = run(&s, &["sh", "-c", &format!("cat {}; exec python3 {app} --lines 200", s.root.join("image").display())]);
    printed(&s, &t, "status");
    let mut v = Viewer::attach(&s, &t, 80, 24, json!({"observe": true}));
    v.until("the image", |v| images(v).len() == 1);
    v.drain(Duration::from_millis(200));
    v.received = 0;
    // The core scrolls the program to read it, then repaints its viewers.
    let read = s.json(&["read", &t, "--lines", "200"]);
    assert_eq!(read["how"], "stitched", "{read}");
    v.drain(Duration::from_millis(300));
    assert_eq!(images(&v).len(), 1);
    assert!((1..100_000).contains(&v.received), "{} bytes", v.received);
}
