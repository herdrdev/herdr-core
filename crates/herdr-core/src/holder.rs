//! The holder: owns every PTY, is every program's parent, always reads output.
//! Spawn, pump, resize, signal, reap. No parsing, no policy. It keeps a ~1 MB
//! tail per terminal so a core that crashed can rebuild screens, and restarts
//! a crashed core itself.

mod output;

use self::output::{Abort, OutputQueue, TURN};
use crate::holder_proto::{self as proto, Exit, Goodbye, HeldTerminal};
use crate::paths::Paths;
use crate::platform::{self, Process, Pty, Stream};
use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const TAIL_BYTES: usize = 1 << 20;
const EXIT_DRAIN: Duration = Duration::from_millis(200);
const BYE_DEADLINE: Duration = Duration::from_secs(5);
/// How long programs get to stop when their terminal goes to sleep.
const FREEZE_WAIT: Duration = Duration::from_secs(2);

struct Term {
    serial: u64,
    pid: u32,
    pty: Arc<Pty>,
    /// Input goes through its own thread: a program that stops reading blocks only itself.
    input: std::sync::mpsc::Sender<Vec<u8>>,
    cols: u16,
    rows: u16,
    tail: VecDeque<u8>,
    raw_offset: u64,
    saved_offset: u64,
    exit: Option<Exit>,
    reader_done: bool,
    /// Since when its output could drain; None while its reader waits for a
    /// core that fell behind. An exit waits for its output from then on.
    drains_since: Option<Instant>,
    /// Its programs are stopped until something wakes them.
    asleep: bool,
}

impl Term {
    /// Nobody can wake it any more: jobs it leaves behind must not stay stopped.
    fn leave_running(&mut self, id: u32) {
        if std::mem::take(&mut self.asleep) {
            let _ = platform::thaw(&crate::terminals::address(id));
        }
    }
}

/// The connected core. Frames go out through its own writer thread: a core
/// that stops reading must never block anyone holding the state lock.
struct Core {
    generation: u64,
    output: Arc<OutputQueue>,
    stream: Stream,
}

impl Core {
    /// Closing clones alone does not interrupt a blocked socket or pipe write.
    fn abort(&self, defer_finishing: bool) -> Abort {
        let result = self.output.abort(defer_finishing);
        if result == Abort::Aborted {
            let _ = self.stream.shutdown(std::net::Shutdown::Both);
        }
        result
    }
}

struct State {
    terms: HashMap<u32, Term>,
    core: Option<Core>,
    handover: Option<Core>,
    stopping: bool,
    generation: u64,
    next_term: u64,
    previous: &'static str,
    core_left: Instant,
    restarts: Vec<Instant>,
}

struct Holder {
    login_session: Option<platform::LoginSession>,
    state: Mutex<State>,
    changed: Condvar,
    instance: String,
    grace: Duration,
    paths: Paths,
    socket: std::path::PathBuf,
    /// A newer build took over: exit once the last terminal is gone.
    draining: std::sync::atomic::AtomicBool,
}

/// Runs a holder on `socket` (each holder has its own; the core picks the path).
pub fn run(socket: std::path::PathBuf) -> io::Result<()> {
    let login_session = platform::login_session();
    platform::prepare_holder();
    platform::raise_nofile_limit();
    let paths = Paths::from_env().map_err(|e| io::Error::other(e.message))?;
    paths.create_dirs()?;
    // A taken path means another holder lives there; a stale file is removed by the core.
    let listener = platform::listen(&socket)?;
    let grace = std::env::var("HC_HOLDER_GRACE_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(Duration::from_secs(3), Duration::from_millis);
    let holder = Arc::new(Holder {
        login_session,
        state: Mutex::new(State {
            terms: HashMap::new(),
            core: None,
            handover: None,
            stopping: false,
            generation: 0,
            next_term: 0,
            previous: "none",
            core_left: Instant::now(),
            restarts: Vec::new(),
        }),
        changed: Condvar::new(),
        instance: crate::platform::random_hex(),
        grace,
        paths,
        socket,
        draining: Default::default(),
    });
    let supervisor = holder.clone();
    std::thread::spawn(move || supervisor.supervise());
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(stream) => stream,
            Err(err) => {
                let _ = writeln!(io::stderr(), "holder: accept failed: {err}");
                std::thread::sleep(Duration::from_millis(25));
                continue;
            }
        };
        let holder = holder.clone();
        std::thread::spawn(move || {
            if let Err(e) = holder.serve(stream) {
                let _ = writeln!(io::stderr(), "holder: core connection: {e}");
            }
        });
    }
    Ok(())
}

impl Holder {
    fn exit(&self) -> ! {
        platform::remove_endpoint(&self.socket);
        std::process::exit(0);
    }

    fn exit_if_drained(&self, st: &State) {
        if self.draining.load(std::sync::atomic::Ordering::SeqCst) && st.terms.is_empty() {
            self.exit();
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn respond(&self, st: &mut State, id: u32, frame: Vec<u8>) {
        if st.core.as_ref().is_some_and(|core| !core.output.respond(id, frame)) {
            self.core_gone(st);
        }
    }

    fn core_gone(&self, st: &mut State) {
        if let Some(core) = st.core.take() {
            core.abort(false);
            st.previous = "crash";
            st.core_left = Instant::now();
        }
    }

    fn finish_handover<'a>(&'a self, mut st: MutexGuard<'a, State>, deadline_expired: bool) -> MutexGuard<'a, State> {
        let Some(core) = &st.handover else { return st };
        let generation = core.generation;
        // At expiry, mark the handover aborted before shutting down the
        // transport. Disconnecting a Windows pipe can discard an unread BYE.
        let delivered = match core.abort(!deadline_expired) {
            Abort::Finished => true,
            Abort::Aborted => false,
            Abort::Deferred => {
                let output = core.output.clone();
                drop(st);
                let delivered = output.wait_for_bye_result();
                st = self.lock();
                if st.handover.as_ref().is_none_or(|core| core.generation != generation) {
                    return st;
                }
                delivered
            }
        };
        st.previous = if delivered { "handover" } else { "crash" };
        st.handover = None;
        st.core_left = Instant::now();
        st
    }

    fn write_to_core(&self, generation: u64, mut stream: Stream, output: Arc<OutputQueue>) {
        while let Some(write) = output.next() {
            if stream.write_all(write.frame()).is_err() {
                output.abort(false);
                let _ = stream.shutdown(std::net::Shutdown::Both);
                let mut st = self.lock();
                if st.core.as_ref().is_some_and(|c| c.generation == generation) {
                    self.core_gone(&mut st);
                }
                break;
            }
            output.complete(write);
        }
    }

    fn serve(self: &Arc<Self>, mut stream: Stream) -> io::Result<()> {
        let hello = match proto::read(&mut stream)? {
            Some((proto::HELLO, _, payload)) => proto::parse::<proto::Hello>(&payload)?,
            _ => return Ok(()),
        };
        let (writer, kept) = (stream.try_clone()?, stream.try_clone()?);
        let (generation, output) = {
            let mut st = self.lock();
            if st.stopping {
                return Ok(());
            }
            self.core_gone(&mut st);
            let previous_generation = st.generation;
            st = self.finish_handover(st, false);
            if st.stopping || st.generation != previous_generation {
                return Ok(());
            }
            st.generation += 1;
            let mut ids: Vec<u32> = st.terms.keys().copied().collect();
            ids.sort();
            if !hello.sleeps {
                ids.iter().for_each(|id| self.wake(&mut st, *id, 0));
            }
            let legacy_handover = !hello.tail_offsets && st.previous == "handover";
            let tail_start = |t: &Term| {
                if legacy_handover {
                    t.saved_offset.saturating_sub(t.raw_offset).min(t.tail.len() as u64) as usize
                } else {
                    0
                }
            };
            let welcome = proto::Welcome {
                version: proto::VERSION,
                instance: self.instance.clone(),
                pid: std::process::id(),
                build: crate::client::build_id(),
                login_session: self.login_session,
                draining: self.draining.load(std::sync::atomic::Ordering::SeqCst),
                sleeps: true,
                previous: st.previous.into(),
                terminals: ids
                    .iter()
                    .map(|id| {
                        let t = &st.terms[id];
                        HeldTerminal {
                            id: *id,
                            pid: t.pid,
                            cols: t.cols,
                            rows: t.rows,
                            exit: t.exit,
                            raw_offset: t.raw_offset + tail_start(t) as u64,
                            saved_offset: t.saved_offset,
                            asleep: t.asleep,
                        }
                    })
                    .collect(),
            };
            let mut out = proto::json_frame(proto::WELCOME, 0, &welcome);
            for id in &ids {
                let t = &st.terms[id];
                let (a, b) = t.tail.as_slices();
                out.extend(proto::frame(proto::TAIL, *id, &[a, b].concat()[tail_start(t)..]));
            }
            let output = Arc::new(OutputQueue::new(out));
            let generation = st.generation;
            st.core = Some(Core { generation, output: output.clone(), stream: kept });
            (generation, output)
        };
        let holder = self.clone();
        std::thread::spawn(move || holder.write_to_core(generation, writer, output));

        let result = self.commands(&mut stream, generation);
        let mut st = self.lock();
        if st.core.as_ref().is_some_and(|c| c.generation == generation) {
            self.core_gone(&mut st);
        }
        result
    }

    fn commands(self: &Arc<Self>, stream: &mut Stream, generation: u64) -> io::Result<()> {
        while let Some((kind, id, payload)) = proto::read(stream)? {
            let mut st = self.lock();
            if st.core.as_ref().is_none_or(|core| core.generation != generation) {
                return Ok(());
            }
            match kind {
                proto::SPAWN => self.spawn(&mut st, id, proto::parse(&payload)?),
                proto::INPUT => {
                    if let Some(t) = st.terms.get(&id) {
                        let _ = t.input.send(payload);
                    }
                }
                proto::RESIZE => {
                    let size: proto::Size = proto::parse(&payload)?;
                    if let Some(t) = st.terms.get_mut(&id) {
                        t.cols = size.cols;
                        t.rows = size.rows;
                        let pty = t.pty.clone();
                        drop(st);
                        pty.resize(size.cols, size.rows);
                    }
                }
                proto::SIGNAL => {
                    let sig: proto::Signal = proto::parse(&payload)?;
                    self.wake(&mut st, id, 0); // stopped programs can't act on a signal
                    if let Some(t) = st.terms.get(&id).filter(|t| t.exit.is_none()) {
                        // A Windows interrupt can block on the PTY input pipe.
                        let (pty, pid) = (t.pty.clone(), t.pid);
                        drop(st);
                        pty.signal(pid, sig.signal);
                    }
                }
                proto::SLEEP => self.sleep(&mut st, id, proto::parse(&payload)?),
                proto::FOREGROUND => {
                    let pgid = st.terms.get(&id).filter(|t| t.exit.is_none()).map_or(-1, |t| t.pty.foreground());
                    self.respond(&mut st, id, proto::json_frame(proto::FOREGROUND_IS, id, &proto::Foreground { pgid }));
                }
                proto::RELEASE => {
                    st.core.as_ref().expect("current core").output.retire(id);
                    if let Some(mut t) = st.terms.remove(&id) {
                        t.leave_running(id);
                        // Leftover jobs may still hold the PTY (or, on macOS,
                        // survive after XNU revokes the PTY on leader exit).
                        t.pty.hang_up(t.pid, !t.reader_done);
                        self.changed.notify_all();
                    }
                    self.exit_if_drained(&st);
                }
                proto::DRAIN => {
                    self.draining.store(true, std::sync::atomic::Ordering::SeqCst);
                    self.exit_if_drained(&st);
                }
                proto::GOODBYE => {
                    let mode: Goodbye = proto::parse(&payload)?;
                    let output = st.core.as_ref().expect("current core").output.clone();
                    if mode == Goodbye::Shutdown {
                        st.stopping = true;
                        st.terms.iter_mut().for_each(|(id, t)| t.leave_running(*id));
                        // A spawn may have completed after the core gave up waiting.
                        // End its program and foreground job, not detached descendants.
                        for t in st.terms.values().filter(|t| t.exit.is_none()) {
                            t.pty.signal(t.pid, platform::signal::KILL);
                        }
                    } else {
                        // The old core saves screens up to here. Keep the covered bytes
                        // too, in case the next core needs the full tail after a crash.
                        st.terms.values_mut().for_each(|t| t.saved_offset = t.raw_offset + t.tail.len() as u64);
                        st.handover = st.core.take();
                    }
                    output.seal();
                    drop(st);
                    let delivered = output.wait_for_bye(BYE_DEADLINE);
                    let mut st = self.lock();
                    if mode == Goodbye::Shutdown {
                        if !delivered {
                            self.core_gone(&mut st);
                        }
                        self.exit();
                    }
                    if st.handover.as_ref().is_some_and(|core| core.generation == generation) {
                        drop(self.finish_handover(st, !delivered));
                    }
                    return Ok(());
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn spawn(self: &Arc<Self>, st: &mut State, id: u32, spec: proto::Spawn) {
        if let Some(t) = st.terms.get(&id) {
            return self.respond(st, id, proto::json_frame(proto::SPAWNED, id, &proto::Spawned { pid: t.pid }));
        }
        if self.draining.load(std::sync::atomic::Ordering::SeqCst) {
            return self.respond(
                st,
                id,
                proto::json_frame(
                    proto::SPAWN_FAILED,
                    id,
                    &proto::SpawnFailed {
                        error: "holder is draining; start a terminal through the current core".into(),
                    },
                ),
            );
        }
        let name = crate::terminals::address(id);
        let started = platform::spawn_pty(&name, &spec.argv, &spec.env, &spec.cwd, spec.cols, spec.rows)
            .and_then(|(pty, child)| Ok((pty.reader()?, pty.writer()?, pty, child)));
        let frame = match started {
            Err(e) => {
                let error = format!("cannot start {:?}: {e}", spec.argv.first().map_or("", |s| s.as_str()));
                let _ = writeln!(io::stderr(), "holder: {name}: {error}");
                platform::cleanup_terminal_groups();
                proto::json_frame(proto::SPAWN_FAILED, id, &proto::SpawnFailed { error })
            }
            Ok((reader, mut writer, pty, child)) => {
                let pid = child.id();
                let (input, queued) = std::sync::mpsc::channel::<Vec<u8>>();
                std::thread::spawn(move || {
                    for bytes in queued {
                        if writer.write_all(&bytes).is_err() {
                            break;
                        }
                    }
                });
                st.next_term += 1;
                let serial = st.next_term;
                st.terms.insert(
                    id,
                    Term {
                        serial,
                        pid,
                        input,
                        pty: Arc::new(pty),
                        cols: spec.cols,
                        rows: spec.rows,
                        tail: VecDeque::new(),
                        raw_offset: 0,
                        saved_offset: 0,
                        exit: None,
                        reader_done: false,
                        drains_since: Some(Instant::now()),
                        asleep: false,
                    },
                );
                let (holder, waiter) = (self.clone(), self.clone());
                std::thread::spawn(move || holder.pump(id, serial, reader));
                std::thread::spawn(move || waiter.reap(id, serial, child));
                proto::json_frame(proto::SPAWNED, id, &proto::Spawned { pid })
            }
        };
        self.respond(st, id, frame);
    }

    /// Stops a terminal's programs or lets them run again, in the order asked.
    /// Moving their memory out takes seconds, so that has its own thread.
    fn sleep(self: &Arc<Self>, st: &mut State, id: u32, ask: proto::Sleep) {
        if !ask.asleep {
            return self.wake(st, id, ask.request);
        }
        let stopped = match st.terms.get_mut(&id).filter(|t| t.exit.is_none()) {
            Some(t) => platform::freeze(&crate::terminals::address(id), t.pid).map(|()| {
                t.asleep = true;
                t.serial
            }),
            None => Err(io::Error::other("its program has ended")),
        };
        match stopped {
            Ok(serial) => {
                // The core hears it now, so that input meanwhile wakes it.
                self.asleep(st, id, proto::Asleep::default());
                let holder = self.clone();
                std::thread::spawn(move || holder.fall_asleep(id, serial, ask.request));
            }
            Err(e) => {
                let error = Some(e.to_string());
                self.asleep(st, id, proto::Asleep { request: ask.request, error, ..Default::default() });
            }
        }
    }

    /// Once its programs have stopped, moves their memory out, unless it's woken first.
    fn fall_asleep(&self, id: u32, serial: u64, request: u64) {
        let name = crate::terminals::address(id);
        let asleep = |st: &State| st.terms.get(&id).is_some_and(|t| t.serial == serial && t.asleep);
        let deadline = Instant::now() + FREEZE_WAIT;
        let stopped = loop {
            if !asleep(&self.lock()) {
                break Err(io::Error::other("it was used, or ended, before it fell asleep"));
            }
            match platform::frozen(&name) {
                Ok(false) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
                Ok(false) => break Err(io::Error::other("its programs did not stop within 2 s")),
                other => break other,
            }
        };
        let ram = stopped.and_then(|_| platform::reclaim(&name, || asleep(&self.lock())));
        let mut st = self.lock();
        if ram.is_err() && asleep(&st) {
            self.wake(&mut st, id, 0);
        }
        let error = ram.as_ref().err().map(|e| e.to_string());
        self.asleep(&mut st, id, proto::Asleep { request, ram: ram.ok(), error, ..Default::default() });
    }

    /// Lets a sleeping terminal's programs run again, and tells the core.
    fn wake(&self, st: &mut State, id: u32, request: u64) {
        let mut error = None;
        match st.terms.get_mut(&id).filter(|t| t.asleep) {
            Some(t) => match platform::thaw(&crate::terminals::address(id)) {
                Ok(()) => t.asleep = false,
                Err(e) => error = Some(e.to_string()),
            },
            None if request == 0 => return,
            None => {}
        }
        self.asleep(st, id, proto::Asleep { request, error, ..Default::default() });
    }

    /// Tells the core whether a terminal sleeps now.
    fn asleep(&self, st: &mut State, id: u32, mut report: proto::Asleep) {
        report.asleep = st.terms.get(&id).is_some_and(|t| t.asleep);
        self.respond(st, id, proto::json_frame(proto::ASLEEP, id, &report));
    }

    /// Reads into the recovery tail even while between cores.
    fn pump(&self, id: u32, serial: u64, mut reader: impl Read) {
        let mut buf = [0; TURN];
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break, // EIO: every slave side closed
            };
            let mut st = self.lock();
            let Some(t) = st.terms.get_mut(&id).filter(|t| t.serial == serial) else { return };
            t.tail.extend(&buf[..n]);
            let excess = t.tail.len().saturating_sub(TAIL_BYTES);
            t.tail.drain(..excess);
            t.raw_offset += excess as u64;
            if t.exit.is_some() {
                continue;
            }
            let Some(core) = &st.core else { continue };
            let Some(ticket) = core.output.push_output(id, &buf[..n]) else { continue };
            let output = core.output.clone();
            st.terms.get_mut(&id).expect("just found").drains_since = None;
            drop(st);
            output.wait_to_resume(ticket);
            let mut st = self.lock();
            let Some(t) = st.terms.get_mut(&id).filter(|t| t.serial == serial) else { return };
            // The next read uses the then-current connection, even if this wait
            // ended because the previous one was sealed or replaced.
            t.drains_since = Some(Instant::now());
            self.changed.notify_all();
        }
        if let Some(t) = self.lock().terms.get_mut(&id).filter(|t| t.serial == serial) {
            t.reader_done = true;
        }
        self.changed.notify_all();
    }

    /// The exit code comes from here, after the last output has been forwarded.
    fn reap(&self, id: u32, serial: u64, mut child: Process) {
        let (code, signal) = match platform::wait(&mut child) {
            Ok(ended) => ended,
            Err(e) => {
                let _ = writeln!(io::stderr(), "holder: wait {}: {e}", crate::terminals::address(id));
                return;
            }
        };
        let exit = Exit { code, signal };
        let exited = Instant::now();
        let mut st = self.lock();
        if let Some(t) = st.terms.get_mut(&id).filter(|t| t.serial == serial) {
            t.leave_running(id);
        }
        // Hold the lock so cleanup can't remove a new group before its child joins.
        platform::cleanup_terminal_groups();
        while let Some(t) = st.terms.get(&id).filter(|t| t.serial == serial && !t.reader_done) {
            // Its output goes first: time a slow core holds the reader back doesn't count.
            let Some(since) = t.drains_since else {
                st = self.changed.wait(st).unwrap_or_else(|p| p.into_inner());
                continue;
            };
            let deadline = since.max(exited) + EXIT_DRAIN;
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            st = self.changed.wait_timeout(st, left).unwrap_or_else(|p| p.into_inner()).0;
        }
        if let Some(t) = st.terms.get_mut(&id).filter(|t| t.serial == serial) {
            // A descendant can still hold the PTY after the drain deadline.
            // Setting exit seals this terminal against any further output.
            t.exit = Some(exit);
            if let Some(core) = &st.core {
                core.output.exited(id, proto::json_frame(proto::EXITED, id, &exit));
            }
        }
    }

    /// Starts a core when the last one crashed and none came back in time.
    fn supervise(&self) {
        loop {
            std::thread::sleep(self.grace.min(Duration::from_millis(100)));
            let mut st = self.lock();
            if st.stopping || st.core.is_some() || st.handover.is_some() || st.core_left.elapsed() < self.grace {
                continue;
            }
            if st.terms.is_empty() {
                self.exit();
            }
            let now = Instant::now();
            st.restarts.retain(|t| now.duration_since(*t) < Duration::from_secs(300));
            let backoff = self.grace * 2u32.pow(st.restarts.len().min(6) as u32);
            if st.restarts.last().is_some_and(|t| now.duration_since(*t) < backoff.min(Duration::from_secs(60))) {
                continue;
            }
            st.restarts.push(now);
            st.core_left = now;
            drop(st);
            if !platform::holder_can_start_core(self.login_session) {
                let _ = writeln!(io::stderr(), "holder: original GUI login unavailable; waiting for a fresh launcher");
                continue;
            }
            if let Err(e) = crate::client::spawn_core(&self.paths, false) {
                let _ = writeln!(io::stderr(), "holder: cannot start core: {e:?}");
            }
        }
    }
}
