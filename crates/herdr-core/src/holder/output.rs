//! One holder connection's output, independent of its socket.

use crate::holder_proto as proto;
use std::collections::{HashMap, VecDeque};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

pub(super) const TURN: usize = 8 * 1024;
const HIGH: usize = 64 * 1024;
const LOW: usize = 32 * 1024;
const METADATA: usize = 64 * 1024;
const HEADER: usize = 9;

enum Item {
    Output(VecDeque<u8>),
    Response { frame: Vec<u8>, cost: usize },
}

#[derive(Clone, Copy)]
pub(super) struct Ticket {
    id: u32,
    serial: u64,
}

pub(super) enum Write {
    Startup(Vec<u8>),
    Output { ticket: Ticket, frame: Vec<u8> },
    Response { ticket: Ticket, frame: Vec<u8>, cost: usize },
    Bye(Vec<u8>),
}

impl Write {
    pub(super) fn frame(&self) -> &[u8] {
        match self {
            Self::Startup(frame) | Self::Output { frame, .. } | Self::Response { frame, .. } | Self::Bye(frame) => {
                frame
            }
        }
    }
}

struct Lane {
    serial: u64,
    items: VecDeque<Item>,
    /// Includes the selected output until the write completes.
    bytes: usize,
}

#[derive(PartialEq, Eq)]
enum Phase {
    Live,
    Sealed,
    Finishing,
    Finished,
    Aborted,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Abort {
    Deferred,
    Finished,
    Aborted,
}

struct State {
    phase: Phase,
    startup: Vec<u8>,
    lanes: HashMap<u32, Lane>,
    next_serial: u64,
    ready: VecDeque<u32>,
    metadata: usize,
}

impl State {
    /// Empty lanes can remain through an in-flight write. Only lanes with
    /// pending items are in the ready ring, and each appears there once.
    fn enqueue(&mut self, id: u32) -> &mut Lane {
        let lane = self.lanes.entry(id).or_insert_with(|| {
            self.next_serial += 1;
            Lane { serial: self.next_serial, items: VecDeque::new(), bytes: 0 }
        });
        if lane.items.is_empty() {
            self.ready.push_back(id);
        }
        lane
    }

    fn backpressured(&self, ticket: Ticket) -> bool {
        self.phase == Phase::Live
            && self.lanes.get(&ticket.id).is_some_and(|lane| lane.serial == ticket.serial && lane.bytes > LOW)
    }
}

pub(super) struct OutputQueue {
    state: Mutex<State>,
    ready: Condvar,
    changed: Condvar,
}

impl OutputQueue {
    pub(super) fn new(startup: Vec<u8>) -> Self {
        Self {
            state: Mutex::new(State {
                phase: Phase::Live,
                startup,
                lanes: HashMap::new(),
                next_serial: 0,
                ready: VecDeque::new(),
                metadata: 0,
            }),
            ready: Condvar::new(),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(super) fn push_output(&self, id: u32, bytes: &[u8]) -> Option<Ticket> {
        debug_assert!(!bytes.is_empty() && bytes.len() <= TURN);
        let mut state = self.lock();
        if state.phase != Phase::Live {
            return None;
        }
        let lane = state.enqueue(id);
        match lane.items.back_mut() {
            Some(Item::Output(pending)) => pending.extend(bytes),
            _ => lane.items.push_back(Item::Output(bytes.iter().copied().collect())),
        }
        lane.bytes += bytes.len();
        // Each terminal has one producer. At most one read crosses the high watermark.
        let pause = (lane.bytes > HIGH).then_some(Ticket { id, serial: lane.serial });
        self.ready.notify_one();
        pause
    }

    /// False means the connection exceeded its response budget.
    pub(super) fn respond(&self, id: u32, frame: Vec<u8>) -> bool {
        let cost = frame.len();
        self.push_response(id, frame, cost)
    }

    pub(super) fn exited(&self, id: u32, frame: Vec<u8>) {
        // One reserved exit marker per terminal.
        self.push_response(id, frame, 0);
    }

    fn push_response(&self, id: u32, frame: Vec<u8>, cost: usize) -> bool {
        let mut state = self.lock();
        if state.phase != Phase::Live {
            return true;
        }
        if state.metadata + cost > METADATA {
            return false;
        }
        state.metadata += cost;
        state.enqueue(id).items.push_back(Item::Response { frame, cost });
        self.ready.notify_one();
        true
    }

    pub(super) fn wait_to_resume(&self, ticket: Ticket) {
        drop(self.changed.wait_while(self.lock(), |state| state.backpressured(ticket)));
    }

    pub(super) fn retire(&self, id: u32) {
        let mut state = self.lock();
        if let Some(lane) = state.lanes.remove(&id) {
            if !lane.items.is_empty() {
                state.ready.retain(|ready| *ready != id);
            }
            state.metadata -= lane
                .items
                .iter()
                .filter_map(|item| match item {
                    Item::Response { cost, .. } => Some(*cost),
                    Item::Output(_) => None,
                })
                .sum::<usize>();
            self.changed.notify_all();
        }
    }

    /// Selects only one write. The caller finishes it before selecting again.
    pub(super) fn next(&self) -> Option<Write> {
        let mut state = self
            .ready
            .wait_while(self.lock(), |state| {
                state.phase == Phase::Live && state.startup.is_empty() && state.ready.is_empty()
            })
            .unwrap_or_else(|p| p.into_inner());
        if matches!(state.phase, Phase::Aborted | Phase::Finishing | Phase::Finished) {
            return None;
        }
        if !state.startup.is_empty() {
            return Some(Write::Startup(std::mem::take(&mut state.startup)));
        }
        let Some(id) = state.ready.pop_front() else {
            state.phase = Phase::Finishing;
            return Some(Write::Bye(proto::frame(proto::BYE, 0, &[])));
        };
        let lane = state.lanes.get_mut(&id).expect("ready lane");
        let ticket = Ticket { id, serial: lane.serial };
        let write = match lane.items.front_mut().expect("ready item") {
            Item::Output(pending) => {
                let len = pending.len().min(TURN);
                let mut frame = Vec::with_capacity(HEADER + len);
                frame.push(proto::OUTPUT);
                frame.extend_from_slice(&id.to_le_bytes());
                frame.extend_from_slice(&(len as u32).to_le_bytes());
                let (head, tail) = pending.as_slices();
                let split = head.len().min(len);
                frame.extend_from_slice(&head[..split]);
                frame.extend_from_slice(&tail[..len - split]);
                drop(pending.drain(..len));
                if pending.is_empty() {
                    lane.items.pop_front();
                }
                Write::Output { ticket, frame }
            }
            Item::Response { .. } => {
                let Some(Item::Response { frame, cost }) = lane.items.pop_front() else { unreachable!() };
                Write::Response { ticket, frame, cost }
            }
        };
        if !lane.items.is_empty() {
            state.ready.push_back(id);
        }
        Some(write)
    }

    pub(super) fn complete(&self, write: Write) {
        let mut state = self.lock();
        if state.phase == Phase::Aborted {
            return;
        }
        let (ticket, bytes) = match write {
            Write::Output { ticket, frame } => (ticket, frame.len() - HEADER),
            Write::Response { ticket, cost, .. } => {
                state.metadata -= cost;
                (ticket, 0)
            }
            Write::Startup(_) => return,
            Write::Bye(_) => {
                state.phase = Phase::Finished;
                self.changed.notify_all();
                return;
            }
        };
        if let Some(lane) = state.lanes.get_mut(&ticket.id).filter(|lane| lane.serial == ticket.serial) {
            let before = lane.bytes;
            lane.bytes -= bytes;
            if before > LOW && lane.bytes <= LOW {
                self.changed.notify_all();
            }
            if lane.items.is_empty() {
                state.lanes.remove(&ticket.id);
            }
        }
    }

    pub(super) fn seal(&self) {
        let mut state = self.lock();
        if state.phase == Phase::Live {
            state.phase = Phase::Sealed;
            self.ready.notify_one();
            self.changed.notify_all();
        }
    }

    /// The takeover decision and the selection of BYE both hold the queue lock.
    pub(super) fn abort(&self, defer_finishing: bool) -> Abort {
        let mut state = self.lock();
        match state.phase {
            Phase::Finished => return Abort::Finished,
            Phase::Finishing if defer_finishing => return Abort::Deferred,
            _ => {}
        }
        state.phase = Phase::Aborted;
        state.startup = Vec::new();
        state.lanes.clear();
        state.ready.clear();
        state.metadata = 0;
        self.ready.notify_one();
        self.changed.notify_all();
        Abort::Aborted
    }

    pub(super) fn wait_for_bye(&self, timeout: Duration) -> bool {
        let (state, _) = self
            .changed
            .wait_timeout_while(self.lock(), timeout, |state| matches!(state.phase, Phase::Sealed | Phase::Finishing))
            .unwrap_or_else(|p| p.into_inner());
        state.phase == Phase::Finished
    }

    pub(super) fn wait_for_bye_result(&self) -> bool {
        let state = self
            .changed
            .wait_while(self.lock(), |state| state.phase == Phase::Finishing)
            .unwrap_or_else(|p| p.into_inner());
        state.phase == Phase::Finished
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn next(queue: &OutputQueue) -> Write {
        queue.next().expect("pending write")
    }

    fn output(queue: &OutputQueue, id: u32, bytes: &[u8]) -> Option<Ticket> {
        queue.push_output(id, bytes)
    }

    #[test]
    fn ready_terminals_get_byte_bounded_turns_in_order() {
        let queue = OutputQueue::new(vec![]);
        let streams: Vec<_> = [3, 19, 71]
            .into_iter()
            .map(|n| (0..5 * TURN + n).map(|i| (i % (251 - n)) as u8).collect::<Vec<_>>())
            .collect();
        for (id, stream) in streams.iter().enumerate() {
            for read in stream.chunks(TURN / (id + 1) - 1) {
                output(&queue, id as u32, read);
            }
        }
        let write = next(&queue);
        assert!(matches!(&write, Write::Output { ticket, frame } if ticket.id == 0 && frame.len() == HEADER + TURN));
        output(&queue, 3, b"e");
        let suffix = b"new output";
        output(&queue, 0, suffix);
        let mut got = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
        queue.seal();
        assert!(output(&queue, 4, b"late").is_none());
        let mut write = write;
        let mut order = Vec::new();
        while let Write::Output { ticket, frame } = &write {
            let (kind, id, bytes) = proto::read(&mut frame.as_slice()).unwrap().unwrap();
            assert_eq!((kind, id), (proto::OUTPUT, ticket.id));
            assert!(bytes.len() <= TURN);
            order.push(ticket.id);
            got[ticket.id as usize].extend(bytes);
            queue.complete(write);
            write = next(&queue);
        }
        assert!(matches!(write, Write::Bye(_)));
        assert_eq!(&order[..5], &[0, 1, 2, 0, 3]);
        for (id, stream) in streams.iter().enumerate() {
            assert!(got[id].starts_with(stream));
            assert_eq!(&got[id][stream.len()..], if id == 0 { suffix.as_slice() } else { &[] });
        }
        assert_eq!(got[3], b"e");
    }

    #[test]
    fn in_flight_bytes_hold_only_their_own_producer_until_low_watermark() {
        let queue = Arc::new(OutputQueue::new(vec![]));
        let data = vec![b'x'; TURN];
        output(&queue, 1, &data);
        let mut write = next(&queue);
        for _ in 1..HIGH / TURN {
            assert!(output(&queue, 1, &data).is_none());
        }
        let ticket = output(&queue, 1, &data).expect("in-flight bytes count");
        assert!(output(&queue, 2, b"echo").is_none());
        let (done, waiting) = std::sync::mpsc::channel();
        let producer = queue.clone();
        let waiter = std::thread::spawn(move || {
            producer.wait_to_resume(ticket);
            done.send(()).unwrap();
        });
        for left in (LOW / TURN..HIGH / TURN + 1).rev() {
            let state = queue.lock();
            assert_eq!(state.lanes[&1].bytes, (left + 1) * TURN);
            assert_eq!(state.ready.iter().filter(|id| **id == 1).count(), 1);
            assert!(state.backpressured(ticket));
            drop(state);
            queue.complete(write);
            write = next(&queue);
            if matches!(&write, Write::Output { ticket, .. } if ticket.id == 2) {
                queue.complete(write);
                write = next(&queue);
            }
        }
        waiting.recv_timeout(Duration::from_secs(2)).unwrap();
        waiter.join().unwrap();
    }

    #[test]
    fn startup_and_exit_are_ordered_and_bye_is_final() {
        let queue = OutputQueue::new(b"welcome, all tails".to_vec());
        queue.respond(1, proto::json_frame(proto::SPAWNED, 1, &proto::Spawned { pid: 11 }));
        output(&queue, 1, b"one");
        queue.respond(1, proto::json_frame(proto::FOREGROUND_IS, 1, &proto::Foreground { pgid: 11 }));
        output(&queue, 1, b"two");
        queue.exited(1, proto::json_frame(proto::EXITED, 1, &proto::Exit { code: Some(0), signal: None }));
        output(&queue, 2, b"other");
        let startup = next(&queue);
        assert!(matches!(&startup, Write::Startup(bytes) if bytes == b"welcome, all tails"));
        queue.seal();
        queue.complete(startup);
        let mut kinds = Vec::new();
        loop {
            let write = next(&queue);
            kinds.push(write.frame()[0]);
            let bye = matches!(write, Write::Bye(_));
            queue.complete(write);
            if bye {
                break;
            }
        }
        assert_eq!(
            kinds,
            [
                proto::SPAWNED,
                proto::OUTPUT,
                proto::OUTPUT,
                proto::FOREGROUND_IS,
                proto::OUTPUT,
                proto::EXITED,
                proto::BYE
            ]
        );
        assert!(queue.next().is_none());
        assert_eq!(queue.abort(false), Abort::Finished);
    }

    #[cfg(unix)]
    #[test]
    fn takeover_preserves_a_bye_written_before_completion() {
        use std::io::Write as _;
        let queue = OutputQueue::new(vec![]);
        let (mut writer, mut peer) = crate::platform::Stream::pair().unwrap();
        queue.seal();
        let bye = next(&queue);
        writer.write_all(bye.frame()).unwrap();
        assert!(matches!(proto::read(&mut peer).unwrap(), Some((proto::BYE, 0, _))));

        assert_eq!(queue.abort(true), Abort::Deferred);
        std::thread::scope(|scope| {
            let takeover = scope.spawn(|| queue.wait_for_bye_result());
            queue.complete(bye);
            assert!(takeover.join().unwrap());
        });
    }

    #[cfg(unix)]
    #[test]
    fn takeover_reports_crash_if_shutdown_prevents_the_final_write() {
        use std::io::Write as _;
        let queue = OutputQueue::new(vec![]);
        let (mut writer, _peer) = crate::platform::Stream::pair().unwrap();
        queue.seal();
        let bye = next(&queue);

        assert_eq!(queue.abort(true), Abort::Deferred);
        std::thread::scope(|scope| {
            let takeover = scope.spawn(|| queue.wait_for_bye_result());
            writer.shutdown(std::net::Shutdown::Both).unwrap();
            assert!(writer.write_all(bye.frame()).is_err());
            assert_eq!(queue.abort(false), Abort::Aborted);
            assert!(!takeover.join().unwrap());
        });
    }

    #[test]
    fn aborting_a_final_write_keeps_late_completion_from_reporting_handover() {
        let queue = OutputQueue::new(vec![]);
        queue.seal();
        let bye = next(&queue);
        assert!(matches!(bye, Write::Bye(_)));

        assert_eq!(queue.abort(false), Abort::Aborted);
        queue.complete(bye);
        assert!(!queue.wait_for_bye_result());
        assert_eq!(queue.abort(true), Abort::Aborted);
    }

    #[test]
    fn seal_abort_and_retire_free_waiters_and_retired_writes_do_not_charge_reused_ids() {
        for end in [
            OutputQueue::seal,
            |q: &OutputQueue| {
                q.abort(false);
            },
            |q: &OutputQueue| q.retire(7),
        ] {
            let queue = Arc::new(OutputQueue::new(vec![]));
            let mut ticket = None;
            for _ in 0..=HIGH / TURN {
                ticket = output(&queue, 7, &[0; TURN]);
            }
            let old = next(&queue);
            let (done, waiting) = std::sync::mpsc::channel();
            let producer = queue.clone();
            let waiter = std::thread::spawn(move || {
                producer.wait_to_resume(ticket.unwrap());
                done.send(()).unwrap();
            });
            end(&queue);
            output(&queue, 7, b"new");
            let reused = queue.lock().lanes.get(&7).map(|lane| (lane.serial, lane.bytes));
            queue.complete(old);
            if let Some((serial, 3)) = reused {
                let state = queue.lock();
                assert_eq!(state.lanes[&7].serial, serial);
                assert_eq!(state.lanes[&7].bytes, 3);
            }
            waiting.recv_timeout(Duration::from_secs(2)).unwrap();
            waiter.join().unwrap();
        }
    }

    #[test]
    fn response_budget_includes_in_flight_metadata_and_reserves_exit() {
        let queue = OutputQueue::new(vec![]);
        assert!(queue.respond(1, proto::frame(proto::SPAWN_FAILED, 1, &vec![0; METADATA - HEADER])));
        let write = next(&queue);
        queue.exited(2, proto::json_frame(proto::EXITED, 2, &proto::Exit { code: Some(0), signal: None }));
        let foreground = || proto::json_frame(proto::FOREGROUND_IS, 3, &proto::Foreground { pgid: 0 });
        assert!(!queue.respond(3, foreground()));
        queue.complete(write);
        assert_eq!(next(&queue).frame()[0], proto::EXITED);
        assert!(queue.respond(3, foreground()));
    }
}
