//! git: a work tree's status, diffs, stage, commit, branches and worktrees
//! through the API, here or on a machine, always with fixed flags. A caller
//! that is a terminal (an agent) needs the person's grant for that repository
//! to commit, switch branches or remove a worktree.

#![cfg(unix)]

mod common;

use common::*;
use serde_json::{Value, json};

/// A repository with one commit on `main`, in its own folder under the session.
/// The session's root as git reports it: macOS keeps /var/tmp behind a /private symlink.
fn root(s: &Session) -> std::path::PathBuf {
    std::fs::canonicalize(&s.root).unwrap()
}

fn repo(s: &Session, name: &str) -> String {
    let dir = root(s).join(name);
    std::fs::create_dir_all(&dir).unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.name", "Test"],
        &["config", "user.email", "test@example.com"],
    ] {
        assert!(s.program("git").current_dir(&dir).args(args).status().unwrap().success(), "git {args:?}");
    }
    std::fs::write(dir.join("a.txt"), "one\n").unwrap();
    for args in [&["add", "a.txt"][..], &["commit", "-q", "-m", "first"]] {
        assert!(s.program("git").current_dir(&dir).args(args).status().unwrap().success(), "git {args:?}");
    }
    dir.display().to_string()
}

fn ok(reply: Value) -> Value {
    assert!(reply["error"].is_null(), "{reply}");
    reply["result"].clone()
}

fn kind(reply: &Value) -> String {
    reply["error"]["data"]["kind"].as_str().unwrap_or_else(|| panic!("no error: {reply}")).to_string()
}

fn files(status: &Value) -> Vec<(String, String, String)> {
    let mut rows: Vec<_> = status["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            let change = |k: &str| f[k].as_str().unwrap_or("").to_string();
            (f["path"].as_str().unwrap().into(), change("staged"), change("unstaged"))
        })
        .collect();
    rows.sort();
    rows
}

#[test]
fn a_person_reads_stages_commits_and_switches_branches() {
    let s = Session::new();
    s.json(&["server", "status"]);
    let dir = repo(&s, "work");
    let mut c = s.connect();
    std::fs::write(format!("{dir}/a.txt"), "one\ntwo\n").unwrap();
    std::fs::write(format!("{dir}/-rf"), "a file named like a flag\n").unwrap();
    std::fs::write(format!("{dir}/*"), "a file named like a glob\n").unwrap();

    let st = ok(c.call(1, "git.status", json!({"folder": dir})));
    assert_eq!((st["branch"].as_str(), st["root"].as_str()), (Some("main"), Some(dir.as_str())));
    assert_eq!(
        files(&st),
        [
            ("*".into(), "".into(), "untracked".into()),
            ("-rf".into(), "".into(), "untracked".into()),
            ("a.txt".into(), "".into(), "modified".into())
        ]
    );

    let diff = ok(c.call(2, "git.diff", json!({"folder": dir, "paths": ["a.txt"]})));
    assert!(diff["text"].as_str().unwrap().contains("+two"), "{diff}");
    assert_eq!(diff["limited"], false);

    // Names are literal: `-rf` is no flag and `*` stages only the file called `*`.
    let st = ok(c.call(3, "git.stage", json!({"folder": dir, "paths": ["a.txt", "-rf", "*"]})));
    let staged: Vec<_> = files(&st).into_iter().map(|(p, staged, _)| (p, staged)).collect();
    assert_eq!(
        staged,
        [("*".into(), "added".into()), ("-rf".into(), "added".into()), ("a.txt".into(), "modified".into())]
    );
    let staged_diff = ok(c.call(4, "git.diff", json!({"folder": dir, "staged": true, "paths": ["a.txt"]})));
    assert!(staged_diff["text"].as_str().unwrap().contains("+two"));

    let st = ok(c.call(5, "git.unstage", json!({"folder": dir, "paths": ["-rf"]})));
    assert!(files(&st).contains(&("-rf".into(), "".into(), "untracked".into())), "{st}");

    let done = ok(c.call(6, "git.commit", json!({"folder": dir, "message": "second\n\nbody"})));
    let sha = done["sha"].as_str().unwrap().to_string();
    let log = s.program("git").current_dir(&dir).args(["log", "-1", "--format=%H %s"]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&log.stdout).trim(), format!("{sha} second"));
    assert_eq!(files(&done["status"]), [("-rf".into(), "".into(), "untracked".into())], "* and a.txt committed");

    // Discard puts back what the index has; untracked files stay. What it dropped is kept under
    // the ref it answers with, so a misclick is undone with `git restore --source=<ref>`.
    std::fs::write(format!("{dir}/a.txt"), "changed\n").unwrap();
    let discarded = ok(c.call(7, "git.discard", json!({"folder": dir, "paths": ["a.txt"]})));
    assert_eq!(std::fs::read_to_string(format!("{dir}/a.txt")).unwrap(), "one\ntwo\n");
    assert_eq!(files(&discarded["status"]), [("-rf".into(), "".into(), "untracked".into())]);
    let saved = discarded["saved"].as_str().unwrap().to_string();
    assert!(saved.starts_with("refs/herdr/discarded/"), "{saved}");
    let restore = s.program("git").current_dir(&dir).args(["restore", "--source", &saved, "--", "a.txt"]).status();
    assert!(restore.unwrap().success());
    assert_eq!(std::fs::read_to_string(format!("{dir}/a.txt")).unwrap(), "changed\n", "restored from {saved}");
    let index = s.program("git").current_dir(&dir).args(["diff", "--cached", "--name-only"]).output().unwrap();
    assert!(index.stdout.is_empty(), "the backup never touched the index");

    let st = ok(c.call(8, "git.checkout", json!({"folder": dir, "branch": "topic", "create": true})));
    assert_eq!(st["branch"], "topic");
    let branches = ok(c.call(9, "git.branches", json!({"folder": dir})));
    let names: Vec<_> = branches["items"].as_array().unwrap().iter().map(|b| b["name"].as_str().unwrap()).collect();
    assert_eq!((names, branches["current"].as_str()), (vec!["main", "topic"], Some("topic")));
    assert_eq!(branches["items"][0]["sha"], sha);
    assert_eq!(ok(c.call(10, "git.checkout", json!({"folder": dir, "branch": "main"})))["branch"], "main");
}

#[test]
fn worktrees_are_listed_added_and_removed() {
    let s = Session::new();
    s.json(&["server", "status"]);
    let dir = repo(&s, "main");
    let tree = root(&s).join("feature").display().to_string();
    let mut c = s.connect();
    let list =
        ok(c.call(1, "git.worktree.add", json!({"folder": dir, "path": tree, "branch": "feature", "create": true})));
    let rows: Vec<_> =
        list["items"].as_array().unwrap().iter().map(|w| (w["path"].as_str().unwrap(), w["branch"].as_str())).collect();
    assert_eq!(rows, [(dir.as_str(), Some("main")), (tree.as_str(), Some("feature"))]);
    assert!(std::path::Path::new(&tree).join("a.txt").exists());
    // A status inside the worktree reports its own root.
    assert_eq!(ok(c.call(2, "git.status", json!({"folder": tree})))["root"], tree);

    std::fs::write(format!("{tree}/dirty.txt"), "x").unwrap();
    assert_eq!(kind(&c.call(3, "git.worktree.remove", json!({"folder": dir, "path": tree}))), "git_failed", "dirty");
    let list = ok(c.call(4, "git.worktree.remove", json!({"folder": dir, "path": tree, "force": true})));
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert!(!std::path::Path::new(&tree).exists());
    assert_eq!(ok(c.call(5, "git.worktree.list", json!({"folder": dir})))["items"][0]["path"], dir);
}

#[test]
fn an_agent_needs_the_persons_grant_to_commit_switch_or_remove_a_worktree() {
    let s = Session::new();
    s.json(&["server", "status"]);
    let dir = repo(&s, "work");
    let tree = root(&s).join("wt").display().to_string();
    let mut c = s.connect();
    std::fs::write(format!("{dir}/b.txt"), "b\n").unwrap();
    let agent = |params: Value| {
        let mut p = params;
        p["caller"] = "t1".into();
        p
    };
    // Reads and staging are the agent's own; the three named writes are not.
    ok(c.call(1, "git.stage", agent(json!({"folder": dir, "paths": ["b.txt"]}))));
    ok(c.call(2, "git.worktree.add", agent(json!({"folder": dir, "path": tree, "branch": "wt", "create": true}))));
    for (id, method, params) in [
        (3, "git.commit", json!({"folder": dir, "message": "by an agent"})),
        (4, "git.checkout", json!({"folder": dir, "branch": "wt2", "create": true})),
        (5, "git.worktree.remove", json!({"folder": dir, "path": tree})),
        (16, "git.discard", json!({"folder": dir, "paths": ["a.txt"]})),
    ] {
        let refused = c.call(id, method, agent(params));
        assert_eq!(kind(&refused), "needs_grant", "{method}: {refused}");
    }
    assert_eq!(ok(c.call(6, "git.status", json!({"folder": dir})))["branch"], "main", "nothing switched");

    // Only a person grants: an agent asking for itself is refused.
    std::fs::write(format!("{dir}/a.txt"), "agent's edit\n").unwrap();
    let grant = json!({"folder": dir, "grants": ["git.commit", "git.worktree.remove"]});
    assert_eq!(kind(&c.call(7, "grant.set", agent(grant.clone()))), "protected");
    assert_eq!(kind(&c.call(8, "grant.set", json!({"folder": dir, "grants": ["git.push"]}))), "invalid_params");
    let set = ok(c.call(9, "grant.set", grant));
    assert_eq!(set["grants"], json!(["git.commit", "git.worktree.remove"]));
    // Granted for the repository, so its worktrees share it; kept across a restart.
    s.json(&["server", "restart"]);
    let mut c = s.connect();
    assert_eq!(ok(c.call(10, "grant.get", json!({"folder": tree})))["grants"], set["grants"]);
    assert!(ok(c.call(11, "git.commit", agent(json!({"folder": dir, "message": "by an agent"}))))["sha"].is_string());
    ok(c.call(12, "git.worktree.remove", agent(json!({"folder": dir, "path": tree}))));
    assert_eq!(kind(&c.call(13, "git.checkout", agent(json!({"folder": dir, "branch": "wt"})))), "needs_grant");
    assert_eq!(kind(&c.call(17, "git.discard", agent(json!({"folder": dir, "paths": ["a.txt"]})))), "needs_grant");
    assert_eq!(std::fs::read_to_string(format!("{dir}/a.txt")).unwrap(), "agent's edit\n", "nothing dropped");
    ok(c.call(18, "grant.set", json!({"folder": dir, "grants": ["git.discard"]})));
    assert!(ok(c.call(19, "git.discard", agent(json!({"folder": dir, "paths": ["a.txt"]}))))["saved"].is_string());
    // Taking it back: an empty list.
    ok(c.call(14, "grant.set", json!({"folder": dir, "grants": []})));
    assert_eq!(kind(&c.call(15, "git.commit", agent(json!({"folder": dir, "message": "x"})))), "needs_grant");
}

#[test]
fn paths_stay_inside_the_work_tree_and_names_are_never_flags() {
    let s = Session::new();
    s.json(&["server", "status"]);
    let dir = repo(&s, "work");
    let outside = s.root.join("outside.txt");
    std::fs::write(&outside, "secret\n").unwrap();
    let mut c = s.connect();
    for (id, path) in
        [(1, outside.display().to_string()), (2, "../outside.txt".into()), (3, "sub/../../outside.txt".into())]
    {
        assert_eq!(kind(&c.call(id, "git.stage", json!({"folder": dir, "paths": [path]}))), "invalid_params", "{path}");
    }
    for branch in ["-f", "--orphan=x", "bad..name", ""] {
        let r = c.call(4, "git.checkout", json!({"folder": dir, "branch": branch, "create": true}));
        assert_eq!(kind(&r), "invalid_params", "{branch:?}: {r}");
    }
    assert_eq!(kind(&c.call(5, "git.commit", json!({"folder": dir, "message": "  \n"}))), "invalid_params");
    assert_eq!(kind(&c.call(6, "git.status", json!({"folder": s.root.display().to_string()}))), "not_found");
    assert_eq!(kind(&c.call(7, "git.stage", json!({"folder": dir, "paths": []}))), "invalid_params");
}

#[test]
fn git_runs_on_a_machine_with_its_folder_from_that_home() {
    let rohan = Session::new();
    let s = Session::new();
    let mut s = s;
    s.env.push(fake_ssh(&s, &[("rohan", &rohan)]));
    s.json(&["machine", "add", "rohan"]);
    repo(&rohan, "there");
    let mut c = s.connect();
    let st = ok(c.call(1, "git.status", json!({"folder": "there", "on": "rohan"})));
    assert_eq!(st["root"].as_str(), Some(root(&rohan).join("there").display().to_string().as_str()));
    let hello = ok(c.call(2, "hello", json!({})));
    let methods: Vec<_> = hello["methods"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    for m in ["git.status", "git.commit", "git.worktree.remove", "grant.get", "grant.set"] {
        assert!(methods.contains(&m), "{m} advertised");
    }
}
