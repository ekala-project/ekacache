#!/usr/bin/env bash
# What makes a Rust workspace cacheable: each scenario builds a generated workspace two ways, one
# that defeats ekacache and one that doesn't, and reports the time and the crates compiled.
#
#   build-id     a build ID (think git hash) read in a library crate vs in the binary crate
#   layout       a change in the crate at the bottom of the graph vs in the binary crate
#   lto          rebuild after `cargo clean` with ThinLTO (release) vs without (dev)
#   incremental  rebuild after `cargo clean` with incremental compilation on vs off
#   target-dir   rebuild after `cargo clean` in the same target directory vs in another one
#
# The workspace (crates/model <- store <- api <- app, plus serde, regex, thiserror and clap) is
# generated under the work directory; Cargo.lock next to this script pins the dependencies. Each
# side of each scenario starts with an empty private ecd, seeds it with one build, makes its
# change, then times a build from an empty target directory without ec and with it.
#
#   nix-shell examples/cacheable --run 'examples/cacheable/demo.sh'              # all five
#   nix-shell examples/cacheable --run 'examples/cacheable/demo.sh build-id lto'
#
# EC and ECD select the binaries (default: ec and ecd on PATH). EKACACHE_DEMO_DIR is the work
# directory (default ~/.cache/ekacache-cacheable). Crates are downloaded once, before any timing.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
work=${EKACACHE_DEMO_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/ekacache-cacheable}
scenarios=${*:-build-id layout lto incremental target-dir}
EC=${EC:-$(command -v ec || true)}
ECD=${ECD:-$(command -v ecd || true)}
[ -x "$EC" ] && [ -x "$ECD" ] || { echo "set EC and ECD to the ec and ecd binaries" >&2; exit 1; }
N=${EKACACHE_DEMO_SIZE:-300} # generated types per crate

say() { printf '\033[1m==> %s\033[0m\n' "$*" >&2; }
now() { perl -MTime::HiRes=time -e 'printf "%.1f", time'; }

mkdir -p "$work/log"
ws=$work/ws
ln -sf "$EC" "$work/rustcwrap"
export EKACACHE_SOCK=$work/sock CARGO_INCREMENTAL=0 BUILD_ID=1

# --- the workspace
gen() {
    rm -rf "$ws"
    mkdir -p "$ws"/crates/{model,store,api,app}/src
    cat >"$ws/Cargo.toml" <<'EOF'
[workspace]
resolver = "2"
members = ["crates/*"]

[workspace.dependencies]
serde = { version = "1", features = ["derive"] }
serde_json = "1"
regex = "1"
thiserror = "2"
clap = { version = "4", features = ["derive"] }

[profile.release]
lto = "thin"
EOF
    # model and app can each read BUILD_ID, behind their `build-id` feature
    for c in model app; do
        cat >"$ws/crates/$c/build.rs" <<'EOF'
fn main() {
    println!("cargo:rerun-if-env-changed=BUILD_ID");
    if std::env::var_os("CARGO_FEATURE_BUILD_ID").is_some() {
        println!("cargo:rustc-env=BUILD_ID={}", std::env::var("BUILD_ID").unwrap_or_default());
    }
}
EOF
    done
    cat >"$ws/crates/model/Cargo.toml" <<'EOF'
[package]
name = "model"
version = "0.1.0"
edition = "2021"

[features]
build-id = []

[dependencies]
serde.workspace = true
serde_json.workspace = true
thiserror.workspace = true
EOF
    {
        echo 'use serde::{Deserialize, Serialize};'
        echo '#[cfg(feature = "build-id")] pub const BUILD_ID: &str = env!("BUILD_ID");'
        echo '#[cfg(not(feature = "build-id"))] pub const BUILD_ID: &str = "";'
        echo '#[derive(Debug, thiserror::Error)]'
        echo 'pub enum Error { #[error("bad item {0}")] Bad(u64), #[error(transparent)] Json(#[from] serde_json::Error) }'
        for i in $(seq 0 $((N - 1))); do
            echo "#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]"
            echo "pub struct Item$i { pub id: u64, pub name: String, pub tags: Vec<String>, pub price: f64, pub parent: Option<u64>, pub note: Option<String> }"
        done
        echo 'pub fn edit_marker() -> u64 { 0 }'
    } >"$ws/crates/model/src/lib.rs"

    printf '[package]\nname = "store"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\nmodel = { path = "../model" }\nserde_json.workspace = true\n' \
        >"$ws/crates/store/Cargo.toml"
    {
        echo 'use model::*;'
        for i in $(seq 0 $((N - 1))); do
            echo "pub fn save_$i(x: &Item$i) -> Result<String, Error> { Ok(serde_json::to_string(x)?) }"
            echo "pub fn load_$i(s: &str) -> Result<Item$i, Error> { Ok(serde_json::from_str(s)?) }"
        done
    } >"$ws/crates/store/src/lib.rs"

    printf '[package]\nname = "api"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\nmodel = { path = "../model" }\nstore = { path = "../store" }\nregex.workspace = true\n' \
        >"$ws/crates/api/Cargo.toml"
    {
        echo 'use std::sync::LazyLock;'
        echo 'static NAME: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[a-z][a-z0-9-]*$").unwrap());'
        for i in $(seq 0 $((N - 1))); do
            echo "pub fn handle_$i(s: &str) -> Result<String, model::Error> { let x = store::load_$i(s)?; if !NAME.is_match(&x.name) { return Err(model::Error::Bad(x.id)); } store::save_$i(&x) }"
        done
    } >"$ws/crates/api/src/lib.rs"

    cat >"$ws/crates/app/Cargo.toml" <<'EOF'
[package]
name = "app"
version = "0.1.0"
edition = "2021"

[features]
build-id = []

[dependencies]
model = { path = "../model" }
api = { path = "../api" }
clap.workspace = true
EOF
    cat >"$ws/crates/app/src/main.rs" <<'EOF'
use clap::Parser;
#[cfg(feature = "build-id")] const BUILD_ID: &str = env!("BUILD_ID");
#[cfg(not(feature = "build-id"))] const BUILD_ID: &str = model::BUILD_ID;
#[derive(Parser)]
struct Args { input: String }
fn edit_marker() -> u64 { 0 }
fn main() {
    let a = Args::parse();
    println!("{} {} {:?}", BUILD_ID, edit_marker(), api::handle_0(&a.input));
}
EOF
    if [ -f "$here/Cargo.lock" ]; then
        cp "$here/Cargo.lock" "$ws/Cargo.lock"
    else
        (cd "$ws" && cargo generate-lockfile -q) && cp "$ws/Cargo.lock" "$here/Cargo.lock"
    fi
}

# a source change: crates/<crate>'s edit_marker returns something new
edit() {
    local f=$ws/crates/$1/src/lib.rs
    [ "$1" = app ] && f=$ws/crates/app/src/main.rs
    perl -pi -e 's/fn edit_marker\(\) -> u64 \{ \d+ \}/"fn edit_marker() -> u64 { ".time()." }"/e' "$f"
}

# --- a private ecd, emptied for each side of each scenario
ecd_pid=
fresh_cache() {
    [ -n "$ecd_pid" ] && { kill "$ecd_pid" 2>/dev/null || true; wait "$ecd_pid" 2>/dev/null || true; }
    rm -rf "$work/xdg" "$EKACACHE_SOCK"
    mkdir -p "$work/xdg"
    XDG_CACHE_HOME=$work/xdg "$ECD" "$EKACACHE_SOCK" >>"$work/ecd.log" 2>&1 &
    ecd_pid=$!
    for _ in $(seq 100); do [ -S "$EKACACHE_SOCK" ] && return; sleep 0.1; done
    echo "ecd did not start; see $work/ecd.log" >&2; exit 1
}
trap '[ -n "$ecd_pid" ] && kill "$ecd_pid" 2>/dev/null' EXIT

# build <label> <plain|ec> <target dir> [cargo args…]: prints the seconds taken
build() {
    local label=$1 mode=$2 target=$3 t0 t1
    shift 3
    rm -f "$work/log/$label.ec"
    t0=$(now)
    if [ "$mode" = ec ]; then
        (cd "$ws" && EKACACHE_LOG=$work/log/$label.ec RUSTC_WRAPPER=$work/rustcwrap \
            CARGO_TARGET_DIR=$target cargo build --offline --locked "$@") >"$work/log/$label.out" 2>&1
    else
        (cd "$ws" && unset EKACACHE_SOCK && CARGO_TARGET_DIR=$target \
            cargo build --offline --locked "$@") >"$work/log/$label.out" 2>&1
    fi || { echo "build $label failed; see $work/log/$label.out" >&2; exit 1; }
    t1=$(now)
    perl -e "printf '%.1f', $t1 - $t0"
}
# crates compiled and cacheable crates in total, from an ec build's log
counts() { awk -F'\t' '$2=="compiled"{m++} $2=="cached"||$2=="compiled"{n++} END{printf "%d of %d", m, n}' "$work/log/$1.ec"; }

row() { printf '%s\t%s\t%s\t%s\t%s\n' "$@" | tee -a "$work/results.tsv"; }

# one side of a scenario: seed, change, then time plain and ec from an empty target directory
#   side <scenario> <side> <setup cmd> <change cmd> <ec target> [cargo args…]
side() {
    local s=$1 name=$2 setup=$3 change=$4 target=$5 p k
    shift 5
    say "$s: $name"
    fresh_cache
    gen
    eval "$setup"
    rm -rf "$work/t"; build "$s-$name-seed" ec "$work/t" "$@" >/dev/null
    eval "$change"
    rm -rf "$work/t-plain"; p=$(build "$s-$name-plain" plain "$work/t-plain" "$@")
    rm -rf "$work/t" "$work/t2"; k=$(build "$s-$name-ec" ec "$target" "$@")
    row "$s" "$name" "$p" "$k" "$(counts "$s-$name-ec")"
}

say "fetching crates"
gen
(cd "$ws" && cargo fetch --locked -q)
[ -f "$work/results.tsv" ] || printf 'scenario\tside\tplain_s\tec_s\tcompiled\n' >"$work/results.tsv"
printf 'scenario\tside\tplain_s\tec_s\tcompiled\n'

for s in $scenarios; do
    case $s in
    build-id)
        side build-id in-library 'export BUILD_ID=1' 'edit app; export BUILD_ID=2' "$work/t" --features model/build-id
        side build-id in-binary 'export BUILD_ID=1' 'edit app; export BUILD_ID=2' "$work/t" --features app/build-id
        export BUILD_ID=1
        ;;
    layout)
        side layout change-in-model : 'edit model' "$work/t"
        side layout change-in-app : 'edit app' "$work/t"
        ;;
    lto)
        side lto thin-lto : : "$work/t" --release
        side lto no-lto : : "$work/t"
        ;;
    incremental)
        side incremental on 'export CARGO_INCREMENTAL=1' : "$work/t"
        side incremental off 'export CARGO_INCREMENTAL=0' : "$work/t"
        export CARGO_INCREMENTAL=0
        ;;
    target-dir)
        side target-dir other-dir : : "$work/t2"
        side target-dir same-dir : : "$work/t"
        ;;
    *) echo "unknown scenario: $s" >&2; exit 2 ;;
    esac
done
echo "results: $work/results.tsv; logs: $work/log (*.ec: one EKACACHE_LOG row per compile)"
