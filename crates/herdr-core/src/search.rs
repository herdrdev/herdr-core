//! `file.search`: paths under a folder that hold the query's letters in order,
//! case-insensitively, as a palette filters. Inside a git work tree the
//! candidates are what git tracks or would track, so ignored files never show.

use crate::rpc::RpcError;
use crate::runtime::Core;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

/// Rows one search gives at most, and its default.
pub const MAX_ITEMS: usize = 5000;
/// Entries a walk outside git looks at before it stops (`limited`).
const MAX_SCAN: usize = 200_000;

#[derive(Deserialize, JsonSchema)]
pub struct FileSearchParams {
    /// Letters a path must hold in this order, any case; empty matches all.
    pub query: String,
    /// Where to search: absolute, or from the core's folder (with `on`, that machine's home).
    pub folder: String,
    /// On another machine (see `hc machine ls`).
    #[serde(default)]
    pub on: Option<String>,
    /// At most this many rows (default and cap: 5,000).
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Dir,
    File,
    Link,
}

#[derive(Debug, PartialEq, Serialize, JsonSchema)]
pub struct Found {
    /// From the folder searched.
    pub path: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: Kind,
}

#[derive(Serialize, JsonSchema)]
pub struct FileSearchResult {
    /// In path order.
    pub items: Vec<Found>,
    /// More matched than given, or the folder was too big to look at whole.
    pub limited: bool,
}

/// Whether `path` holds every char of `query` (already lowercase) in order.
pub fn matches(query: &[char], path: &str) -> bool {
    let mut want = query.iter().peekable();
    for c in path.chars().flat_map(char::to_lowercase) {
        if want.peek() == Some(&&c) {
            want.next();
        }
    }
    want.peek().is_none()
}

/// Every folder above each path, so folders match by their own path too.
fn with_folders(files: Vec<String>) -> BTreeSet<String> {
    let mut all = BTreeSet::new();
    for file in files {
        let mut cut = file.as_str();
        while let Some((parent, _)) = cut.rsplit_once('/') {
            if !all.insert(parent.to_string()) {
                break;
            }
            cut = parent;
        }
        all.insert(file);
    }
    all
}

fn kind_of(meta: &std::fs::Metadata) -> Kind {
    let t = meta.file_type();
    if t.is_symlink() {
        Kind::Link
    } else if t.is_dir() {
        Kind::Dir
    } else {
        Kind::File
    }
}

/// The paths `git ls-files` gives for `folder`, or `None` outside a work tree.
async fn tracked(core: &Arc<Core>, folder: &str) -> Option<(Vec<String>, bool)> {
    let args = ["git", "-c", "core.quotepath=off", "ls-files", "-z", "--cached", "--others", "--exclude-standard"];
    let p = crate::api::ExecParams {
        argv: args.iter().map(|a| a.to_string()).collect(),
        line: None,
        on: None,
        cwd: Some(folder.into()),
        env: vec![crate::api::Label("LC_ALL".into(), "C".into())],
        timeout: Some(60.0),
        input: None,
        stdin: false,
    };
    let r = crate::exec::run(core, p, false).await.ok().filter(|r| r.code == Some(0))?;
    let out = crate::put::decode(&r.stdout)?;
    let files = String::from_utf8_lossy(&out).split('\0').filter(|f| !f.is_empty()).map(String::from).collect();
    Some((files, r.truncated))
}

/// Everything under `root` (links not followed), at most `MAX_SCAN` entries.
fn walk(root: &Path) -> (Vec<(String, Kind)>, bool) {
    let (mut found, mut queue) = (Vec::new(), vec![String::new()]);
    while let Some(rel) = queue.pop() {
        let Ok(entries) = std::fs::read_dir(root.join(&rel)) else { continue };
        for entry in entries.flatten() {
            if found.len() == MAX_SCAN {
                return (found, true);
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            let Ok(meta) = entry.metadata() else { continue };
            let kind = kind_of(&meta);
            if kind == Kind::Dir {
                queue.push(path.clone());
            }
            found.push((path, kind));
        }
    }
    (found, false)
}

pub async fn search(core: &Arc<Core>, p: FileSearchParams, from_afar: bool) -> Result<FileSearchResult, RpcError> {
    let folder = crate::exec::folder(Some(&p.folder), from_afar);
    match std::fs::metadata(&folder) {
        Err(_) => return Err(RpcError::new("not_found", format!("no folder {folder}"), "")),
        Ok(meta) if !meta.is_dir() => return Err(RpcError::invalid_params(format!("{folder} is not a folder"))),
        Ok(_) => {}
    }
    let limit = p.limit.unwrap_or(MAX_ITEMS).min(MAX_ITEMS);
    let query: Vec<char> = p.query.chars().flat_map(char::to_lowercase).collect();
    let root = Path::new(&folder).to_path_buf();
    let listed = tracked(core, &folder).await;
    tokio::task::spawn_blocking(move || {
        let (candidates, mut limited): (Vec<(String, Option<Kind>)>, bool) = match listed {
            Some((files, cut)) => (with_folders(files).into_iter().map(|f| (f, None)).collect(), cut),
            None => {
                let (mut all, cut) = walk(&root);
                all.sort();
                (all.into_iter().map(|(f, k)| (f, Some(k))).collect(), cut)
            }
        };
        let mut items = Vec::new();
        for (path, kind) in candidates.into_iter().filter(|(path, _)| matches(&query, path)) {
            // Git lists files deleted since they were staged: only what is there now counts.
            let Some(kind) = kind.or_else(|| std::fs::symlink_metadata(root.join(&path)).ok().map(|m| kind_of(&m)))
            else {
                continue;
            };
            if items.len() == limit {
                limited = true;
                break;
            }
            let name = path.rsplit('/').next().unwrap_or(&path).to_string();
            items.push(Found { path, name, kind });
        }
        FileSearchResult { items, limited }
    })
    .await
    .map_err(|e| RpcError::internal(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_match_in_order_in_any_case() {
        let q = |s: &str| s.chars().flat_map(char::to_lowercase).collect::<Vec<_>>();
        assert!(matches(&q("SrcMain"), "src/app/main.rs"));
        assert!(matches(&q(""), "anything"));
        assert!(!matches(&q("mainsrc"), "src/app/main.rs"), "order counts");
        assert!(matches(&q("ü"), "Über.txt"));
    }

    #[test]
    fn folders_above_files_are_candidates_once() {
        let all = with_folders(vec!["a/b/c.rs".into(), "a/b/d.rs".into(), "e".into()]);
        assert_eq!(all.into_iter().collect::<Vec<_>>(), ["a", "a/b", "a/b/c.rs", "a/b/d.rs", "e"]);
    }
}
