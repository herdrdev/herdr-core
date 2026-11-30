#!/usr/bin/env bash
# What .github/workflows/ci.yml runs, on this machine: lint, the test job for
# this platform (same flags and test set), and upgrade from the last release.
# GitHub's macOS queue is unreliable, so macOS is checked here, not there.
#   scripts/ci-local.sh        log: target/ci-local/<sha>.log
# Ends with one summary line; any failure exits non-zero.
# Installs nothing. Tests get a scratch HOME and XDG dirs under /var/tmp, so
# the real ~/.config, ~/.claude, ~/.codex and the running core are untouched.
set -uo pipefail
root=$(git rev-parse --show-toplevel)
cd "$root"
start=$(date +%s)
sha=$(git rev-parse HEAD)
os=$(uname -s | tr '[:upper:]' '[:lower:]'); [ "$os" = darwin ] && os=macos
arch=$(uname -m); [ "$arch" = arm64 ] && arch=aarch64
dirty=""; [ -n "$(git status --porcelain)" ] && dirty=" WARNING:dirty-tree"
mkdir -p target/ci-local
log="$root/target/ci-local/$sha.log"
: >"$log"

# ci.yml's Zig (0.16): $ZIG, else zig on PATH, else an unpacked copy in ~/.local.
if [ -z "${ZIG:-}" ] && ! command -v zig >/dev/null; then
    for z in "$HOME"/.local/opt/zig-*-0.16.*/zig "$HOME"/.local/share/zig/zig-*-0.16.*/zig; do
        [ -x "$z" ] && export ZIG="$z" && break
    done
fi
# Tests run with a scratch HOME; cargo keeps the real one's registry.
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
export PATH="$CARGO_HOME/bin:$PATH"
scratch=$(mktemp -d /var/tmp/hc-ci-local.XXXXXX)
trap 'rm -rf "$scratch"' EXIT
mkdir -p "$scratch"/{config,state,cache,data,run}

step() { # name, command...: logged, output appended to the log
    local name=$1; shift
    printf '\n=== %s: %s\n' "$name" "$*" | tee -a "$log"
    "$@" >>"$log" 2>&1
    local rc=$?
    printf '=== %s: exit %d\n' "$name" "$rc" | tee -a "$log"
    return $rc
}
sandboxed() { # a command with the scratch HOME and XDG dirs
    env HOME="$scratch" XDG_CONFIG_HOME="$scratch/config" XDG_STATE_HOME="$scratch/state" \
        XDG_CACHE_HOME="$scratch/cache" XDG_DATA_HOME="$scratch/data" XDG_RUNTIME_DIR="$scratch/run" \
        HC_SESSION="ci-local-$$" "$@"
}

{ echo "ci-local $sha $os/$arch$dirty"; cargo --version; rustc --version; echo "ZIG=${ZIG:-zig}"
  echo "ci.yml pins Rust $(sed -n 's/^  RUST_TOOLCHAIN: //p' .github/workflows/ci.yml)"; } >>"$log"

step submodule git submodule update --init --depth 1 vendor/ghostty

case "$os/$arch" in
    macos/aarch64) target=aarch64-apple-darwin threads=2 ;;
    linux/x86_64) target=x86_64-unknown-linux-musl threads=4 ;;
    *) echo "ci-local: no ci.yml test job for $os/$arch" >&2; exit 2 ;;
esac

# lint job (Windows clippy only where that target's std is installed).
lint=ok
step fmt cargo fmt --all -- --check || lint=fail
step deny cargo deny check || lint=fail
if [ -d "$(rustc --print sysroot)/lib/rustlib/x86_64-pc-windows-msvc" ]; then
    step clippy-windows env ZIG="$root/scripts/zig-stub.sh" CARGO_TARGET_DIR=target/lint-windows \
        cargo clippy --locked --target x86_64-pc-windows-msvc --all-targets -- -D warnings || lint=fail
else
    echo "=== clippy-windows: skipped, x86_64-pc-windows-msvc not installed (GitHub's lint job runs it)" | tee -a "$log"
fi
# test job: clippy, then the tests (macOS skips stitch, as ci.yml does).
step clippy cargo clippy --locked --target "$target" --all-targets -- -D warnings || lint=fail
only=()
if [ "$os" = macos ]; then
    for t in crates/herdr-core/tests/*.rs; do
        name=$(basename "$t" .rs)
        [ "$name" = stitch ] || only+=(--test "$name")
    done
    only+=(--lib --bins)
fi
test_ok=true
step test sandboxed cargo test --locked --no-fail-fast --target "$target" "${only[@]}" -- --test-threads "$threads" \
    || test_ok=false
passed=$(sed -n 's/^test result: .* \([0-9][0-9]*\) passed; \([0-9][0-9]*\) failed.*/\1/p' "$log" | paste -sd+ - | bc)
failed=$(sed -n 's/^test result: .* \([0-9][0-9]*\) passed; \([0-9][0-9]*\) failed.*/\2/p' "$log" | paste -sd+ - | bc)
passed=${passed:-0} failed=${failed:-0}
# A build error runs no tests but must still fail.
$test_ok || [ "$failed" -gt 0 ] || failed=1

# upgrade job: from the last release tag.
tag=$(git describe --tags --abbrev=0 --match 'v*' 2>/dev/null || true)
if [ -z "$tag" ]; then
    upgrade=skip
    echo "=== upgrade: skipped, no release tag" | tee -a "$log"
elif step upgrade sandboxed scripts/upgrade-test.sh "$tag"; then
    upgrade=ok
else
    upgrade=fail
fi

result=PASS
{ [ "$lint" = ok ] && $test_ok && [ "$failed" = 0 ] && [ "$upgrade" != fail ]; } || result=FAIL
secs=$(($(date +%s) - start))
line="ci-local: $sha $os/$arch $result lint=$lint test=$passed/$failed upgrade=$upgrade $((secs / 60))m$((secs % 60))s$dirty"
echo "$line" | tee -a "$log"
echo "log: $log"
[ "$result" = PASS ]
