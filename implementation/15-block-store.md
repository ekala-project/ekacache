# 15. A content-addressed block store

Status: design accepted 2026-12-04 (§Decisions, B-D5 to B-D8); the B2 normative text and
B-D9 to B-D13 adopted 2026-12-05 ([behaviors/README.md](../behaviors/README.md), §Normative
text). Phase B0 (measurement) is implemented. B2 is implemented (2026-12-06): its model is
[`spec/blocks.qnt`](../spec/blocks.qnt), its vectors
[`tests/vectors/ecd-store.toml`](../tests/vectors/ecd-store.toml), and §Code below lists where
it lives.

## Goal

The cache is addressed by inputs: k1 hashes the compiler, the working directory, the flags and
the source, and k2 adds the identities of what the compile read
([`ec-keys.md`](../behaviors/ec-keys.md)). Rebuilding a similar project (a version bump,
another build directory, a flag that does not change code generation) misses on every
compilation unit and stores outputs that are identical or nearly so under new keys. The
premise is that many of them share most of their bytes.

The design: ec stops compressing values, and ecd stores each value as a **recipe** (its list
of block hashes) over a pool of **content-addressed blocks** cut by content-defined chunking
and compressed one by one at zstd level 1, so identical and similar values share storage.

## Decisions (2026-12-04)

| # | Question | Decision |
|---|---|---|
| B-D1 | Where values are cut into blocks | **In ecd.** ec sends whole uncompressed values; the local socket protocol is unchanged apart from the value encoding. Socket bandwidth is nearly free, so chunking in ec would buy little. |
| B-D2 | Compression | **Decide after measuring.** ec drops zstd. The block record keeps a flag so that ecd can compress blocks if real stores need the space (see §Measurements). |
| B-D3 | Deduplication scope on the central server | **Global, server-side only.** One block pool across namespaces. Builders always upload whole values and the server deduplicates them itself, so no namespace can learn what another stores. No upload saving. |
| B-D4 | Order | **Measure first** (B0, B1), then design the formats. |

Revised after the Lua measurements (§Measurements), the same day:

| # | Question | Decision |
|---|---|---|
| B-D5 | Compression (resolves B-D2) | **ecd compresses each distinct block at zstd level 1.** Blocks without compression were 1.3–3.6× today's store; with it, 0.61–0.98×. ec still sends raw values (B-D1), so the compressor lives in ecd only. |
| B-D6 | Block size | **4 KiB average**: `Params::with_average(4096)`, so min 2 KiB, max 16 KiB. Best or near-best with compression in every scenario; 16 KiB won one by 0.05×. B1 can still move it before the format is fixed. |
| B-D7 | Central pooling (replaces B-D3's "global") | **Per shard for now** (rather than blocks sharded by hash, or one pool for the whole server): each `shard-NNN` keeps its own block pool, shared by every namespace in it. No cross-shard reads on GET. A server-wide pool is B4, if B1 shows per-shard finds too little. |
| B-D8 | Upstream wire | **Whole values, compressed at zstd level 1 by the builder's ecd.** The builder's ecd compresses a value once before PUT to its upstream and decompresses a GET reply; the central server decompresses, chunks and stores blocks. Still server-side dedup only (B-D3): no namespace learns what another holds. |

Made while drafting the normative text (2026-12-04), adopted with it on 2026-12-05:

| # | Question | Decision |
|---|---|---|
| B-D9 | Mixed versions on one host | **Protocol version 2 on the Unix socket means raw values** (the HELLO rule requires a new version for any wire change). An ecd that speaks it decodes framed PUTs and frames GET replies for version 0 and 1 connections; an ec that speaks it frames values on a version-1 connection. So an ec pinned by an older nixpkgs keeps working against a newer system ecd, and the reverse. ec keeps `ekacache_core::frame` for that. |
| B-D10 | B2 and B3 | **One phase.** The network body stays a framed value on every version, as it already was in practice (ec's frames), so the network wire does not change: a B2 server decodes it, a B2 builder encodes it. Shipping B2 without that would let a B2 builder upload raw values that older builders serve to ec as frames. |
| B-D11 | Crash safety for a multi-record PUT | **Spans.** A PUT of a value over 2 047 bytes writes one span: a 16-byte header with the body length, written under the lock at reserve, around its new block records and the recipe. One header write under the lock however many blocks; a crash or a failed write leaves a span the scan steps over. Dead marks are `EKVD` and `EKSD`. |
| B-D12 | Old stores | **New magics, removed at load.** Value records become `EKV1`; a pack whose first record is `EKR1`/`EKRD` is removed with one log line, and hints get an `EKH2` header. No manual emptying. |
| B-D13 | Dangling recipes and HAS | A GET or HAS of a recipe whose block is gone is a miss and unindexes the recipe. HAS reads the recipe record (not the blocks) for that. Reusing a block or reading it refreshes its pack's recency; a block whose only copy is in a slower tier is written again. |

## B0: measurement tool (done)

`cargo run --release -p ekacached --example dups -- --blocks <store dirs>`
([`doc/development.md`](../doc/development.md)). It reads a store's packs without changing
them, finds the live record of each key as `load` does, and reports duplicate values: overall,
within each central namespace, by key class and by value size. With `--blocks` it decodes each
live value, cuts it into blocks with `ekacached::store::chunk` (a gear rolling hash, mean
block size about `2 × min`, cut at `4 × avg` at most) at several average sizes, and reports:

- `store`: distinct block bytes plus recipes (32 bytes per block reference);
- `zstd store`: the same with each distinct block compressed at zstd level 1;
- both as a ratio of the bytes the same values take in the store today (compressed by ec);
- `index`: the memory an in-memory block index would need (about 64 bytes per distinct block).

## Measurements

Lua compiled through ec and ecd with gcc 14 (`-O2 -fPIC`), two builds per store, every compile
a miss. The rows are the 64 `o/` values (object files); "today" is what the store holds now.

| Scenario | Whole-value dedup, uncompressed | Best blocks, uncompressed | Best blocks, zstd per block |
|---|---|---|---|
| version bump 5.4.6 → 5.4.7 | 2.13× today | 2.10× (1 KiB) | 0.80× (16 KiB) |
| version bump, `-g` | 2.30× | 1.95× (1 KiB) | 0.91× (4 KiB) |
| same tree at another path, `-g` | 2.29× | 1.33× (1 KiB) | 0.61× (4 KiB) |

nixpkgs' gcc writes `.debug_*` as zlib-compressed sections. With `-gz=none` the objects are 33%
bigger, and blocks deduplicate no better: the best uncompressed block store holds 83% (version
bump) and 57% (other path) of the decoded bytes, against 85% and 58% with `-g`. In bytes it is
worse (4.0 MiB against 3.1 MiB, 2.8 MiB against 2.1 MiB), and with zstd per block it is the same
within 5%. When code changes, DWARF offsets and line tables change with it, so the compressed
stream was not what kept blocks apart.

Across all values (manifests and stderr included) the picture is the same: 1.38× to 3.56×
today uncompressed, 0.61× to 0.98× with zstd per block. Manifests deduplicate well in blocks,
because flag variants and versions read mostly the same headers.

Earlier, without the cache (`/tmp/cas-exp`): flag variants that do not change code (warnings,
unused `-D`, `-frandom-seed`, a store hash in an unused `-I`) give byte-identical objects, so
whole-value dedup takes them all; `-O2` → `-O3` shares 3–13%.

What it means:

- **Blocks without compression did not pay for themselves in two builds.** Compression gives
  2.3–2.7× on objects; blocks recovered at most 42% of the bytes (other build path, `-g`).
- **Savings grow with the number of similar builds; compression's do not.** In the other-path
  case the second build added 0.3 MiB of new blocks against 0.8 MiB compressed, so an
  uncompressed block store breaks even at about three similar builds. For version bumps each
  build added more new block bytes than its compressed size, so it never breaks even.
- **Blocks plus per-block compression beat today in every scenario** (0.61–0.98×). Small
  blocks compress worse, so the best size is 4–16 KiB with compression and 1 KiB without.
- **Index memory is the main cost.** Measured at about 64 B per distinct block: at a 4 KiB
  average, a 50 GiB store holds about 13 M blocks, or about 0.8 GiB of index, on top of the
  key index ecd keeps now.

iets (Rust, 208 crates from crates.io; release profile with thin LTO) built through
`rustcwrap` by `scripts/store-harness.sh`, 0.4.0 then 0.4.1, into one B2 store (2026-12-07,
rustc 1.98.0):

| Phase | Time | ec outcomes |
|---|---|---|
| cold 0.4.0, ecd killed at 60 s and started again | 151 s | 175 compiled, 2 lost in flight, 1 no daemon |
| warm 0.4.0, same binary | 82 s | 175 hits; the 3 the crash lost compiled again |
| bump to 0.4.1 | 108 s | 177 hits; only the `iets` lib compiled (107 s of the cold build) |
| 0.4.1 after a clean restart | 74 s | all 178 hits |

The rest of a warm build is binaries, build scripts, proc-macros and the LTO link, which
are not cacheable. The restart after the kill scanned the unsealed pack back to 498 keys and
the survey finds no torn, dead or bad records. The store holds 629 MiB of values in 183 MiB
(0.29×): blocks save 28% (mostly an rlib and its `.rmeta` holding the same metadata) and zstd
61% of what is left. Across the bump the `iets` outputs (an 80 MiB rlib and a 9 MiB `.rmeta`
per version) share at most a few MiB of blocks with the old ones: the version is in
`-C metadata`, so every symbol hash in them changes.

The five releases 0.1.0, 0.2.0, 0.3.0, 0.4.0 and 0.4.1 built in turn into one store
(`HARNESS_SERIES`, 2026-12-08). Each row is what that release's misses added: logical
bytes, distinct raw block bytes, and their stored bytes:

| Release | ec outcomes | Logical | New blocks | Stored | Dedup | zstd-1 |
|---|---|---|---|---|---|---|
| 0.1.0 (empty store) | 182 compiled | 477.8 MiB | 327.2 MiB | 124.0 MiB | 32% | 62% |
| 0.2.0 | 113 hits, 57 compiled | 241.5 MiB | 144.0 MiB | 64.7 MiB | 40% | 55% |
| 0.3.0 | 29 hits, 149 compiled | 498.9 MiB | 282.5 MiB | 112.1 MiB | 43% | 60% |
| 0.4.0 | 155 hits, 23 compiled | 176.7 MiB | 124.6 MiB | 56.1 MiB | 30% | 55% |
| 0.4.1 | 177 hits, 1 compiled | 89.0 MiB | 78.4 MiB | 35.5 MiB | 12% | 55% |

In all, 1.45 GiB of values are held in 403 MiB (0.27×): blocks save 35.5% and zstd 59% of
what is left. A build of 0.4.1 again is all hits, and the survey finds no bad records.

- **Keys miss much more than the source changes.** 27 crates changed from 0.1.0 to 0.2.0
  but 57 compiled, because a crate's key changes with each of its dependencies. 0.3.0
  changed `[profile.release]` (fat LTO with one codegen unit to thin LTO with 16), which
  changes every crate's flags: 149 compiled for 56 changed crates.
- **Blocks get back a third to almost half of a miss's bytes.** Most of it is metadata: the
  same crate built again with new dependency hashes or codegen flags, and an rlib with its
  `.rmeta`. The one crate whose version changed (0.4.1) shares 12%.
- **Compression saves more than deduplication.**

`dups --blocks` on the final store, the zstd store column (blocks, compressed one by one,
plus 32 B of recipe per block), against the 392 MiB of blocks the store holds:

| Average block | zstd-1 | zstd-3 | zstd-9 | zstd-19 |
|---|---|---|---|---|
| whole values | 491 MiB | 418 MiB | 359 MiB | 300 MiB |
| 4 KiB (today) | 403 MiB | 396 MiB | 387 MiB | 375 MiB |
| 16 KiB | 368 MiB | 358 MiB | 344 MiB | 331 MiB |
| 32 KiB | 365 MiB | 353 MiB | 336 MiB | — |

Bigger blocks lose little deduplication on these outputs (968 MiB of distinct raw bytes at
4 KiB, 1002 MiB at 16 KiB) and compress better: 16 KiB at zstd-1 is 9% smaller than today,
with a quarter of the block index (3.5 MiB against 13.8 MiB here). Whole values at zstd-19
beat every block store, but at a CPU cost that rules them out at PUT time (dups took 36
minutes for its three zstd-19 rows, against 3.5 minutes for seven at level 1).

In an all-hits build of 0.4.1 (74 s), the time goes to what ec does not cache: the thin-LTO
link of the binary (47 s), proc-macro crates (about 35 s of compiles on the critical path,
led by `prost_derive`, `miette_derive` and `thiserror_impl`) and build scripts (about 12 s).
Hits take 31 ms on average.

Caching the proc-macros (proposed Q-RS-12, `EKACACHE_RUSTC_PROC_MACRO=1`, 2026-12-08): the
harness passes with the same binaries in every phase, and nine proc-macros become hits. In an
all-hits build of 0.4.1 the uncached compile time falls from 111 s to 69 s: the nine took
41.5 s and now take 0.5 s (`prost_derive` 9.8 s to 66 ms). Wall time barely moves on 24
cores (77 s against 75 s, with another build loading the machine): the binary's link (49 s)
waits on the `iets` lib, not on the proc-macros. The store grows 5% (183 to 196 MiB).

**B1** is running `dups --blocks` on real stores: a builder's local store after a few
weeks, and a central store. Those numbers decide B-D2 and the block size.

## Normative text (B2, adopted 2026-12-05)

| Doc | What changes |
|---|---|
| [`ecd-store.md`](../behaviors/ecd-store.md) | §Constants; §Cutting blocks (the chunker, readers do not depend on it); §Pack file format (`EKV1` value, `EKS1` span, `EKB1` block, `EKC1` recipe, dead `EKVD`/`EKSD`); §Hint file format (`EKH2` header, kinds); §In-memory state (block index, `live`, `dangling`); §Put (`putValue`, `putBlocks` with probe, compress, reserve, write, publish); §Get, §Integrity (recipe and block checks, dangling recipes); §Recency; §load (spans, torn spans, §Old packs); §moveDown; §Durability |
| [`ecd-protocol.md`](../behaviors/ecd-protocol.md) | §HELLO version 2; §GET frames the value on versions 0 and 1; §PUT decodes it (`bad value`) |
| [`ec-cache-client.md`](../behaviors/ec-cache-client.md) | `HELLO 2`; §Value encoding by version; §RecvValue; Q-CLIENT-5 becomes a MUST close on version 2 |
| [`ecd-remote.md`](../behaviors/ecd-remote.md) | per-shard block pools; §Bodies (framed, decoded by the server, `ERR badvalue`); purges and blocks; §Local GET and §Write-behind encode and decode; block metrics |
| `ec-keys.md`, `ec-cc-mode.md`, `ec-cache-commands.md` | "before compression" wording |
| [`README.md`](../behaviors/README.md) | a row under §Proposed changes awaiting sign-off |

The model is [`spec/blocks.qnt`](../spec/blocks.qnt), a module next to `store.qnt` so that
`store_itf` keeps replaying the value-record model (its traces only ever write values of at
most `inlineMax` bytes, so they drive the B2 code unchanged). Its `safety`
invariant says that a GET serves a miss or exactly a value some PUT stored under the key
(`indexSound`: the indexed recipe is that PUT's list of hashes; `blocksSound`: every block
entry points at a written record of that hash), that a recipe dangles only after an eviction or
a power loss took one of its blocks, and `liveAccounting` with blocks. Scenario tests cover a
shared block, a block copied again from the cold tier, eviction leaving a recipe dangling, a
block reused at reserve and evicted before publish, a torn span, the torn tail and failed
spans.

`tests/blocks_itf.rs` replays traces of `blocks.qnt` (generated through
`tests/itf-wrappers/blocks_long.qnt`, which restarts less often than `step` so that PUTs get
published; [12 §L4](12-testing.md)):

1. `putBlocks` in stages: `Store::reserve_blocks` runs steps 0-3 and returns a `SpanPut`
   (its pack, offset, length and fresh hashes), `write_next` writes one record, and
   `publish_blocks` or `fail_blocks` runs step 5. `Store::put` chains the same stages.
2. Each model hash is a 16 KiB block of pseudo-random bytes in which the chunker finds no cut,
   built at the start of the test by changing the byte after which it would cut; a value then
   cuts at exactly its blocks' boundaries, and the bytes do not compress (`s = r = 16384`).
3. `crashWith(power, keep, keepRecs)` truncates each picked pack where the model's `lose`
   ends it.
4. The model keeps its abstract lengths. The replay maps a model offset to bytes by walking
   the model file's spans (span header 16, block record 49 + 16384, recipe record 26 + 8 +
   32n), maps `live` the same way, and does not use the store's pack limit: where the model
   rotates, it calls `Store::rotate_now` before reserving.

What the draft keeps: the `STATS` line (`keys` counts keys, `live` includes block bytes), the
key formats, whole-pack LRU without reference counts, adopted Q-STORE-16 (nothing but lookups
and one header write under the lock), and `HAS` reading no value bytes.

## Code (B2)

| Where | What |
|---|---|
| `ekacached::store::spans` | `putBlocks`: cut, hash, probe, compress (a second spool for a spooled body), reserve, write, publish |
| `ekacached::store::record` | the `EKV1`/`EKS1`/`EKB1`/`EKC1` layouts and `EKH2` hint entries; the vector test |
| `ekacached::store::read` | GET of a recipe: the recipe check, block lookup, dangling recipes, the block reader and its checks; `contains` |
| `ekacached::store::load` | old packs, `EKH2` hints with kinds, the span scan; `addBlock` |
| `ekacached::store::demote` | eviction drops block entries |
| `ekacached::framing`, `server`, `net`, `upstream`, `central` | protocol version 2, framed values on v0/v1 and on the network, `ERR badvalue` |
| `ekacache::client` | `HELLO 2`, raw values |
| `tests/blocks_itf.rs` | replay of `spec/blocks.qnt` traces against `putBlocks` in stages, `move_down`, crashes and restarts |
| `tests/blocks.rs` | round trips (memory and spooled bodies), shared blocks, compression, hints and the scan, torn spans and tails, lost and evicted blocks, recopy from the cold tier, bad blocks and recipes, old packs, old hints |
| `tests/serve.rs`, `client_ecd.rs`, `remote.rs`, `upstream.rs` | the wire side: raw and framed values by version, mixed versions, bad values |

`examples/dups.rs` (the survey) reads both formats: packs from before B2 get the old report,
and B2 packs a report of inline values and recipes, distinct blocks (stored and raw), recopies,
unnamed blocks and dangling recipes, and what deduplication and compression saved, by key
class. Its `--blocks` simulation still runs over values from before B2 only.

## Phases

| Phase | Content | Status |
|---|---|---|
| B0 | `store::chunk`, `store::survey`, `dups --blocks` | done |
| B1 | measure real local and central stores; confirm the 4 KiB size and per-shard pooling | waiting for data |
| B2 | normative text (adopted 2026-12-05), `spec/blocks.qnt`, vectors; protocol version 2 and raw values in ec; store with spans, recipes and zstd-1 blocks, local and per shard; framed network bodies; tests | done 2026-12-06 (§Code) |
| B3 | merged into B2 (B-D10) | — |
| B4 | a server-wide block pool, if B1 shows per-shard dedup finds too little | not started |

## Open questions

1. Whether B1 moves the block size off 4 KiB (B-D6) before the format is fixed. On the iets
   series (§Measurements), 16 KiB stores 9% less at zstd-1 and keeps a quarter of the index.
2. Index memory: is about 0.8 GiB per 50 GiB of store at 4 KiB acceptable on builders? If
   not: bigger blocks for big values, or an on-disk block index.
3. GET on a version 0 or 1 connection (and every network GET) builds the framed value before
   the header. Sending the stored compressed blocks as concatenated frames avoids
   recompressing, but a raw block still needs a frame of its own; whether the simpler
   recompress-everything path is fast enough is to be measured.
4. `examples/load.rs` sends arbitrary bodies to a central server; with §Bodies it must send
   framed values.
