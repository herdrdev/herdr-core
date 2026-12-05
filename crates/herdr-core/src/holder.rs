//! The holder: owns every PTY, is every program's parent, always reads output.
//! Spawn, pump, resize, signal, reap. No parsing, no policy. It keeps a ~1 MB
//! tail per terminal so a core that crashed can rebuild screens, and restarts
//! a crashed core itself.

use crate::holder_proto::{self as proto, Exit, Goodbye, HeldTerminal};
use crate::paths::Paths;
use crate::platform::{self, Process, Pty, Stream};
use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const TAIL_BYTES: usize = 1 << 20;
const EXIT_DRAIN: Duration = Duration::from_millis(200);
/// Output queued for a core that reads slowly before programs have to wait for it.
const BACKLOG_BYTES: usize = 8 << 20;

struct Term {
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
}

/// The connected core. Frames go out through its own writer thread: a core
/// that stops reading must never block anyone holding the state lock.
struct Core {
    generation: u64,
    frames: std::sync::mpsc::Sender<Vec<u8>>,
    backlog: Arc<Backlog>,
    /// Shut down to free a writer stuck on a core that is gone.
    stream: Stream,
}

/// Bytes queued for one core; None once its writer stopped.
struct Backlog {
    bytes: Mutex<Option<usize>>,
    changed: Condvar,
}

impl Backlog {
    fn update(&self, f: impl FnOnce(&mut Option<usize>)) {
        f(&mut self.bytes.lock().unwrap_or_else(|p| p.into_inner()));
        self.changed.notify_all();
    }

    fn over(&self, limit: usize) -> bool {
        self.bytes.lock().unwrap_or_else(|p| p.into_inner()).is_some_and(|n| n > limit)
    }

    /// Waits (never under the state lock) until at most `limit` bytes are queued or the writer stopped.
    fn wait(&self, limit: usize, timeout: Duration) {
        let bytes = self.bytes.lock().unwrap_or_else(|p| p.into_inner());
        let _ = self.changed.wait_timeout_while(bytes, timeout, |b| b.is_some_and(|n| n > limit));
    }
}

struct State {
    terms: HashMap<u32, Term>,
    core: Option<Core>,
    generation: u64,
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
    /// Serialized privacy probes: a TCC prompt may block one for a while, and
    /// the holder's command reader must never wait for it.
    privacy_probe: std::sync::mpsc::SyncSender<(u32, proto::PrivacyProbe)>,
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
    // One probe queued behind the one running: a TCC prompt can block a probe
    // for hours, and queuing more behind it only piles up stale work.
    let (privacy_probe, privacy_requests) = std::sync::mpsc::sync_channel(1);
    let holder = Arc::new(Holder {
        login_session,
        state: Mutex::new(State {
            terms: HashMap::new(),
            core: None,
            generation: 0,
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
        privacy_probe,
    });
    let supervisor = holder.clone();
    std::thread::spawn(move || supervisor.supervise());
    let probing = holder.clone();
    std::thread::spawn(move || probing.privacy_worker(privacy_requests));
    for stream in listener.incoming() {
        let holder = holder.clone();
        let stream = stream?;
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

    fn exit_if_drained(&self) {
        if self.draining.load(std::sync::atomic::Ordering::SeqCst) && self.lock().terms.is_empty() {
            self.exit();
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// One worker serializes probes. A prompt can block the filesystem call,
    /// while terminal IO and holder commands continue on their own threads.
    fn privacy_worker(&self, requests: Receiver<(u32, proto::PrivacyProbe)>) {
        for (seq, request) in requests {
            let report = platform::probe_privacy(&request.folders);
            let mut st = self.lock();
            self.to_core(&mut st, &proto::json_frame(proto::PRIVACY_REPORT, seq, &report));
        }
    }

    /// Queues a frame for the current core.
    fn to_core(&self, st: &mut State, frame: &[u8]) {
        if let Some(core) = &st.core {
            core.backlog.update(|b| *b = b.map(|n| n + frame.len()));
            let _ = core.frames.send(frame.to_vec());
        }
    }

    /// A handover lets the writer deliver what is queued (BYE last) but no longer
    /// holds programs back for it; any other end cuts it off.
    fn core_gone(&self, st: &mut State, how: &'static str) {
        if let Some(core) = st.core.take() {
            match how {
                "handover" => core.backlog.update(|b| *b = None),
                _ => drop(core.stream.shutdown(std::net::Shutdown::Both)),
            }
        }
        st.previous = how;
        st.core_left = Instant::now();
    }

    /// Writes one core's frames in order; a failed write means that core is gone.
    fn write_to_core(&self, generation: u64, mut stream: Stream, frames: Receiver<Vec<u8>>, backlog: Arc<Backlog>) {
        for frame in frames {
            if stream.write_all(&frame).is_err() {
                break;
            }
            backlog.update(|b| *b = b.map(|n| n.saturating_sub(frame.len())));
        }
        backlog.update(|b| *b = None);
        let mut st = self.lock();
        if st.core.as_ref().is_some_and(|c| c.generation == generation) {
            self.core_gone(&mut st, "crash");
        }
    }

    fn serve(self: &Arc<Self>, mut stream: Stream) -> io::Result<()> {
        let hello = match proto::read(&mut stream)? {
            Some((proto::HELLO, _, payload)) => proto::parse::<proto::Hello>(&payload)?,
            _ => return Ok(()),
        };
        let generation = {
            let mut st = self.lock();
            if st.core.is_some() {
                self.core_gone(&mut st, "crash");
            }
            st.generation += 1;
            let mut ids: Vec<u32> = st.terms.keys().copied().collect();
            ids.sort();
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
                privacy_probe: platform::privacy_supported(),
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
            let (frames, queued) = std::sync::mpsc::channel();
            let backlog = Arc::new(Backlog { bytes: Mutex::new(Some(0)), changed: Condvar::new() });
            let (writer, kept) = (stream.try_clone()?, stream.try_clone()?);
            let (holder, written, generation) = (self.clone(), backlog.clone(), st.generation);
            std::thread::spawn(move || holder.write_to_core(generation, writer, queued, written));
            st.core = Some(Core { generation, frames, backlog, stream: kept });
            self.to_core(&mut st, &out);
            generation
        };

        let result = self.commands(&mut stream, generation);
        let mut st = self.lock();
        if st.core.as_ref().is_some_and(|c| c.generation == generation) {
            self.core_gone(&mut st, "crash");
        }
        result
    }

    fn commands(self: &Arc<Self>, stream: &mut Stream, generation: u64) -> io::Result<()> {
        while let Some((kind, id, payload)) = proto::read(stream)? {
            match kind {
                proto::SPAWN => self.spawn(id, proto::parse(&payload)?),
                proto::INPUT => {
                    if let Some(t) = self.lock().terms.get(&id) {
                        let _ = t.input.send(payload);
                    }
                }
                proto::RESIZE => {
                    let size: proto::Size = proto::parse(&payload)?;
                    let mut st = self.lock();
                    if let Some(t) = st.terms.get_mut(&id) {
                        t.cols = size.cols;
                        t.rows = size.rows;
                        t.pty.resize(size.cols, size.rows);
                    }
                }
                proto::SIGNAL => {
                    let sig: proto::Signal = proto::parse(&payload)?;
                    let st = self.lock();
                    // Never signal after reaping: the pid may belong to someone else now.
                    if let Some(t) = st.terms.get(&id).filter(|t| t.exit.is_none()) {
                        t.pty.signal(t.pid, sig.signal);
                    }
                }
                proto::FOREGROUND => {
                    let mut st = self.lock();
                    let pgid = st.terms.get(&id).filter(|t| t.exit.is_none()).map_or(-1, |t| t.pty.foreground());
                    self.to_core(&mut st, &proto::json_frame(proto::FOREGROUND_IS, id, &proto::Foreground { pgid }));
                }
                proto::PRIVACY_PROBE => {
                    if let Ok(request) = proto::parse::<proto::PrivacyProbe>(&payload) {
                        // Busy means a probe is still out, likely on a prompt:
                        // drop this one and let the core's next round retry.
                        if self.privacy_probe.try_send((id, request)).is_err() {
                            let _ = writeln!(io::stderr(), "holder: privacy probe dropped; one is still running");
                        }
                    }
                }
                proto::RELEASE => {
                    if let Some(t) = self.lock().terms.remove(&id) {
                        // Leftover jobs may still hold the PTY (or, on macOS,
                        // survive after XNU revokes the PTY on leader exit).
                        t.pty.hang_up(t.pid, !t.reader_done);
                    }
                    self.exit_if_drained();
                }
                proto::DRAIN => {
                    self.draining.store(true, std::sync::atomic::Ordering::SeqCst);
                    self.exit_if_drained();
                }
                proto::GOODBYE => {
                    let mode: Goodbye = proto::parse(&payload)?;
                    let mut st = self.lock();
                    // Read late, after a newer core said hello: that one stays.
                    if st.core.as_ref().is_none_or(|c| c.generation != generation) {
                        return Ok(());
                    }
                    if mode == Goodbye::Handover {
                        // The core saves screens up to here. Keep the covered bytes too:
                        // a crash before the next snapshot still needs them for recovery.
                        st.terms.values_mut().for_each(|t| t.saved_offset = t.raw_offset + t.tail.len() as u64);
                    }
                    if mode == Goodbye::Shutdown {
                        // A spawn may have completed after the core gave up waiting.
                        // End its program and foreground job, not detached descendants.
                        for t in st.terms.values().filter(|t| t.exit.is_none()) {
                            t.pty.signal(t.pid, crate::platform::signal::KILL);
                        }
                        self.to_core(&mut st, &proto::frame(proto::BYE, 0, &[]));
                        let backlog = st.core.as_ref().map(|c| c.backlog.clone());
                        drop(st);
                        if let Some(backlog) = backlog {
                            backlog.wait(0, Duration::from_secs(5));
                        }
                        self.exit();
                    }
                    self.to_core(&mut st, &proto::frame(proto::BYE, 0, &[]));
                    self.core_gone(&mut st, "handover");
                    return Ok(());
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn spawn(self: &Arc<Self>, id: u32, spec: proto::Spawn) {
        let mut st = self.lock();
        if let Some(t) = st.terms.get(&id) {
            let frame = proto::json_frame(proto::SPAWNED, id, &proto::Spawned { pid: t.pid });
            return self.to_core(&mut st, &frame);
        }
        if self.draining.load(std::sync::atomic::Ordering::SeqCst) {
            let frame = proto::json_frame(
                proto::SPAWN_FAILED,
                id,
                &proto::SpawnFailed { error: "holder is draining; start a terminal through the current core".into() },
            );
            return self.to_core(&mut st, &frame);
        }
        let started = platform::spawn_pty(&spec.argv, &spec.env, &spec.cwd, spec.cols, spec.rows)
            .and_then(|(pty, child)| Ok((pty.reader()?, pty.writer()?, pty, child)));
        let frame = match started {
            Err(e) => {
                let error = format!("cannot start {:?}: {e}", spec.argv.first().map_or("", |s| s.as_str()));
                let _ = writeln!(io::stderr(), "holder: {}: {error}", crate::terminals::address(id));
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
                st.terms.insert(
                    id,
                    Term {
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
                    },
                );
                let (holder, waiter) = (self.clone(), self.clone());
                std::thread::spawn(move || holder.pump(id, reader));
                std::thread::spawn(move || waiter.reap(id, child));
                proto::json_frame(proto::SPAWNED, id, &proto::Spawned { pid })
            }
        };
        self.to_core(&mut st, &frame);
    }

    /// Always reads, core or not, so programs never stall on a full PTY.
    fn pump(&self, id: u32, mut reader: impl Read) {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break, // EIO: every slave side closed
            };
            let mut st = self.lock();
            let Some(t) = st.terms.get_mut(&id) else { break };
            t.tail.extend(&buf[..n]);
            let excess = t.tail.len().saturating_sub(TAIL_BYTES);
            t.tail.drain(..excess);
            t.raw_offset += excess as u64;
            self.to_core(&mut st, &proto::frame(proto::OUTPUT, id, &buf[..n]));
            // A core that falls behind slows its programs, as a PTY nobody reads would.
            let Some(backlog) = st.core.as_ref().map(|c| c.backlog.clone()).filter(|b| b.over(BACKLOG_BYTES)) else {
                continue;
            };
            st.terms.get_mut(&id).expect("just found").drains_since = None;
            drop(st);
            backlog.wait(BACKLOG_BYTES, Duration::MAX);
            if let Some(t) = self.lock().terms.get_mut(&id) {
                t.drains_since = Some(Instant::now());
            }
            self.changed.notify_all();
        }
        if let Some(t) = self.lock().terms.get_mut(&id) {
            t.reader_done = true;
        }
        self.changed.notify_all();
    }

    /// The exit code comes from here, after the last output has been forwarded.
    fn reap(self: &Arc<Self>, id: u32, mut child: Process) {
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
        while let Some(t) = st.terms.get(&id).filter(|t| !t.reader_done) {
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
        if let Some(t) = st.terms.get_mut(&id) {
            t.exit = Some(exit);
            self.to_core(&mut st, &proto::json_frame(proto::EXITED, id, &exit));
        }
    }

    /// Starts a core when the last one crashed and none came back in time.
    fn supervise(&self) {
        loop {
            std::thread::sleep(self.grace.min(Duration::from_millis(100)));
            let mut st = self.lock();
            if st.core.is_some() || st.core_left.elapsed() < self.grace {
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
