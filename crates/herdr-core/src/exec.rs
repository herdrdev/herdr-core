//! `machine.exec`: one program without a terminal, and exactly what it wrote.
//! Nothing it started outlives it: its own process group (a job on Windows)
//! and scope token, swept whenever it ends. The token is kept in the state dir
//! until swept, so a core that crashed mid-exec sweeps it at its next start.

use crate::api::{ExecParams, ExecResult};
use crate::rpc::RpcError;
use crate::runtime::Core;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::watch;

pub const MAX_STDOUT: usize = 8 << 20;
pub const MAX_STDERR: usize = 1 << 20;
pub const MAX_STDIN: usize = 8 << 20;
pub const DEFAULT_TIMEOUT: f64 = 60.0;
const MAX_TIMEOUT: f64 = 600.0;
const MAX_RUNNING: usize = 16;
/// How long output may still come after everything was ended (a process that
/// escaped the sweep may hold a pipe).
const DRAIN: Duration = Duration::from_secs(2);

static RUNNING: AtomicUsize = AtomicUsize::new(0);

/// One of the `MAX_RUNNING` places, given back on drop: held until
/// everything the exec started was ended, so a stopping core waits for that.
struct Slot;

impl Slot {
    /// Cleanup counts as running too, past the limit.
    fn cleanup() -> Slot {
        RUNNING.fetch_add(1, Ordering::SeqCst);
        Slot
    }

    fn take() -> Result<Slot, RpcError> {
        if RUNNING.fetch_add(1, Ordering::SeqCst) >= MAX_RUNNING {
            RUNNING.fetch_sub(1, Ordering::SeqCst);
            return Err(RpcError::new(
                "unavailable",
                format!("{MAX_RUNNING} execs are running already"),
                "try again when one is done",
            ));
        }
        Ok(Slot)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        RUNNING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Takes an exec's marker off the disk.
type Unmark = Box<dyn FnOnce() + Send>;

/// An exec's marker on disk and its slot. A later core sweeps by the marker, so
/// only `remove` takes it off: dropping this keeps it and gives the slot back.
struct Marker {
    unmark: Unmark,
    _slot: Slot,
}

impl Marker {
    /// Waits for the disk, so never on the runtime thread.
    fn remove(self) {
        (self.unmark)();
    }
}

/// A marker with no program under it yet: dropped, it is removed on a thread of
/// its own, as the dropping one may be the runtime's.
struct Unused(Option<Marker>);

impl Unused {
    fn take(mut self) -> Marker {
        self.0.take().expect("until taken")
    }
}

impl Drop for Unused {
    fn drop(&mut self) {
        if let Some(marker) = self.0.take() {
            std::thread::spawn(move || marker.remove());
        }
    }
}

async fn remove(marker: Marker) {
    let _ = tokio::task::spawn_blocking(move || marker.remove()).await;
}

/// Puts an exec's marker on disk.
fn mark(file: &Path) -> std::io::Result<Unmark> {
    std::fs::create_dir_all(file.parent().expect("in execs/"))?;
    std::fs::write(file, b"")?;
    let file = file.to_path_buf();
    Ok(Box::new(move || drop(std::fs::remove_file(file))))
}

/// Seconds to run, checked before anything starts.
pub fn timeout(secs: Option<f64>) -> Result<Duration, RpcError> {
    match secs.unwrap_or(DEFAULT_TIMEOUT) {
        s if s > 0.0 && s <= MAX_TIMEOUT => Ok(Duration::from_secs_f64(s)),
        s => Err(RpcError::invalid_params(format!("timeout must be more than 0 and at most {MAX_TIMEOUT} s, not {s}"))),
    }
}

/// What runs: `argv` as given, or `line` in this machine's shell.
fn program(argv: Vec<String>, line: Option<&str>) -> Result<Vec<String>, RpcError> {
    match (line, argv.is_empty()) {
        (Some(line), true) => Ok(crate::platform::shell_line(line)),
        (None, false) => Ok(argv),
        _ => Err(RpcError::invalid_params("give either argv or line")),
    }
}

/// The core's environment without hc's own marks, plus `extra`, plus its
/// token; `PWD` is its folder as the caller named it (as for terminals).
fn env(
    base: BTreeMap<String, String>,
    extra: BTreeMap<String, String>,
    token: &str,
    cwd: &str,
) -> BTreeMap<String, String> {
    let hc_own = ["HC_TERMINAL_ID", crate::sweep::VAR, crate::sweep::RUNTIME];
    let mut env: BTreeMap<String, String> = base
        .into_iter()
        .filter(|(k, _)| !crate::api::IDENTITY_VARS.contains(&k.as_str()) && !hc_own.contains(&k.as_str()))
        .collect();
    if let Some(lang) = crate::locale::for_programs(&env) {
        env.insert("LANG".into(), lang);
    }
    env.insert("PWD".into(), cwd.into());
    env.extend(extra);
    env.retain(|key, _| !crate::platform::resume_env(key.as_ref()));
    env.insert(crate::sweep::VAR.into(), token.into());
    env
}

fn tokens_dir(state: &Path) -> PathBuf {
    state.join("execs")
}

/// At start: sweep what execs of a crashed core left running.
pub fn sweep_leftovers(state: &Path) {
    let dir = tokens_dir(state);
    let files: Vec<PathBuf> = std::fs::read_dir(&dir).into_iter().flatten().flatten().map(|e| e.path()).collect();
    if files.is_empty() {
        return;
    }
    let slot = Slot::cleanup();
    std::thread::spawn(move || {
        let _slot = slot;
        let tokens: Vec<String> = files.iter().filter_map(|f| Some(f.file_name()?.to_str()?.to_string())).collect();
        crate::sweep::sweep(&tokens);
        files.iter().for_each(|f| drop(std::fs::remove_file(f)));
    });
}

/// The folder `cwd` names: from this machine's home for a caller from afar,
/// else from the core's folder; that start when none is given.
/// Use HOME, not the core's cwd: the underlying home directory may have been replaced.
pub fn folder(cwd: Option<&str>, from_afar: bool) -> String {
    let start = match (from_afar, std::env::var("HOME")) {
        (true, Ok(home)) => home,
        _ => std::env::current_dir().map(|d| d.display().to_string()).unwrap_or_else(|_| "/".into()),
    };
    match cwd {
        Some(cwd) => Path::new(&start).join(cwd).display().to_string(),
        None => start,
    }
}

/// Runs it to the end (exit, timeout, or the core stopping) and returns what it wrote.
pub async fn run(core: &Arc<Core>, p: ExecParams, from_afar: bool) -> Result<ExecResult, RpcError> {
    let argv = program(p.argv, p.line.as_deref())?;
    let limit = timeout(p.timeout)?;
    let input = match &p.input {
        Some(data) => Some(
            crate::put::decode(data)
                .filter(|b| b.len() <= MAX_STDIN)
                .ok_or_else(|| RpcError::invalid_params("input: base64, at most 8 MB raw"))?,
        ),
        None => None,
    };
    let started = Instant::now();
    let cwd = folder(p.cwd.as_deref(), from_afar);
    let mut tree = spawn(core, argv, cwd, crate::api::labels(&p.env), input.is_some(), || true, mark).await?;
    let child = tree.child();
    let (out, err) = (child.stdout.take().expect("piped"), child.stderr.take().expect("piped"));
    let stdin = child.stdin.take();
    let (ended, ended_rx) = watch::channel(false);
    let main = async {
        let stop = stopping(core);
        // Not reaped yet: its group stays its own until everything is ended.
        let timed_out = tokio::select! {
            () = crate::platform::exited(tree.child()) => false,
            _ = tokio::time::sleep(limit) => true,
            _ = stop => true,
        };
        tree.end().await;
        let _ = ended.send(true);
        (tree.child().wait().await.ok(), timed_out)
    };
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let ((status, timed_out), cut_out, cut_err, ()) = tokio::join!(
        main,
        capture(out, &mut stdout, MAX_STDOUT, ended_rx.clone()),
        capture(err, &mut stderr, MAX_STDERR, ended_rx.clone()),
        feed(stdin, input.unwrap_or_default(), ended_rx)
    );
    if core.lock().stopping {
        return Err(RpcError::new("unavailable", "the core stopped during the exec", ""));
    }
    Ok(ExecResult {
        code: status.and_then(|s| s.code()),
        signal: status.as_ref().and_then(crate::platform::exit_signal),
        stdout: crate::put::encode(&stdout),
        stderr: crate::put::encode(&stderr),
        truncated: cut_out || cut_err,
        timed_out,
        ms: started.elapsed().as_millis() as u64,
    })
}

/// Waits until the core is stopping.
pub(crate) async fn stopping(core: &Core) {
    loop {
        let changed = core.changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        if core.lock().stopping {
            return;
        }
        changed.await;
    }
}

/// A stopping core waits (a while) for its execs to end their trees.
pub async fn wait_all() {
    let deadline = Instant::now() + Duration::from_secs(6);
    while RUNNING.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Reads a pipe to its end, keeping the first `max` bytes; returns whether
/// it dropped any. Gives up `DRAIN` after everything was ended.
async fn capture(
    mut pipe: impl AsyncRead + Unpin,
    keep: &mut Vec<u8>,
    max: usize,
    mut ended: watch::Receiver<bool>,
) -> bool {
    let mut buf = vec![0u8; 64 << 10];
    let mut cut = false;
    let give_up = async move {
        let _ = ended.wait_for(|e| *e).await;
        tokio::time::sleep(DRAIN).await;
    };
    tokio::pin!(give_up);
    loop {
        let n = tokio::select! {
            n = pipe.read(&mut buf) => n.unwrap_or(0),
            _ = &mut give_up => return cut,
        };
        if n == 0 {
            return cut;
        }
        let room = max - keep.len();
        keep.extend_from_slice(&buf[..n.min(room)]);
        cut |= n > room;
    }
}

/// Writes `input` to its stdin, then closes it; gives up once everything was
/// ended (or it stopped reading).
async fn feed(stdin: Option<tokio::process::ChildStdin>, input: Vec<u8>, mut ended: watch::Receiver<bool>) {
    let Some(mut stdin) = stdin else { return };
    tokio::select! {
        _ = tokio::io::AsyncWriteExt::write_all(&mut stdin, &input) => {}
        _ = ended.wait_for(|e| *e) => {}
    }
}

/// Everything one exec started: its group or job, its token, and its marker
/// with its slot (none once its ending has started).
pub(crate) struct Tree {
    child: Option<tokio::process::Child>,
    group: crate::platform::ExecGroup,
    token: String,
    marker: Option<Marker>,
}

impl Tree {
    pub(crate) fn child(&mut self) -> &mut tokio::process::Child {
        self.child.as_mut().expect("its child until dropped")
    }

    /// Ends it all, once; the slot goes when that is done. `child`, when
    /// given, is reaped only after that (its group id stays its own).
    fn ender(&mut self, child: Option<tokio::process::Child>) -> Option<impl FnOnce() + Send + 'static> {
        let marker = self.marker.take()?;
        let (group, token) = (self.group.clone(), self.token.clone());
        Some(move || {
            group.end();
            crate::sweep::sweep(&[token]);
            group.kill();
            drop(child);
            marker.remove();
        })
    }

    pub(crate) async fn end(&mut self) {
        if let Some(ender) = self.ender(None) {
            let _ = tokio::task::spawn_blocking(ender).await;
        }
    }
}

impl Drop for Tree {
    /// Its caller went away: end it all without waiting here.
    fn drop(&mut self) {
        let child = self.child.take();
        if let Some(ender) = self.ender(child) {
            self.group.end();
            std::thread::spawn(ender);
        }
    }
}

pub(crate) async fn streaming(
    core: &Arc<Core>,
    argv: Vec<String>,
    line: Option<&str>,
    cwd: Option<&str>,
    allowed: impl FnOnce() -> bool,
) -> Result<Tree, RpcError> {
    spawn(core, program(argv, line)?, folder(cwd, true), BTreeMap::new(), true, allowed, mark).await
}

async fn spawn(
    core: &Arc<Core>,
    argv: Vec<String>,
    cwd: String,
    extra: BTreeMap<String, String>,
    pipe: bool,
    allowed: impl FnOnce() -> bool,
    mark: impl FnOnce(&Path) -> std::io::Result<Unmark> + Send + 'static,
) -> Result<Tree, RpcError> {
    crate::api::not_stopping(&core.lock())?;
    let base = crate::platform::program_env().await;
    let slot = Slot::take()?;
    let token = crate::sweep::token();
    let file = tokens_dir(&core.paths.state).join(&token);
    let unused = crate::api::blocking(move || {
        let unmark = mark(&file).map_err(|e| RpcError::internal(format!("cannot note the exec: {e}")))?;
        Ok(Unused(Some(Marker { unmark, _slot: slot })))
    })
    .await?;
    // Asked here, with nothing awaited before the start: access may have been
    // lost, or the core begun stopping, while the disk held the marker up.
    let may_start = if allowed() {
        crate::api::not_stopping(&core.lock())
    } else {
        Err(RpcError::new("denied", "stream access lost", ""))
    };
    if let Err(e) = may_start {
        remove(unused.take()).await;
        return Err(e);
    }
    let mut cmd = tokio::process::Command::new(&argv[0]);
    #[cfg(windows)]
    if crate::platform::is_shell_line(&argv) {
        cmd.args(&argv[1..4]).raw_arg(format!("\"{}\"", argv[4]));
    } else {
        cmd.args(&argv[1..]);
    }
    #[cfg(unix)]
    cmd.args(&argv[1..]);
    cmd.current_dir(&cwd)
        .env_clear()
        .envs(env(base, extra, &token, &cwd))
        .stdin(if pipe { std::process::Stdio::piped() } else { std::process::Stdio::null() })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    crate::platform::exec_group(&mut cmd);

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            remove(unused.take()).await;
            let what = if std::path::Path::new(&cwd).is_dir() { argv[0].clone() } else { format!("folder {cwd}") };
            return Err(RpcError::new("spawn_failed", format!("cannot start {what}: {e}"), ""));
        }
    };
    // It exists: from here the marker goes only once everything was ended.
    let marker = unused.take();
    // Never run uncontained.
    let group = match crate::platform::ExecGroup::new(&child) {
        Ok(group) => group,
        Err(e) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            remove(marker).await;
            return Err(RpcError::new("spawn_failed", format!("cannot contain {}: {e}", argv[0]), ""));
        }
    };

    Ok(Tree { child: Some(child), group, token, marker: Some(marker) })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::runtime::tests::test_core;
    use std::sync::mpsc;
    use tokio::sync::oneshot;

    type Signal = oneshot::Receiver<()>;

    /// Held by every test here: they alone take slots, and one counts them.
    static SLOTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn markers(core: &Core) -> usize {
        std::fs::read_dir(tokens_dir(&core.paths.state)).unwrap().count()
    }

    /// `mark` on a disk that stalls until released: the write, then when it
    /// began, its release and when the marker is there.
    fn stalled() -> (impl FnOnce(&Path) -> std::io::Result<Unmark> + Send + 'static, Signal, mpsc::Sender<()>, Signal) {
        let (writing, started) = oneshot::channel();
        let (release, blocked) = mpsc::channel();
        let (written, done) = oneshot::channel();
        let write = move |file: &Path| {
            writing.send(()).unwrap();
            blocked
                .recv_timeout(Duration::from_secs(5))
                .map_err(|_| std::io::Error::other("nothing else ran while the marker write was stalled"))?;
            let unmark = mark(file)?;
            let _ = written.send(());
            Ok(unmark)
        };
        (write, started, release, done)
    }

    async fn start_true(
        core: &Arc<Core>,
        allowed: impl FnOnce() -> bool,
        write: impl FnOnce(&Path) -> std::io::Result<Unmark> + Send + 'static,
    ) -> Result<Tree, RpcError> {
        spawn(core, vec!["true".into()], "/".into(), BTreeMap::new(), false, allowed, write).await
    }

    #[tokio::test]
    async fn a_stalled_marker_write_holds_up_only_its_own_exec() {
        let _slots = SLOTS.lock().await;
        let (core, root) = test_core();
        let (write, started, release, _) = stalled();
        // Its program succeeds only if its marker is there when it starts.
        let script = format!("test -f '{}'/$HC_SCOPE", tokens_dir(&core.paths.state).display());
        let argv = vec!["sh".into(), "-c".into(), script];
        let exec = spawn(&core, argv, "/".into(), BTreeMap::new(), false, || true, write);
        let meanwhile = async {
            started.await.unwrap();
            let call = crate::api::Call { core: &core, conn: None, peer: None, plain: None, can_wait: true };
            crate::api::dispatch(&call, "doc.get", serde_json::json!({"name": "x"})).await.unwrap();
            let _ = release.send(());
        };
        let (tree, ()) = tokio::join!(exec, meanwhile);
        let mut tree = tree.unwrap();
        // Reaped last: until then its group id is nobody else's.
        crate::platform::exited(tree.child()).await;
        tree.end().await;
        assert!(tree.child().wait().await.unwrap().success(), "started without its marker");
        assert_eq!(markers(&core), 0);
        drop((tree, core));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn an_exec_dropped_or_denied_during_its_marker_write_leaves_no_marker() {
        let _slots = SLOTS.lock().await;
        let (core, root) = test_core();

        // Its caller goes away: the write still ends, and takes its marker back.
        let (write, started, release, written) = stalled();
        tokio::select! {
            _ = start_true(&core, || true, write) => panic!("started without its marker"),
            _ = started => {}
        }
        release.send(()).unwrap();
        written.await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while markers(&core) > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("a marker was left behind");

        // Access is lost meanwhile: nothing starts.
        let (write, started, release, _) = stalled();
        let access = std::sync::atomic::AtomicBool::new(true);
        let meanwhile = async {
            started.await.unwrap();
            access.store(false, Ordering::SeqCst);
            release.send(()).unwrap();
        };
        let (denied, ()) = tokio::join!(start_true(&core, || access.load(Ordering::SeqCst), write), meanwhile);
        assert_eq!(denied.err().expect("not started").kind, "denied");
        assert_eq!(markers(&core), 0);
        drop(core);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_core_that_begins_stopping_during_the_marker_write_starts_nothing() {
        let _slots = SLOTS.lock().await;
        let (core, root) = test_core();
        let (write, started, release, _) = stalled();
        let meanwhile = async {
            started.await.unwrap();
            core.lock().stopping = true;
            release.send(()).unwrap();
        };
        let (refused, ()) = tokio::join!(start_true(&core, || true, write), meanwhile);
        assert_eq!(refused.err().expect("not started").kind, "unavailable");
        assert_eq!(markers(&core), 0);
        drop(core);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_caller_gone_after_the_marker_write_leaves_its_removal_to_another_thread() {
        // One blocking thread: a later task runs only once the write has handed over its result.
        let mut runtime = tokio::runtime::Builder::new_current_thread();
        runtime.enable_all().max_blocking_threads(1).build().unwrap().block_on(async {
            let _slots = SLOTS.lock().await;
            let (core, root) = test_core();
            let (write, started, release, _) = stalled();
            let (removed, remover) = mpsc::channel();
            let write = move |file: &Path| {
                let unmark = write(file)?;
                Ok(Box::new(move || {
                    unmark();
                    removed.send(std::thread::current().id()).unwrap();
                }) as Unmark)
            };
            let mut exec = Box::pin(start_true(&core, || true, write));
            tokio::select! {
                _ = &mut exec => panic!("started without its marker"),
                _ = started => {}
            }
            release.send(()).unwrap();
            tokio::task::spawn_blocking(|| ()).await.unwrap();
            drop(exec);
            let on = remover.recv_timeout(Duration::from_secs(5)).expect("a marker was left behind");
            assert_ne!(on, std::thread::current().id(), "removed on the runtime thread");
            assert_eq!(markers(&core), 0);
            drop(core);
            std::fs::remove_dir_all(root).unwrap();
        });
    }

    #[tokio::test]
    async fn an_ending_that_never_runs_keeps_the_marker_and_gives_the_slot_back() {
        let _slots = SLOTS.lock().await;
        wait_all().await;
        let (core, root) = test_core();
        let mut tree = start_true(&core, || true, mark).await.unwrap();
        crate::platform::exited(tree.child()).await;
        assert_eq!(RUNNING.load(Ordering::SeqCst), 1);
        // As at a runtime shutdown, which drops queued blocking tasks unrun.
        drop(tree.ender(None).expect("not ended yet"));
        // A removal gives the slot back only after it: once it is back, look.
        wait_all().await;
        assert_eq!(RUNNING.load(Ordering::SeqCst), 0);
        assert_eq!(markers(&core), 1, "the next core has nothing to sweep by");
        // Nothing ends this tree any more: its ending was dropped.
        tree.child().wait().await.unwrap();
        drop(core);
        std::fs::remove_dir_all(root).unwrap();
    }
}
