#!/bin/sh
# Formats, lints every target, and runs the unit tests on the host.
set -eu
cd "$(dirname "$0")/.."

targets="
aarch64-apple-darwin
x86_64-unknown-linux-gnu
aarch64-unknown-linux-gnu
x86_64-pc-windows-gnu
x86_64-unknown-freebsd
aarch64-apple-ios
aarch64-linux-android
"

cargo fmt --check
for target in $targets; do
    echo "clippy: $target"
    cargo clippy --locked --quiet --all-targets --target "$target" -- -D warnings
done
cargo test --locked
