//! What git's fixed-flag output means, and which names and paths a call may
//! hand to git. No IO: `api/git.rs` runs git and keeps the grants.

use crate::rpc::RpcError;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::{Component, Path};

/// Rows one reply gives (files, branches, worktrees); `limited` says more matched.
pub const MAX_ITEMS: usize = 5000;

/// How a file differs, in the index (`staged`) or the work tree (`unstaged`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Change {
    Modified,
    Typechange,
    Added,
    Deleted,
    Renamed,
    Copied,
    Unmerged,
    Untracked,
}

/// What a person lets the agents in a repository do. Everything else needs none.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema)]
pub enum Grant {
    #[serde(rename = "git.commit")]
    Commit,
    #[serde(rename = "git.checkout")]
    Checkout,
    #[serde(rename = "git.worktree.remove")]
    WorktreeRemove,
    #[serde(rename = "git.discard")]
    Discard,
}

#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
pub struct GitFile {
    /// From the work tree's root, as git names it.
    pub path: String,
    /// The path it was renamed or copied from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    pub staged: Option<Change>,
    pub unstaged: Option<Change>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, JsonSchema)]
pub struct Branch {
    /// The branch; null when HEAD is detached.
    pub branch: Option<String>,
    /// HEAD's commit; null before the first commit.
    pub head: Option<String>,
    pub upstream: Option<String>,
    pub ahead: u64,
    pub behind: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, JsonSchema)]
pub struct BranchRow {
    /// `main`, or `origin/main` for a remote one.
    pub name: String,
    pub sha: String,
    pub upstream: Option<String>,
    pub remote: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, JsonSchema)]
pub struct Worktree {
    pub path: String,
    pub head: Option<String>,
    /// Its branch; null when detached or bare.
    pub branch: Option<String>,
    pub detached: bool,
    pub bare: bool,
    pub locked: bool,
    pub prunable: bool,
}

/// `git status --porcelain=v2 --branch -z`: the branch, then at most
/// `MAX_ITEMS` files and whether there were more.
pub fn status(out: &[u8]) -> (Branch, Vec<GitFile>, bool) {
    let text = String::from_utf8_lossy(out);
    let mut fields = text.split('\0').filter(|f| !f.is_empty());
    let (mut branch, mut files, mut limited) = (Branch::default(), Vec::new(), false);
    while let Some(field) = fields.next() {
        let (kind, rest) = field.split_once(' ').unwrap_or((field, ""));
        let file = match kind {
            "#" => {
                header(&mut branch, rest);
                continue;
            }
            "1" => changed(rest, 6, None),
            "2" => {
                let from = fields.next().map(String::from);
                changed(rest, 7, from)
            }
            "u" => rest.splitn(10, ' ').nth(9).map(|path| GitFile {
                path: path.into(),
                from: None,
                staged: Some(Change::Unmerged),
                unstaged: Some(Change::Unmerged),
            }),
            "?" => Some(GitFile { path: rest.into(), from: None, staged: None, unstaged: Some(Change::Untracked) }),
            _ => None,
        };
        match file {
            Some(_) if files.len() == MAX_ITEMS => limited = true,
            Some(file) => files.push(file),
            None => {}
        }
    }
    (branch, files, limited)
}

fn header(branch: &mut Branch, line: &str) {
    let (key, value) = line.split_once(' ').unwrap_or((line, ""));
    match key {
        "branch.oid" => branch.head = (value != "(initial)").then(|| value.into()),
        "branch.head" => branch.branch = (value != "(detached)").then(|| value.into()),
        "branch.upstream" => branch.upstream = Some(value.into()),
        "branch.ab" => {
            let mut counts = value.split(' ').map(|n| n.trim_start_matches(['+', '-']).parse().unwrap_or(0));
            branch.ahead = counts.next().unwrap_or(0);
            branch.behind = counts.next().unwrap_or(0);
        }
        _ => {}
    }
}

/// A `1` or `2` row: `XY`, `between` fields, then the path (which may hold spaces).
fn changed(rest: &str, between: usize, from: Option<String>) -> Option<GitFile> {
    let mut parts = rest.splitn(between + 2, ' ');
    let xy = parts.next()?.as_bytes();
    let path = parts.nth(between)?;
    Some(GitFile { path: path.into(), from, staged: change(*xy.first()?), unstaged: change(*xy.get(1)?) })
}

fn change(c: u8) -> Option<Change> {
    match c {
        b'M' => Some(Change::Modified),
        b'T' => Some(Change::Typechange),
        b'A' => Some(Change::Added),
        b'D' => Some(Change::Deleted),
        b'R' => Some(Change::Renamed),
        b'C' => Some(Change::Copied),
        b'U' => Some(Change::Unmerged),
        _ => None,
    }
}

/// The `for-each-ref` format `branches` reads: NUL-separated, one ref a line.
pub const BRANCH_FORMAT: &str = "--format=%(refname)%00%(objectname)%00%(upstream:short)%00%(HEAD)";

/// Local and remote branches (not a remote's `HEAD`), the current one, and
/// whether there were more than `MAX_ITEMS`.
pub fn branches(out: &[u8]) -> (Vec<BranchRow>, Option<String>, bool) {
    let text = String::from_utf8_lossy(out);
    let (mut rows, mut current, mut limited) = (Vec::new(), None, false);
    for line in text.lines() {
        let mut f = line.split('\0');
        let (Some(refname), Some(sha), Some(upstream), Some(head)) = (f.next(), f.next(), f.next(), f.next()) else {
            continue;
        };
        let (name, remote) = match (refname.strip_prefix("refs/heads/"), refname.strip_prefix("refs/remotes/")) {
            (Some(name), _) => (name, false),
            (None, Some(name)) if !name.ends_with("/HEAD") => (name, true),
            _ => continue,
        };
        if head == "*" {
            current = Some(name.to_string());
        }
        if rows.len() == MAX_ITEMS {
            limited = true;
            continue;
        }
        let upstream = (!upstream.is_empty()).then(|| upstream.to_string());
        rows.push(BranchRow { name: name.into(), sha: sha.into(), upstream, remote });
    }
    (rows, current, limited)
}

/// `git worktree list --porcelain -z`: one worktree per run of fields, each
/// run ended by an empty field.
pub fn worktrees(out: &[u8]) -> (Vec<Worktree>, bool) {
    let text = String::from_utf8_lossy(out);
    let (mut rows, mut limited) = (Vec::new(), false);
    let mut row: Option<Worktree> = None;
    for field in text.split('\0') {
        let (key, value) = field.split_once(' ').unwrap_or((field, ""));
        match (key, row.as_mut()) {
            ("worktree", _) => row = Some(Worktree { path: value.into(), ..Worktree::default() }),
            ("HEAD", Some(w)) => w.head = Some(value.into()),
            ("branch", Some(w)) => w.branch = Some(value.strip_prefix("refs/heads/").unwrap_or(value).into()),
            ("detached", Some(w)) => w.detached = true,
            ("bare", Some(w)) => w.bare = true,
            ("locked", Some(w)) => w.locked = true,
            ("prunable", Some(w)) => w.prunable = true,
            ("", Some(_)) => match row.take() {
                Some(_) if rows.len() == MAX_ITEMS => limited = true,
                Some(w) => rows.push(w),
                None => {}
            },
            _ => {}
        }
    }
    (rows, limited)
}

/// A path inside the work tree, from its root: never absolute, never `..`,
/// so no call reaches a file outside the repository it names.
pub fn inside(path: &str) -> Result<&str, RpcError> {
    let p = Path::new(path);
    let escapes = p.components().any(|c| !matches!(c, Component::Normal(_) | Component::CurDir));
    if path.is_empty() || path.contains('\0') || escapes {
        return Err(RpcError::invalid_params(format!("{path:?}: a path from the work tree's root, without ..")));
    }
    Ok(path)
}

/// Paths for a call that changes files: at least one, each inside.
pub fn paths(paths: &[String]) -> Result<Vec<&str>, RpcError> {
    if paths.is_empty() {
        return Err(RpcError::invalid_params("name at least one path"));
    }
    paths.iter().map(|p| inside(p)).collect()
}

/// A branch name that can never be read as a flag; git then checks the rest
/// (`check-ref-format --branch`).
pub fn branch_name(name: &str) -> Result<&str, RpcError> {
    if name.is_empty() || name.starts_with('-') || name.contains('\0') {
        return Err(RpcError::invalid_params(format!("{name:?} is not a branch name")));
    }
    Ok(name)
}

/// Whether `caller` is a terminal, here (`t3`) or on a machine (`desktop/t3`):
/// that is an agent, and the person's grant decides its commits.
pub fn is_agent(caller: Option<&str>) -> bool {
    caller.and_then(|c| c.rsplit('/').next()).and_then(crate::terminals::parse_id).is_some()
}

/// Refuses an agent the write `want` unless the person granted it for this repository.
pub fn check(granted: &[Grant], want: Grant, caller: Option<&str>) -> Result<(), RpcError> {
    if !is_agent(caller) || granted.contains(&want) {
        return Ok(());
    }
    let name = serde_json::to_value(want).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
    Err(RpcError::new(
        "needs_grant",
        format!("{name} by an agent needs the person's grant for this repository"),
        "ask the person: they grant it with grant.set, or make the change themselves",
    ))
}

#[cfg(test)]
mod tests;
