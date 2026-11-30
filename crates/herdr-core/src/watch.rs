//! `file.watch` / `file.unwatch`: core looks at a folder (or file) every
//! second and sends subscribers a `file` event naming the paths under it that
//! were added, changed or removed. Looking is bounded: at most `MAX_WATCHES`
//! watches, `MAX_PATHS` entries each, and nothing inside a `.git` folder.

use crate::rpc::RpcError;
use crate::runtime::{Core, now_ms};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

pub const MAX_WATCHES: usize = 32;
pub const MAX_PATHS: usize = 5000;
const EVERY: Duration = Duration::from_secs(1);
/// The longest a watch waits between looks while nothing changes or its folder is too big to see whole.
const SLOWEST: Duration = Duration::from_secs(5);

#[derive(Deserialize, JsonSchema)]
pub struct FileWatchParams {
    /// A folder or file: absolute, or from the core's folder (with `on`, that machine's home).
    pub path: String,
    /// On another machine (see `hc machine ls`); its events arrive with `machine`.
    #[serde(default)]
    pub on: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub struct FileWatchResult {
    /// Names this watch in its `file` events, in `events.subscribe {watches}` and in file.unwatch.
    pub watch: String,
    /// The folder or file looked at.
    pub path: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct FileUnwatchParams {
    pub watch: String,
    #[serde(default)]
    pub on: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub struct FileUnwatchResult {
    pub watch: String,
    /// It stopped: nobody else watched the same path.
    pub removed: bool,
}

/// What one look saw of one path: enough to tell it changed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stamp {
    dir: bool,
    len: u64,
    modified: Option<SystemTime>,
}

pub type Scan = BTreeMap<String, Stamp>;

struct Watch {
    root: PathBuf,
    /// file.watch calls on this path not yet answered by file.unwatch.
    held: u32,
    seen: Scan,
    every: Duration,
    due: std::time::Instant,
}

#[derive(Default)]
struct Watches {
    next: u64,
    by_id: BTreeMap<String, Watch>,
    polling: bool,
}

static WATCHES: Mutex<Watches> = Mutex::new(Watches { next: 0, by_id: BTreeMap::new(), polling: false });

fn watches() -> std::sync::MutexGuard<'static, Watches> {
    WATCHES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How long to wait before the next look: at once again after a change, else
/// twice as long, up to `SLOWEST` (a look that hit `MAX_PATHS` also slows down).
pub fn next_every(every: Duration, changed: bool, capped: bool) -> Duration {
    match changed && !capped {
        true => EVERY,
        false => (every * 2).min(SLOWEST),
    }
}

/// Paths added, removed or changed between two looks, in path order, at most `MAX_PATHS`.
pub fn changed(before: &Scan, after: &Scan) -> (Vec<String>, bool) {
    let gone = before.keys().filter(|p| !after.contains_key(*p));
    let new_or_changed = after.iter().filter(|(p, s)| before.get(*p) != Some(s)).map(|(p, _)| p);
    let mut paths: Vec<String> = gone.chain(new_or_changed).cloned().collect();
    paths.sort();
    let limited = paths.len() > MAX_PATHS;
    paths.truncate(MAX_PATHS);
    (paths, limited)
}

/// Everything under `root` (the root itself as `""` when it is a file), links
/// not followed, `.git` contents skipped, at most `MAX_PATHS` entries.
pub fn scan(root: &Path) -> Scan {
    let stamp = |m: &std::fs::Metadata| Stamp { dir: m.is_dir(), len: m.len(), modified: m.modified().ok() };
    let mut seen = Scan::new();
    match std::fs::symlink_metadata(root) {
        Ok(m) if !m.is_dir() => {
            seen.insert(String::new(), stamp(&m));
            return seen;
        }
        Err(_) => return seen,
        Ok(_) => {}
    }
    let mut queue = vec![String::new()];
    while let Some(rel) = queue.pop() {
        let Ok(entries) = std::fs::read_dir(root.join(&rel)) else { continue };
        for entry in entries.flatten() {
            if seen.len() == MAX_PATHS {
                return seen;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() && name != ".git" {
                queue.push(path.clone());
            }
            seen.insert(path, stamp(&meta));
        }
    }
    seen
}

pub async fn watch(core: &Arc<Core>, p: FileWatchParams, from_afar: bool) -> Result<FileWatchResult, RpcError> {
    let root = PathBuf::from(crate::exec::folder(Some(&p.path), from_afar));
    let root = std::fs::canonicalize(&root)
        .map_err(|_| RpcError::new("not_found", format!("no file or folder {}", root.display()), ""))?;
    let path = root.display().to_string();
    if let Some((id, w)) = watches().by_id.iter_mut().find(|(_, w)| w.root == root) {
        w.held += 1;
        return Ok(FileWatchResult { watch: id.clone(), path });
    }
    let first = {
        let root = root.clone();
        tokio::task::spawn_blocking(move || scan(&root)).await.map_err(|e| RpcError::internal(e.to_string()))?
    };
    let mut all = watches();
    if let Some((id, w)) = all.by_id.iter_mut().find(|(_, w)| w.root == root) {
        w.held += 1;
        return Ok(FileWatchResult { watch: id.clone(), path });
    }
    if all.by_id.len() >= MAX_WATCHES {
        return Err(RpcError::new("unavailable", format!("{MAX_WATCHES} watches are running"), "unwatch one first"));
    }
    all.next += 1;
    let id = format!("w{}", all.next);
    let due = std::time::Instant::now() + EVERY;
    all.by_id.insert(id.clone(), Watch { root, held: 1, seen: first, every: EVERY, due });
    if !all.polling {
        all.polling = true;
        tokio::spawn(poll(core.clone()));
    }
    Ok(FileWatchResult { watch: id, path })
}

pub fn unwatch(p: FileUnwatchParams) -> Result<FileUnwatchResult, RpcError> {
    let mut all = watches();
    let Some(w) = all.by_id.get_mut(&p.watch) else {
        return Err(RpcError::new("not_found", format!("no watch {}", p.watch), "it was unwatched already"));
    };
    w.held -= 1;
    let removed = w.held == 0;
    if removed {
        all.by_id.remove(&p.watch);
    }
    Ok(FileUnwatchResult { watch: p.watch, removed })
}

/// Looks at each watch when it is due, while there is one and the core runs.
async fn poll(core: Arc<Core>) {
    loop {
        tokio::time::sleep(EVERY).await;
        let roots: Vec<(String, PathBuf)> = {
            let mut all = watches();
            if all.by_id.is_empty() || core.lock().stopping {
                all.polling = false;
                return;
            }
            let now = std::time::Instant::now();
            all.by_id.iter().filter(|(_, w)| w.due <= now).map(|(id, w)| (id.clone(), w.root.clone())).collect()
        };
        for (id, root) in roots {
            let Ok(now) = tokio::task::spawn_blocking(move || scan(&root)).await else { continue };
            let (paths, limited, root) = {
                let mut all = watches();
                let Some(w) = all.by_id.get_mut(&id) else { continue };
                let capped = now.len() >= MAX_PATHS;
                let (paths, limited) = changed(&w.seen, &now);
                w.every = next_every(w.every, !paths.is_empty(), capped);
                w.due = std::time::Instant::now() + w.every;
                w.seen = now;
                (paths, limited, w.root.display().to_string())
            };
            if !paths.is_empty() {
                let data = json!({"watch": id, "path": root, "paths": paths, "limited": limited, "at": now_ms()});
                core.file_event(&mut core.lock(), &id, data, None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp(len: u64) -> Stamp {
        Stamp { dir: false, len, modified: None }
    }

    #[test]
    fn changes_are_what_came_went_or_differs_in_path_order() {
        let before: Scan = [("a".into(), stamp(1)), ("b".into(), stamp(1)), ("c".into(), stamp(1))].into();
        let after: Scan = [("a".into(), stamp(1)), ("b".into(), stamp(2)), ("d".into(), stamp(1))].into();
        assert_eq!(changed(&before, &after), (vec!["b".into(), "c".into(), "d".into()], false));
        assert_eq!(changed(&after, &after), (vec![], false));
        let many: Scan = (0..=MAX_PATHS).map(|i| (format!("f{i:05}"), stamp(0))).collect();
        let (paths, limited) = changed(&Scan::new(), &many);
        assert_eq!((paths.len(), limited), (MAX_PATHS, true));
    }

    #[test]
    fn quiet_or_too_big_watches_slow_down_and_a_change_speeds_them_up() {
        let slower: Vec<u64> = std::iter::successors(Some(EVERY), |e| Some(next_every(*e, false, false)))
            .take(5)
            .map(|e| e.as_millis() as u64)
            .collect();
        assert_eq!(slower, [1000, 2000, 4000, 5000, 5000]);
        assert_eq!(next_every(SLOWEST, true, false), EVERY, "a change: look again soon");
        assert_eq!(next_every(EVERY, true, true), Duration::from_secs(2), "too big to see whole: slow down anyway");
    }

    #[test]
    fn a_look_stops_at_its_bound_and_never_enters_git() {
        let dir = crate::test_tmp().join(format!("hc-watch-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".git/objects")).unwrap();
        std::fs::write(dir.join(".git/objects/x"), "").unwrap();
        std::fs::write(dir.join("a"), "").unwrap();
        assert_eq!(scan(&dir).into_keys().collect::<Vec<_>>(), [".git", "a"]);
        for i in 0..MAX_PATHS {
            std::fs::write(dir.join(format!("f{i}")), "").unwrap();
        }
        assert_eq!(scan(&dir).len(), MAX_PATHS);
        assert_eq!(scan(&dir.join("a")).into_keys().collect::<Vec<_>>(), [""], "a file is its own one path");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
