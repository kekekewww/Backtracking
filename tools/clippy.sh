#!/bin/bash
# Lets Clippy read every package that Windows or macOS builds, as the checks on GitHub do.
# Whatever it says counts as an error, and one error does not hide those in other programs. The
# packages have nothing built in common unless CARGO_TARGET_DIR names one folder for all of them.
cd "$(dirname "$0")/.." || exit
failed=0
check() { cargo clippy --locked --keep-going --all-targets "$@" -- -D warnings || failed=1; }

check --workspace
check --manifest-path crates/backtracking-ui/Cargo.toml
check --manifest-path crates/backtracking-addon/Cargo.toml --all-features
check --manifest-path addons/backtracking-agent/Cargo.toml
case "$(uname -s)" in
MINGW* | MSYS*) check --manifest-path desktop/windows/Cargo.toml ;;
esac
check --manifest-path plugins/backtracking-plugin/Cargo.toml
exit "$failed"
