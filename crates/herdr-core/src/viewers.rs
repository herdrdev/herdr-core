//! Viewers: raw attach streams on framed connections. First paint, live
//! bytes (minus answered queries), input, and who sets the size.

use crate::holder_proto as proto;
use crate::relay::image_answer_wait;
use crate::rpc::RpcError;
use crate::runtime::{Core, State};
use crate::wire::Conn;
use ghostty_vt::Rgb;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

mod tape;
#[cfg(test)]
mod tests;

pub use tape::{Position, Resume, Tape};

/// What a viewer's own terminal looks like, reported by the client.
#[derive(Serialize, Deserialize, JsonSchema, Clone, Default, Debug, PartialEq)]
pub struct Display {
    /// Default foreground as `#rrggbb`.
    pub fg: Option<String>,
    /// Default background as `#rrggbb`.
    pub bg: Option<String>,
    /// Cursor color as `#rrggbb`.
    pub cursor: Option<String>,
    /// Cell size in pixels: `[width, height]`.
    pub cell: Option<[u32; 2]>,
}

pub struct Viewer {
    pub conn: Arc<Conn>,
    pub channel: u32,
    pub observe: bool,
    resize_notifications: bool,
    /// It asked for POSITION after every paint.
    positions: bool,
    repaint_pending: bool,
    size: (u16, u16),
    /// None: not active since it came back after a dropped line.
    active_at: Option<Instant>,
    display: Display,
    /// An unfinished sequence exceeded continuation tracking; skip its tail.
    pub(crate) recovering: bool,
    answers: crate::relay::Answers,
}

impl Display {
    /// Answer the program's color and cell-size queries with these facts.
    pub(crate) fn apply(&self, screen: &mut ghostty_vt::Terminal) {
        screen.set_display(rgb(&self.fg), rgb(&self.bg), rgb(&self.cursor), self.cell.map(|[w, h]| (w, h)));
    }
}

impl Viewer {
    /// A paint replaces what the viewer had; one that asked learns the
    /// position its next DATA starts at. False: too far behind, nothing queued.
    pub(crate) fn paint(&self, paint: &[u8], at: Position) -> bool {
        let mut queued = false;
        self.conn.with(|out| {
            queued = out.data(self.channel, paint);
            if queued && self.positions {
                out.ordered(self.channel, crate::wire::POSITION, &at.frame());
            }
        });
        queued
    }
}

fn rgb(hex: &Option<String>) -> Option<Rgb> {
    let hex = hex.as_deref()?.strip_prefix('#')?;
    let n = u32::from_str_radix(hex, 16).ok().filter(|_| hex.len() == 6)?;
    Some([(n >> 16) as u8, (n >> 8) as u8, n as u8])
}

pub struct AttachRequest {
    pub observe: bool,
    pub resize_notifications: bool,
    pub history: usize,
    pub size: (u16, u16),
    pub display: Display,
    pub resumed: bool,
    pub positions: bool,
    pub since: Option<Position>,
}

pub struct Attached {
    pub channel: u32,
    /// The position after the first paint, for a viewer that asked.
    pub position: Option<Position>,
    /// How a reattach with `since` began.
    pub resume: Option<Resume>,
}

impl Core {
    /// Output position and recent output of a live terminal, from its first use.
    pub(crate) fn tape<'a>(&self, st: &'a mut State, id: u32) -> &'a mut Tape {
        st.tapes.entry(id).or_insert_with(|| Tape::new(self.settings().resume_bytes()))
    }

    /// Adds a viewer: queues the first paint (or, resuming exactly, the output
    /// it missed), then every live byte follows in order.
    pub fn attach(&self, conn: &Arc<Conn>, id: u32, req: AttachRequest) -> Result<Attached, RpcError> {
        let mut st = self.lock();
        if let Some(t) = st.reg.terminals.get(&id) {
            t.check_program()?;
        }
        if !st.screens.contains_key(&id) {
            return Err(RpcError::new(
                "finished",
                format!("{} has finished", crate::terminals::address(id)),
                format!("read what it left: hc read {}", crate::terminals::address(id)),
            ));
        }
        let channel = conn.new_channel();
        let recovering = st.screens[&id].continuation().is_none();
        st.viewers.entry(id).or_default().push(Viewer {
            conn: conn.clone(),
            channel,
            observe: req.observe,
            resize_notifications: req.observe && req.resize_notifications,
            positions: req.positions,
            repaint_pending: false,
            size: req.size,
            active_at: (!req.resumed).then(Instant::now),
            display: req.display,
            recovering,
            answers: Default::default(),
        });
        if !req.observe {
            self.apply_size(&mut st, id);
        }
        // After its own size is applied: a resize it brings is a change its bytes don't carry.
        let tape = self.tape(&mut st, id);
        let position = tape.position();
        let resumed = req.since.map(|since| tape.resume(since));
        let (paint, recovering, resume) = match resumed {
            Some(Ok(missed)) => (missed, false, Some(Resume::Exact)),
            other => (first_paint(&st, id, req.history), recovering, other.map(|r| r.unwrap_err())),
        };
        let viewer = st.viewers.get_mut(&id).unwrap().last_mut().unwrap();
        viewer.repaint_pending = false;
        viewer.recovering = recovering;
        conn.with(|out| {
            out.open_paused(channel);
            if req.observe && req.resize_notifications {
                let t = &st.reg.terminals[&id];
                let size = [t.cols.to_le_bytes(), t.rows.to_le_bytes()].concat();
                out.resize(channel, &size);
            }
            out.data(channel, &paint);
            if req.positions {
                out.ordered(channel, crate::wire::POSITION, &position.frame());
            }
        });
        Ok(Attached { channel, position: req.positions.then_some(position), resume })
    }

    /// A single runtime task owns image deadlines, including output from holder threads.
    pub async fn expire_image_answers(self: Arc<Self>) {
        loop {
            let next = {
                let mut st = self.lock();
                let now = tokio::time::Instant::now();
                let due: Vec<_> = st
                    .image_deadlines
                    .iter()
                    .filter(|(_, (_, at))| *at <= now)
                    .map(|(&id, &(wait, _))| (id, wait))
                    .collect();
                for (id, wait) in due {
                    st.image_deadlines.remove(&id);
                    let late = st.relays.get_mut(&id).map(|r| r.expire(wait)).unwrap_or_default();
                    let Some(gate) = st.gates.get_mut(&id) else { continue };
                    let late = gate.viewer(&late, false);
                    if let Some(link) = st.link(id) {
                        link.input(id, &late);
                    }
                }
                st.image_deadlines.values().map(|&(_, at)| at).min()
            };
            match next {
                Some(at) => tokio::select! {
                    _ = tokio::time::sleep_until(at) => {}
                    _ = self.image_due.notified() => {}
                },
                None => self.image_due.notified().await,
            }
        }
    }

    /// Program output: through the relay to the screen and every viewer,
    /// then whatever status or title it reported.
    pub fn output(self: &Arc<Self>, st: &mut State, id: u32, bytes: &[u8]) {
        self.resume_output(st, id, bytes, crate::runtime::now_ms());
        st.last_output.insert(id, Instant::now());
        *st.output_seq.entry(id).or_default() += 1;
        if let Some(t) = st.reg.terminals.get_mut(&id) {
            t.printed += bytes.iter().filter(|b| **b == b'\n').count() as u64;
        }
        // While a read scrolls the app, its frames are ours alone: viewers get one repaint after.
        let scrolling = st.stitching.contains(&id);
        let instance = st.reg.terminals.get(&id).and_then(|t| t.holder.clone());
        let State { screens, relays, viewers, holders, output_watch, gates, tapes, .. } = st;
        let holder = holders.iter().find(|l| Some(&l.instance) == instance.as_ref());
        let Some(screen) = screens.get_mut(&id) else { return };
        let relay = relays.entry(id).or_default();
        let recovering = viewers.get(&id).into_iter().flatten().any(|v| v.recovering);
        let (out, recovered) =
            if recovering { relay.feed_to_ground(screen, bytes) } else { (relay.feed(screen, bytes), None) };
        let tape = tapes.entry(id).or_insert_with(|| Tape::new(self.settings().resume_bytes()));
        let before = tape.position();
        tape.record(&out);
        let win32_input = relay.win32_input.take();
        if let Some(watchers) = output_watch.get_mut(&id).filter(|_| !scrolling) {
            watchers.retain(|w| w.send(out.clone()).is_ok());
        }
        relay.expect_answers(viewers.get_mut(&id).into_iter().flatten().filter(|v| !v.observe).map(|v| &mut v.answers));
        let (replies, wait) = relay.take_replies(screen, answering(viewers.get(&id)));
        let replies = ordered_replies(gates.entry(id).or_default(), &replies);
        if let Some(link) = holder {
            link.input(id, &replies);
        }
        if let Some(wait) = wait {
            st.image_deadlines.insert(id, (wait, tokio::time::Instant::now() + image_answer_wait()));
            self.image_due.notify_one();
        }
        let reports = screen.take_status_reports();
        let title = screen.take_title_changed().then(|| screen.title());
        let full_screen = screen.alt_screen();
        // Before any repaint below, so it carries the mode this output just set.
        if let Some(on) = win32_input
            && let Some(t) = st.reg.terminals.get_mut(&id).filter(|t| t.win32_input != on)
        {
            t.win32_input = on;
            self.save(st);
        }
        // The recovered screen is the one at `at` in this output.
        let recovered = recovered.map(|(at, paint)| {
            (paint_state(st, id, paint), at, Position { offset: before.offset + at as u64, ..before })
        });
        let mut behind = Vec::new();
        for (index, v) in st.viewers.get_mut(&id).into_iter().flatten().enumerate().filter(|_| !scrolling) {
            if v.repaint_pending {
                continue;
            }
            let (painted, bytes) = if v.recovering {
                let Some((paint, at, position)) = &recovered else { continue };
                v.recovering = false;
                (v.paint(paint, *position), &out[*at..])
            } else {
                (true, &out[..])
            };
            let mut queued = painted;
            if painted {
                v.conn.with(|ob| queued = ob.data(v.channel, bytes));
            }
            if !queued {
                behind.push(index);
            }
        }
        if !behind.is_empty() {
            let paint = first_paint(st, id, 0);
            let position = self.tape(st, id).position();
            let recovering = st.screens[&id].continuation().is_none();
            let viewers = st.viewers.get_mut(&id).expect("viewers with queued output");
            for index in behind {
                let v = &mut viewers[index];
                v.recovering = recovering;
                v.paint(&paint, position);
            }
        }
        if full_screen && let Some(t) = st.reg.terminals.get_mut(&id) {
            t.full_screen = true;
        }
        if !reports.is_empty() {
            self.report_status(st, id, &reports);
        }
        if let Some(title) = title {
            st.reg.terminals.get_mut(&id).expect("live terminal").title = title.clone();
            self.save_soon();
            self.emit(st, "title", id, serde_json::json!({"title": title}));
        }
    }

    /// Applies 7501 reports and tells subscribers what changed.
    pub fn report_status(&self, st: &mut State, id: u32, reports: &[ghostty_vt::StatusReport]) {
        let word = |st: &State| st.reg.terminals[&id].status.as_ref().map(|s| s.state.clone());
        let mut word_changed = false;
        for r in reports {
            let was = word(st);
            let t = st.reg.terminals.get_mut(&id).expect("live terminal");
            let change = crate::status::apply(t, r);
            self.status_changed(st, id, change);
            word_changed |= word(st) != was;
        }
        // Losing the holder too (a reboot) leaves no tail to replay: queue a new word,
        // and with it a turn or news, for immediate persistence. Messages and progress can wait.
        if word_changed { self.save(st) } else { self.save_soon() }
    }

    pub fn status_changed(&self, st: &mut State, id: u32, change: crate::status::Change) {
        let t = st.reg.terminals.get_mut(&id).expect("reported terminal");
        let first_task_finished = t.first_task_turn.is_some_and(|turn| {
            t.turn > turn
                || (change.root_report
                    && t.status.as_ref().is_some_and(|s| matches!(s.state.as_str(), "done" | "blocked" | "error")))
        });
        if first_task_finished {
            t.first_task_turn = None;
        }
        let (status, records, turn, reported, status_ms) =
            (t.status.clone(), t.records.clone(), t.turn, t.reported, t.status_ms);
        if change.status {
            self.emit(
                st,
                "status",
                id,
                serde_json::json!({"status": status, "records": records, "reported": reported, "status_ms": status_ms}),
            );
        }
        if change.turn_ended {
            let state = status.map(|s| s.state);
            self.emit(st, "turn", id, serde_json::json!({"turn": turn, "state": state}));
        }
        if (change.turn_ended || change.stuck || first_task_finished) && st.reg.terminals[&id].is_live() {
            self.news(st, id);
        }
    }

    fn viewer<'a>(st: &'a mut State, conn: &Arc<Conn>, channel: u32) -> Option<(u32, &'a mut Viewer)> {
        st.viewers.iter_mut().find_map(|(id, vs)| {
            vs.iter_mut().find(|v| Arc::ptr_eq(&v.conn, conn) && v.channel == channel).map(|v| (*id, v))
        })
    }

    /// Typing, resizing or focusing makes a viewer the one whose size and colors count.
    fn touch(&self, st: &mut State, conn: &Arc<Conn>, channel: u32, f: impl FnOnce(&mut Viewer)) -> Option<u32> {
        let (id, v) = Self::viewer(st, conn, channel)?;
        f(v);
        if v.observe {
            return None;
        }
        v.active_at = Some(Instant::now());
        self.apply_size(st, id);
        Some(id)
    }

    pub fn viewer_input(&self, conn: &Arc<Conn>, channel: u32, bytes: &[u8], automatic: bool) {
        let mut st = self.lock();
        let id = if automatic {
            Self::viewer(&mut st, conn, channel).filter(|(_, v)| !v.observe).map(|(id, _)| id)
        } else {
            self.touch(&mut st, conn, channel, |_| {})
        };
        if let Some(id) = id {
            let (bytes, answered) = Self::viewer(&mut st, conn, channel).unwrap().1.answers.input(bytes, automatic);
            let mut now = Vec::new();
            let mut from = 0;
            let viewer = Some((conn, channel));
            // Insert at the complete answer, before any trailing unfinished APC.
            // Queue both through the gate so expiry cannot overtake them.
            for (end, query) in answered {
                now.extend(st.gates.entry(id).or_default().viewer_from(&bytes[from..end], !automatic, viewer));
                let waited = st.relays.get_mut(&id).map(|r| r.answered(&[(end, query)])).unwrap_or_default();
                now.extend(st.gates.entry(id).or_default().viewer(&waited, false));
                from = end;
            }
            now.extend(st.gates.entry(id).or_default().viewer_from(&bytes[from..], !automatic, viewer));
            if let Some(link) = st.link(id) {
                link.input(id, &now);
            }
        }
    }

    pub fn viewer_resize(&self, conn: &Arc<Conn>, channel: u32, cols: u16, rows: u16) {
        let mut st = self.lock();
        self.touch(&mut st, conn, channel, |v| v.size = (cols, rows));
    }

    pub fn viewer_facts(&self, conn: &Arc<Conn>, channel: u32, display: Display) {
        let mut st = self.lock();
        let Some((id, v)) = Self::viewer(&mut st, conn, channel) else { return };
        v.display.fg = display.fg.or(v.display.fg.take());
        v.display.bg = display.bg.or(v.display.bg.take());
        v.display.cursor = display.cursor.or(v.display.cursor.take());
        v.display.cell = display.cell.or(v.display.cell);
        let display = st.viewers[&id]
            .iter()
            .filter(|v| !v.observe)
            .max_by_key(|v| v.active_at)
            .filter(|v| Arc::ptr_eq(&v.conn, conn) && v.channel == channel)
            .map(|v| v.display.clone());
        if let Some(display) = display {
            self.apply_display(&mut st, id, Some(&display));
        }
    }

    /// Focus changes count as activity, and reach programs that asked for them.
    pub fn viewer_focus(&self, conn: &Arc<Conn>, channel: u32, focused: bool) {
        let mut st = self.lock();
        let id = if focused {
            self.touch(&mut st, conn, channel, |_| {})
        } else {
            Self::viewer(&mut st, conn, channel).filter(|(_, v)| !v.observe).map(|(id, _)| id)
        };
        if let Some(id) = id
            && st.screens.get(&id).is_some_and(|s| s.dec_mode(1004))
            && let Some(link) = st.link(id)
        {
            link.input(id, if focused { b"\x1b[I" } else { b"\x1b[O" });
        }
    }

    /// A viewer left (`channel` = None: the whole connection went away).
    pub fn detach(&self, conn: &Arc<Conn>, channel: Option<u32>) {
        let mut st = self.lock();
        self.unsubscribe(&mut st, conn, channel);
        let mut touched = Vec::new();
        for (id, vs) in st.viewers.iter_mut() {
            let mut typing_left = false;
            let mut counting_left = false;
            vs.retain(|v| {
                let leaves = Arc::ptr_eq(&v.conn, conn) && channel.is_none_or(|c| c == v.channel);
                typing_left |= leaves && !v.observe;
                counting_left |= leaves && !v.observe && v.positions;
                !leaves
            });
            // The last typing viewer leaving keeps its size when it counts
            // positions: a viewer whose line dropped comes back to the same
            // grid, so the output it missed replays exactly instead of being
            // reflowed to the headless size (a resize barrier, `repaint`).
            let typing_remains = vs.iter().any(|v| !v.observe);
            if typing_left && (typing_remains || !counting_left) {
                touched.push(*id);
            }
        }
        st.viewers.retain(|_, vs| !vs.is_empty());
        for id in touched {
            self.apply_size(&mut st, id);
        }
    }

    /// The most recently active typing viewer sets size and display facts;
    /// with none, the terminal runs headless.
    fn apply_size(&self, st: &mut State, id: u32) {
        let leader = st.viewers.get(&id).and_then(|vs| vs.iter().filter(|v| !v.observe).max_by_key(|v| v.active_at));
        let (cols, rows) = leader.map_or_else(|| self.headless(), |v| v.size);
        let display = leader.map(|v| v.display.clone());
        if !st.screens.contains_key(&id) {
            return;
        }
        self.apply_display(st, id, display.as_ref());
        let rec = st.reg.terminals.get_mut(&id).expect("live terminal");
        if (rec.cols, rec.rows) == (cols, rows) || cols == 0 || rows == 0 {
            return;
        }
        st.screens.get_mut(&id).expect("live screen").resize(cols, rows);
        rec.cols = cols;
        rec.rows = rows;
        self.tape(st, id).barrier();
        if let Some(link) = st.link(id) {
            link.send(&proto::json_frame(proto::RESIZE, id, &proto::Size { cols, rows }));
        }
        let size = [cols.to_le_bytes(), rows.to_le_bytes()].concat();
        for v in st.viewers.get_mut(&id).into_iter().flatten().filter(|v| v.resize_notifications) {
            v.repaint_pending = true;
            v.conn.repaints.store(true, Ordering::SeqCst);
            v.conn.with(|out| out.resize(v.channel, &size));
        }
        self.save_soon();
        self.emit(st, "size", id, serde_json::json!({"cols": cols, "rows": rows}));
    }

    /// Serialize only the latest grid, when a viewer has credit to receive it.
    pub fn prepare_repaints(&self, conn: &Arc<Conn>) {
        // Most wakes have nothing to repaint: they must not wait while output is parsed.
        if !conn.repaints.load(Ordering::SeqCst) {
            return;
        }
        let mut st = self.lock();
        let ids: Vec<u32> = st.viewers.keys().copied().collect();
        for id in ids {
            self.queue_resize_paints(&mut st, id, Some(conn));
        }
        // Still set for a viewer without credit: its paint goes when credit wakes the writer.
        let waiting = st.viewers.values().flatten().any(|v| v.repaint_pending && Arc::ptr_eq(&v.conn, conn));
        conn.repaints.store(waiting, Ordering::SeqCst);
    }

    /// On exit there will be no later writer pass over this screen.
    pub(crate) fn queue_resize_paints(&self, st: &mut State, id: u32, conn: Option<&Arc<Conn>>) {
        let ready = |v: &Viewer| {
            v.repaint_pending && conn.is_none_or(|conn| Arc::ptr_eq(&v.conn, conn) && conn.outbox().can_send(v.channel))
        };
        if !st.viewers.get(&id).into_iter().flatten().any(ready) {
            return;
        }
        let paint = first_paint(st, id, 0);
        let position = self.tape(st, id).position();
        let recovering = st.screens[&id].continuation().is_none();
        for v in st.viewers.get_mut(&id).into_iter().flatten().filter(|v| ready(v)) {
            v.paint(&paint, position);
            v.repaint_pending = false;
            v.recovering = recovering;
        }
    }

    fn apply_display(&self, st: &mut State, id: u32, display: Option<&Display>) {
        let answering = answering(st.viewers.get(&id));
        let State { screens, relays, .. } = st;
        let Some(screen) = screens.get_mut(&id) else { return };
        if let Some(d) = display {
            d.apply(screen);
        }
        // Display changes can notify an idle program, even without a resize or output.
        // In order behind a viewer's image answer; only output begins a wait.
        let (replies, _) = relays.entry(id).or_default().take_replies(screen, answering);
        let replies = ordered_replies(st.gates.entry(id).or_default(), &replies);
        if let Some(link) = st.link(id) {
            link.input(id, &replies);
        }
    }
}

/// DA1 must follow already queued viewer answers, even after their relay wait ended.
/// Prompt queries and other screen replies remain immediate.
fn ordered_replies(gate: &mut crate::input::Gate, replies: &[u8]) -> Vec<u8> {
    let mut now = Vec::with_capacity(replies.len());
    let mut i = 0;
    while i < replies.len() {
        if let Some(n) = crate::relay::da1_len(&replies[i..]) {
            now.extend(gate.viewer(&replies[i..i + n], false));
            i += n;
        } else {
            now.push(replies[i]);
            i += 1;
        }
    }
    now
}

/// Whether a viewer could answer an image: observers' replies never reach the program.
fn answering(viewers: Option<&Vec<Viewer>>) -> bool {
    viewers.is_some_and(|vs| vs.iter().any(|v| !v.observe))
}

/// The screen, then the latest 7501 report of every record and whether the
/// program wants win32 key events (both pass through to viewers, so a new one
/// must see them too; a viewer repainted after falling behind gets the mode
/// either way).
pub(crate) fn first_paint(st: &State, id: u32, history: usize) -> Vec<u8> {
    #[cfg(test)]
    tests::PAINTS.with(|n| n.set(n.get() + 1));
    let screen = &st.screens[&id];
    let mut paint = paint_state(st, id, screen.paint(history));
    if let Some(continuation) = screen.continuation() {
        paint.extend(continuation);
    }
    paint
}

fn paint_state(st: &State, id: u32, screen: Vec<u8>) -> Vec<u8> {
    // A backlog may have ended in any parser state, not at an escape boundary.
    let mut paint = vec![0x18];
    paint.extend(screen);
    let t = &st.reg.terminals[&id];
    paint.extend(if t.win32_input { b"\x1b[?9001h" } else { b"\x1b[?9001l" });
    let root = t.status.iter().map(|s| ("", s));
    for (rid, status) in root.chain(t.records.iter().map(|(k, s)| (k.as_str(), s))) {
        paint.extend(status.encode(rid).as_bytes());
    }
    paint
}
