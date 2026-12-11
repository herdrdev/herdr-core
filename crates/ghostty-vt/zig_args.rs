pub(crate) fn target_args(target: &str, host: &str) -> Vec<String> {
    if target.starts_with("armv7-") {
        let zig_target = match target {
            "armv7-unknown-linux-musleabihf" => "arm-linux-musleabihf",
            "armv7-unknown-linux-gnueabihf" => "arm-linux-gnueabihf",
            _ => panic!(
                "unsupported ARMv7 target {target}: use armv7-unknown-linux-musleabihf or armv7-unknown-linux-gnueabihf"
            ),
        };
        return vec!["-Dcpu=generic+v7a+vfp3d16-neon-vfp3-d32".into(), format!("-Dtarget={zig_target}")];
    }

    // Baseline CPU, never this machine's: hc is copied to other machines
    // (releases, `hc machine add`), whose CPUs may lack this one's features.
    let mut args = vec!["-Dcpu=baseline".into()];
    // Building for another target than this machine (the static musl Linux
    // release), or for Windows (its libc must be named): Zig must build for it too.
    if target != host || target.contains("windows") {
        args.push(format!("-Dtarget={}", zig_target(target)));
    }
    args
}

/// Cargo's target triple as Zig names it: `x86_64-unknown-linux-musl` ->
/// `x86_64-linux-musl`, `aarch64-apple-darwin` -> `aarch64-macos`,
/// `x86_64-pc-windows-msvc` -> `x86_64-windows-msvc`.
fn zig_target(triple: &str) -> String {
    let arch = triple.split('-').next().unwrap_or("native");
    let os = if triple.contains("apple") {
        "macos"
    } else if triple.contains("windows") {
        "windows"
    } else {
        "linux"
    };
    let abi = ["musl", "gnu", "msvc"].into_iter().find(|abi| triple.ends_with(abi));
    abi.map_or(format!("{arch}-{os}"), |abi| format!("{arch}-{os}-{abi}"))
}

#[cfg(test)]
mod tests {
    use super::target_args;

    #[test]
    fn zig_target_and_cpu_flags_match_cargo_targets() {
        let linux = "x86_64-unknown-linux-gnu";
        let windows = "x86_64-pc-windows-msvc";
        let armv7_cpu = "-Dcpu=generic+v7a+vfp3d16-neon-vfp3-d32";
        let armv7_musl = "armv7-unknown-linux-musleabihf";
        let armv7_gnu = "armv7-unknown-linux-gnueabihf";
        let cases = [
            (armv7_musl, linux, &[armv7_cpu, "-Dtarget=arm-linux-musleabihf"][..]),
            (armv7_gnu, linux, &[armv7_cpu, "-Dtarget=arm-linux-gnueabihf"][..]),
            (armv7_musl, armv7_musl, &[armv7_cpu, "-Dtarget=arm-linux-musleabihf"][..]),
            (armv7_gnu, armv7_gnu, &[armv7_cpu, "-Dtarget=arm-linux-gnueabihf"][..]),
            ("x86_64-unknown-linux-musl", linux, &["-Dcpu=baseline", "-Dtarget=x86_64-linux-musl"][..]),
            (linux, linux, &["-Dcpu=baseline"][..]),
            (windows, windows, &["-Dcpu=baseline", "-Dtarget=x86_64-windows-msvc"][..]),
        ];

        for (target, host, expected) in cases {
            assert_eq!(target_args(target, host), expected, "target {target}, host {host}");
        }
    }

    #[test]
    #[should_panic(expected = "unsupported ARMv7 target")]
    fn rejects_armv7_soft_float() {
        target_args("armv7-unknown-linux-gnueabi", "x86_64-unknown-linux-gnu");
    }
}
