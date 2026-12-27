//! Screens of terminals on their way to disk. The registry writer writes them, each before
//! the registry that follows it, so a record on disk never runs ahead of its screen.
use crate::paths::write_atomic;
use crate::terminals::address;
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

/// What waits for a slow disk may take this much memory: six full default
/// histories. Past it, whoever adds to it waits for the disk. The batch being written
/// comes on top, so twice this at most, besides the entry that goes past it.
const MAX_WAITING: usize = 32 << 20;

/// Counted for every entry besides its screen, so that removals are bounded too.
const ENTRY_COST: usize = 128;

/// What the disk should hold of a terminal.
#[derive(Clone)]
enum Wanted {
    Screen(Arc<[u8]>),
    NoScreen,
    /// The terminal is removed: no screen, and no files put beside it.
    Nothing,
}

impl Wanted {
    fn cost(&self) -> usize {
        ENTRY_COST + if let Wanted::Screen(bytes) = self { bytes.len() } else { 0 }
    }
}

/// One entry per terminal: a newer one replaces what is not on disk yet.
#[derive(Default)]
struct Waiting {
    wanted: BTreeMap<u32, (u64, Wanted)>,
    last: u64,
    /// The cost of all entries.
    cost: usize,
}

impl Waiting {
    fn add(&mut self, id: u32, wanted: Wanted) {
        self.last += 1;
        self.cost += wanted.cost();
        if let Some((_, replaced)) = self.wanted.insert(id, (self.last, wanted)) {
            self.cost -= replaced.cost();
        }
    }

    fn written(&mut self, id: u32, turn: u64) {
        if self.wanted.get(&id).is_some_and(|(now, _)| *now == turn) {
            self.cost -= self.wanted.remove(&id).map_or(0, |(_, wanted)| wanted.cost());
        }
    }
}

pub(crate) struct ScreenFiles {
    state: PathBuf,
    waiting: Mutex<Waiting>,
    /// Held while writing, so files change in the order they were asked for.
    writing: Mutex<()>,
}

impl ScreenFiles {
    pub fn new(state: PathBuf) -> Self {
        Self { state, waiting: Default::default(), writing: Default::default() }
    }

    fn waiting(&self) -> MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn path(&self, id: u32) -> PathBuf {
        self.state.join("screens").join(format!("{}.snap", address(id)))
    }

    /// Call with the core lock held and save the registry after it.
    fn want(&self, id: u32, wanted: Wanted) {
        let cost = {
            let mut waiting = self.waiting();
            waiting.add(id, wanted);
            waiting.cost
        };
        if cost > MAX_WAITING {
            self.write();
        }
    }

    pub fn save(&self, id: u32, screen: Vec<u8>) {
        self.want(id, Wanted::Screen(screen.into()));
    }

    pub fn forget(&self, id: u32) {
        self.want(id, Wanted::NoScreen);
    }

    /// Also removes the files put beside the terminal.
    pub fn remove(&self, id: u32) {
        self.want(id, Wanted::Nothing);
    }

    /// The last saved screen, on disk yet or not.
    pub fn read(&self, id: u32) -> Option<Vec<u8>> {
        let waiting = self.waiting().wanted.get(&id).map(|(_, wanted)| wanted.clone());
        match waiting {
            Some(Wanted::Screen(bytes)) => Some(bytes.to_vec()),
            Some(Wanted::NoScreen | Wanted::Nothing) => None,
            None => std::fs::read(self.path(id)).ok(),
        }
    }

    /// Writes what waits now, not what comes meanwhile: the registry written next may need
    /// a screen that a newer entry already replaces. Waits for the disk.
    pub fn write(&self) {
        let _writing = self.writing.lock().unwrap_or_else(|p| p.into_inner());
        let batch = self.waiting().wanted.clone();
        for (id, (turn, wanted)) in batch {
            self.apply(id, &wanted);
            // Readers got it from memory until now; a newer one stays for the next write.
            self.waiting().written(id, turn);
        }
    }

    fn apply(&self, id: u32, wanted: &Wanted) {
        let path = self.path(id);
        if let Wanted::Screen(bytes) = wanted {
            if let Err(e) = write_atomic(&path, bytes) {
                let _ = writeln!(io::stderr(), "core: cannot save screen of {}: {e}", address(id));
            }
            return;
        }
        let _ = std::fs::remove_file(path);
        if let Wanted::Nothing = wanted {
            let _ = std::fs::remove_dir_all(crate::put::dir(&self.state, id));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The registry being written still names terminal 3, which is removed meanwhile.
    #[cfg(unix)]
    #[test]
    fn a_removal_during_a_write_does_not_take_a_screen_out_of_it() {
        let state = crate::test_tmp().join(format!("hc-screens-{}", crate::platform::random_hex()));
        std::fs::create_dir_all(state.join("screens")).unwrap();
        let files = Arc::new(ScreenFiles::new(state.clone()));
        // Opening either end of a pipe waits for the other one.
        let pipes = [1, 2].map(|id| files.path(id).with_extension("tmp"));
        pipes.iter().for_each(|pipe| crate::runtime::tests::make_pipe(pipe));
        for id in 1..=3 {
            files.save(id, b"screen".to_vec());
        }
        let writer = std::thread::spawn({
            let files = files.clone();
            move || files.write()
        });
        // The write has begun, and gets no further than the second screen.
        drop(std::fs::File::open(&pipes[0]).unwrap());
        files.remove(3);
        drop(std::fs::File::open(&pipes[1]).unwrap());
        writer.join().unwrap();
        let during = (std::fs::read(files.path(3)).ok(), files.read(3));
        files.write();
        let after = (files.path(3).exists(), files.waiting().cost);
        std::fs::remove_dir_all(state).unwrap();
        assert_eq!((during, after), ((Some(b"screen".to_vec()), None), (false, 0)));
    }

    #[test]
    fn screens_past_the_memory_limit_are_written_by_whoever_saves_them() {
        let state = crate::test_tmp().join(format!("hc-screens-{}", crate::platform::random_hex()));
        std::fs::create_dir_all(state.join("screens")).unwrap();
        let files = ScreenFiles::new(state.clone());
        let waiting = |files: &ScreenFiles| files.waiting().wanted.len();
        files.save(1, vec![1; MAX_WAITING / 2 - ENTRY_COST]);
        files.save(2, vec![2; MAX_WAITING / 2 - ENTRY_COST]);
        assert_eq!((waiting(&files), files.path(1).exists()), (2, false));
        files.save(3, vec![3]);
        let written = (waiting(&files), files.path(1).exists(), files.read(3));
        std::fs::remove_dir_all(state).unwrap();
        assert_eq!(written, (0, true, Some(vec![3])));
    }
}
