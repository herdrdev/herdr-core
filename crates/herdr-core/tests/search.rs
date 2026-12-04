//! file.search: paths under a folder that hold the query's letters in order,
//! case-insensitively; inside a git work tree, what git ignores is skipped.

#![cfg(unix)]

mod common;

use common::*;
use serde_json::{Value, json};

fn tree(s: &Session, name: &str) -> std::path::PathBuf {
    let dir = std::fs::canonicalize(&s.root).unwrap().join(name);
    for file in ["src/app/main.rs", "src/lib.rs", "README.md", "target/debug/out.bin"] {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "x").unwrap();
    }
    std::fs::write(dir.join(".gitignore"), "target/\n").unwrap();
    std::os::unix::fs::symlink("README.md", dir.join("link")).unwrap();
    dir
}

fn found(reply: &Value) -> Vec<(String, String, String)> {
    assert!(reply["error"].is_null(), "{reply}");
    let items = reply["result"]["items"].as_array().unwrap();
    items
        .iter()
        .map(|i| {
            let field = |k: &str| i[k].as_str().unwrap().to_string();
            (field("path"), field("name"), field("type"))
        })
        .collect()
}

fn row(path: &str, name: &str, kind: &str) -> (String, String, String) {
    (path.into(), name.into(), kind.into())
}

#[test]
fn search_matches_letters_in_order_and_skips_what_git_ignores() {
    let s = Session::new();
    s.json(&["server", "status"]);
    let dir = tree(&s, "repo");
    assert!(s.program("git").current_dir(&dir).args(["init", "-q"]).status().unwrap().success());
    let folder = dir.display().to_string();
    let mut c = s.connect();
    let search = |c: &mut Conn, query: &str| c.call(1, "file.search", json!({"query": query, "folder": folder}));

    assert_eq!(
        found(&search(&mut c, "APP")),
        [row("src/app", "app", "dir"), row("src/app/main.rs", "main.rs", "file")]
    );
    assert_eq!(found(&search(&mut c, "srcmain")), [row("src/app/main.rs", "main.rs", "file")]);
    assert_eq!(found(&search(&mut c, "link")), [row("link", "link", "link")]);
    assert_eq!(found(&search(&mut c, "out.bin")), [], "ignored by git");

    let some = c.call(2, "file.search", json!({"query": "", "folder": folder, "limit": 2}));
    assert_eq!((found(&some).len(), &some["result"]["limited"]), (2, &json!(true)));
    let all = c.call(3, "file.search", json!({"query": "", "folder": folder}));
    assert_eq!(all["result"]["limited"], false, "{all}");
}

#[test]
fn outside_a_work_tree_every_entry_counts_and_bad_folders_say_so() {
    let s = Session::new();
    s.json(&["server", "status"]);
    let dir = tree(&s, "plain");
    let folder = dir.display().to_string();
    let mut c = s.connect();
    let r = c.call(1, "file.search", json!({"query": "outbin", "folder": folder}));
    assert_eq!(found(&r), [row("target/debug/out.bin", "out.bin", "file")]);

    let missing = c.call(2, "file.search", json!({"query": "x", "folder": dir.join("nope").display().to_string()}));
    assert_eq!(missing["error"]["data"]["kind"], "not_found", "{missing}");
    let file = c.call(3, "file.search", json!({"query": "x", "folder": dir.join("README.md").display().to_string()}));
    assert_eq!(file["error"]["data"]["kind"], "invalid_params", "{file}");
    let capped = c.call(4, "file.search", json!({"query": "", "folder": folder, "limit": 100000}));
    assert!(capped["error"].is_null(), "a limit over 5,000 is capped: {capped}");
}
