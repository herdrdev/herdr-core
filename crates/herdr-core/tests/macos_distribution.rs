//! macOS release orchestration, without production identities or credentials.
#![cfg(unix)]

mod common;

use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

#[test]
fn calendar_and_reminder_descriptions_cover_macos_13_and_14() {
    let plist = include_str!("../../../distribution/macos-Info.plist");
    for service in ["Calendars", "Reminders"] {
        for access in ["", "FullAccess"] {
            assert!(plist.contains(&format!("<key>NS{service}{access}UsageDescription</key>")));
        }
    }
}

/// What macOS shows (privacy prompts, Login Items) says Quoterm; what
/// installs, updates and privacy grants key on stays Herdr's.
#[test]
fn the_bundle_is_shown_as_quoterm_core_but_keeps_herdrs_identity() {
    let plist = include_str!("../../../distribution/macos-Info.plist");
    for kept in [
        "<key>CFBundleIdentifier</key><string>dev.herdr.core</string>",
        "<key>CFBundleExecutable</key><string>herdr-core</string>",
        "<key>CFBundleName</key><string>Quoterm Core</string>",
        "<key>CFBundleDisplayName</key><string>Quoterm Core</string>",
    ] {
        assert!(plist.contains(kept), "{kept}");
    }
    assert!(!plist.contains("Herdr"), "a usage description still names Herdr");
    let skill = include_str!("../src/SKILL.md");
    assert!(skill.contains("privacy requests from terminal programs belong to Quoterm Core"), "SKILL.md");
}

struct Scratch {
    root: PathBuf,
}

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let root = common::test_tmp().join(format!(
            "hc-macos-distribution-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&root).unwrap();
        Self { root }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn stub(s: &Scratch, name: &str, body: &str) {
    let path = s.root.join("tools").join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, format!("#!/bin/sh\nprintf '%s\\n' \"{name} $*\" >> \"$CALLS\"\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn script(s: &Scratch, name: &str, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Command {
    // As the scripts run: their shebang, /bin/bash (3.2 on macOS).
    let mut cmd = Command::new("/bin/bash");
    cmd.arg(format!("{ROOT}/scripts/{name}"))
        .args(args)
        .env("PATH", format!("{}:{}", s.root.join("tools").display(), std::env::var("PATH").unwrap()))
        .env("CALLS", s.root.join("calls"))
        .env_remove("APPLE_CERTIFICATE_P12")
        .env_remove("APPLE_CERTIFICATE_PASSWORD")
        .env_remove("QUOTERM_CERTIFICATE_P12")
        .env_remove("QUOTERM_CERTIFICATE_PASSWORD");
    cmd
}

#[test]
fn mac_sign_uses_runtime_and_entitlements_even_for_ad_hoc_builds() {
    let s = Scratch::new();
    stub(&s, "codesign", "exit 0");
    std::fs::create_dir_all(s.root.join("herdr-core/Contents/MacOS")).unwrap();
    let out = script(&s, "mac-sign", [s.root.join("herdr-core")]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let calls = std::fs::read_to_string(s.root.join("calls")).unwrap();
    assert!(calls.contains("--options runtime"), "{calls}");
    assert!(calls.contains("--entitlements ") && calls.contains("macos-entitlements.plist"), "{calls}");
    assert!(calls.contains("--identifier dev.herdr.core"), "{calls}");
    assert!(calls.contains("--verify --strict"), "{calls}");
    let lines: Vec<_> = calls.lines().collect();
    assert!(lines[0].ends_with("/Contents/MacOS/herdr-core"), "nested executable first: {calls}");
    assert!(lines[1].ends_with("/herdr-core"), "then bundle: {calls}");
}

#[test]
fn release_archive_binaries_verify_independently() {
    let s = Scratch::new();
    let bin = s.root.join("herdr-core");
    let app = s.root.join("Herdr Core.app");
    std::fs::copy(env!("CARGO_BIN_EXE_herdr-core"), &bin).unwrap();
    if !cfg!(target_os = "macos") {
        // Model resource sealing: an executable copied out of a signed bundle
        // fails verification until signed again as a standalone target.
        stub(
            &s,
            "codesign",
            "for last; do :; done\ncase $1 in --force) if [ -d \"$last/Contents\" ]; then echo sealed > \"$last/Contents/MacOS/herdr-core\"; else echo standalone > \"$last\"; fi ;; --verify) if [ -f \"$last\" ]; then grep -q standalone \"$last\"; fi ;; esac",
        );
    }
    let archive = s.root.join("release.tar.gz");
    for (name, args) in [
        ("mac-bundle", vec![bin.clone(), app.clone()]),
        ("mac-sign", vec![app.clone()]),
        ("mac-sign", vec![bin]),
        ("package", vec![app, archive.clone()]),
    ] {
        let out = script(&s, name, args).output().unwrap();
        assert!(out.status.success(), "{name}: {out:?}");
    }
    let extracted = s.root.join("extracted");
    std::fs::create_dir(&extracted).unwrap();
    assert!(Command::new("tar").arg("-xzf").arg(archive).arg("-C").arg(&extracted).status().unwrap().success());
    let standalone = s.root.join("bare-herdr-core");
    std::fs::rename(extracted.join("herdr-core"), &standalone).unwrap();
    for path in [extracted.join("Herdr Core.app"), standalone] {
        let out = Command::new("codesign")
            .args(["--verify", "--strict"])
            .arg(&path)
            .env("PATH", format!("{}:{}", s.root.join("tools").display(), std::env::var("PATH").unwrap()))
            .env("CALLS", s.root.join("calls"))
            .output()
            .unwrap();
        assert!(out.status.success(), "{}: {out:?}", path.display());
    }
}

#[test]
fn production_signing_covers_both_release_targets() {
    let workflow = std::fs::read_to_string(format!("{ROOT}/.github/workflows/release.yml")).unwrap();
    for target in ["Herdr Core.app", "herdr-core"] {
        for script in ["mac-sign", "mac-notarize"] {
            assert!(workflow.contains(&format!("scripts/{script} 'target/${{{{ matrix.target }}}}/release/{target}'")));
        }
    }
    for bundle in [false, true] {
        let s = Scratch::new();
        if bundle {
            std::fs::create_dir_all(s.root.join("herdr-core/Contents/MacOS")).unwrap();
        } else {
            std::fs::write(s.root.join("herdr-core"), "standalone").unwrap();
        }
        stub(&s, "codesign", "exit 0");
        stub(
            &s,
            "security",
            "case $1 in list-keychains) if [ $# = 3 ]; then echo '\"/test/login.keychain-db\"'; fi ;; find-identity) echo '1) ABCDEF \"Developer ID Application: Test\"' ;; esac",
        );
        let out = script(&s, "mac-sign", [s.root.join("herdr-core")])
            .env("APPLE_CERTIFICATE_P12", "dGVzdA==")
            .env("APPLE_CERTIFICATE_PASSWORD", "test-password")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let calls = std::fs::read_to_string(s.root.join("calls")).unwrap();
        let signs: Vec<_> = calls.lines().filter(|line| line.starts_with("codesign --force")).collect();
        assert_eq!(signs.len(), if bundle { 2 } else { 1 }, "{calls}");
        for sign in signs {
            for option in
                ["--timestamp", "--options runtime", "--entitlements", "--identifier dev.herdr.core", "--sign ABCDEF"]
            {
                assert!(sign.contains(option), "{sign}");
            }
        }
        assert!(calls.contains("codesign --verify --strict"), "{calls}");
        assert!(calls.contains("security delete-keychain"), "{calls}");
    }
}

/// Quoterm's own self-signed certificate signs when there is no Developer ID:
/// untrusted (found without -v), no Apple timestamp. A Developer ID wins.
#[test]
fn quoterm_certificate_signs_without_a_developer_id() {
    // A user with no keychain searched yet (a fresh account, an isolated HOME) too.
    for (developer_id, searched) in [(false, true), (true, true), (false, false)] {
        let s = Scratch::new();
        std::fs::create_dir_all(s.root.join("herdr-core/Contents/MacOS")).unwrap();
        stub(&s, "codesign", "exit 0");
        let listed = if searched { "echo '\"/test/login.keychain-db\"'" } else { ":" };
        stub(
            &s,
            "security",
            &format!(
                "case $1 in list-keychains) if [ $# = 3 ]; then {listed}; fi ;; \
             find-identity) case $* in *-v*) echo '1) ABCDEF \"Developer ID Application: Test\"' ;; \
             *) echo '1) 616CD95B \"Quoterm Core Signing\" (CSSMERR_TP_NOT_TRUSTED)' ;; esac ;; esac"
            ),
        );
        let mut cmd = script(&s, "mac-sign", [s.root.join("herdr-core")]);
        cmd.env("QUOTERM_CERTIFICATE_P12", "dGVzdA==").env("QUOTERM_CERTIFICATE_PASSWORD", "test-password");
        if developer_id {
            cmd.env("APPLE_CERTIFICATE_P12", "dGVzdA==").env("APPLE_CERTIFICATE_PASSWORD", "test-password");
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let calls = std::fs::read_to_string(s.root.join("calls")).unwrap();
        let signs: Vec<_> = calls.lines().filter(|line| line.starts_with("codesign --force")).collect();
        assert_eq!(signs.len(), 2, "{calls}");
        for sign in signs {
            for option in ["--options runtime", "--entitlements", "--identifier dev.herdr.core"] {
                assert!(sign.contains(option), "{sign}");
            }
            if developer_id {
                assert!(sign.contains("--sign ABCDEF") && sign.contains("--timestamp "), "{sign}");
            } else {
                assert!(sign.contains("--sign 616CD95B") && sign.contains("--timestamp=none"), "{sign}");
            }
        }
        assert!(calls.contains("security delete-keychain"), "{calls}");
    }
}

#[test]
fn release_builds_get_quoterms_certificate_only_from_tags() {
    let workflow = std::fs::read_to_string(format!("{ROOT}/.github/workflows/release.yml")).unwrap();
    for secret in ["QUOTERM_CERTIFICATE_P12", "QUOTERM_CERTIFICATE_PASSWORD"] {
        assert!(
            workflow.contains(&format!(
                "{secret}: ${{{{ github.event_name == 'push' && github.ref_type == 'tag' && secrets.{secret} || '' }}}}"
            )),
            "{secret}"
        );
    }
}

/// The tag's check reads the pin from the code; an ad-hoc build, or one
/// signed by another certificate, fails it.
#[test]
fn a_tag_fails_unless_signed_as_meant() {
    let workflow = std::fs::read_to_string(format!("{ROOT}/.github/workflows/release.yml")).unwrap();
    for target in ["Herdr Core.app", "herdr-core"] {
        assert!(
            workflow
                .contains(&format!("scripts/mac-check-signature 'target/${{{{ matrix.target }}}}/release/{target}'")),
            "{target}"
        );
    }
    let source = std::fs::read_to_string(format!("{ROOT}/crates/herdr-core/src/platform/macos_bundle.rs")).unwrap();
    let pin = Command::new(format!("{ROOT}/scripts/mac-check-signature")).arg("--pin").output().unwrap();
    let pin = String::from_utf8(pin.stdout).unwrap();
    assert_eq!(pin.trim().len(), 40);
    assert!(source.contains(&format!("pub const QUOTERM_CERTIFICATE: &str = \"{}\";", pin.trim())), "{pin}");
    let requirement = |developer_id: bool| {
        let mut cmd = Command::new(format!("{ROOT}/scripts/mac-check-signature"));
        cmd.arg("--requirement").env_remove("APPLE_CERTIFICATE_P12");
        if developer_id {
            cmd.env("APPLE_CERTIFICATE_P12", "set");
        }
        String::from_utf8(cmd.output().unwrap().stdout).unwrap().trim().to_owned()
    };
    assert_eq!(
        requirement(true),
        "=identifier \"dev.herdr.core\" and anchor apple generic and certificate leaf[field.1.2.840.113635.100.6.1.13]",
        "a Developer ID Application certificate, not any Apple one (Apple Development)"
    );
    assert_eq!(
        requirement(false),
        format!("=identifier \"dev.herdr.core\" and certificate leaf = H\"{}\"", pin.trim())
    );
    if !cfg!(target_os = "macos") {
        return;
    }
    for developer_id in [false, true] {
        let text = requirement(developer_id);
        let compiled = Command::new("/usr/bin/csreq")
            .args([format!("-r={}", text.trim_start_matches('=')), "-t".into()])
            .output()
            .unwrap();
        assert!(compiled.status.success(), "{compiled:?}");
    }
    let s = Scratch::new();
    let bin = s.root.join("herdr-core");
    std::fs::copy("/bin/ls", &bin).unwrap();
    let signed =
        Command::new("codesign").args(["--force", "--sign", "-", "--identifier", "dev.herdr.core"]).arg(&bin).status();
    assert!(signed.unwrap().success());
    for developer_id in [false, true] {
        let mut check = Command::new(format!("{ROOT}/scripts/mac-check-signature"));
        check.arg(&bin).env_remove("APPLE_CERTIFICATE_P12");
        if developer_id {
            check.env("APPLE_CERTIFICATE_P12", "set");
        }
        let out = check.output().unwrap();
        assert!(!out.status.success(), "an ad-hoc build passed (developer id: {developer_id})");
        assert!(String::from_utf8_lossy(&out.stderr).contains("not signed as a Quoterm release"), "{out:?}");
    }
}

#[test]
fn advertised_personal_information_has_runtime_entitlements() {
    let entitlements = std::fs::read_to_string(format!("{ROOT}/distribution/macos-entitlements.plist")).unwrap();
    for key in ["addressbook", "calendars", "photos-library"] {
        assert!(entitlements.contains(&format!("com.apple.security.personal-information.{key}</key><true/>")));
    }
}

#[test]
fn notarization_requires_acceptance_before_gatekeeper_assessment() {
    for (accepted, bundle) in [(true, true), (false, true), (true, false), (false, false)] {
        let s = Scratch::new();
        if bundle {
            std::fs::create_dir_all(s.root.join("herdr-core/Contents")).unwrap();
        } else {
            std::fs::write(s.root.join("herdr-core"), "standalone").unwrap();
        }
        stub(&s, "codesign", "case $* in *-dvv*) echo 'Authority=Developer ID Application: Test' >&2 ;; esac");
        stub(&s, "ditto", "exit 0");
        stub(&s, "spctl", "exit 0");
        stub(
            &s,
            "xcrun",
            "case $2 in submit) printf '{\"id\":\"test-id\",\"status\":\"%s\"}\\n' \"$NOTARY_STATUS\" ;; log) for last; do :; done; echo '{}' > \"$last\" ;; esac",
        );
        let out = script(&s, "mac-notarize", [s.root.join("herdr-core")])
            .env("APPLE_API_KEY", "test-private-key")
            .env("APPLE_API_KEY_ID", "test-key-id")
            .env("APPLE_API_ISSUER", "test-issuer")
            .env("NOTARY_STATUS", if accepted { "Accepted" } else { "Invalid" })
            .output()
            .unwrap();
        assert_eq!(out.status.success(), accepted, "{out:?}");
        let calls = std::fs::read_to_string(s.root.join("calls")).unwrap();
        assert!(calls.contains("notarytool submit") && calls.contains("--wait"), "{calls}");
        assert_eq!(calls.contains("spctl --assess --type execute"), accepted && bundle, "{calls}");
        assert_eq!(
            calls.contains("spctl --assess --type open --context context:primary-signature"),
            accepted && !bundle,
            "{calls}"
        );
        assert_eq!(calls.contains("stapler staple"), accepted && bundle, "{calls}");
        assert_eq!(calls.contains("stapler validate"), accepted && bundle, "{calls}");
        assert_eq!(calls.contains("notarytool log test-id"), !accepted, "{calls}");
    }
}

#[test]
fn gatekeeper_assessment_waits_for_a_fresh_ticket() {
    for (passes_on, success) in [(3, true), (99, false)] {
        let s = Scratch::new();
        std::fs::write(s.root.join("herdr-core"), "standalone").unwrap();
        stub(&s, "codesign", "case $* in *-dvv*) echo 'Authority=Developer ID Application: Test' >&2 ;; esac");
        stub(&s, "ditto", "exit 0");
        stub(&s, "sleep", "exit 0");
        stub(&s, "spctl", &format!("[ \"$(grep -c '^spctl' \"$CALLS\")\" -ge {passes_on} ]"));
        stub(&s, "xcrun", "printf '{\"id\":\"test-id\",\"status\":\"Accepted\"}\\n'");
        let out = script(&s, "mac-notarize", [s.root.join("herdr-core")])
            .env("APPLE_API_KEY", "test-private-key")
            .env("APPLE_API_KEY_ID", "test-key-id")
            .env("APPLE_API_ISSUER", "test-issuer")
            .output()
            .unwrap();
        assert_eq!(out.status.success(), success, "{out:?}");
        let calls = std::fs::read_to_string(s.root.join("calls")).unwrap();
        assert_eq!(calls.lines().filter(|l| l.starts_with("spctl")).count(), if success { 3 } else { 40 }, "{calls}");
    }
}
