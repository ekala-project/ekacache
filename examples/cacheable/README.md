# What makes a Rust workspace cacheable

`demo.sh` builds a generated workspace two ways for each of five habits, one that defeats
ekacache and one that doesn't, and reports the build time and how many library crates were
compiled instead of coming from the cache.

```console
$ nix-shell examples/cacheable --run 'examples/cacheable/demo.sh'
$ nix-shell examples/cacheable --run 'examples/cacheable/demo.sh build-id lto'
```

`EC` and `ECD` select the binaries (default: `ec` and `ecd` on `PATH`). `EKACACHE_DEMO_DIR` is the
work directory (default `~/.cache/ekacache-cacheable`), and `EKACACHE_DEMO_SIZE` the number of
generated types per crate (default 300). Crates are downloaded once, before any timing.

## The workspace

Four crates in a chain, `model ← store ← api ← app`, with serde, serde_json, regex, thiserror
and clap (32 library crates in all):

- `model`: 300 structs deriving serde's traits;
- `store`: JSON save and load functions for each struct;
- `api`: a handler for each struct that validates with a regex;
- `app`: the binary, with a clap command line.

`model` and `app` each have a `build-id` feature that reads `BUILD_ID` through a build script, the
way a project bakes in its git hash. `Cargo.lock` pins the dependencies.

## How each side is measured

Each side of each scenario starts with an empty private `ecd`. It builds once through `ec` to
fill the cache, makes its change, then builds from an empty target directory twice: without
`ec`, and with it. Builds use the dev profile with `CARGO_INCREMENTAL=0` unless the scenario
says otherwise. The counts come from `EKACACHE_LOG`.

| Scenario | Defeats the cache | Cacheable |
|---|---|---|
| `build-id` | `BUILD_ID` read in `model`; the next build changes it and `app` | read in `app` |
| `layout` | a change in `model`, at the bottom of the graph | a change in `app` |
| `lto` | `cargo clean` and rebuild, `--release` with ThinLTO | dev profile, no LTO |
| `incremental` | `cargo clean` and rebuild, `CARGO_INCREMENTAL=1` | `CARGO_INCREMENTAL=0` |
| `target-dir` | `cargo clean` and rebuild in another target directory | the same one |

`results.tsv` in the work directory collects every run. `log/*.ec` has one row per compile with
the outcome and, for a miss, the reason.
