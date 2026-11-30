//! `git.*` and `grant.*`: a work tree's changes through git with fixed flags,
//! run like `machine.exec` (contained, bounded, timed out). Agents need the
//! person's grant, kept per repository, to commit, check out or remove a worktree.

use super::*;
use crate::git::{self as decide, Grant};
use std::path::Path;

mod discard;
mod grants;
mod types;
pub use types::*;

const READ_S: f64 = 60.0;
/// Writes run hooks (commit) or copy a tree (worktree add).
const WRITE_S: f64 = 300.0;
/// No prompt, pager or colour; paths literal (no globs or `:(magic)`); output in the C locale.
const ENV: &[(&str, &str)] = &[
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_LITERAL_PATHSPECS", "1"),
    ("GIT_OPTIONAL_LOCKS", "0"),
    ("GIT_PAGER", "cat"),
    ("LC_ALL", "C"),
];

struct Repo {
    root: String,
    /// The common git folder: one repository, whichever worktree.
    common: String,
}

struct Out {
    stdout: Vec<u8>,
    truncated: bool,
}

async fn git(core: Ctx<'_>, cwd: &str, args: &[&str], input: Option<&[u8]>, secs: f64) -> Result<Out, RpcError> {
    run_git(core, cwd, args, &[], input, secs).await
}

/// Git with more environment (a scratch index, an identity), as a write.
async fn git_in(
    core: Ctx<'_>,
    cwd: &str,
    args: &[&str],
    extra: &[(String, String)],
    input: Option<&[u8]>,
) -> Result<Out, RpcError> {
    run_git(core, cwd, args, extra, input, WRITE_S).await
}

async fn run_git(
    core: Ctx<'_>,
    cwd: &str,
    args: &[&str],
    extra: &[(String, String)],
    input: Option<&[u8]>,
    secs: f64,
) -> Result<Out, RpcError> {
    let fixed = ["git", "--no-pager", "-c", "core.quotepath=off", "-c", "color.ui=false"];
    let argv = fixed.iter().chain(args).map(|a| a.to_string()).collect();
    let own = ENV.iter().map(|(k, v)| (k.to_string(), v.to_string()));
    let env = own.chain(extra.iter().cloned()).map(|(k, v)| Label(k, v)).collect();
    let p = ExecParams {
        argv,
        line: None,
        on: None,
        cwd: Some(cwd.into()),
        env,
        timeout: Some(secs),
        input: input.map(crate::put::encode),
        stdin: false,
    };
    let r = crate::exec::run(core, p, false).await?;
    let decoded = |s: &str| crate::put::decode(s).unwrap_or_default();
    let (stdout, stderr) = (decoded(&r.stdout), decoded(&r.stderr));
    if r.timed_out {
        return Err(RpcError::new("git_failed", format!("git {} took over {secs} s", args[0]), ""));
    }
    if r.code != Some(0) {
        let said = String::from_utf8_lossy(if stderr.is_empty() { &stdout } else { &stderr });
        let said: String = said.trim().chars().take(2000).collect();
        return Err(RpcError::new("git_failed", format!("git {}: {said}", args[0]), ""));
    }
    Ok(Out { stdout, truncated: r.truncated })
}

async fn repo(core: Ctx<'_>, at: &GitAt) -> Result<Repo, RpcError> {
    let folder = crate::exec::folder(Some(&at.folder), from_afar(core));
    let not_a_repo = || RpcError::new("not_found", format!("{folder} is not in a git work tree"), "");
    if !Path::new(&folder).is_dir() {
        return Err(not_a_repo());
    }
    let args = ["rev-parse", "--path-format=absolute", "--show-toplevel", "--git-common-dir"];
    let out = git(core, &folder, &args, None, READ_S).await.map_err(|e| match e.kind.as_str() {
        "git_failed" => not_a_repo(),
        _ => e,
    })?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut lines = text.lines();
    match (lines.next(), lines.next()) {
        (Some(root), Some(common)) => Ok(Repo { root: root.into(), common: common.into() }),
        _ => Err(not_a_repo()),
    }
}

async fn granted(core: Ctx<'_>, repo: &Repo, want: Grant, caller: Option<&str>) -> Result<(), RpcError> {
    let (state, key) = (core.paths.state.clone(), repo.common.clone());
    let have = blocking(move || Ok(grants::get(&state, &key))).await?;
    decide::check(&have, want, caller)
}

async fn status(core: Ctx<'_>, repo: &Repo) -> Result<GitStatus, RpcError> {
    let args = ["status", "--porcelain=v2", "--branch", "-z", "--untracked-files=all"];
    let out = git(core, &repo.root, &args, None, READ_S).await?;
    let (branch, files, limited) = decide::status(&out.stdout);
    Ok(GitStatus { root: repo.root.clone(), branch, files, limited: limited || out.truncated })
}

/// `args`, `--`, then each path checked to be inside the work tree.
async fn on_paths(core: Ctx<'_>, p: &GitPathsParams, args: &[&str]) -> Result<GitStatus, RpcError> {
    let paths = decide::paths(&p.paths)?;
    let repo = repo(core, &p.at).await?;
    let argv: Vec<&str> = args.iter().copied().chain(["--"]).chain(paths).collect();
    git(core, &repo.root, &argv, None, WRITE_S).await?;
    status(core, &repo).await
}

/// A name git accepts for a branch, never a flag.
async fn branch(core: Ctx<'_>, repo: &Repo, name: &str) -> Result<(), RpcError> {
    let name = decide::branch_name(name)?;
    let checked = git(core, &repo.root, &["check-ref-format", "--branch", name], None, READ_S).await;
    checked.map(drop).map_err(|e| match e.kind.as_str() {
        "git_failed" => RpcError::invalid_params(format!("{name:?} is not a branch name")),
        _ => e,
    })
}

async fn worktrees(core: Ctx<'_>, repo: &Repo) -> Result<GitWorktrees, RpcError> {
    let out = git(core, &repo.root, &["worktree", "list", "--porcelain", "-z"], None, READ_S).await?;
    let (items, limited) = decide::worktrees(&out.stdout);
    Ok(GitWorktrees { items, limited: limited || out.truncated })
}

fn from_root(repo: &Repo, path: &str) -> String {
    Path::new(&repo.root).join(path).display().to_string()
}

pub(super) async fn git_status(core: Ctx<'_>, p: GitAt) -> Result<GitStatus, RpcError> {
    status(core, &repo(core, &p).await?).await
}

pub(super) async fn git_diff(core: Ctx<'_>, p: GitDiffParams) -> Result<GitDiff, RpcError> {
    let paths: Vec<&str> = p.paths.iter().map(|path| decide::inside(path)).collect::<Result<_, _>>()?;
    let repo = repo(core, &p.at).await?;
    let mut args = vec!["diff", "--no-color", "--no-ext-diff", "--no-textconv"];
    if p.staged {
        args.push("--cached");
    }
    args.push("--");
    args.extend(paths);
    let out = git(core, &repo.root, &args, None, READ_S).await?;
    Ok(GitDiff { text: String::from_utf8_lossy(&out.stdout).into_owned(), limited: out.truncated })
}

pub(super) async fn git_stage(core: Ctx<'_>, p: GitPathsParams) -> Result<GitStatus, RpcError> {
    on_paths(core, &p, &["add", "-A"]).await
}

pub(super) async fn git_unstage(core: Ctx<'_>, p: GitPathsParams) -> Result<GitStatus, RpcError> {
    on_paths(core, &p, &["reset", "-q"]).await
}

pub(super) async fn git_discard(core: Ctx<'_>, p: GitPathsParams) -> Result<GitDiscard, RpcError> {
    let paths = decide::paths(&p.paths)?;
    let repo = repo(core, &p.at).await?;
    granted(core, &repo, Grant::Discard, p.at.caller.as_deref()).await?;
    let saved = discard::save(core, &repo, &paths).await?;
    let argv: Vec<&str> = ["restore", "--worktree", "--"].into_iter().chain(paths).collect();
    git(core, &repo.root, &argv, None, WRITE_S).await?;
    Ok(GitDiscard { saved, status: status(core, &repo).await? })
}

pub(super) async fn git_commit(core: Ctx<'_>, p: GitCommitParams) -> Result<GitCommit, RpcError> {
    if p.message.trim().is_empty() {
        return Err(RpcError::invalid_params("the message is empty"));
    }
    let paths: Vec<&str> = p.paths.iter().map(|path| decide::inside(path)).collect::<Result<_, _>>()?;
    let repo = repo(core, &p.at).await?;
    granted(core, &repo, Grant::Commit, p.at.caller.as_deref()).await?;
    let mut args = vec!["commit", "-q", "--cleanup=strip", "-F", "-"];
    if !paths.is_empty() {
        args.extend(["--only", "--"]);
        args.extend(paths);
    }
    git(core, &repo.root, &args, Some(p.message.as_bytes()), WRITE_S).await?;
    let head = git(core, &repo.root, &["rev-parse", "HEAD"], None, READ_S).await?;
    let sha = String::from_utf8_lossy(&head.stdout).trim().to_string();
    Ok(GitCommit { sha, status: status(core, &repo).await? })
}

pub(super) async fn git_checkout(core: Ctx<'_>, p: GitCheckoutParams) -> Result<GitStatus, RpcError> {
    let repo = repo(core, &p.at).await?;
    branch(core, &repo, &p.branch).await?;
    granted(core, &repo, Grant::Checkout, p.at.caller.as_deref()).await?;
    let name = p.branch.as_str();
    let args = if p.create { vec!["switch", "-c", name] } else { vec!["switch", name] };
    git(core, &repo.root, &args, None, WRITE_S).await?;
    status(core, &repo).await
}

pub(super) async fn git_branches(core: Ctx<'_>, p: GitAt) -> Result<GitBranches, RpcError> {
    let repo = repo(core, &p).await?;
    let args = ["for-each-ref", decide::BRANCH_FORMAT, "refs/heads", "refs/remotes"];
    let out = git(core, &repo.root, &args, None, READ_S).await?;
    let (items, current, limited) = decide::branches(&out.stdout);
    Ok(GitBranches { current, items, limited: limited || out.truncated })
}

pub(super) async fn git_worktree_list(core: Ctx<'_>, p: GitAt) -> Result<GitWorktrees, RpcError> {
    worktrees(core, &repo(core, &p).await?).await
}

pub(super) async fn git_worktree_add(core: Ctx<'_>, p: GitWorktreeAddParams) -> Result<GitWorktrees, RpcError> {
    let repo = repo(core, &p.at).await?;
    branch(core, &repo, &p.branch).await?;
    let (path, name) = (from_root(&repo, &p.path), p.branch.as_str());
    let args = if p.create {
        vec!["worktree", "add", "-b", name, "--", path.as_str()]
    } else {
        vec!["worktree", "add", "--", path.as_str(), name]
    };
    git(core, &repo.root, &args, None, WRITE_S).await?;
    worktrees(core, &repo).await
}

pub(super) async fn git_worktree_remove(core: Ctx<'_>, p: GitWorktreeRemoveParams) -> Result<GitWorktrees, RpcError> {
    let repo = repo(core, &p.at).await?;
    granted(core, &repo, Grant::WorktreeRemove, p.at.caller.as_deref()).await?;
    let path = from_root(&repo, &p.path);
    let mut args = vec!["worktree", "remove"];
    if p.force {
        args.push("--force");
    }
    args.extend(["--", path.as_str()]);
    git(core, &repo.root, &args, None, WRITE_S).await?;
    worktrees(core, &repo).await
}

pub(super) async fn grant_get(core: Ctx<'_>, p: GitAt) -> Result<Grants, RpcError> {
    let repo = repo(core, &p).await?;
    let (state, key) = (core.paths.state.clone(), repo.common.clone());
    let grants = blocking(move || Ok(grants::get(&state, &key))).await?;
    Ok(Grants { repo: repo.common, grants })
}

pub(super) async fn grant_set(core: Ctx<'_>, p: GrantSetParams) -> Result<Grants, RpcError> {
    if decide::is_agent(p.at.caller.as_deref()) {
        return Err(RpcError::new("protected", "only a person grants agents", "ask the person to grant it"));
    }
    let repo = repo(core, &p.at).await?;
    let (state, key) = (core.paths.state.clone(), repo.common.clone());
    let grants = blocking(move || grants::set(&state, &key, p.grants)).await?;
    Ok(Grants { repo: repo.common, grants })
}
