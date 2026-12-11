#!/usr/bin/env bash
# Builds rxh with profile-guided optimization (PGO).
#
# Usage: dist/pgo.sh [RXH-BENCH ARGS...]
#
#   1. Builds rxh instrumented (`-Cprofile-generate`) and rxh-bench.
#   2. Trains: runs rxh-bench against the instrumented rxh. The default is
#      `--quick` over every scenario; arguments replace it (`-s throughput -d 10`).
#   3. Merges the profiles with the llvm-profdata of the Rust toolchain
#      (`rustup component add llvm-tools`).
#   4. Builds rxh again with `-Cprofile-use`.
#
# Prints the path of the optimized binary: $PGO_DIR/use/<target>/release/rxh.
# Environment: TARGET (default: the host triple), PGO_DIR (default:
# target/pgo). Extra RUSTFLAGS are kept. Run it on the machine and
# architecture the binary is for: the training runs the instrumented binary.
set -euo pipefail

cd "$(dirname "$0")/.."
host=$(rustc -vV | sed -n 's/^host: //p')
target=${TARGET:-$host}
mkdir -p "${PGO_DIR:-target/pgo}"
dir=$(cd "${PGO_DIR:-target/pgo}" && pwd)
profdata=$(rustc --print sysroot)/lib/rustlib/$host/bin/llvm-profdata
if [[ ! -x $profdata ]]; then
    echo "llvm-profdata not found, run: rustup component add llvm-tools" >&2
    exit 2
fi
if (($# == 0)); then
    set -- --quick
fi

# An explicit --target keeps the instrumentation out of build scripts and
# procedural macros.
build() {
    local stage=$1 flags=$2
    RUSTFLAGS="${RUSTFLAGS:-} $flags" cargo build --release --locked -p rxh-cli \
        --target "$target" --target-dir "$dir/$stage" >&2
}

rm -rf "$dir/profiles" "$dir/merged.profdata"
mkdir -p "$dir/profiles"
build generate "-Cprofile-generate=$dir/profiles"
cargo build --release --locked -p rxh-bench >&2

# rxh-bench stops rxh with SIGTERM, so every process writes its profile on
# exit. %p and %m: one file per process. The instrumented binary is slow and
# may miss a verdict: the profiles still count, so ignore the exit code.
ulimit -Sn 8192 2>/dev/null || true
LLVM_PROFILE_FILE="$dir/profiles/rxh-%p-%m.profraw" \
    ./target/release/rxh-bench --rxh "$dir/generate/$target/release/rxh" \
    --no-caddy "$@" >&2 || echo "rxh-bench exited with $?, keeping the profiles" >&2
if [[ -z $(find "$dir/profiles" -name '*.profraw' -size +0 -print -quit) ]]; then
    echo "the training wrote no profile" >&2
    exit 1
fi
"$profdata" merge -o "$dir/merged.profdata" "$dir/profiles"

build use "-Cprofile-use=$dir/merged.profdata"
echo "$dir/use/$target/release/rxh"
