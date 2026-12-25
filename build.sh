#!/bin/sh
# Builds ./vena: first the Matrix library (Rust), then the program (Blood).
# `./build.sh test` also checks and tests both. On Windows, run it in Git Bash; it makes ./vena.exe.
set -eu
cd "$(dirname "$0")"
export CARGO_TARGET_DIR="$PWD/rust/target"

library=libvena_ffi.a
program=vena
case "$(uname -s)" in
    # The oldest macOS that Blood programs run on, for the C code in the library as well.
    Darwin) export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-15.0}" ;;
    MINGW* | MSYS* | CYGWIN*)
        library=vena_ffi.lib
        program=vena.exe
        # Saves installing an assembler for the cryptography.
        export AWS_LC_SYS_PREBUILT_NASM=1
        ;;
esac

blood pkg fetch
# From inside rust/, where Cargo finds .cargo/config.toml, which names the processors to build for.
(cd rust && cargo build --release --locked)
mkdir -p native
cp "rust/target/release/$library" native/

if [ "${1:-}" = test ]; then
    blood check
    blood test
    (cd rust && cargo test --release --locked)
fi

blood build -o "$program"
