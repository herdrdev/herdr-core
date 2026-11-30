use super::*;

#[test]
fn status_reads_branch_renames_conflicts_untracked_and_paths_with_spaces() {
    let out = b"# branch.oid 1111\0# branch.head topic\0# branch.upstream origin/topic\0# branch.ab +2 -3\0\
1 .M N... 100644 100644 100644 aaa aaa a file.txt\0\
2 R. N... 100644 100644 100644 bbb bbb R100 new name\0old name\0\
u UU N... 100644 100644 100644 100644 ccc ddd eee both.txt\0\
? new dir/x\0! ignored\0";
    let (branch, files, limited) = status(out);
    let want = Branch {
        branch: Some("topic".into()),
        head: Some("1111".into()),
        upstream: Some("origin/topic".into()),
        ahead: 2,
        behind: 3,
    };
    assert_eq!((branch, limited), (want, false));
    let row = |path: &str, from: Option<&str>, staged, unstaged| GitFile {
        path: path.into(),
        from: from.map(String::from),
        staged,
        unstaged,
    };
    assert_eq!(
        files,
        [
            row("a file.txt", None, None, Some(Change::Modified)),
            row("new name", Some("old name"), Some(Change::Renamed), None),
            row("both.txt", None, Some(Change::Unmerged), Some(Change::Unmerged)),
            row("new dir/x", None, None, Some(Change::Untracked)),
        ]
    );
    let (fresh, _, _) = status(b"# branch.oid (initial)\0# branch.head (detached)\0");
    assert_eq!((fresh.branch, fresh.head), (None, None));
}

#[test]
fn every_list_stops_at_its_bound_and_says_so() {
    let many: Vec<u8> = (0..=MAX_ITEMS).flat_map(|i| format!("? f{i}\0").into_bytes()).collect();
    let (_, files, limited) = status(&many);
    assert_eq!((files.len(), limited), (MAX_ITEMS, true));
    let refs: String = (0..=MAX_ITEMS).map(|i| format!("refs/heads/b{i}\0s\0\0 \n")).collect();
    let (rows, _, limited) = branches(refs.as_bytes());
    assert_eq!((rows.len(), limited), (MAX_ITEMS, true));
    let trees: String = (0..=MAX_ITEMS).map(|i| format!("worktree /w{i}\0HEAD s\0detached\0\0")).collect();
    let (rows, limited) = worktrees(trees.as_bytes());
    assert_eq!((rows.len(), limited), (MAX_ITEMS, true));
}

#[test]
fn branches_and_worktrees_read_their_porcelain() {
    let refs = "refs/heads/main\0aaa\0origin/main\0*\nrefs/remotes/origin/HEAD\0aaa\0\0 \nrefs/remotes/origin/main\0aaa\0\0 \n";
    let (rows, current, _) = branches(refs.as_bytes());
    let names: Vec<_> = rows.iter().map(|b| (b.name.as_str(), b.remote, b.upstream.as_deref())).collect();
    assert_eq!(names, [("main", false, Some("origin/main")), ("origin/main", true, None)]);
    assert_eq!(current.as_deref(), Some("main"));

    let out =
        b"worktree /r\0HEAD aaa\0branch refs/heads/main\0\0worktree /w\0HEAD bbb\0detached\0locked why\0prunable\0\0";
    let (rows, _) = worktrees(out);
    assert_eq!(
        rows[0],
        Worktree { path: "/r".into(), head: Some("aaa".into()), branch: Some("main".into()), ..Worktree::default() }
    );
    assert_eq!(
        (rows[1].detached, rows[1].locked, rows[1].prunable, rows[1].branch.as_deref()),
        (true, true, true, None)
    );
}

#[test]
fn only_paths_inside_the_tree_and_names_that_are_no_flags_reach_git() {
    for good in ["a.txt", "-rf", "*", "dir/./b", ":(top)x"] {
        assert_eq!(inside(good).ok(), Some(good));
    }
    for bad in ["", "/etc/passwd", "../x", "a/../../x", "a/..", "a\0b"] {
        assert_eq!(inside(bad).unwrap_err().kind, "invalid_params", "{bad:?}");
    }
    assert_eq!(paths(&[]).unwrap_err().kind, "invalid_params");
    for bad in ["", "-f", "--orphan=x"] {
        assert_eq!(branch_name(bad).unwrap_err().kind, "invalid_params", "{bad:?}");
    }
    assert_eq!(branch_name("feature/x").ok(), Some("feature/x"));
}

#[test]
fn an_agent_writes_only_what_the_person_granted() {
    assert!(is_agent(Some("t1")) && is_agent(Some("desktop/t1")));
    assert!(!is_agent(None) && !is_agent(Some("ppid:42")) && !is_agent(Some("desktop/ppid:42")));
    assert!(check(&[], Grant::Commit, None).is_ok(), "a person needs no grant");
    let refused = check(&[Grant::Checkout], Grant::Commit, Some("t1")).unwrap_err();
    assert_eq!(refused.kind, "needs_grant");
    assert!(refused.message.starts_with("git.commit"), "{}", refused.message);
    assert!(check(&[Grant::Commit], Grant::Commit, Some("t1")).is_ok());
}
