//! Builds libghostty-vt from the pinned Ghostty submodule with Zig.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

mod zig_args;

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let src = manifest
        .join("../../vendor/ghostty")
        .canonicalize()
        .expect("vendor/ghostty missing: run `git submodule update --init --depth 1`");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    for path in ["src", "build.zig", "build.zig.zon", "include"] {
        println!("cargo:rerun-if-changed={}", src.join(path).display());
    }
    let zon = std::fs::read_to_string(src.join("build.zig.zon")).expect("cannot read vendor/ghostty/build.zig.zon");
    let version = zon
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once('=')?;
            (key.trim() == ".version").then_some(value.trim())
        })
        .and_then(|value| value.strip_prefix('"')?.split_once('"'))
        .map(|(version, _)| version)
        .filter(|version| !version.is_empty())
        .expect("expected .version in vendor/ghostty/build.zig.zon");
    println!("cargo:rustc-env=GHOSTTY_VERSION={version}");
    println!("cargo:rerun-if-env-changed=ZIG");

    let (target, host) = (std::env::var("TARGET").unwrap(), std::env::var("HOST").unwrap());
    let windows = target.contains("windows");
    let args = zig_args::target_args(&target, &host);
    let armv7_musl = target == "armv7-unknown-linux-musleabihf";
    let src = if armv7_musl { with_armv7_musl_pic(&src, &out) } else { src };
    let mut zig = PathBuf::from(std::env::var("ZIG").unwrap_or_else(|_| "zig".into()));
    // Zig on Windows fails starting its helpers when PATH holds certain links
    // (the folder junctions some installers make): it only
    // needs Windows itself and its own folder.
    let mut clean_path = None;
    if cfg!(windows) {
        zig = which(&zig).unwrap_or_else(|| panic!("{zig:?} not found on PATH (Zig 0.16 required; or set ZIG)"));
        let root = PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into()));
        clean_path =
            Some(std::env::join_paths([zig.parent().unwrap().to_path_buf(), root.join("System32"), root]).unwrap());
    }
    let mut build = Command::new(&zig);
    build.current_dir(&src).args(["build", "-Demit-lib-vt", "-Doptimize=ReleaseFast"]).args(args);
    if armv7_musl {
        build.arg(format!("-Dversion-string={version}"));
    }
    if let Some(path) = clean_path {
        build.env("PATH", path);
    }
    // Only the static library is linked. Ghostty builds the xcframework whenever
    // it finds xcodebuild, and with only the Command Line Tools installed
    // /usr/bin/xcodebuild exists but fails.
    if target.contains("apple") {
        build.arg("-Demit-xcframework=false");
    }
    let status = build
        .arg("--prefix")
        .arg(out.join("zig-out"))
        .arg("--cache-dir")
        .arg(out.join("zig-cache"))
        .status()
        .unwrap_or_else(|e| panic!("cannot run {zig:?} (Zig 0.16 required): {e}"));
    assert!(status.success(), "zig build of libghostty-vt failed: {status}");

    // Keep only the static archive in the search path so the linker can't pick
    // the shared one. On Windows (MSVC) the static one has its own name.
    let lib = out.join("lib");
    std::fs::create_dir_all(&lib).unwrap();
    let name = if windows { "ghostty-vt-static.lib" } else { "libghostty-vt.a" };
    std::fs::copy(out.join("zig-out/lib").join(name), lib.join(name)).unwrap();
    println!("cargo:rustc-link-search=native={}", lib.display());
    println!("cargo:rustc-link-lib=static={}", if windows { "ghostty-vt-static" } else { "ghostty-vt" });
}

fn with_armv7_musl_pic(src: &Path, out: &Path) -> PathBuf {
    let recipe = "pkg/simdutf/build.zig";
    println!("cargo:rerun-if-changed={}", src.join("pkg").display());
    let copy = out.join("ghostty-armv7-musl");
    if copy.exists() {
        fs::remove_dir_all(&copy).unwrap();
    }
    copy_source(src, &copy).expect("cannot copy Ghostty sources for ARMv7 musl");

    let path = copy.join(recipe);
    let source = fs::read_to_string(&path).unwrap();
    let old = "target.result.abi == .musl or";
    let fixed = "target.result.abi.isMusl() or";
    if source.matches(old).count() == 1 {
        fs::write(path, source.replace(old, fixed)).unwrap();
    } else {
        assert!(source.contains(fixed), "Ghostty's simdutf build changed; check PIC backport #15376");
    }
    copy
}

fn copy_source(src: &Path, dest: &Path) -> std::io::Result<()> {
    fs::create_dir(dest)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_str(), Some(".git" | ".zig-cache" | "zig-cache" | "zig-out" | "zig-pkg")) {
            continue;
        }
        if entry.file_type()?.is_dir() {
            copy_source(&entry.path(), &dest.join(name))?;
        } else {
            fs::copy(entry.path(), dest.join(name))?;
        }
    }
    Ok(())
}

/// A program's full path, as the shell would find it.
fn which(program: &PathBuf) -> Option<PathBuf> {
    if program.components().count() > 1 {
        return Some(program.clone());
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .flat_map(|dir| [dir.join(program), dir.join(program).with_extension("exe")])
        .find(|p| p.is_file())
}
