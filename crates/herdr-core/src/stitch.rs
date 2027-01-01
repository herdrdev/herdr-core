//! Reading a full-screen app's history by scrolling it: glue each page onto
//! what was already read. Rows are screen rows, each exactly as wide as the screen.

use crate::runtime::Core;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Of the rows two screens could share, how many must match to be "the same screen".
const SIMILAR_PERCENT: usize = 70;
/// Of the rows two pages overlap in, how many must match to trust a scroll distance.
const ALIGN_PERCENT: usize = 30;

#[derive(Debug, PartialEq)]
pub enum Merge {
    /// The page scrolled up: this many new rows were added on top.
    Advanced(usize),
    /// Nothing moved (at the top, or the app ignored the scroll).
    Unchanged,
    /// Can't tell how far it moved: don't trust anything more.
    Unaligned,
    /// Only blank rows are left to line up with (a picture, to us): text just
    /// scrolled out above them (`None`), or new text came in above them (`Some`:
    /// how many rows below the stretch are known exactly).
    Gap(Option<usize>),
}

const TRACK: char = '│';
const THUMBS: [char; 2] = ['┃', '█'];

/// What a row says, for comparing: trailing space trimmed, and a scrollbar
/// (3+ rows ending in track and thumb glyphs) left out, since it moves while
/// the text doesn't. Its rows needn't touch: an overlay or a picture's first
/// row may cover it. The rows themselves are never changed.
fn identities(rows: &[String]) -> Vec<String> {
    let bar = has_scrollbar(rows);
    rows.iter()
        .map(|row| {
            let mut text = row.clone();
            if bar && bar_glyph(row).is_some() {
                text.pop();
            }
            text.trim_end().to_string()
        })
        .collect()
}

/// The scrollbar glyph a row ends in, if any.
fn bar_glyph(row: &str) -> Option<char> {
    row.chars().last().filter(|&c| c == TRACK || THUMBS.contains(&c))
}

fn has_scrollbar(rows: &[String]) -> bool {
    let glyphs: Vec<char> = rows.iter().filter_map(|r| bar_glyph(r)).collect();
    glyphs.len() >= 3 && glyphs.contains(&TRACK) && glyphs.iter().any(|c| THUMBS.contains(c))
}

/// A scrollbar whose thumb is not at the top: there is more above.
/// Track above the thumb, looking up from it: rows without a glyph (an
/// overlay, a picture) are skipped, and a box corner ends the scrollbar.
fn scrolled_down(rows: &[String]) -> bool {
    let Some(thumb) = rows.iter().position(|r| bar_glyph(r).is_some_and(|c| THUMBS.contains(&c))) else {
        return false;
    };
    has_scrollbar(rows)
        && rows[..thumb]
            .iter()
            .rev()
            .map(|r| r.chars().last())
            .take_while(|c| !matches!(c, Some('┐' | '┘' | '┤' | '╮' | '╯')))
            .any(|c| c == Some(TRACK))
}

fn mostly_blank(ids: &[String]) -> bool {
    ids.iter().filter(|id| !id.is_empty()).count() * 2 < ids.len()
}

/// Whether two screens show the same thing, give or take a small changing
/// region (a timer, a spinner).
pub fn similar(a: &[String], b: &[String]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    // Inside a picture only the scrollbar shows where the view is.
    let (ids_a, ids_b) = (identities(a), identities(b));
    if mostly_blank(&ids_a)
        && has_scrollbar(a)
        && has_scrollbar(b)
        && !a.iter().map(|r| bar_glyph(r)).eq(b.iter().map(|r| bar_glyph(r)))
    {
        return false;
    }
    let (a, b) = (ids_a, ids_b);
    let pairs: Vec<(&String, &String)> = a.iter().zip(&b).filter(|(x, y)| !x.is_empty() || !y.is_empty()).collect();
    let same = pairs.iter().filter(|(x, y)| x == y).count();
    pairs.is_empty() || same * 100 >= pairs.len() * SIMILAR_PERCENT
}

/// How far `next` scrolled up from `previous`, and a row that proves it: a
/// matching row unique on both pages. Two plausible distances = ambiguous.
fn alignment(previous: &[String], next: &[String]) -> Option<(usize, usize)> {
    let count = |rows: &[String]| {
        let mut n: HashMap<String, usize> = HashMap::new();
        for r in rows {
            *n.entry(r.clone()).or_default() += 1;
        }
        n
    };
    let (in_prev, in_next) = (count(previous), count(next));
    let mut found = None;
    for shift in 1..previous.len() {
        let (mut comparable, mut matches, mut anchor) = (0, 0, None);
        for i in 0..previous.len() - shift {
            let (before, after) = (&previous[i], &next[i + shift]);
            if before.is_empty() || after.is_empty() {
                continue;
            }
            comparable += 1;
            if before == after {
                matches += 1;
                if in_prev[before] == 1 && in_next[after] == 1 {
                    anchor.get_or_insert(i);
                }
            }
        }
        let Some(anchor) = anchor else { continue };
        if matches * 100 < comparable * ALIGN_PERCENT {
            continue;
        }
        if found.is_some() {
            return None;
        }
        found = Some((shift, anchor));
    }
    found
}

/// Glues `next` (one scroll up from `previous`) onto `history`, which starts
/// with `previous`. Overlapping rows are refreshed too: a pinned header may
/// have hidden transcript rows on the previous page.
pub fn merge_up(history: &mut Vec<String>, previous: &[String], next: &[String]) -> Merge {
    if previous.len() != next.len() {
        return Merge::Unaligned;
    }
    let (prev_ids, next_ids) = (identities(previous), identities(next));
    if prev_ids == next_ids {
        return Merge::Unchanged;
    }
    let Some((shift, anchor)) = alignment(&prev_ids, &next_ids) else {
        if let Some(gap) = bridge(history, &prev_ids, &next_ids, next) {
            return gap;
        }
        // Not scrolled, but a small region (a timer, a status row) redrew.
        return if similar(previous, next) { Merge::Unchanged } else { Merge::Unaligned };
    };
    let history_ids = identities(&history[..history.len().min(previous.len())]);
    let raw = previous[anchor].trim_end();
    let Some(at) = history_ids.iter().position(|id| *id == prev_ids[anchor] || id == raw) else {
        return Merge::Unaligned;
    };
    let boundary = anchor + shift;
    history.splice(0..at, next[..boundary].iter().cloned());
    Merge::Advanced(boundary - at)
}

/// A blank stretch too tall to line up across sits between `previous` and
/// `next`. Text left below it (nothing to add), came in above it, or both in
/// one step: new text goes in with one blank row standing for the stretch,
/// whose height is unknown. A few other rows (a timer, a status) may redraw
/// meanwhile, and a page that lost its text must be mostly blank: a pinned row
/// vanishing at the top is not a picture. `None`: not that.
fn bridge(history: &mut Vec<String>, prev_ids: &[String], next_ids: &[String], next: &[String]) -> Option<Merge> {
    let (mut left, mut came, mut redrawn) = (Vec::new(), Vec::new(), Vec::new());
    for (i, (p, n)) in prev_ids.iter().zip(next_ids).enumerate() {
        match (p.is_empty(), n.is_empty()) {
            (false, true) => left.push(i),
            (true, false) => came.push(i),
            (false, false) if p != n => redrawn.push(i),
            _ => {}
        }
    }
    // A pinned header giving way to the text above the stretch is part of that text.
    let header = came.first().and_then(|&c| redrawn.first().copied().filter(|&r| r < c));
    let others = redrawn.iter().filter(|&&r| came.first().is_none_or(|&c| r > c)).count();
    let fits = others <= left.len() + came.len()
        && (left.is_empty() || mostly_blank(next_ids))
        && (came.is_empty() || mostly_blank(prev_ids))
        && came.last().zip(left.first()).is_none_or(|(c, l)| c < l);
    match (came.first(), came.last()) {
        _ if !fits => None,
        (Some(&first), Some(&last)) => {
            let (from, to) = (header.unwrap_or(first), last + 1);
            let below = history.len() - first;
            let stretch = " ".repeat(next[from].chars().count());
            history.splice(from..first, next[from..to].iter().cloned().chain([stretch]));
            Some(Merge::Gap(Some(below)))
        }
        _ if !left.is_empty() => Some(Merge::Gap(None)),
        _ => None,
    }
}

/// Wheel notches per scroll step.
const NOTCHES: usize = 3;
/// Output silent this long (and no synchronized frame open) = the redraw is done.
const SETTLE: Duration = Duration::from_millis(10);
/// How long one scroll step may take to show.
const STEP: Duration = Duration::from_millis(120);
const RESTORE_MAX: Duration = Duration::from_secs(10);
/// The longest a step may stretch to for a slow app.
const MAX_PACE: Duration = Duration::from_secs(1);

fn limit() -> Duration {
    Duration::from_millis(std::env::var("HC_STITCH_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(15_000))
}

/// A stitched read's text, whether it is complete, and if not, why.
pub type Answer = (String, bool, Option<&'static str>);

/// What a stitched read captured: the rows (history, then the screen), how
/// many of them are the screen, whether it reached the top, how many rows at
/// the bottom are exact (all, unless it crossed a blank stretch), and why it
/// stopped short.
pub struct Capture {
    rows: Vec<String>,
    screen: usize,
    top: bool,
    exact: usize,
    stopped: Option<&'static str>,
}

impl Capture {
    /// A small redraw can pass the restoration check. Don't cache the old
    /// screen under the sequence of the new one.
    fn refresh(mut self, initial: Vec<String>, restored: &[String]) -> Option<Self> {
        if restored.len() != initial.len() {
            return None;
        }
        let start = self.rows.len().checked_sub(initial.len())?;
        for ((row, before), now) in self.rows[start..].iter_mut().zip(initial).zip(restored) {
            if before != *now {
                // A pinned header may have given way to history. Don't overwrite it.
                if *row != before {
                    return None;
                }
                row.clone_from(now);
            }
        }
        Some(self)
    }

    /// Covers `lines` of history: it reached the top, or holds that many.
    fn covers(&self, lines: usize) -> bool {
        self.top || self.rows.len().saturating_sub(self.screen) >= lines
    }

    /// The screen plus up to `lines` of history.
    fn answer(&self, lines: usize) -> Answer {
        let keep = (lines + self.screen).min(self.rows.len());
        let text = text(&self.rows[self.rows.len() - keep..]);
        if !self.covers(lines) {
            (text, false, self.stopped)
        } else if keep > self.exact {
            (text, false, Some("gap"))
        } else {
            (text, true, None)
        }
    }
}

/// Guarantees `st.stitching`, `gate.busy`, held viewer bytes, and viewer repaint
/// are cleaned up even if the local stitch task panics.
struct StitchGuard {
    core: Arc<Core>,
    id: u32,
    disarmed: bool,
}

impl StitchGuard {
    fn finish(mut self) -> (Vec<u8>, Option<u64>) {
        self.disarmed = true;
        self.cleanup()
    }

    fn cleanup(&self) -> (Vec<u8>, Option<u64>) {
        let mut st = self.core.lock();
        st.stitching.remove(&self.id);
        let held = st.gates.entry(self.id).or_default().set_busy(false);
        if let Some(link) = st.link(self.id) {
            link.input(self.id, &held);
        }
        if st.screens.contains_key(&self.id) {
            let paints = crate::viewers::recovery_paints(&st, self.id, st.viewers.get(&self.id).into_iter().flatten());
            let recovering = st.screens[&self.id].continuation().is_none();
            let t = &st.reg.terminals[&self.id];
            let (cols, rows) = (t.cols, t.rows);
            for v in st.viewers.get_mut(&self.id).into_iter().flatten() {
                v.recovering = recovering;
                let paint = paints[v.paint_slot()].as_deref().unwrap();
                v.conn.with(|out| {
                    if !out.data(v.channel, paint) {
                        v.recover_paint(out, cols, rows, paint);
                    }
                });
            }
        }
        let seq = st.output_seq.get(&self.id).copied().unwrap_or(0);
        (held, (!st.stitch_resized.remove(&self.id)).then_some(seq))
    }
}

impl Drop for StitchGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            let _ = self.cleanup();
        }
    }
}

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn cache_capture(st: &mut crate::runtime::State, id: u32, seq: u64, capture: Capture) {
    if st.output_seq.get(&id).copied().unwrap_or(0) == seq {
        st.stitched.insert(id, (seq, capture));
    }
}

impl Core {
    /// Reads a full-screen app's history by scrolling it with the mouse wheel,
    /// then scrolls it back. Only for an app on the alternate screen that takes
    /// the wheel and isn't working, blocked or in error. `None`: read the plain
    /// screen instead, marked incomplete (any doubt ends up here).
    pub async fn stitch(self: &Arc<Self>, id: u32, lines: usize) -> Option<Answer> {
        // Nothing printed since a read that covers this one: answer from memory.
        let ready = |st: &crate::runtime::State| -> Result<Option<Answer>, ()> {
            let t = st.reg.terminals.get(&id).filter(|t| t.is_live()).ok_or(())?;
            let screen = st.screens.get(&id).ok_or(())?;
            let busy = crate::status::state(t).is_some_and(|w| matches!(w, "working" | "blocked" | "error"));
            if !screen.alt_screen() || busy || screen.wheel(true).is_empty() {
                return Err(());
            }
            Ok(st
                .stitched
                .get(&id)
                .filter(|(seq, capture)| st.output_seq.get(&id) == Some(seq) && capture.covers(lines))
                .map(|(_, capture)| capture.answer(lines)))
        };
        if let Some(answer) = ready(&self.lock()).ok()? {
            return Some(answer);
        }
        // The input queue: no send, keys or note in between. A person's keys wait.
        let queue = self.lock().queues.entry(id).or_default().clone();
        let turn = queue.lock_owned().await;
        let guard = {
            // Whatever went in while we queued (a send) may have changed that.
            let mut st = self.lock();
            if let Some(answer) = ready(&st).ok()? {
                return Some(answer);
            }
            st.gates.entry(id).or_default().set_busy(true);
            st.stitching.insert(id);
            StitchGuard { core: Arc::clone(self), id, disarmed: false }
        };
        // Once scrolling starts, run it under local ownership so cancelling the caller
        // still restores the viewport before releasing queued typing and repainting.
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel_guard = CancelOnDrop(Arc::clone(&cancelled));
        let core = Arc::clone(self);
        let handle = tokio::spawn(async move {
            let _turn = turn;
            let result = core.scroll_and_read(id, lines, &cancelled).await;
            let (held, current) = guard.finish();
            let (capture, seq) = result?;
            if seq != current? {
                return None;
            }
            let answer = capture.answer(lines);
            if held.is_empty() {
                cache_capture(&mut core.lock(), id, seq, capture);
            }
            Some(answer)
        });
        let answer = handle.await.ok().flatten();
        drop(cancel_guard);
        answer
    }

    async fn scroll_and_read(&self, id: u32, lines: usize, cancelled: &AtomicBool) -> Option<(Capture, u64)> {
        let deadline = Instant::now() + limit();
        let mut pace = STEP;
        let initial = self.settled(id, deadline, cancelled).await?;
        // Already scrolled up by someone? Then we can't know where "back" is.
        // One notch: a view that close to the bottom still moves all of it,
        // so one notch up puts it back exactly. Judge the last frame of the
        // step: a notch may redraw via in-between frames ("loading...").
        self.wheel(id, false, 1);
        let started = Instant::now();
        let mut stoppable = Some(cancelled);
        let mut probe_deadline = deadline;
        let probe = loop {
            match self.next_page(id, started, &mut pace, probe_deadline, stoppable).await {
                Some((page, true, _)) => break page,
                Some(_) => {}
                None if stoppable.is_some() => {
                    // A key or timeout can beat the redraw. Finish this same step so we
                    // can undo a moving probe without waiting a full quiet second.
                    stoppable = None;
                    probe_deadline = Instant::now() + MAX_PACE * 2;
                }
                None => return None,
            }
        };
        if !similar(&probe, &initial) {
            self.undo_probe(id).await;
            return None;
        }
        stoppable?; // An interrupted probe only restores the view.
        let want = lines + initial.len();
        let (mut history, mut previous) = (initial.clone(), initial.clone());
        let (mut ups, mut top, mut valid, mut still) = (0, false, true, false);
        let (mut exact, mut stopped) = (usize::MAX, None);
        // Steps taken inside a blank stretch, where pages look alike: only the
        // app redrawing after each scroll shows it still moves.
        let mut blank: Option<usize> = None;
        'scroll: while history.len() < want {
            let before = self.lock().output_seq.get(&id).copied();
            self.wheel(id, true, NOTCHES);
            ups += NOTCHES;
            let started = Instant::now();
            loop {
                let Some((next, step_over, _)) =
                    self.next_page(id, started, &mut pace, deadline, Some(cancelled)).await
                else {
                    valid = false;
                    break 'scroll;
                };
                // On a copy: a half-drawn frame ("loading...") must not leave a gap.
                let mut merged = history.clone();
                let merge = merge_up(&mut merged, &previous, &next);
                // Already in a blank stretch, or starting in one: a thumb below
                // the top of its scrollbar says there is more above.
                let in_blank = || blank.is_some() || (scrolled_down(&next) && mostly_blank(&identities(&next)));
                match merge {
                    Merge::Advanced(_) => {
                        history = merged;
                        (previous, still, blank) = (next, false, None);
                        continue 'scroll;
                    }
                    Merge::Gap(below) if step_over => {
                        history = merged;
                        exact = exact.min(below.unwrap_or(usize::MAX));
                        blank = below.is_none().then_some(0);
                        (previous, still) = (next, false);
                        continue 'scroll;
                    }
                    // Text coming back would be a gap: anything else here is only a
                    // timer or status redrawing beside the blank stretch.
                    Merge::Unchanged | Merge::Unaligned if step_over && in_blank() => {
                        let steps = blank.unwrap_or(0) + 1;
                        let redrew = self.lock().output_seq.get(&id).copied() != before;
                        if !redrew || steps > initial.len() {
                            stopped = Some("gap");
                            break 'scroll;
                        }
                        blank = Some(steps);
                        continue 'scroll;
                    }
                    // A slow redraw looks like the top: believe it after two quiet
                    // steps and then a quiet second (wheel events may still be queued).
                    Merge::Unchanged if step_over && still => {
                        let Some((last, _)) = self.quiet_page(id, deadline).await else {
                            valid = false;
                            break 'scroll;
                        };
                        match merge_up(&mut history, &previous, &last) {
                            Merge::Unchanged if !scrolled_down(&last) => {
                                top = true;
                                break 'scroll;
                            }
                            Merge::Unchanged | Merge::Unaligned => {
                                stopped = Some("unaligned");
                                break 'scroll;
                            }
                            Merge::Gap(below) => {
                                exact = exact.min(below.unwrap_or(usize::MAX));
                                blank = below.is_none().then_some(0);
                            }
                            Merge::Advanced(_) => {}
                        }
                        (previous, still) = (last, false);
                        continue 'scroll;
                    }
                    Merge::Unchanged if step_over => {
                        still = true;
                        continue 'scroll;
                    }
                    Merge::Unaligned if step_over => {
                        stopped = Some("unaligned");
                        break 'scroll;
                    }
                    _ => {} // half a redraw so far: wait for the rest
                }
            }
        }
        self.wheel(id, false, ups);
        let (restored, seq) = self.put_back(id, &initial, &mut pace, ups).await?;
        let capture = valid.then_some(Capture { rows: history, screen: initial.len(), top, exact, stopped })?;
        Some((capture.refresh(initial, &restored)?, seq))
    }

    /// The probe moved a view someone scrolled up: one notch back, then let it draw.
    async fn undo_probe(&self, id: u32) {
        self.wheel(id, true, 1);
        let _ = self.quiet_page(id, Instant::now() + MAX_PACE * 2).await;
    }

    fn wheel(&self, id: u32, up: bool, notches: usize) {
        let st = self.lock();
        if let (Some(screen), Some(link)) = (st.screens.get(&id), st.link(id)) {
            link.input(id, &screen.wheel(up).repeat(notches));
        }
    }

    fn rows(&self, id: u32) -> Option<Vec<String>> {
        self.lock().screens.get(&id).map(|s| s.screen_rows())
    }

    /// A person pressed a key (or the caller cancelled): stop scrolling (any held key
    /// goes in after we put the view back).
    fn interrupted(&self, id: u32, cancelled: &AtomicBool) -> bool {
        cancelled.load(Ordering::Relaxed) || self.lock().gates.get(&id).is_some_and(|g| g.has_held())
    }

    /// The screen once output has gone quiet.
    async fn settled(&self, id: u32, deadline: Instant, cancelled: &AtomicBool) -> Option<Vec<String>> {
        loop {
            let quiet = {
                let st = self.lock();
                let sync = st.screens.get(&id).is_some_and(|s| s.dec_mode(2026));
                st.last_output.get(&id).is_none_or(|t| t.elapsed() >= SETTLE) && !sync
            };
            if quiet {
                return self.rows(id);
            }
            if Instant::now() >= deadline || self.interrupted(id, cancelled) {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// The screen after the next redraw (new output, then quiet), or as it is
    /// once the step (from `started`, `pace` long) is over with nothing printed.
    /// Says whether the step is over. The pace stretches to 3x the slowest
    /// redraw seen, so a slow app isn't mistaken for one that didn't move.
    async fn next_page(
        &self,
        id: u32,
        started: Instant,
        pace: &mut Duration,
        deadline: Instant,
        stoppable: Option<&AtomicBool>,
    ) -> Option<(Vec<String>, bool, u64)> {
        let seen = self.lock().output_seq.get(&id).copied();
        let mut measured = false;
        loop {
            tokio::time::sleep(Duration::from_millis(5)).await;
            if Instant::now() >= deadline || stoppable.is_some_and(|c| self.interrupted(id, c)) {
                return None;
            }
            let st = self.lock();
            let screen = st.screens.get(&id)?;
            let seq = st.output_seq.get(&id).copied();
            let printed = seq != seen;
            let quiet = st.last_output.get(&id).is_none_or(|t| t.elapsed() >= SETTLE) && !screen.dec_mode(2026);
            if printed && !measured {
                measured = true;
                *pace = (*pace).max(started.elapsed() * 3).min(MAX_PACE);
            }
            let over = started.elapsed() >= *pace;
            if quiet && (printed || over) {
                // Sample the rows and their sequence under the same lock as the quiet check.
                return Some((screen.screen_rows(), over, seq.unwrap_or(0)));
            }
        }
    }

    /// The screen once a whole `MAX_PACE` passed with nothing printed: every
    /// queued wheel step has been drawn.
    async fn quiet_page(&self, id: u32, deadline: Instant) -> Option<(Vec<String>, u64)> {
        loop {
            let mut quiet = MAX_PACE;
            if let (rows, true, seq) = self.next_page(id, Instant::now(), &mut quiet, deadline, None).await? {
                return Some((rows, seq));
            }
        }
    }

    /// Scrolls down until the screen matches where it started. A slow app gets
    /// as long as its `steps` queued wheel steps take at its pace.
    async fn put_back(
        &self,
        id: u32,
        initial: &[String],
        pace: &mut Duration,
        steps: usize,
    ) -> Option<(Vec<String>, u64)> {
        let deadline = Instant::now() + RESTORE_MAX.max(*pace * steps as u32 + MAX_PACE);
        loop {
            let (rows, over, _) = self.next_page(id, Instant::now(), pace, deadline, None).await?;
            if similar(&rows, initial) {
                // A slow app may still have wheel events queued: believe it once
                // a whole second passed with nothing printed.
                match self.quiet_page(id, deadline).await {
                    Some((rows, seq)) if similar(&rows, initial) => return Some((rows, seq)),
                    Some(_) => continue,
                    None => return None,
                }
            }
            if over {
                self.wheel(id, false, (initial.len() / 2).max(1));
            }
        }
    }
}

/// Rows as text: trailing space trimmed, trailing blank rows dropped.
pub fn text(rows: &[String]) -> String {
    let mut lines: Vec<&str> = rows.iter().map(|r| r.trim_end()).collect();
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    //! Full-screen history reconstruction regression tests.
    use super::*;

    const W: usize = 20;

    fn page(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|l| format!("{l:<W$}")).collect()
    }

    fn ids(rows: &[String]) -> Vec<String> {
        identities(rows)
    }

    #[test]
    fn similar_screens_tolerate_a_small_changing_region() {
        let initial = page(&["line 1", "line 2", "worked for 2s", "prompt"]);
        assert!(similar(&initial, &page(&["line 1", "line 2", "worked for 3s", "prompt"])));
        assert!(!similar(&initial, &page(&["older", "line 1", "line 2", "prompt"])));
    }

    #[test]
    fn a_scroll_up_adds_only_the_new_rows() {
        let previous = page(&["line 3", "line 4", "line 5", "status"]);
        let next = page(&["line 1", "line 2", "line 3", "line 4"]);
        let mut history = previous.clone();
        assert_eq!(merge_up(&mut history, &previous, &next), Merge::Advanced(2));
        assert_eq!(ids(&history), ["line 1", "line 2", "line 3", "line 4", "line 5", "status"]);
    }

    #[test]
    fn a_sticky_header_is_not_repeated() {
        let previous = page(&["sticky", "line 4", "line 5", "line 6", "line 7"]);
        let next = page(&["sticky", "line 2", "line 3", "line 4", "line 5"]);
        let mut history = previous.clone();
        assert_eq!(merge_up(&mut history, &previous, &next), Merge::Advanced(2));
        assert_eq!(ids(&history), ["sticky", "line 2", "line 3", "line 4", "line 5", "line 6", "line 7"]);
    }

    #[test]
    fn text_a_pinned_header_hid_comes_back_on_the_next_page() {
        let pages = [
            page(&["line 4", "line 5", "line 6", "line 7", "line 8"]),
            page(&["pinned", "line 3", "line 4", "line 5", "line 6"]),
            page(&["pinned", "line 1", "line 2", "line 3", "line 4"]),
            page(&["title", "line 0", "line 1", "line 2", "line 3"]),
        ];
        let mut history = pages[0].clone();
        for pair in pages.windows(2) {
            assert!(matches!(merge_up(&mut history, &pair[0], &pair[1]), Merge::Advanced(_)));
        }
        let want = ["title", "line 0", "line 1", "line 2", "line 3", "line 4", "line 5", "line 6", "line 7", "line 8"];
        assert_eq!(ids(&history), want);
    }

    #[test]
    fn repeated_continuation_rows_survive_scrolling() {
        let rows: Vec<String> = (1..=18)
            .flat_map(|n| [format!("line {n:03} begins"), "same continuation".into(), "same ending".into()])
            .map(|l| format!("{l:<W$}"))
            .collect();
        for shift in [3, 15] {
            for offset in 0..3 {
                let previous = rows[offset + shift..offset + shift + 36].to_vec();
                let next = rows[offset..offset + 36].to_vec();
                let mut history = previous.clone();
                assert_eq!(
                    merge_up(&mut history, &previous, &next),
                    Merge::Advanced(shift),
                    "shift {shift} offset {offset}"
                );
                assert_eq!(&history[..shift], &next[..shift]);
                assert_eq!(&history[shift..], &previous[..]);
            }
        }
    }

    /// Ten transcript rows with an optional scrollbar in the last column (thumb
    /// on rows 3..6), then a prompt and a status row.
    fn transcript(first: usize, scrollbar: bool) -> Vec<String> {
        let mut rows: Vec<String> = (0..10)
            .map(|i| {
                let edge = match (scrollbar, (3..6).contains(&i)) {
                    (false, _) => ' ',
                    (true, true) => '┃',
                    (true, false) => TRACK,
                };
                format!("{:<19}{edge}", format!("line {}", first + i))
            })
            .collect();
        rows.extend(page(&["prompt", "status"]));
        rows
    }

    fn set_edge(row: &mut String, at: usize, c: char) {
        *row = row.chars().enumerate().map(|(i, x)| if i == at { c } else { x }).collect();
    }

    #[test]
    fn an_appearing_scrollbar_is_ignored_and_rows_are_kept_as_they_were() {
        let initial = transcript(10, false);
        let scrolled = transcript(7, true);
        let mut history = initial.clone();
        assert_eq!(merge_up(&mut history, &initial, &scrolled), Merge::Advanced(3));
        assert_eq!(&history[..3], &scrolled[..3]);
        assert_eq!(&history[3..], &initial[..]);
        assert!(similar(&initial, &transcript(10, true)));
        assert!(!similar(&initial, &scrolled));

        // The thumb moves on the next page: still aligned.
        let mut older = transcript(4, true);
        for row in &mut older[..10] {
            let swapped = if row.ends_with(TRACK) { '█' } else { TRACK };
            set_edge(row, 19, swapped);
        }
        assert_eq!(merge_up(&mut history, &scrolled, &older), Merge::Advanced(3));
        assert_eq!(&history[..3], &older[..3]);
    }

    #[test]
    fn a_scrollbar_broken_by_an_overlay_row_is_still_ignored() {
        let mut initial = transcript(10, true);
        set_edge(&mut initial[6], 19, ' ');
        assert_eq!(ids(&initial)[8], "line 18");
    }

    /// Blank rows with a scrollbar whose 3-row thumb starts at `thumb`, then a status row.
    fn blank_with_thumb(thumb: usize) -> Vec<String> {
        let mut rows: Vec<String> = (0..8)
            .map(|i| format!("{:<19}{}", "", if (thumb..thumb + 3).contains(&i) { '┃' } else { TRACK }))
            .collect();
        rows.extend(page(&["status"]));
        rows
    }

    #[test]
    fn a_boxed_header_is_not_scrollbar_track_but_track_above_the_thumb_is() {
        let boxed: Vec<String> = [("┌──", '┐'), ("│ Header", '│'), ("└──", '┘')]
            .into_iter()
            .map(|(text, edge)| format!("{text:<19}{edge}"))
            .chain(blank_with_thumb(0))
            .collect();
        assert!(!scrolled_down(&boxed));
        assert!(scrolled_down(&blank_with_thumb(4)));
    }

    #[test]
    fn inside_a_picture_only_the_thumb_tells_two_views_apart() {
        assert!(similar(&blank_with_thumb(4), &blank_with_thumb(4)));
        assert!(!similar(&blank_with_thumb(4), &blank_with_thumb(2)));
    }

    #[test]
    fn a_retained_anchor_still_matches_after_the_thumb_moves() {
        let initial = transcript(10, true);
        let mut scrolled = transcript(7, true);
        let mut older = transcript(4, true);
        for row in &mut scrolled[..3] {
            *row = format!("{:<19}{TRACK}", "repeated");
        }
        for row in &mut older[3..6] {
            *row = format!("{:<19}┃", "repeated");
        }
        let mut history = initial.clone();
        assert_eq!(merge_up(&mut history, &initial, &scrolled), Merge::Advanced(3));
        assert_eq!(merge_up(&mut history, &scrolled, &older), Merge::Advanced(3));
        assert_eq!(&history[..6], &older[..6]);
        assert_eq!(&history[6..], &initial[..]);
    }

    #[test]
    fn scrollbar_handling_never_hides_real_text_or_aligns_unrelated_pages() {
        let initial = transcript(10, false);
        let mut changed = transcript(10, true);
        for row in &mut changed[..10] {
            set_edge(row, 18, 'x');
        }
        assert!(!similar(&initial, &changed));
        let mut history = initial.clone();
        assert_eq!(merge_up(&mut history, &initial, &changed), Merge::Unaligned);
        assert_eq!(history, initial);

        let mut real_edge = initial.clone();
        for row in &mut real_edge[..10] {
            set_edge(row, 19, 'x');
        }
        assert!(!similar(&real_edge, &transcript(10, true)));

        // A box border is not a scrollbar: no thumb.
        let boxed = vec!["one   │".to_string(), "two   │".into(), "three │".into(), "four  │".into()];
        assert_eq!(ids(&boxed), ["one   │", "two   │", "three │", "four  │"]);
    }

    #[test]
    fn unchanged_and_unaligned_pages_leave_history_alone() {
        let previous = page(&["line 1", "line 2", "line 3"]);
        let mut history = previous.clone();
        assert_eq!(merge_up(&mut history, &previous, &previous), Merge::Unchanged);
        assert_eq!(merge_up(&mut history, &previous, &page(&["other a", "other b", "other c"])), Merge::Unaligned);
        assert_eq!(history, previous);
    }

    #[test]
    fn at_the_top_a_changing_status_row_still_counts_as_unchanged() {
        let previous = page(&["line 1", "line 2", "line 3", "line 4", "wheels=3"]);
        let next = page(&["line 1", "line 2", "line 3", "line 4", "wheels=6"]);
        let mut history = previous.clone();
        assert_eq!(merge_up(&mut history, &previous, &next), Merge::Unchanged);
        assert_eq!(history, previous);
    }

    #[test]
    fn competing_unique_anchors_do_not_prove_a_distance() {
        let previous = page(&["U1", "U2", "U3", "c", "d"]);
        let mut history = previous.clone();
        assert_eq!(merge_up(&mut history, &previous, &page(&["a", "b", "U2", "U3", "U1"])), Merge::Unaligned);
        assert_eq!(history, previous);
    }

    #[test]
    fn a_picture_taller_than_the_screen_is_scrolled_past() {
        // An inline image shows as blank rows. Ten of them, on an 8-row transcript.
        let mut all: Vec<String> = (1..=6).map(|n| format!("line {n}")).collect();
        all.extend((0..10).map(|_| String::new()));
        all.extend((7..=12).map(|n| format!("line {n}")));
        let view = |top: usize| {
            let mut rows: Vec<String> = all[top..top + 8].iter().map(|l| format!("{l:<W$}")).collect();
            rows.extend(page(&["prompt", "status"]));
            rows
        };
        let bottom = all.len() - 8;
        // Apps scroll a few rows per step, or more when the wheel speeds up.
        for step in 1..8 {
            let mut history = view(bottom);
            let mut previous = history.clone();
            for top in (0..bottom).rev().step_by(step).chain([0]) {
                let next = view(top);
                let merge = merge_up(&mut history, &previous, &next);
                assert!(
                    matches!(merge, Merge::Advanced(_) | Merge::Gap(_) | Merge::Unchanged),
                    "step {step}, at row {top}: {merge:?}"
                );
                previous = next;
            }
            let text: Vec<String> = ids(&history).into_iter().filter(|l| l.starts_with("line")).collect();
            assert_eq!(text, (1..=12).map(|n| format!("line {n}")).collect::<Vec<_>>(), "step {step}");
        }
    }

    #[test]
    fn a_pinned_header_giving_way_to_text_above_a_picture_keeps_that_text() {
        let previous = page(&["pinned", "", "", "", "", "status"]);
        let next = page(&["line 1", "line 2", "", "", "", "status"]);
        let mut history = previous.clone();
        history.extend(page(&["line 9"]));
        assert!(matches!(merge_up(&mut history, &previous, &next), Merge::Gap(Some(_))));
        let text: Vec<String> = ids(&history).into_iter().filter(|l| !l.is_empty()).collect();
        assert_eq!(text, ["line 1", "line 2", "status", "line 9"]);
    }

    #[test]
    fn a_pinned_row_vanishing_at_the_top_is_the_top_not_a_picture() {
        let previous = page(&["pinned prompt", "title", "line 1", "line 2", "line 3", "status"]);
        let next = page(&["", "title", "line 1", "line 2", "line 3", "status"]);
        let mut history = previous.clone();
        assert_eq!(merge_up(&mut history, &previous, &next), Merge::Unchanged);
    }

    #[test]
    fn repeated_rows_alone_do_not_prove_a_distance() {
        let previous = page(&["a", "b", "a", "b", "a", "b"]);
        let mut history = previous.clone();
        assert_eq!(merge_up(&mut history, &previous, &page(&["b", "a", "b", "a", "b", "a"])), Merge::Unaligned);
        assert_eq!(history, previous);
    }

    #[test]
    fn stitch_guard_clears_stitching_and_busy_gate_on_drop() {
        let dir = crate::test_tmp().join(format!("hc-stitch-guard-{}", crate::platform::random_hex()));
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
            st.gates.entry(1).or_default().set_busy(true);
            st.stitching.insert(1);
            assert!(st.gates.get_mut(&1).unwrap().viewer(b"held", true).is_empty());
        }
        {
            let _guard = StitchGuard { core: Arc::clone(&core), id: 1, disarmed: false };
        }
        let mut st = core.lock();
        assert!(!st.stitching.contains(&1), "cancelled stitch must clear st.stitching");
        assert_eq!(st.gates.entry(1).or_default().viewer(b"ok", true), b"ok");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cache_capture_skips_stale_sequence() {
        let dir = crate::test_tmp().join(format!("hc-stitch-cache-{}", crate::platform::random_hex()));
        let paths = crate::paths::Paths {
            socket: dir.join("core.sock"),
            holder_socket: dir.join("holder.sock"),
            state: dir.join("state"),
            config: dir.join("config.toml"),
        };
        paths.create_dirs().unwrap();
        let core = Core::start(paths, crate::api::CoreInfo { id: "0".repeat(32), name: "test".into() }).unwrap();
        let mut st = core.lock();
        st.output_seq.insert(1, 5);
        // Output advanced to 5 after capture took seq 4: must not cache stale text.
        cache_capture(
            &mut st,
            1,
            4,
            Capture { rows: vec!["old".into()], screen: 1, top: true, exact: 1, stopped: None },
        );
        assert!(!st.stitched.contains_key(&1));
        // Matching seq 5 caches cleanly.
        cache_capture(
            &mut st,
            1,
            5,
            Capture { rows: vec!["cur".into()], screen: 1, top: true, exact: 1, stopped: None },
        );
        assert_eq!(st.stitched.get(&1).map(|(seq, _)| *seq), Some(5));
        drop(st);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
