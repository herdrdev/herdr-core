use super::*;
use std::cell::Cell;
use std::rc::Rc;

/// Pids and the processes behind them. `reused` gives a pid to another process just before the call with that number.
struct Fake {
    table: BTreeMap<i32, Owner>,
    listed: Option<i32>,
    calls: usize,
    reused: Option<(usize, i32, Owner)>,
    stats: usize,
    /// How many handles may still be opened.
    handles: Rc<Cell<usize>>,
}

#[derive(Clone, Copy)]
struct Owner {
    id: u32,
    started: u64,
    zombie: bool,
}

struct Handle {
    pid: i32,
    id: u32,
    handles: Rc<Cell<usize>>,
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.handles.set(self.handles.get() + 1);
    }
}

type Known = BTreeMap<i32, (Handle, u64)>;

const PARENT: i32 = 1;

fn owner(id: u32, started: u64) -> Owner {
    Owner { id, started, zombie: false }
}

impl Fake {
    fn new(processes: impl IntoIterator<Item = (i32, Owner)>, handles: usize) -> Fake {
        let (table, handles) = (processes.into_iter().collect(), Rc::new(Cell::new(handles)));
        Fake { table, listed: None, calls: 0, reused: None, stats: 0, handles }
    }

    fn look(&mut self, known: &mut Known, oldest: u64) -> Vec<Process> {
        (self.listed, self.calls, self.stats) = (None, 0, 0);
        since(self, known, oldest)
    }

    fn call(&mut self) {
        self.calls += 1;
        if let Some((_, pid, new)) = self.reused.take_if(|(at, ..)| *at == self.calls) {
            self.table.insert(pid, new);
        }
    }

    /// What reading every process finds.
    fn all_since(&self, oldest: u64) -> Vec<Process> {
        let live = self.table.iter().filter(|(_, o)| !o.zombie && o.started >= oldest);
        live.map(|(pid, o)| (*pid, PARENT, o.started)).collect()
    }
}

impl Look for Fake {
    type Handle = Handle;

    fn next(&mut self) -> Option<i32> {
        self.call();
        self.listed = self.table.keys().copied().find(|pid| Some(*pid) > self.listed);
        self.listed
    }

    fn open(&mut self, pid: i32) -> Option<Handle> {
        self.call();
        let (id, left) = (self.table.get(&pid)?.id, self.handles.get().checked_sub(1)?);
        self.handles.set(left);
        Some(Handle { pid, id, handles: self.handles.clone() })
    }

    fn exited(&mut self, handle: &Handle) -> bool {
        self.call();
        self.table.get(&handle.pid).is_none_or(|o| o.id != handle.id || o.zombie)
    }

    fn stat(&mut self, pid: i32) -> Option<(i32, u64)> {
        self.call();
        self.stats += 1;
        self.table.get(&pid).filter(|o| !o.zombie).map(|o| (PARENT, o.started))
    }
}

#[test]
fn older_processes_are_read_once_as_far_as_handles_go() {
    for (handles, again) in [(1000, 0), (4, 6), (0, 10)] {
        let mut fake = Fake::new((10..20).map(|pid| (pid, owner(pid as u32, 5))), handles);
        fake.table.insert(30, owner(30, 60));
        let mut known = Known::new();
        for older in [10, again, again] {
            assert_eq!(fake.look(&mut known, 50), [(30, PARENT, 60)], "{handles} handles");
            assert_eq!(fake.stats, older + 1, "{handles} handles: the younger one every time");
        }
    }
}

/// Pid 20 goes from an old process to a young one before each call of a look in turn.
#[test]
fn a_pid_that_changes_hands_at_any_moment_never_hides_its_new_process() {
    let start = |warm: bool| {
        let mut fake = Fake::new([(10, owner(1, 55)), (20, owner(2, 5)), (30, owner(3, 55))], 1000);
        let mut known = Known::new();
        if warm {
            fake.look(&mut known, 50);
        }
        (fake, known)
    };
    let all = [(10, PARENT, 55), (20, PARENT, 60), (30, PARENT, 55)];
    for warm in [true, false] {
        let (mut fake, mut known) = start(warm);
        fake.look(&mut known, 50);
        let calls = fake.calls;
        let mut seen_at_once = Vec::new();
        for at in 1..=calls {
            let (mut fake, mut known) = start(warm);
            fake.reused = Some((at, 20, owner(4, 60)));
            seen_at_once.push(fake.look(&mut known, 50) == all);
            assert!(fake.reused.is_none(), "warm: {warm}, call {at}");
            assert_eq!(fake.look(&mut known, 50), all, "warm: {warm}, call {at}: missed for good");
        }
        // Up to the last call about pid 20 (its check when warm, its read when not), as when every process is read.
        assert_eq!(seen_at_once, (1..=calls).map(|at| at <= 6).collect::<Vec<_>>(), "warm: {warm}");
    }
}

/// Exits, zombies and reused pids between looks, with tokens of any age and too few handles.
#[test]
fn finds_what_reading_every_process_finds() {
    let mut seed = 7u64;
    let mut below = |n: u64| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) % n
    };
    let (mut fake, mut known, mut id) = (Fake::new([], 12), Known::new(), 0);
    for now in 0..20_000 {
        for _ in 0..below(6) {
            let pid = 2 + below(24) as i32; // few pids, so nearly all are reused
            match below(4) {
                0 => drop(fake.table.remove(&pid)),
                1 => drop(fake.table.get_mut(&pid).map(|o| o.zombie = true)),
                _ => {
                    id += 1;
                    fake.table.insert(pid, owner(id, now));
                }
            }
        }
        let oldest = now.saturating_sub(below(8));
        assert_eq!(fake.look(&mut known, oldest), fake.all_since(oldest), "at {now}");
        assert_eq!(fake.handles.get(), 12 - known.len(), "at {now}: closed when no longer known");
        assert!(known.keys().all(|pid| fake.table.contains_key(pid)), "at {now}: forgotten when no longer listed");
    }
}

#[test]
fn a_stat_line_parses_with_any_name() {
    let line = |name: &[u8], state: &str| {
        [b"42 (", name, format!(") {state} 7 {}991 5 5\n", "0 ".repeat(17)).as_bytes()].concat()
    };
    for name in [&b"sh"[..], b"a) Z 1 (b", b") ", b"caf\xc3"] {
        assert_eq!(parse_stat(&line(name, "S")), Some((7, 991)), "{name:?}");
        assert_eq!(parse_stat(&line(name, "Z")), None, "{name:?}");
    }
    assert_eq!(parse_stat(b"42 (sh) S 7 0 0\n"), Some((7, u64::MAX)), "no start");
}

/// The kernel's part, with one process.
#[test]
#[cfg(target_os = "linux")]
fn a_pidfd_reports_the_exit_while_the_pid_is_still_taken() {
    let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
    let pid = child.id() as i32;
    let mut look = proc::Proc::new(i32::MAX);
    let handle = look.open(pid).expect("Linux 5.3 or later");
    assert!(!look.exited(&handle));

    child.kill().unwrap();
    // Exited but not reaped: its pid can't go to another process yet.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let flags = libc::WEXITED | libc::WNOWAIT;
    assert_eq!(unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, flags) }, 0);
    assert!(look.exited(&handle));
    assert!(std::path::Path::new(&format!("/proc/{pid}")).exists() && look.stat(pid).is_none(), "a zombie");
    child.wait().unwrap();
}

/// So they take none of the files this process may open.
#[test]
#[cfg(target_os = "linux")]
fn pidfds_are_kept_in_a_file_table_of_their_own() {
    let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
    let pid = child.id() as i32;
    let (_, _, started) = *processes(0).iter().find(|p| p.0 == pid).expect("it runs");
    assert!(processes(started).iter().any(|p| p.0 == pid));
    assert!(!processes(started + 1).iter().any(|p| p.0 == pid));

    let read = |path: std::path::PathBuf| std::fs::read_to_string(path).unwrap_or_default();
    let pidfds = |thread: &std::path::Path| -> Vec<i32> {
        let files = std::fs::read_dir(thread.join("fdinfo")).unwrap().flatten();
        files.filter_map(|f| read(f.path()).lines().find_map(|l| l.strip_prefix("Pid:")?.trim().parse().ok())).collect()
    };
    let mut threads = std::fs::read_dir("/proc/self/task").unwrap().flatten().map(|t| t.path());
    match threads.find(|t| read(t.join("comm")).trim() == KEEPER_NAME) {
        Some(keeper) => assert!(!pidfds(&keeper).is_empty(), "kept there"),
        None => eprintln!("no file table of its own (Linux 5.9): every process was read"),
    }
    assert!(!pidfds("/proc/thread-self".as_ref()).contains(&pid), "but not here");
    child.kill().unwrap();
    child.wait().unwrap();
}

/// Then every caller reads for itself, all at once, rather than waiting for a thread that still has to read most.
#[test]
#[cfg(target_os = "linux")]
fn the_thread_ends_once_a_process_cannot_be_held() {
    let answered = |last| {
        let (ask, asked) = std::sync::mpsc::channel();
        let answers = [(); 2].map(|()| {
            let (answer, answered) = std::sync::mpsc::channel();
            ask.send((0, answer)).unwrap();
            answered
        });
        drop(ask);
        proc::keep(asked, last);
        answers.map(|a| a.recv().is_ok_and(|found| found.iter().any(|p| p.0 == std::process::id() as i32)))
    };
    assert_eq!(answered(0), [true, false]);
    // Within what this process may open.
    if processes(0).len() < 500 {
        assert_eq!(answered(i32::MAX), [true, true]);
    }
}
