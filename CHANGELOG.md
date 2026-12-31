# Changelog

## Unreleased

### New

- Time saved. Every compile that `ec` stores also stores what it cost: the compiler's CPU
  time, its subprocesses included, and its wall-clock time (a new `t/<k2>` entry). On a hit,
  `ecd` adds that cost to the tool's total. `ec stats` prints a `saved … CPU, … wall over
  <n> timed hits` line for C/C++ and Rust. The `STATS` line ends with six more fields
  (`cc_`/`rustc_` `timed`, `saved_cpu_us`, `saved_wall_us`), and `/metrics` gains
  `ekacache_local_timed_hits_total`, `ekacache_local_saved_cpu_seconds_total` and
  `ekacache_local_saved_wall_seconds_total`, labelled by `tool`. Entries stored before this
  release have no cost, so their hits count but save nothing. Keys are unchanged. Each store
  adds one small entry, and each hit makes one more lookup.

### Changed

- `ekacache_local_unread_hits_total{namespace,tool}` counts trusted misses that a namespace the
  socket does not read would have answered.
- Rust: `ec` remembers each `--extern` file's identity in `$TMPDIR/.ekacache-ids-<uid>` and
  hashes it again only when the file changes. `EKACACHE_ID_CACHE=0` turns this off.
- `ec slot` and C/C++ mode print `ec: cannot execute …` or `ec: fork failed` when they cannot
  run the program, instead of exiting 127 silently.
- `ec cache` prints its usage and exits 2 on a wrong argument count or an unknown verb; a
  mistyped verb no longer acts as `get`.
- `ec cache put-dir` exits 1 with `ec: put-dir <key>: cannot read …` when the tree cannot be
  read, instead of aborting.
- `ec cache get-dir` refuses a listing with absolute, `..` or symlink-crossing paths before
  writing anything (`ec: get-dir <key>: unsafe path in listing: …`, exit 1).
- `STATS` `puts` (and `ekacache_local_puts_total`) counts only PUTs answered `OK`, not refused
  ones.
- `ecd` sends the replies to pipelined requests together, in fewer writes.
- `ecd` sends a hit's `OK <len>` header and the first part of its value in one write.
- Network protocol version 2 sends values raw (no zstd framing); older builders and servers keep
  version 1.
- Unix sockets: at most `local.max_connections` (8192) connections, an idle timeout (1 h, never
  while a slot is held) and an I/O timeout (60 s).
- The store: pack ids above 999 999 load, stray files in the pack directory are left alone,
  one unreadable pack no longer stops `ecd` from starting, and sealing or evicting a pack no
  longer makes lookups wait.

## 0.3.0 (2026-12-27)

Upgrading from 0.2.0: rustc entries miss once (`rs-schema=10`), as do cc entries written
outside `/build`. Stores need no migration.

### New

- `ec stats` shows `ecd`'s lookups, slots and store use, from the admin endpoint when
  `admin_listen` is set, and otherwise from the socket. Per tool (C/C++, Rust, Go), it shows how
  many compiles asked the cache, how many hit, and why the rest missed (`new-key`,
  `inputs-changed`, `object-gone`). The raw lookup rate underrates the hit rate, because one
  compile makes several lookups. `ecd` counts these queries for every build on the machine.
  The counts are the twelve `<tool>_<outcome>` fields at the end of the `STATS` line, and
  `ekacache_local_queries_total{tool,outcome}` in `/metrics`.
- Trusted and untrusted builds on one machine. The config's `local` section gives the local
  `ecd` more Unix sockets. Each socket has the namespaces it reads and at most one that it
  writes. Local namespaces can have their own budgets. A socket with no write namespace
  answers PUTs `OK` and drops them. Only `main`, the usual store, is uploaded upstream. The
  NixOS module's `trust` options map an untrusted socket into every build. They also install
  a `pre-build-hook` that gives a trusted user's command the trusted socket. See the book's
  "Trusted and untrusted builds". Without `local`, nothing changes.
- NixOS module: it applies the new `overlay.nix`, so `pkgs.ekacache` and `pkgs.ekacached`
  exist wherever the module is imported. `package` defaults to `pkgs.ekacached`.

### More hits

- rustc and cc keys no longer depend on the build directory. `--extern` is keyed by crate name
  and content, and a `NIX_BUILD_TOP` other than `/build` is keyed as `/build`. Crates and C
  compiles in different Nix build directories (macOS, unsandboxed builds) now share entries.
  A cc `-D`/`-U` define keeps the build directory in the key, because the program may read it
  at run time. `ec` does not detect a Rust crate that keeps a build path from `env!` as a
  run-time value. Outside a Linux sandbox, a hit from another build directory gives that crate
  the other build's directory.
- Crates that use a proc-macro directly (`serde` with `derive`, `tokio` with `macros`, …) now
  hit across derivations.
  - Linux: the proc-macro's `.so` names the package's `$out/lib` in its run path, which gave
    those crates a new key in every derivation. `ec` now identifies the `.so` without the
    `$out` entries.
  - macOS: the dylib is identified without its install name, UUID and signature.
- cc mode no longer stores the links rustc makes through `cc`. Each one had a random directory
  name, so it was a miss that could never hit again.

### Faster builds

- On a rustc miss, `ec` passes rustc's messages through while rustc runs, instead of after it
  exits. cargo starts a crate's dependents when rustc reports its metadata. With `ec`, every
  miss used to hold its dependents back until codegen finished.

### Safety

- The local `ecd` never replaces a stored result. A PUT of an `o/`, `e/`, `d/`, `r/`, `b/` or
  `go/o/` key that is already stored is dropped, and still answered `OK`. A build that can
  reach the socket can no longer overwrite an entry other builds replay. Manifests and Go
  action entries are replaced as before, and the central store is unchanged. Dropped PUTs are
  counted in `ekacache_store_puts_dropped_total`.
- rustc keys include `NIX_RUSTFLAGS`, which nixpkgs' rustc wrapper adds to rustc's arguments.
  Before this, a crate built without debug information could be replayed into a
  `separateDebugInfo` build when `RUSTC_WRAPPER=rustcwrap` ran in front of that wrapper.
- Documented that write-once results do not stop a build from redirecting a cached compile. A
  replaced manifest that lists nothing validates, and points at a result key the build can
  fill. The fix is to keep untrusted writers off the socket that trusted builds read.

## 0.2.0 (2026-12-10)

First release: the Rust rewrite of jig and jigd.

- `ec`: caches C/C++ compiles, configure probes, links, rustc library crates and Go builds.
- `ecd`: per-machine daemon with compiler slots.
- Content-addressed block store: values over 2 KiB are split into zstd-compressed blocks,
  and identical blocks are stored once. Every record is CRC32C-checked.
- Central cache over TCP + TLS 1.3, with identities, namespaces, rate limits and metrics.
- Upstreams: read-through and background uploads to central servers.
- NixOS module (`services.ekacache`).
- Linux and macOS.
- Optimizations:
  - Packaged `ec` is static: a third less time per cc hit.
  - GETs read back-to-back blocks in one `pread` and reuse a zstd context per thread: about
    20% faster.
  - A local PUT is acknowledged once queued: 1 MiB PUT 4.35 → 0.53 ms.
  - Result PUTs are pipelined in one batch, saving 2–3 round trips per miss.
  - The central cache serves stored blocks without recompressing (1 MiB: 2 ms → 71 µs).
  - `ec` allocates a GET's value once: 64 MiB GET 17% faster.
- Not compatible with jig: new names for the environment, socket, store and messages.
