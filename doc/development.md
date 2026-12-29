# Development

## Environment

Use `nix-shell` ([`shell.nix`](../shell.nix)). It provides the pinned rustc (MSRV, see
`rust-toolchain.toml`), clippy, rustfmt and zstd, plus go and the testing tools (cargo-deny,
cargo-fuzz, hyperfine, strace). `EKACACHE_STORE_DIR` is read at
**build time** (default `/nix/store`), because keys and the default socket path derive from it.

```console
$ nix-shell --run 'cargo build'
$ nix-build -A ekacache          # bin/ec, libexec/ekacache/<mode> symlinks
$ nix-build -A ekacached         # bin/ecd
$ nix-build -A tests.nixos       # NixOS VM test of nixos/module.nix (Linux with KVM)
```

## Before committing

```console
$ nix-shell --run 'cargo fmt --all'
$ nix-shell --run 'cargo clippy --workspace --all-targets -- -D warnings'   # pedantic, see Cargo.toml [lints]
$ nix-shell --run scripts/check-macos.sh    # if you touched anything cfg-dependent
$ nix-shell --run 'cargo test --workspace'
```

## Test layers

The full description is in [12-testing.md](../implementation/12-testing.md).

| Layer | What | Where |
|---|---|---|
| L1 vectors | test vectors from the behaviour docs | `tests/vectors/*.toml`, `scripts/check-vectors.sh` |
| L2 ported tests | the C++/Go unit tests of jig and jigd, ported (the originals went with `legacy/`, last at `86ea083`) | `legacy_port.rs`, `legacy_store.rs`, `serve.rs`, `identity.rs` |
| L4 Quint MBT | replay ITF traces from `spec/` against the code | `*_itf.rs`, `nix_store_quint.rs`, `gocache_mbt.rs`, `scripts/gen-itf.sh` |
| L5 fuzzing | 12 targets, no panics and oracle checks | `fuzz/`, `scripts/fuzz.sh` |
| perf | every layer of a hit, from hashing and the store to whole ec processes ([benchmarks.md](benchmarks.md)) | `benches/` in each crate, `scripts/bench.sh` |
| remote | in-process central servers and upstreams with rcgen certificates | `crates/ekacached/tests/remote.rs`, `upstream.rs`, `daemon.rs` |
| remote model | `spec/remote.qnt` invariants by simulation (no replay) | the `quint` CI job |
| load | N TLS clients pipelining PUT/GET at a release `ecd`; throughput and peak RSS | `crates/ekacached/examples/load.rs` |
| NixOS VM | `services.ekacache` under systemd: central + two build hosts, sandbox socket, reload, drain | `nixos/test.nix` |

A plain `cargo test` covers L1, L2, unit tests and fake-daemon transcripts. Tests that need
real binaries **skip and print a message** unless these are set:

| Variable | Points at |
|---|---|
| `EC_RUST_ECD` | `target/debug/ecd`; build it first with `cargo build -p ekacached` |
| `EC_RUST_EC` | `ec`, for the fuzz scripts |
| `EKACACHE_TEST_GCC`, `EKACACHE_TEST_CLANG` | real compilers for the cc-mode end-to-end tests |

The full matrix:

```console
$ nix-shell --run 'cargo build -p ekacached && EC_RUST_ECD=$PWD/target/debug/ecd \
    EKACACHE_TEST_GCC=… EKACACHE_TEST_CLANG=… \
    cargo test --workspace --no-fail-fast'
```

The load test is run by hand, against a release build (results are recorded in
[STATUS.md](../implementation/STATUS.md)):

```console
$ nix-shell --run 'cargo build --release -p ekacached && \
    cargo run --release -p ekacached --example load -- target/release/ecd 64 10 4096 32'
```

To measure how much of a store is duplicate values (the question behind content addressing),
point the `dups` example at every directory of one store: a local store's tiers, or a central
`store.dir` and its `cold_dir`. It only reads, so it is safe on a live store.

```console
$ nix-shell --run 'cargo run --release -p ekacached --example dups -- \
    [--decoded] [--top 10] ~/.cache/ekacache/packs'
```

It reports live versus superseded bytes, the bytes a store keeping one copy of each value
would save (overall, within each central namespace, by key class and by value size), and the
most duplicated values with some of their keys. `--decoded` also compares values after zstd
decoding. `--blocks[=1,2,4,8,16,32]` simulates a content-addressed block store over the decoded
values at those average block sizes (KiB), with and without per-block zstd, and compares it with
the store today ([implementation/15](../implementation/15-block-store.md)). The logic is
`ekacached::store::survey` and `store::chunk`, tested in `tests/survey.rs`.

Three harnesses measure on real builds, outside Nix's sandbox; each script's header lists its
knobs. `scripts/cc-harness.sh` measures ec's C/C++ hit rate on nixpkgs packages, with ec under
the cc-wrapper and a private ecd: a warm rebuild, a dependency rebuilt with a new hash or
renamed, a variant in between, and the local compilers compared. `scripts/store-harness.sh` fills a private ecd through `rustcwrap` with cargo
builds across a version bump, with a crash and a reopen, then prints STATS and the `dups`
report ([implementation/15](../implementation/15-block-store.md)). `scripts/delta-harness.sh`
builds nixpkgs packages at two versions with gcc or clang and replays their objects through
the delta store policies ([implementation/17](../implementation/17-delta-compression.md)
§C0 results).

ITF traces are generated rather than committed (`tests/itf/*/` is ignored). Run
`scripts/gen-itf.sh` before the replay tests, or they pass with a "no traces" message.

## CI

[`.github/workflows/ci.yml`](../.github/workflows/ci.yml) runs these jobs:

- **check:** fmt, clippy, cargo-deny, `check-vectors` and `check-macos`.
- **test:** x86_64 and aarch64.
- **i686:** the package built and tested for i686-linux (32-bit `time_t` and `usize`).
- **quint:** the model tests, invariants and trace replay.
- **e2e:** both architectures, with ecd and real compilers (GCC 15, clang 20).
- **macOS:** macos-15 and macos-15-intel, the workspace tests with ecd.
- **nixos:** the NixOS VM test (`nix-build -A tests.nixos`).
- **nightly:** bench and fuzz.

To read a failed job's log:

```console
$ gh run view <run> --json jobs --jq '.jobs[]|"\(.databaseId) \(.name) \(.conclusion)"'
$ gh api repos/<owner>/<repo>/actions/jobs/<job-id>/logs
```

## The user docs book

[`book/`](../book/) is the user-facing documentation (mdBook). The `book` workflow builds it on
pull requests and publishes it to GitHub Pages from `main`. To preview it:

```console
$ nix-shell -p mdbook --run 'mdbook serve book'    # http://localhost:3000
```

Update the book when a change is visible to users: messages, exit codes, environment
variables, what is cached, or the setup steps.

## Debugging tips

- `EKACACHE_LOG=<file>` makes ec log one line per decision (`compiled`, `cached`, `linked`,
  `query`, …). Many tests assert on these lines.
- A test that hangs usually has a daemon that never exits. The ecd test helper
  (`crates/ekacached/tests/common`) kills a child after 60 s and names it.
- macOS differs from Linux in errno values, strerror text, `sun_path` length (104 bytes rather
  than 108), SIGPIPE versus EPIPE, the lack of abstract sockets, Mach-O sections, and APFS
  refusing non-UTF-8 names. Write tests with `cfg!` branches that cite the behaviour doc.
