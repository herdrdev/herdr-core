#!/bin/sh
# cc-rs exports the Cargo target, whose spelling differs from Zig's.
set -eu
case "$TARGET" in
    x86_64-pc-windows-msvc) target=x86_64-windows-gnu ;; # Windows type-check from Unix
    aarch64-pc-windows-msvc) target=aarch64-windows-gnu ;;
    x86_64-unknown-linux-musl) target=x86_64-linux-musl ;;
    aarch64-unknown-linux-musl) target=aarch64-linux-musl ;;
    *) echo "unsupported Zig C target: $TARGET" >&2; exit 1 ;;
esac
for arg do
    shift
    case "$arg" in
        --target=*) ;;
        *) set -- "$@" "$arg" ;;
    esac
done
exec zig cc -target "$target" "$@"
