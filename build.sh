#!/bin/sh
# Builds ./vena: first the Matrix library (Rust), then the program (Blood).
# `./build.sh test` also checks and tests both.
set -eu
cd "$(dirname "$0")"
export CARGO_TARGET_DIR="$PWD/rust/target"

blood pkg fetch
cargo build --release --locked --manifest-path rust/Cargo.toml
mkdir -p native
cp rust/target/release/libvena_ffi.a native/

if [ "${1:-}" = test ]; then
    blood check
    blood test
    cargo test --release --locked --manifest-path rust/Cargo.toml
fi

blood build -o vena
