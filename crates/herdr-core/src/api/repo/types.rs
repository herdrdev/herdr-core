use crate::git::{Branch, BranchRow, GitFile, Grant, Worktree};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// A git work tree here or on a machine.
#[derive(Deserialize, JsonSchema)]
pub struct GitAt {
    /// A folder in the work tree: absolute, or from the core's folder (with
    /// `on`, that machine's home). Paths in params and results are from the
    /// work tree's root.
    pub folder: String,
    /// On another machine (see `hc machine ls`).
    #[serde(default)]
    pub on: Option<String>,
    /// Who is calling (`HC_TERMINAL_ID` inside a terminal). A terminal is an
    /// agent: it needs the person's grant to commit, check out or remove a worktree.
    #[serde(default)]
    pub caller: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub struct GitStatus {
    /// The work tree's root.
    pub root: String,
    #[serde(flatten)]
    pub branch: Branch,
    /// Changed, unmerged and untracked files (each untracked file, not its folder).
    pub files: Vec<GitFile>,
    /// More files changed than the 5,000 given.
    pub limited: bool,
}

#[derive(Deserialize, JsonSchema)]
pub struct GitDiffParams {
    #[serde(flatten)]
    pub at: GitAt,
    /// Only these paths (default: every tracked change).
    #[serde(default)]
    pub paths: Vec<String>,
    /// The index against HEAD instead of the work tree against the index.
    #[serde(default)]
    pub staged: bool,
}

#[derive(Serialize, JsonSchema)]
pub struct GitDiff {
    /// A unified diff, without colour.
    pub text: String,
    /// It was longer than the 8 MB given.
    pub limited: bool,
}

#[derive(Deserialize, JsonSchema)]
pub struct GitPathsParams {
    #[serde(flatten)]
    pub at: GitAt,
    /// Paths taken as written: no globs, no flags, nothing outside the work tree.
    pub paths: Vec<String>,
}

#[derive(Serialize, JsonSchema)]
pub struct GitDiscard {
    /// A ref keeping what was dropped (`refs/herdr/discarded/<utc>-<id>`):
    /// `git restore --source=<saved> -- <path>` brings a file back.
    pub saved: String,
    pub status: GitStatus,
}

#[derive(Deserialize, JsonSchema)]
pub struct GitCommitParams {
    #[serde(flatten)]
    pub at: GitAt,
    /// The commit message (comments and surrounding blank lines are stripped).
    pub message: String,
    /// Commit only these paths, as they are in the work tree (default: what is staged).
    #[serde(default)]
    pub paths: Vec<String>,
}

#[derive(Serialize, JsonSchema)]
pub struct GitCommit {
    pub sha: String,
    pub status: GitStatus,
}

#[derive(Deserialize, JsonSchema)]
pub struct GitCheckoutParams {
    #[serde(flatten)]
    pub at: GitAt,
    pub branch: String,
    /// Make the branch at HEAD first.
    #[serde(default)]
    pub create: bool,
}

#[derive(Serialize, JsonSchema)]
pub struct GitBranches {
    /// The branch HEAD is on; null when detached.
    pub current: Option<String>,
    /// Local branches, then remote ones, by name.
    pub items: Vec<BranchRow>,
    pub limited: bool,
}

#[derive(Deserialize, JsonSchema)]
pub struct GitWorktreeAddParams {
    #[serde(flatten)]
    pub at: GitAt,
    /// Where the new worktree goes: absolute, or from the work tree's root.
    pub path: String,
    pub branch: String,
    /// Make the branch at HEAD first.
    #[serde(default)]
    pub create: bool,
}

#[derive(Deserialize, JsonSchema)]
pub struct GitWorktreeRemoveParams {
    #[serde(flatten)]
    pub at: GitAt,
    /// The worktree: absolute, or from the work tree's root.
    pub path: String,
    /// Remove it even with changes or untracked files in it.
    #[serde(default)]
    pub force: bool,
}

#[derive(Serialize, JsonSchema)]
pub struct GitWorktrees {
    /// The main work tree first.
    pub items: Vec<Worktree>,
    pub limited: bool,
}

#[derive(Deserialize, JsonSchema)]
pub struct GrantSetParams {
    #[serde(flatten)]
    pub at: GitAt,
    /// Everything agents may do in this repository; empty takes all back.
    pub grants: Vec<Grant>,
}

#[derive(Serialize, JsonSchema)]
pub struct Grants {
    /// The repository the grants are kept for: its common git folder, shared by its worktrees.
    pub repo: String,
    pub grants: Vec<Grant>,
}
