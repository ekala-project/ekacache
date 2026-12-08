#!/bin/sh
# Fills a private ecd's store with real cargo builds across a version bump, then checks and
# surveys it (implementation/15-block-store.md §B1). Runs on the host, outside Nix's sandbox.
#
# Phases, each a `cargo build --release` from an empty target directory, through
# RUSTC_WRAPPER=rustcwrap (book/src/builds/rust.md):
#
#   1. cold     FROM, empty store: everything compiles; ecd is killed (SIGKILL) after
#               HARNESS_KILL_AFTER seconds, with PUTs in flight, and started again
#   2. warm     FROM again: hits, except what the crash lost; the binary is the same
#   3. bump     TO, in the same checkout: the crates that did not change are hits
#   4. reopen   TO, after a clean stop (SIGTERM) and a start from the hints: all hits
#
# A crate that fails to compile (a build script's probe) is not stored and does not count as
# a miss.
#
# After each phase it prints ec's outcomes (EKACACHE_LOG), and at the end ecd's STATS and the
# `dups` report of the store. The work directory keeps the checkout, the store, the logs and
# a summary (summary.txt); pass the same one again to reuse the checkout and cargo's
# downloads (the store starts empty every run).
#
#   nix-shell --run 'scripts/store-harness.sh [workdir]'
#   HARNESS_REPO=https://github.com/numtide/iets HARNESS_FROM=v0.4.0 HARNESS_TO=v0.4.1 \
#     HARNESS_BIN=iets HARNESS_KILL_AFTER=20 nix-shell --run scripts/store-harness.sh
#
# HARNESS_TOOLCHAIN is a colon-separated list of directories put first on PATH for the
# project's builds only (the project may need a newer rustc than this repository's shell):
#
#   HARNESS_TOOLCHAIN=$(nix-build --no-out-link ../corepkgs -A rustc -A cargo | sed 's|$|/bin|' | paste -sd:)
#
# With HARNESS_SERIES="v0.1.0 v0.2.0 ..." it builds each tag in turn into one store instead,
# then the last tag again (all hits), and prints after each tag what its misses added to the
# store: logical bytes, distinct raw block bytes, stored bytes, and what block deduplication
# and compression saved on them.
#
# Exits 1 if a check fails: a warm or reopened build that is not all hits, a binary that
# differs between the cold and the warm build, or a bad record in the store.
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
repo=${HARNESS_REPO:-https://github.com/numtide/iets}
from=${HARNESS_FROM:-v0.4.0}
to=${HARNESS_TO:-v0.4.1}
binname=${HARNESS_BIN:-iets}
kill_after=${HARNESS_KILL_AFTER:-20}
toolchain=${HARNESS_TOOLCHAIN:+$HARNESS_TOOLCHAIN:}
work=${1:-$(mktemp -d)}
mkdir -p "$work"
work=$(cd "$work" && pwd)

cargo build -q --release --locked -p ekacache -p ekacached --manifest-path "$root/Cargo.toml"
cargo build -q --release --locked -p ekacached --example dups --manifest-path "$root/Cargo.toml"
bin=$root/target/release
# ec picks its mode from argv[0]
ln -sf "$bin/ec" "$work/rustcwrap"

[ -d "$work/src/.git" ] || git clone -q "$repo" "$work/src"
rm -rf "$work/cache" "$work/logs"
mkdir -p "$work/logs"
sock=$work/sock
summary=$work/summary.txt
: >"$summary"
pid=
status=0

say() { echo "$*" | tee -a "$summary"; }
fail() { say "FAIL: $*"; status=1; }

start_ecd() {
    rm -f "$sock"
    XDG_CACHE_HOME=$work/cache "$bin/ecd" "$sock" 2>>"$work/logs/ecd.log" &
    pid=$!
    i=0
    while [ ! -S "$sock" ]; do
        i=$((i + 1))
        [ "$i" -le 100 ] || { cat "$work/logs/ecd.log" >&2; echo "ecd did not start" >&2; exit 1; }
        sleep 0.1
    done
}

stop_ecd() { # signal
    [ -n "$pid" ] || return 0
    kill "-$1" "$pid" 2>/dev/null || true
    # an ecd the crash restarted is not this shell's child: wait does not apply
    wait "$pid" 2>/dev/null || while kill -0 "$pid" 2>/dev/null; do sleep 0.1; done
    pid=
}

cleanup() { stop_ecd KILL; }
trap cleanup EXIT INT TERM

stats() {
    python3 -I - "$sock" <<'EOF'
import socket, sys
s = socket.socket(socket.AF_UNIX)
s.connect(sys.argv[1])
s.sendall(b"STATS\n")
s.shutdown(socket.SHUT_WR)
out = b""
while chunk := s.recv(65536):
    out += chunk
print(out.decode(errors="replace").strip())
EOF
}

# build PHASE TAG: a release build from an empty target directory; prints the outcomes
build() {
    phase=$1 tag=$2
    git -C "$work/src" checkout -q "$tag"
    rm -rf "$work/src/target"
    log=$work/logs/$phase.ec.log
    : >"$log"
    t0=$(date +%s)
    (
        cd "$work/src"
        PATH=$toolchain$PATH
        export PATH
        EKACACHE_SOCK=$sock EKACACHE_LOG=$log RUSTC_WRAPPER=$work/rustcwrap \
            CARGO_INCREMENTAL=0 cargo build --release --locked -q
    ) >"$work/logs/$phase.cargo.log" 2>&1 || {
        tail -20 "$work/logs/$phase.cargo.log" >&2
        fail "$phase: cargo build failed (logs/$phase.cargo.log)"
        return 0
    }
    t1=$(date +%s)
    sha=$(sha256sum "$work/src/target/release/$binname" | cut -c1-16)
    counts=$(cut -f2 "$log" | sort | uniq -c | awk '{printf "%s %s, ", $1, $2}')
    say "$phase ($tag): $((t1 - t0)) s, binary $sha; ${counts% , }"
    eval "sha_$(echo "$phase" | tr -c "A-Za-z0-9_\n" _)=$sha"
}

# the outcomes of a phase other than hits, for cacheable invocations
misses() {
    cut -f2 "$work/logs/$1.ec.log" | grep -v -x -e cached -e cached-error -e uncacheable -e uncacheable-nosrc -e linked -e query -e failed | sort | uniq -c || true
}

# dups' report in bytes: logical recipe bytes, distinct raw block bytes, stored block bytes
store_bytes() {
    "$bin/examples/dups" "$work/cache/ekacache/packs" >"$work/logs/$1.dups" 2>&1
    python3 -I -c '
import re, sys
units = {"B": 1, "KiB": 1 << 10, "MiB": 1 << 20, "GiB": 1 << 30, "TiB": 1 << 40}
def b(n, u):
    return round(float(n) * units[u])
text = open(sys.argv[1]).read()
r = re.search(r"recipes \(([\d.]+) (\w+),", text)
k = re.search(r"distinct, ([\d.]+) (\w+) stored, ([\d.]+) (\w+) raw", text)
print(b(*r.groups()) if r else 0, b(*k.groups()[2:]) if k else 0, b(*k.groups()[:2]) if k else 0)
' "$work/logs/$1.dups"
}

# what a tag's misses added: the last six numbers are the store before and after it
added() {
    python3 -I -c '
import sys
a = [int(x) for x in sys.argv[2:]]
(l0, r0, s0), (l1, r1, s1) = a[-6:-3], a[-3:]
dl, dr, ds = l1 - l0, r1 - r0, s1 - s0
m = 1 << 20
print("%s: +%.1f logical, +%.1f raw, +%.1f stored; dedup %.0f%%, zstd %.0f%%" % (
    sys.argv[1], dl / m, dr / m, ds / m,
    100 * (1 - dr / dl) if dl else 0, 100 * (1 - ds / dr) if dr else 0))
' "$@"
}

if [ -n "${HARNESS_SERIES:-}" ]; then
    say "harness: $repo series $HARNESS_SERIES in $work"
    start_ecd
    say "what each tag's misses added (MiB): logical, distinct raw blocks, stored; saved by dedup, by zstd"
    set -- 0 0 0
    last=
    for tag in $HARNESS_SERIES; do
        build "$tag" "$tag"
        # shellcheck disable=SC2046
        set -- "$@" $(store_bytes "$tag")
        added "$tag" "$@" | tee -a "$summary"
        last=$tag
    done
    build again "$last"
    [ -z "$(misses again)" ] || fail "again: not all hits: $(misses again | tr '\n' ' ')"
    say "--- STATS"
    stats | tee -a "$summary"
    stop_ecd TERM
    say "--- dups"
    "$bin/examples/dups" "$work/cache/ekacache/packs" 2>&1 | tee -a "$summary"
    if grep -E '[1-9][0-9]* bad CRC' "$summary" >/dev/null; then
        fail "the store holds records with a bad CRC"
    fi
    [ "$status" -eq 0 ] && say "ok"
    exit "$status"
fi

say "harness: $repo $from -> $to in $work"
start_ecd
# kill ecd part way through the cold build, with PUTs in flight, and start it again
rm -f "$work/ecd.pid"
(
    sleep "$kill_after"
    kill -KILL "$pid" 2>/dev/null || exit 0
    sleep 0.5
    start_ecd
    echo "$pid" >"$work/ecd.pid"
    wait "$pid"
) &
killer=$!
build cold "$from"
if [ -s "$work/ecd.pid" ]; then
    wait "$pid" 2>/dev/null || true # reap the killed ecd
    pid=$(cat "$work/ecd.pid")
    say "cold: ecd killed after ${kill_after}s and started again"
else
    kill "$killer" 2>/dev/null || true
    fail "cold: the build finished before the kill at ${kill_after}s"
fi
build warm "$from"
[ "${sha_cold:-}" = "${sha_warm:-x}" ] || fail "warm: the binary differs from the cold build's"
say "warm: not hits: $(misses warm | tr '\n' ' ')"
build bump "$to"
say "bump: compiled: $(grep -P '\tcompiled' "$work/logs/bump.ec.log" | cut -f3 | tr '\n' ' ')"

stop_ecd TERM
start_ecd
build reopen "$to"
[ -z "$(misses reopen)" ] || fail "reopen: not all hits: $(misses reopen | tr '\n' ' ')"

say "--- STATS"
stats | tee -a "$summary"
stop_ecd TERM

say "--- dups"
"$bin/examples/dups" "$work/cache/ekacache/packs" 2>&1 | tee -a "$summary"
if grep -E '[1-9][0-9]* bad CRC' "$summary" >/dev/null; then
    fail "the store holds records with a bad CRC"
fi
[ "$status" -eq 0 ] && say "ok"
exit "$status"
