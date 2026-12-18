#!/usr/bin/env bash
# cc-harness: measures ec's C/C++ hit rate on real nixpkgs package builds.
#
# Each build runs a package's phases up to buildPhase in a `nix-shell --pure` of its
# derivation, with ec between nixpkgs' cc-wrapper and the real compiler (the placement
# book/src/builds/integration.md recommends) and a private ecd. The derivation's own
# environment is used, so the wrapper's flags (-isystem <dep>-dev/include,
# -frandom-seed=<10 chars of $out>, …) reach ec as they would in a sandboxed build.
#
#   warm      cold then the same derivation again: what is left uncached on a pure rebuild
#   rehash    a dependency (zlib) rebuilt with a new hash and the same content
#   rename    the dependency renamed (a version bump whose headers did not change)
#   variant   A, B, A where B's dependency has a different header: does A still hit?
#   toolchain the same-version compilers in the local store, compared after masking hashes
#
# rehash, rename and variant run in content mode twice: once as nixpkgs builds
# (-frandom-seed from $out) and once with the seed fixed, which is what masking it in keys
# would give. A content-mode build is compared, object by object, with an uncached build of
# the same derivation.
#
# Run from the repository inside nix-shell (cargo); the builds use the system's <nixpkgs>:
#
#   nix-shell --run 'scripts/cc-harness.sh'                 # every scenario
#   nix-shell --run 'scripts/cc-harness.sh warm rehash'     # some
#
# Knobs: HARNESS_WORK (a directory to keep; default a fresh temp dir), HARNESS_PKGS (default
# "libpng file libarchive gnused"; gnused only runs `warm`, it has no zlib dependency),
# HARNESS_CC=gcc|clang (default gcc; clang uses clangStdenv).
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
work=${HARNESS_WORK:-$(mktemp -d "${TMPDIR:-/tmp}/cc-harness.XXXXXX")}
pkgs=${HARNESS_PKGS:-libpng file libarchive gnused}
cc=${HARNESS_CC:-gcc}
scenarios=${*:-warm rehash rename variant toolchain}
mkdir -p "$work/logs" "$work/runs"
summary=$work/summary.txt
: >"$summary"
say() { printf '%s\n' "$*" | tee -a "$summary"; }

(cd "$repo" && cargo build -q --release --locked -p ekacache -p ekacached)
bin=$repo/target/release

case $cc in
gcc) stdenv=stdenv ;;
clang) stdenv=clangStdenv ;;
*) echo "HARNESS_CC must be gcc or clang" >&2; exit 2 ;;
esac

# --- the wrapper with ec under it -------------------------------------------------------
wrapper=$(nix-instantiate --eval --strict -E "with import <nixpkgs> {}; \"\${$stdenv.cc}\"" | tr -d '"')
ccw=$work/ccw
rm -rf "$ccw"
mkdir -p "$ccw"
for f in "$wrapper"/bin/*; do
    b=${f##*/}
    if [ -L "$f" ]; then
        t=$(readlink "$f")
        case $t in */*) ;; *) ln -s "$t" "$ccw/$b" ;; esac
        continue
    fi
    grep -q '^ *exec /nix/store/[^ ]*/bin/[^ ]* \\$' "$f" || continue
    # ec in front of the unwrapped compiler on both paths (exec and response file); a line
    # before them logs the final argv, so misses can be explained by diffing it
    sed -e "s|^\( *\)exec \(/nix/store/[^ ]*/bin/[^ ]*\) \\\\\$|\1exec $bin/ec \2 \\\\|" \
        -e "s|^\( *\)\(/nix/store/[^ ]*/bin/[^ ]*\) \"@\$responseFile\"|\1$bin/ec \2 \"@\$responseFile\"|" \
        -e "s|^if (( \"\${NIX_CC_USE_RESPONSE_FILE:-0}\" >= 1 )); then|[ -z \"\${HARNESS_ARGLOG:-}\" ] \|\| printf '%s\\\\t%s\\\\n' \"\$PWD\" \"\${extraBefore+\${extraBefore[*]}} \${params+\${params[*]}} \${extraAfter+\${extraAfter[*]}}\" >>\"\$HARNESS_ARGLOG\"\n&|" \
        "$f" >"$ccw/$b"
    chmod +x "$ccw/$b"
    grep -q "$bin/ec" "$ccw/$b" || { echo "could not put ec into $f" >&2; exit 1; }
done
real_cc=$(sed -n "s|^ *exec $bin/ec \(/nix/store/[^ ]*\) .*|\1|p" "$ccw/$cc" | head -1)

# --- ecd ---------------------------------------------------------------------------------
sock=$work/sock
start_ecd() {
    rm -f "$sock"
    XDG_CACHE_HOME=$work/cache "$bin/ecd" "$sock" 2>>"$work/logs/ecd.log" &
    ecd_pid=$!
    local i=0
    while [ ! -S "$sock" ]; do
        i=$((i + 1))
        [ "$i" -le 100 ] || { cat "$work/logs/ecd.log" >&2; echo "ecd did not start" >&2; exit 1; }
        sleep 0.05
    done
}
stop_ecd() { [ -z "${ecd_pid:-}" ] || { kill "$ecd_pid" 2>/dev/null || true; wait "$ecd_pid" 2>/dev/null || true; }; ecd_pid=; }
trap stop_ecd EXIT

# --- the in-shell driver -----------------------------------------------------------------
cat >"$work/drive.sh" <<'EOF'
# sourced by nix-shell --run after $stdenv/setup: the phases up to buildPhase (not set -u:
# setup hooks read unset variables)
set -e
export PATH=$HARNESS_CCW:$PATH GZIP_NO_TIMESTAMPS=1
outbase=${out##*/}
seed=${outbase:0:10}
if [ -n "${HARNESS_FIXED_SEED:-}" ]; then
    NIX_CFLAGS_COMPILE=${NIX_CFLAGS_COMPILE//-frandom-seed=$seed/-frandom-seed=eeeeeeeeee}
fi
# the roots a content-mode build may read: every store path the environment and the wrapper
# name (in a deployment the stdenv adapter would set this)
if [ "${EKACACHE_STORE_IDENTITY:-}" = content ]; then
    EKACACHE_STORE_ROOTS=$( { env; cat "$NIX_CC"/nix-support/* "$NIX_CC"/bin/* "$NIX_BINTOOLS"/nix-support/* 2>/dev/null; } |
        grep -a -o '/nix/store/[0-9a-z]\{32\}-[^/:" '"'"'=]*' | sort -u | tr '\n' ' ')
    export EKACACHE_STORE_ROOTS
fi
printf 'out=%s\nNIX_CFLAGS_COMPILE=%s\n' "$out" "$NIX_CFLAGS_COMPILE" >"$HARNESS_OUT/env"
env | grep '^NIX_CFLAGS_COMPILE_' >>"$HARNESS_OUT/env" || true
rm -rf "$HARNESS_BUILD"
mkdir -p "$HARNESS_BUILD"
cd "$HARNESS_BUILD"
for curPhase in ${prePhases[*]:-} unpackPhase patchPhase ${preConfigurePhases[*]:-} configurePhase ${preBuildPhases[*]:-} buildPhase; do
    case $curPhase in
    configurePhase | buildPhase) tag=${curPhase%Phase} ;;
    *) tag=pre ;;
    esac
    export EKACACHE_LOG=$HARNESS_OUT/$tag.log EKACACHE_LOG_ARGS=$HARNESS_OUT/$tag.args HARNESS_ARGLOG=$HARNESS_OUT/$tag.argv
    t0=$(date +%s%N)
    runPhase "$curPhase" >>"$HARNESS_OUT/phases.log" 2>&1
    t1=$(date +%s%N)
    echo "$tag $(((t1 - t0) / 1000000))" >>"$HARNESS_OUT/times"
done
echo "$PWD" >"$HARNESS_OUT/srcdir"
EOF

# the package expression; $1 package, $2 how zlib is changed (base, rehash, rename, variant)
expr() {
    local dep
    case $2 in
    base) dep=zlib ;;
    rehash) dep='zlib.overrideAttrs (o: { HARNESS_SALT = "1"; })' ;;
    rename) dep='zlib.overrideAttrs (o: { version = o.version + ".1"; src = zlib.src; })' ;;
    variant) dep='zlib.overrideAttrs (o: { postPatch = (o.postPatch or "") + "\necho \"/* harness variant */\" >> zlib.h\n"; })' ;;
    esac
    if [ "$2" = base ]; then
        echo "with import <nixpkgs> {}; $1.override { stdenv = $stdenv; }"
    else
        echo "with import <nixpkgs> {}; $1.override { stdenv = $stdenv; zlib = $dep; }"
    fi
}

# build NAME PKG DEP MODE SEED [nocache]: one build; its logs are in runs/NAME
build() {
    local name=$1 pkg=$2 dep=$3 mode=$4 seed=$5 nocache=${6:-}
    local out=$work/runs/$name
    rm -rf "$out"
    mkdir -p "$out"
    local sockv=$sock
    [ -z "$nocache" ] || sockv=
    local identity=
    [ "$mode" = path ] || identity=content
    local fixed=
    [ "$seed" = out ] || fixed=1
    if ! HARNESS_CCW=$ccw HARNESS_OUT=$out HARNESS_BUILD=$work/b/$pkg HARNESS_FIXED_SEED=$fixed \
        EKACACHE_SOCK=$sockv EKACACHE_STORE_IDENTITY=$identity \
        nix-shell --pure -E "$(expr "$pkg" "$dep")" \
        --keep HARNESS_CCW --keep HARNESS_OUT --keep HARNESS_BUILD --keep HARNESS_FIXED_SEED \
        --keep EKACACHE_SOCK --keep EKACACHE_STORE_IDENTITY \
        --run "source $work/drive.sh" >"$out/nix-shell.log" 2>&1; then
        tail -n 30 "$out/nix-shell.log" "$out/phases.log" >&2 || true
        echo "$name: build failed (runs/$name)" >&2
        exit 1
    fi
    # keep the objects: the build directory is reused
    mkdir -p "$out/objs"
    (cd "$(cat "$out/srcdir")" && find . -name '*.o' -exec cp --parents {} "$out/objs" \;)
    report "$name"
}

# report NAME: outcomes and their ms per phase
report() {
    local out=$work/runs/$1 line=
    for tag in configure build; do
        local t
        t=$(awk -v t="$tag" '$1 == t { print $2 }' "$out/times")
        line+=$(awk -v t="$tag" -v ms="${t:-0}" 'BEGIN { printf " | %s %5.1fs:", t, ms / 1000 }')
        if [ -s "$out/$tag.log" ]; then
            line+=$(awk -F'\t' '{ n[$2]++; ms[$2] += $4 } END { for (o in n) printf " %s %d (%.1fs)", o, n[o], ms[o] / 1000 }' "$out/$tag.log")
        fi
    done
    say "$(printf '%-28s%s' "$1" "$line")"
}

# hits NAME: the build phase's hit share
hits() {
    awk -F'\t' '$2 == "cached" { h++ } $2 != "linked" && $2 != "query" { n++ } END { printf "%d/%d", h, n }' "$work/runs/$1/build.log"
}

# why NAME: the build phase's miss subjects, by kind
why() {
    awk -F'\t' '$2 == "compiled" || $2 == "compiled-unstored" { split($3, a, " "); sub(/:.*/, "", a[2]); print a[2] }' \
        "$work/runs/$1/build.log" | sort | uniq -c | awk '{ printf "%s %s, ", $1, $2 }' | sed 's/, $//'
}

# objdiff A B: objects of build A whose bytes differ from build B's, and those naming a hash
objdiff() {
    local a=$work/runs/$1/objs b=$work/runs/$2/objs n=0 d=0 f
    while IFS= read -r -d '' f; do
        n=$((n + 1))
        cmp -s "$a/$f" "$b/$f" || d=$((d + 1))
    done < <(cd "$a" && find . -name '*.o' -print0)
    echo "$d of $n differ"
}

# stale A HASH: objects of build A naming the store hash HASH, debug sections decompressed
stale() {
    local n=0 f t
    t=$(mktemp)
    while IFS= read -r -d '' f; do
        objcopy --decompress-debug-sections "$f" "$t" 2>/dev/null || cp "$f" "$t"
        ! grep -qaF "$2" "$t" || n=$((n + 1))
    done < <(find "$work/runs/$1/objs" -name '*.o' -print0)
    rm -f "$t"
    echo "$n"
}

# the store hash of the zlib a derivation's build used
zlib_hash() {
    grep -o '/nix/store/[0-9a-z]\{32\}-zlib-[^/ ]*-dev' "$work/runs/$1/env" | head -1 | cut -d/ -f4 | cut -c1-32
}

say "cc-harness: $cc ($real_cc), packages: $pkgs, scenarios: $scenarios, in $work"
say "per phase: wall time, then ec outcomes with count and summed ec wall time"
start_ecd

has() { case " $scenarios " in *" $1 "*) return 0 ;; esac; return 1; }

for pkg in $pkgs; do
    say ""
    say "== $pkg"
    if has warm; then
        build "$pkg.path.cold" "$pkg" base path out
        build "$pkg.path.warm" "$pkg" base path out
        say "warm hits: $(hits "$pkg.path.warm"); misses: $(why "$pkg.path.warm")"
    fi
    [ "$pkg" != gnused ] || continue
    if has rehash; then
        build "$pkg.path.rehash" "$pkg" rehash path out
        say "path mode, zlib rehashed: hits $(hits "$pkg.path.rehash")"
        for seed in out fixed; do
            build "$pkg.content.$seed.base" "$pkg" base content "$seed"
            build "$pkg.content.$seed.rehash" "$pkg" rehash content "$seed"
            say "content mode, seed $seed, zlib rehashed: hits $(hits "$pkg.content.$seed.rehash"); misses: $(why "$pkg.content.$seed.rehash")"
        done
        build "$pkg.nocache.rehash" "$pkg" rehash content fixed nocache
        old=$(zlib_hash "$pkg.content.fixed.base")
        new=$(zlib_hash "$pkg.nocache.rehash")
        say "content mode hit build vs uncached build of the same derivation: $(objdiff "$pkg.content.fixed.rehash" "$pkg.nocache.rehash")"
        say "  objects naming the old zlib hash: hit build $(stale "$pkg.content.fixed.rehash" "$old"), uncached $(stale "$pkg.nocache.rehash" "$old"); naming the new: hit build $(stale "$pkg.content.fixed.rehash" "$new"), uncached $(stale "$pkg.nocache.rehash" "$new")"
    fi
    if has rename; then
        [ -d "$work/runs/$pkg.content.fixed.base" ] || build "$pkg.content.fixed.base" "$pkg" base content fixed
        build "$pkg.content.fixed.rename" "$pkg" rename content fixed
        say "content mode, seed fixed, zlib renamed: hits $(hits "$pkg.content.fixed.rename"); misses: $(why "$pkg.content.fixed.rename")"
    fi
    if has variant; then
        build "$pkg.variant.A" "$pkg" base content fixed
        build "$pkg.variant.B" "$pkg" variant content fixed
        build "$pkg.variant.A2" "$pkg" base content fixed
        say "variants A, B, A (content, seed fixed): B hits $(hits "$pkg.variant.B"), A again hits $(hits "$pkg.variant.A2"); misses: $(why "$pkg.variant.A2")"
    fi
done

if has toolchain; then
    say ""
    say "== toolchain: same-version compilers in /nix/store (driver and cc1), raw and hash-masked"
    base=${real_cc%/bin/*}
    base=${base##*/}
    name=${base:33}
    for d in /nix/store/*-"$name"; do
        [ -x "$d/bin/${real_cc##*/}" ] || continue
        cc1=$(find "$d/libexec" -name cc1 -type f 2>/dev/null | head -1)
        raw=$(cat "$d/bin/${real_cc##*/}" ${cc1:+"$cc1"} | sha256sum | cut -c1-12)
        masked=$(cat "$d/bin/${real_cc##*/}" ${cc1:+"$cc1"} | LC_ALL=C sed -E 's,/nix/store/[0-9a-z]{32}-,/nix/store/*-,g' | sha256sum | cut -c1-12)
        say "  $d: raw $raw, masked $masked"
    done
fi

stop_ecd
say ""
say "logs: $work/runs"
