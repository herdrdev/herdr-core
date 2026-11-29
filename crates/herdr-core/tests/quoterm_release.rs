//! Quoterm's release scripts: a published release and its list never change,
//! and release names count from `-qt.1` everywhere a version is checked.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("hc-quoterm-release-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn manifest(dir: &Path, version: &str, sha: &str) -> PathBuf {
    let file = dir.join(format!("{version}-{sha}.json"));
    let body = format!(
        "{{\n  \"version\": \"{version}\",\n  \"generation\": 1,\n  \"notes\": \"x\",\n  \"targets\": {{\n    \"linux-x86_64\": {{\n      \"url\": \"https://example.invalid/{version}.tar.gz\",\n      \"sha256\": \"{sha}\"\n    }}\n  }}\n}}\n"
    );
    std::fs::write(&file, body).unwrap();
    file
}

fn script(name: &str, args: &[&Path]) -> Output {
    Command::new(format!("{ROOT}/scripts/{name}")).args(args).output().unwrap()
}

fn publish(feed: &Path, manifest: &Path) -> Output {
    script("publish-feed", &[feed, manifest, Path::new("prerelease")])
}

#[test]
fn the_list_takes_no_release_counting_from_qt_0() {
    let dir = scratch("qt0");
    let feed = dir.join("feed");
    for bad in ["0.1.22-qt.0", "0.1.22-qt.01"] {
        let out = publish(&feed, &manifest(&dir, bad, "aa"));
        assert!(!out.status.success(), "{bad} was published");
    }
    assert!(publish(&feed, &manifest(&dir, "0.1.22-qt.1", "aa")).status.success());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_published_version_list_never_changes() {
    let dir = scratch("immutable");
    let feed = dir.join("feed");
    let first = manifest(&dir, "0.1.22-qt.1", "aa");
    assert!(publish(&feed, &first).status.success());
    assert!(publish(&feed, &first).status.success(), "the same list again (a re-run) is fine");
    let rebuilt = manifest(&dir, "0.1.22-qt.1", "bb");
    let out = publish(&feed, &rebuilt);
    assert!(!out.status.success(), "a rebuilt 0.1.22-qt.1 replaced the published list");
    assert!(String::from_utf8_lossy(&out.stderr).contains("already published"));
    for list in ["core/0.1.22-qt.1/manifest.json", "prerelease/core/0.1.22-qt.1/manifest.json"] {
        assert_eq!(std::fs::read(feed.join(list)).unwrap(), std::fs::read(&first).unwrap(), "{list}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_published_release_keeps_its_files() {
    let dir = scratch("assets");
    let (published, build) = (dir.join("published"), dir.join("build"));
    std::fs::create_dir_all(&published).unwrap();
    std::fs::create_dir_all(&build).unwrap();
    for (name, body) in [("herdr-core-linux-x86_64.tar.gz", "A"), ("manifest.json", "M")] {
        std::fs::write(published.join(name), body).unwrap();
        std::fs::write(build.join(name), body).unwrap();
    }
    let files = |names: &[&str]| names.iter().map(|n| build.join(n)).collect::<Vec<_>>();
    let run = |names: &[&str]| {
        let mut args: Vec<&Path> = vec![&published];
        let files = files(names);
        args.extend(files.iter().map(PathBuf::as_path));
        script("same-release", &args)
    };
    assert!(run(&["herdr-core-linux-x86_64.tar.gz", "manifest.json"]).status.success(), "identical re-run");
    std::fs::write(build.join("herdr-core-linux-x86_64.tar.gz"), "rebuilt").unwrap();
    assert!(!run(&["herdr-core-linux-x86_64.tar.gz", "manifest.json"]).status.success(), "a changed archive");
    std::fs::write(build.join("herdr-core-linux-x86_64.tar.gz"), "A").unwrap();
    assert!(!run(&["manifest.json"]).status.success(), "a published file missing from the build");
    std::fs::write(build.join("extra.zip"), "Z").unwrap();
    assert!(!run(&["herdr-core-linux-x86_64.tar.gz", "manifest.json", "extra.zip"]).status.success(), "a new file");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn the_release_workflow_never_replaces_published_files() {
    let workflow = std::fs::read_to_string(format!("{ROOT}/.github/workflows/release.yml")).unwrap();
    assert!(!workflow.contains("--clobber"), "release.yml replaces a published release's files");
    assert!(workflow.contains("scripts/same-release published"), "a re-run must compare with what is published");
}

#[test]
fn release_names_count_from_qt_1_wherever_they_are_checked() {
    let strict = r"(-qt\.[1-9][0-9]*)?$";
    for file in ["justfile", ".github/workflows/promote.yml", ".github/workflows/release.yml", "scripts/publish-feed"] {
        let text = std::fs::read_to_string(format!("{ROOT}/{file}")).unwrap();
        assert!(text.contains(strict), "{file} does not check release names");
        assert!(!text.contains(r"(-qt\.[0-9]+)?"), "{file} still takes -qt.0");
    }
}
