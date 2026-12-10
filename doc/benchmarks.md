# Benchmarks

The benchmark suite times every layer a cache hit goes through, so that a change to one layer
can be measured on its own and checked against the whole hit:

```
ec process start ─ HELLO ─ GET m/ ─ validate ─ GET r/… ─ restore     (e2e/, ec/)
                     │        │                   │
                   ecd: accept, parse, store lookup, pread, CRC, socket write   (daemon/)
                                     │
                     index, packs, blocks, checksums, identities   (store/, ids/, crc32c/, chunk/)
         hashing, framing, masking, manifests   (hash/, frame/, mask/, manifest/, wire/)
```

## Running

```console
$ nix-shell --run 'scripts/bench.sh'                          # everything (about 10 minutes)
$ nix-shell --run 'scripts/bench.sh --quick e2e/cc store/get' # a smoke run of two groups
$ nix-shell --run 'scripts/bench.sh --list'                   # the names, nothing run
```

`scripts/bench.sh` builds release `ec` and `ecd` and runs every `benches/` target with
`cargo bench --workspace --bench '*'`. It sets `EC_RUST_ECD` to that `ecd` and
`EKACACHE_TEST_GCC` to `cc` on PATH, unless they are set already. The `e2e/` group runs that
`ec`, which is dynamically linked. To time another one, such as the static `ec` that
`nix-build -A ekacache` installs, set `EC_RUST_EC` to it. A single target can also be run with
cargo directly:

```console
$ nix-shell --run 'cargo bench -p ekacached --bench store -- store/get'
```

The arguments after `--` are:

| Argument | Effect |
|---|---|
| `FILTER…` | run only the benchmarks whose name contains one of these substrings |
| `--quick` | 8 short samples instead of 25, for a smoke run |
| `--list` | print the names and run nothing |
| `--save FILE` | merge the results into a TSV file, replacing rows of the same name |
| `--baseline FILE` | print each result's change against a saved run |

## Comparing a change

```console
$ git stash; scripts/bench.sh --save /tmp/before.tsv store/get daemon/get; git stash pop
$ scripts/bench.sh --baseline /tmp/before.tsv store/get daemon/get
```

Each line reports the median time per iteration, the 10th to 90th percentile range and, for
benchmarks that move bytes, the throughput at the median. With a baseline, the change column
says `faster` or `slower` only when the change is larger than half the wider of the two runs'
p10–p90 spreads (at least 2%). Otherwise it says `~`.

Run on a quiet machine. A parallel build roughly doubles every process-level number, and the
spread column shows it. On a CPU with two kinds of core, pin the run to one kind. The Ryzen AI 9
HX 370 has four Zen 5 cores (CPUs 0–3, with 12–15 as their SMT siblings) and eight Zen 5c cores
at two thirds of the clock. An unpinned run lands on either, so a median can move by 1.5–2×
between runs. `taskset -c 0-3 scripts/bench.sh …` keeps it on the fast cores. The suite does not drop the page cache, so store reads are
page-cache reads, which is the common case for a hit.

## What each group measures

| Group | Target | Measures | Why it matters |
|---|---|---|---|
| `hash/` | `ekacache-core` `core` | BLAKE3-128 from 64 B to 16 MiB, streamed reads, 300 framed fields | ids of build-tree inputs and externs; k1/k2 |
| `frame/` | `core` | zstd level-1 encode and decode, object-like and incompressible | protocol v0/v1 values, the network protocol |
| `mask/` | `core` | `mask_hashes`, `mask_random_names`, `mask_out`, `resolve_all`, `Store::key` | every key argument; content-mode depfile replay |
| `manifest/` | `core` | depfile parsing; building, validating and parsing manifests of 300 store paths or 50 tree files | the validate step of every hit |
| `wire/` | `core` | request-line parsing | per request in ecd |
| `store/` | `ekacached` `store` | `Store::get` and read by size (inline up to 2047 B, block recipes above), miss, `contains` (inline and recipes), `put` with fresh and duplicate content, GET under a concurrent writer, restart load of 200k keys, rotation and the worst GET overlapping it | ecd's side of every hit |
| `ids/` | `store` | `Identities::of` for 100 files: cold, memoised, and memoised under trusted roots (Q-ID-7) | content-mode IDS |
| `crc32c/`, `chunk/` | `store` | record checksums; content-defined block cutting | every record read; every large PUT |
| `framing/` | `store` | `frame_value` and `decode_body` | the central server's GET and PUT |
| `delta/` | `store` | zstd deltas ([implementation/17](../implementation/17-delta-compression.md)): encode at levels 1 and 3, decode, and decode after decoding a base stored whole, next to a whole value at zstd-1 and blocks (cut, hash, compress; read and join), on synthetic version bumps of 64 KiB to 16 MiB. `EKACACHE_BENCH_DELTA=<target>:<base>` adds a real pair as `real`. Prints each form's stored size to stderr | the delta-compression proposal; nothing in ecd uses deltas yet |
| `daemon/` | `ekacached` `daemon` | a real `ecd` on a socket: connect and HELLO, GET by size, miss, HAS, 64 pipelined GETs, PUT by size, IDS cold and memoised, 4 and 16 concurrent connections | the round trips of a hit |
| `ec/` | `ekacache` `ec` | `Client::get` from a fake daemon (4 KiB to 64 MiB), rustc `pack_files`/`unpack_files` of 28 MiB, cc `parse_invocation`, `request_key`, `key_environment` | ec's side of a hit |
| `e2e/` | `ec` | whole processes against a real ecd: spawning `true` (the floor), `ec --help`, cc hits (trivial, 300 headers, content mode), a cc miss with and without ec, rustc hits (a 1.6 MiB rlib, and a crate with an `--extern`) | what a build sees |

Each `e2e/` hit benchmark first runs once with `EKACACHE_LOG` and fails if the run was not
`cached`, so a setup mistake cannot quietly time a miss. The `e2e/` group skips, with a
message, when there is no `ecd`, C compiler or `rustc`.

## Adding a benchmark

The harness is `ekacache_testkit::bench` (no dependencies, so nothing enters the lock):

```rust
let mut b = Bench::from_args();
if b.wants_group("store/") {               // skip expensive setup when filtered out
    let s = …;
    b.run("store/get/4K", 4096, || get(&s));          // bytes per call, for throughput
    b.run_with_setup("store/put/4K", 4096, || fresh_value(), |v| put(&s, v));
    b.record("store/rotate/seal", 0, samples_ns);     // timed some other way
}
b.finish();
```

Name benchmarks `group/operation/case`. Inputs come from `random_bytes` (incompressible) and
`object_like_bytes` (compresses about like object code), both deterministic. A new
`benches/*.rs` file needs a `[[bench]] name = … harness = false` entry in its crate's
`Cargo.toml`.
