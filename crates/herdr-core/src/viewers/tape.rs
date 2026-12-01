//! A live terminal's output position, and the recent output a viewer can
//! resume from without a repaint.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// A point in a terminal's output: viewers learn it from POSITION frames.
#[derive(Serialize, Deserialize, JsonSchema, Clone, Copy, Debug, PartialEq)]
pub struct Position {
    /// Names one screen's output: it changes when the core or the program restarts.
    pub epoch: u64,
    /// Bytes of output (what viewers receive) since the epoch began.
    pub offset: u64,
}

impl Position {
    pub fn read(frame: &[u8]) -> Option<Position> {
        let frame: &[u8; 16] = frame.try_into().ok()?;
        let word = |at: usize| u64::from_le_bytes(frame[at..at + 8].try_into().unwrap());
        Some(Position { epoch: word(0), offset: word(8) })
    }

    pub fn frame(&self) -> [u8; 16] {
        let mut payload = [0; 16];
        payload[..8].copy_from_slice(&self.epoch.to_le_bytes());
        payload[8..].copy_from_slice(&self.offset.to_le_bytes());
        payload
    }
}

/// How a reattach with `since` began.
#[derive(Serialize, JsonSchema, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Resume {
    /// The output since that position, byte for byte: nothing lost or repeated.
    Exact,
    /// A paint: the output since that position is still held, but the screen
    /// changed in a way its bytes don't carry (a resize, or a read scrolling it).
    Repaint,
    /// A paint: that position is from another epoch, ahead of the output, or
    /// older than what is kept. Output written in between is lost.
    Gap,
}

pub struct Tape {
    epoch: u64,
    end: u64,
    /// The latest output, ending at `end`.
    recent: VecDeque<u8>,
    keep: usize,
    /// The latest offset where viewers got a paint instead of the output.
    barrier: u64,
}

impl Tape {
    pub fn new(keep: usize) -> Tape {
        let mut epoch = [0; 8];
        crate::platform::random_bytes(&mut epoch);
        // 53 bits: a JSON number survives every client, JavaScript's included.
        Tape { epoch: u64::from_le_bytes(epoch) >> 11, end: 0, recent: VecDeque::new(), keep, barrier: 0 }
    }

    pub fn position(&self) -> Position {
        Position { epoch: self.epoch, offset: self.end }
    }

    pub fn record(&mut self, out: &[u8]) {
        self.end += out.len() as u64;
        let tail = &out[out.len().saturating_sub(self.keep)..];
        let over = (self.recent.len() + tail.len()).saturating_sub(self.keep);
        self.recent.drain(..over);
        self.recent.extend(tail);
    }

    /// The bytes so far don't reproduce the screen from here on (a resize, a
    /// read scrolling it). A position at this offset is after the change:
    /// whoever reached it by bytes alone has what a live viewer would show.
    pub fn barrier(&mut self) {
        self.barrier = self.end;
    }

    /// What a viewer that left at `since` gets: the bytes it missed, or why not.
    pub fn resume(&self, since: Position) -> Result<Vec<u8>, Resume> {
        let start = self.end - self.recent.len() as u64;
        if since.epoch != self.epoch || since.offset > self.end || since.offset < start {
            return Err(Resume::Gap);
        }
        if since.offset < self.barrier {
            return Err(Resume::Repaint);
        }
        Ok(self.recent.range((since.offset - start) as usize..).copied().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_position_resumes_exactly_while_its_bytes_are_kept_and_the_screen_kept_its_shape() {
        let mut tape = Tape::new(8);
        tape.record(b"abc");
        let at = tape.position();
        assert_eq!(tape.resume(at), Ok(vec![]), "nothing since: exact, empty");
        tape.record(b"defgh");
        assert_eq!(tape.resume(at), Ok(b"defgh".to_vec()));
        tape.record(b"ijkl");
        assert_eq!(tape.resume(at), Err(Resume::Gap), "past the window");
        assert_eq!(tape.resume(Position { offset: 4, ..at }), Ok(b"efghijkl".to_vec()));
        assert_eq!(tape.resume(Position { offset: 13, ..at }), Err(Resume::Gap), "ahead of the output");
        assert_eq!(tape.resume(Position { epoch: at.epoch ^ 1, ..at }), Err(Resume::Gap));
        assert_eq!(Tape::new(8).resume(Position { offset: 0, ..at }), Err(Resume::Gap), "another epoch");
        tape.record(&[b'k'; 20]);
        assert_eq!(tape.resume(Position { offset: 24, ..at }), Ok(vec![b'k'; 8]), "one write past the window");
    }

    #[test]
    fn a_barrier_after_a_position_turns_its_resume_into_a_repaint() {
        let mut tape = Tape::new(64);
        tape.record(b"before");
        let before = tape.position();
        tape.barrier();
        assert_eq!(tape.resume(before), Ok(vec![]), "a position at the barrier is after it");
        tape.record(b"after");
        assert_eq!(tape.resume(before), Ok(b"after".to_vec()));
        assert_eq!(tape.resume(Position { offset: 2, ..before }), Err(Resume::Repaint));
        tape.barrier();
        assert_eq!(tape.resume(before), Err(Resume::Repaint));
        assert_eq!(tape.resume(tape.position()), Ok(vec![]));
    }
}
