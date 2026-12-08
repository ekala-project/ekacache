#!/bin/sh
# The benchmark suite (doc/benchmarks.md): every `benches/` target of the workspace, built in
# release, with ecd and a C compiler set for the end-to-end and daemon benchmarks.
#
#   scripts/bench.sh [--quick] [--save FILE] [--baseline FILE] [--list] [FILTER...]
#
# FILTER selects benchmarks whose name contains it (`e2e/cc`, `store/get`, `daemon/`). Results
# saved with --save can be compared later with --baseline. The C compiler is
# $EKACACHE_TEST_GCC, else `cc` on PATH; ecd is the one built here unless $EC_RUST_ECD is set.
# Reports numbers; there is no gate. Run on a quiet machine: the spread column shows noise.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
cargo build --release --locked -p ekacached -p ekacache
: "${EC_RUST_ECD:=$root/target/release/ecd}"
: "${EKACACHE_TEST_GCC:=$(command -v cc || true)}"
export EC_RUST_ECD EKACACHE_TEST_GCC
# --save/--baseline go through the environment, so every bench binary shares one file; a
# relative path is taken from where the script was started
save= baseline=
set -- "$@" --end--
while [ "$1" != --end-- ]; do
  case $1 in
    --save) save=$2; shift 2 ;;
    --baseline) baseline=$2; shift 2 ;;
    *) set -- "$@" "$1"; shift ;;
  esac
done
shift
abs() { case $1 in /*) printf '%s' "$1" ;; *) printf '%s/%s' "$OLDPWD" "$1" ;; esac; }
[ -z "$save" ] || export EKACACHE_BENCH_SAVE="$(abs "$save")"
[ -z "$baseline" ] || export EKACACHE_BENCH_BASELINE="$(abs "$baseline")"
exec cargo bench --locked --workspace --bench '*' -- "$@"
