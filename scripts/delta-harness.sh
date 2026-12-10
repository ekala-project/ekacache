#!/usr/bin/env bash
# delta-harness: how much a zstd delta against the same family's earlier output would save on
# real nixpkgs package builds (implementation/17-delta-compression.md, phase C0).
#
# Each build runs a package's phases up to buildPhase in a `nix-shell --pure` of its
# derivation, with a copy of nixpkgs' cc-wrapper that logs every compile of buildPhase (the
# working directory, $NIX_BUILD_TOP, $pname and the argv it passes to the compiler) and then
# runs the compiler as usual; no ec or ecd is involved. Every build unpacks into the same
# directory, which is also $NIX_BUILD_TOP, as /build is in the sandbox. The objects the build
# leaves are kept. Then:
#
#   bump       each package at an earlier release, then at the nixpkgs one
#   toolchain  each package with gcc 13, then with the default gcc (gcc only)
#
# For each scenario the builds are replayed in order through the store policies of the
# `ekacached` example `delta sim` (zstd-1, B2 blocks, A, B), with families from the `ekacache`
# example `families`: with the families as proposed, then (the total only) with the output
# path added to the family, and with paths as spelled. With
# HARNESS_DECOMPRESS_DEBUG=1 it replays them again with the objects' compressed debug sections
# decompressed (`objcopy --decompress-debug-sections`), which is what phase C4 would store.
#
# Run from the repository inside nix-shell (cargo); the builds use the system's <nixpkgs>:
#
#   nix-shell --run 'scripts/delta-harness.sh'               # bump and toolchain
#   HARNESS_CC=clang nix-shell --run 'scripts/delta-harness.sh bump'
#
# Knobs: HARNESS_WORK (a directory to keep; default a fresh temp dir), HARNESS_PKGS (default
# every package below), HARNESS_CC=gcc|clang (default gcc; clang uses clangStdenv).
# The tables are in $HARNESS_WORK/summary.md; a build that fails keeps the objects it compiled.
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
work=${HARNESS_WORK:-$(mktemp -d "${TMPDIR:-/tmp}/delta-harness.XXXXXX")}
cc=${HARNESS_CC:-gcc}
scenarios=${*:-bump toolchain}
mkdir -p "$work/runs"
summary=$work/summary.md
: >"$summary"
say() { printf '%s\n' "$*" | tee -a "$summary"; }

# package  earlier version  fetcher  url  sha256  extra attributes for the earlier release
# Each earlier release builds with the nixpkgs derivation, its source overridden.
releases=$(
    cat <<'EOF'
libpng|1.6.55|fetchurl|https://downloads.sourceforge.net/libpng/libpng-1.6.55.tar.xz|0bg8p1c84ab275y4bga4mxrdq0q65r5hs1w25apdayl3chl749fr|
curl|8.18.0|fetchurl|https://curl.se/download/curl-8.18.0.tar.xz|0ihrm74y401is67zdr1lgkanm94qqzj1xqb5jca21akldqb7kps0|
sqlite|3.50.3|fetchurl|https://sqlite.org/2025/sqlite-autoconf-3500300.tar.gz|0cvjpbfj7ivvx7ksmx6qmkkg0asq1szx4zrib7dllamwzz6rcm7c|
zstd|1.5.6|fetchzip|https://github.com/facebook/zstd/archive/v1.5.6.tar.gz|1mshnj817iqf3qwwhhh6vjivskc2vkc9wwkq9z61hm1a2kd7vix9|patches = [];
re2|2025-08-05|fetchzip|https://github.com/google/re2/archive/2025-08-05.tar.gz|0126nzlsm0y2rb3zs3c3vjcczsjqb0z38332zni1dal9prlz33s3|
yaml-cpp|0.7.0|fetchzip|https://github.com/jbeder/yaml-cpp/archive/yaml-cpp-0.7.0.tar.gz|1nb8mwkj8ksr6abw1iv3i03fnlfqc1ixbm2gjlv4g7wzr1qmdlfs|patches = []; cmakeFlags = (o.cmakeFlags or []) ++ [ "-DCMAKE_POLICY_VERSION_MINIMUM=3.5" ];
fmt|12.0.0|fetchzip|https://github.com/fmtlib/fmt/archive/12.0.0.tar.gz|1a4p4016nac7x9a4z83l3fgxa2x20s04rd721ffvc79mwlhyd401|
EOF
)
pkgs=${HARNESS_PKGS:-$(printf '%s\n' "$releases" | cut -d'|' -f1 | paste -sd' ')}
toolchain_pkgs=${HARNESS_TOOLCHAIN_PKGS:-libpng curl re2}

case $cc in
gcc) stdenv=stdenv ;;
clang) stdenv=clangStdenv ;;
*)
    echo "HARNESS_CC must be gcc or clang" >&2
    exit 2
    ;;
esac

(cd "$repo" && cargo build -q --release --locked -p ekacache --example families -p ekacached --example delta)
families=$repo/target/release/examples/families
delta=$repo/target/release/examples/delta

# --- a cc-wrapper that logs its compiles ------------------------------------------------
# The log block goes just before the wrapper's response-file branch, where the final argv is
# extraBefore + params + extraAfter. A record is NUL-terminated fields: $PWD, $NIX_BUILD_TOP,
# $pname, the argument count, the arguments. Each compile writes its record to a file of its
# own, named by the time it started: printf writes a long record in several pieces, so parallel
# compiles appending to one file would interleave them. build() joins them in time order.
logblock='if [ -n "${HARNESS_ARGLOG:-}" ]; then
  __h=(${extraBefore+"${extraBefore[@]}"} ${params+"${params[@]}"} ${extraAfter+"${extraAfter[@]}"})
  printf "%s\0" "$PWD" "${NIX_BUILD_TOP:-}" "${pname:-}" "${#__h[@]}" ${__h+"${__h[@]}"} >"$HARNESS_ARGLOG/${EPOCHREALTIME/[.,]/}-$$"
fi'
wrapper_for() { # stdenv attribute -> directory of logging wrapper scripts
    local std=$1 dir=$work/ccw-$1 wrapper f b t
    if [ -d "$dir" ]; then
        echo "$dir"
        return
    fi
    wrapper=$(nix-build --no-out-link '<nixpkgs>' -A "$std.cc")
    mkdir -p "$dir"
    for f in "$wrapper"/bin/*; do
        b=${f##*/}
        if [ -L "$f" ]; then
            t=$(readlink "$f")
            case $t in */*) ;; *) ln -s "$t" "$dir/$b" ;; esac
            continue
        fi
        grep -q '^ *exec /nix/store/[^ ]*/bin/[^ ]* \\$' "$f" || continue
        # through the environment: awk -v would turn the block's \0 into a NUL byte
        block=$logblock awk '/^if \(\( "\$\{NIX_CC_USE_RESPONSE_FILE:-[01]\}" >= 1 \)\); then/ { print ENVIRON["block"] } { print }' "$f" >"$dir/$b"
        chmod +x "$dir/$b"
        grep -q HARNESS_ARGLOG "$dir/$b" || {
            echo "no place for the log block in $f" >&2
            exit 1
        }
    done
    echo "$dir"
}

cat >"$work/drive.sh" <<'EOF'
set -e
export PATH=$HARNESS_CCW:$PATH
rm -rf "$HARNESS_BUILD"
mkdir -p "$HARNESS_BUILD"
cd "$HARNESS_BUILD"
export NIX_BUILD_TOP=$HARNESS_BUILD TMPDIR=$HARNESS_BUILD/.tmp
mkdir -p "$TMPDIR"
for curPhase in ${prePhases[*]:-} unpackPhase patchPhase ${preConfigurePhases[*]:-} configurePhase ${preBuildPhases[*]:-} buildPhase; do
    case $curPhase in
    buildPhase) export HARNESS_ARGLOG=$HARNESS_OUT/argv.d ;;
    *) unset HARNESS_ARGLOG ;;
    esac
    runPhase "$curPhase" >>"$HARNESS_OUT/phases.log" 2>&1
done
EOF

build() { # name nix-expression stdenv-attribute
    local name=$1 expr=$2 out=$work/runs/$1 ccw
    ccw=$(wrapper_for "$3")
    rm -rf "$out"
    mkdir -p "$out/objs"
    mkdir -p "$out/argv.d"
    if ! HARNESS_CCW=$ccw HARNESS_OUT=$out HARNESS_BUILD=$work/build nix-shell --pure -E "$expr" \
        --keep HARNESS_CCW --keep HARNESS_OUT --keep HARNESS_BUILD \
        --run "source $work/drive.sh" >"$out/nix-shell.log" 2>&1; then
        echo "$name: the build failed; keeping the objects compiled so far ($out/phases.log)" >&2
    fi
    # the records in the order the compiles started (the names are equal-length microseconds)
    find "$out/argv.d" -type f -printf '%f\n' | sort | sed "s|^|$out/argv.d/|" | xargs -r cat >"$out/argv"
    rm -rf "$out/argv.d"
    (cd "$work/build" && find . -path ./.tmp -prune -o -name '*.o' -type f -exec cp --parents {} "$out/objs" \;)
    echo "$name: $(find "$out/objs" -name '*.o' | wc -l) objects, $(du -sh "$out/objs" | cut -f1)" >&2
}

earlier() { # package stdenv-attribute -> expression of the earlier release
    local line
    line=$(printf '%s\n' "$releases" | grep "^$1|")
    IFS='|' read -r p v fetch url hash extra <<<"$line"
    echo "with import <nixpkgs> {}; ($p.override { stdenv = $2; }).overrideAttrs (o: { version = \"$v\"; src = $fetch { url = \"$url\"; sha256 = \"$hash\"; }; $extra })"
}
current() { echo "with import <nixpkgs> {}; $1.override { stdenv = $2; }"; }

decompressed() { # run name -> a copy of the run with debug sections decompressed
    local src=$work/runs/$1 dst=$work/runs/$1-dz
    rm -rf "$dst"
    cp -r "$src" "$dst"
    find "$dst/objs" -name '*.o' -type f -exec objcopy --decompress-debug-sections {} \;
}

replay() { # title run...
    local title=$1
    shift
    say ""
    say "### $title"
    say ""
    "$families" "${@/#/$work/runs/}" 2>>"$work/families.log" | "$delta" sim | tee -a "$summary"
    say ""
    say "With the output in the family:"
    say ""
    "$families" --with-output "${@/#/$work/runs/}" 2>/dev/null | "$delta" sim | tail -1 | tee -a "$summary"
    say ""
    say "With paths as spelled:"
    say ""
    "$families" --spelled "${@/#/$work/runs/}" 2>/dev/null | "$delta" sim | tail -1 | tee -a "$summary"
    if [ "${HARNESS_DECOMPRESS_DEBUG:-}" = 1 ]; then
        local r dz=()
        for r in "$@"; do
            decompressed "$r"
            dz+=("$r-dz")
        done
        say ""
        say "With debug sections decompressed:"
        say ""
        "$families" "${dz[@]/#/$work/runs/}" 2>/dev/null | "$delta" sim | tee -a "$summary"
    fi
}

say "# delta-harness: $cc, $(date -u +%Y-%m-%d)"
for s in $scenarios; do
    case $s in
    bump)
        runs=()
        for p in $pkgs; do
            build "$p-old" "$(earlier "$p" "$stdenv")" "$stdenv"
            build "$p-new" "$(current "$p" "$stdenv")" "$stdenv"
            runs+=("$p-old" "$p-new")
        done
        replay "bump ($cc)" "${runs[@]}"
        ;;
    toolchain)
        if [ "$cc" != gcc ]; then
            echo "toolchain: gcc only, skipped" >&2
            continue
        fi
        runs=()
        for p in $toolchain_pkgs; do
            build "$p-gcc13" "$(current "$p" gcc13Stdenv)" gcc13Stdenv
            [ -d "$work/runs/$p-new" ] || build "$p-new" "$(current "$p" stdenv)" stdenv
            runs+=("$p-gcc13" "$p-new")
        done
        replay "toolchain (gcc 13, then gcc)" "${runs[@]}"
        ;;
    *)
        echo "unknown scenario $s" >&2
        exit 2
        ;;
    esac
done
echo "summary: $summary" >&2
