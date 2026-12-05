# 15. A content-addressed block store

Status: design accepted 2026-12-04 (§Decisions, B-D5 to B-D8); only phase B0 (measurement) is
implemented, on branch `store-dups`. The normative formats are still
[`behaviors/ecd-store.md`](../behaviors/ecd-store.md),
[`ec-cache-client.md`](../behaviors/ec-cache-client.md) §Value encoding and
[`ecd-remote.md`](../behaviors/ecd-remote.md): B2 starts by changing them, with sign-off on the
exact text.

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
| B-D7 | Central pooling (replaces B-D3's "global") | **Per shard for now** (option 3 of §Central server): each `shard-NNN` keeps its own block pool, shared by every namespace in it. No cross-shard reads on GET. A server-wide pool is B4, if B1 shows per-shard finds too little. |
| B-D8 | Upstream wire | **Whole values, compressed at zstd level 1 by the builder's ecd.** The builder's ecd compresses a value once before PUT to its upstream and decompresses a GET reply; the central server decompresses, chunks and stores blocks. Still server-side dedup only (B-D3): no namespace learns what another holds. |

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

**B1** is running `dups --blocks` on real stores: a builder's local store after a few
weeks, and a central store. Those numbers decide B-D2 and the block size.

## Design sketch (B2 onward, not adopted)

### Value encoding (ec)

ec sends and expects the raw bytes: no 4-byte length header, no zstd frame. This changes
`ec-cache-client.md` §Value encoding and every place that says "before compression". Values in
existing stores do not decode, so this is a flag day: stores are emptied, as for the record
format change of 2026-12-01. cc keys carry no schema version (Q-KEY-10), so a mixed fleet
would read each other's values as misses; the rollout must upgrade ec and ecd together.

### Records

Two new record kinds in the same packs, next to `EKR1`:

- **block** (`EKB1`): `crc32c, u32 len, u8 flags (bit 0: zstd), hash[32], bytes`. Keyed by
  the BLAKE3-256 of the uncompressed bytes. 256 bits because a shard's pool is shared across
  namespaces and a collision would serve one namespace's bytes to another. Bit 0 is set
  unless zstd made the block no smaller (incompressible blocks are stored as they are).
- **recipe** (`EKR2`): an `EKR1` record whose value is `u64 total length, n × hash[32]`.
  Values shorter than one minimum block stay plain `EKR1` records: most `e/`, `d/`, `r/` and
  `m/` values are small, and a recipe would only add a lookup.

Hints gain a block entry (`offset, hash, len, flags`) beside the key entries.

### PUT and GET

- **PUT**: the body is spooled as today, cut into blocks, each hashed. Under the lock, blocks
  already in the index are skipped; the rest are compressed outside the lock, then they and
  the recipe are reserved in the active pack and written outside the lock (adopted Q-STORE-16
  holds). Chunking, hashing and compression move CPU onto the PUT path; ec does not wait for
  it beyond the socket write, but it is not yet measured.
- **GET**: the recipe gives the blocks; each is read with `pread`, CRC-checked and
  decompressed, and the reply streams them in order. The measured cost of zstd-1 decoding on
  the hit path was 0.02–0.12 ms per typical object. A block missing from the index makes the GET a miss, and the
  recipe is unindexed. ec already handles a miss after a valid manifest (`object-gone`).

### Eviction

Whole-pack LRU stays; there is no reference counting or compaction. A recipe whose block was
evicted reads as a miss. Two rules keep shared blocks alive:

- reading a block refreshes its pack's recency, as reading a value does now;
- a PUT that would reference a block in the coldest pack or in the cold tier writes a fresh
  copy of that block into the active pack instead.

`live` accounting counts each distinct block once, in the pack that holds the copy in the
index. `spec/store.qnt` needs block records and an invariant that a GET never returns bytes
other than the ones PUT (recipes may dangle; blocks may not change).

### Central server

Shards are chosen by key (FNV-1a of the stored key), so identical content under two keys
usually lands in two shards and would not be deduplicated. Options:

1. blocks sharded by hash, recipes by key: full dedup, but a GET touches several shards;
2. one block pool for the whole server beside the sharded recipe stores;
3. accept per-shard dedup (about `1/n` of cross-key duplicates found with `n` shards).

**Chosen for now: 3** (B-D7). Each shard is a block store exactly like a local one, so B2's
store code serves both. `dups` already groups by `shard-NNN`; B1 should add a per-shard
figure to the block report to show what option 2 would add.

### Upstream wire

B-D8: PUT and GET bodies on the upstream link carry one zstd level-1 frame of the whole value,
compressed by the builder's ecd, instead of the raw value. `ecd-remote.md` needs:

- the body encoding of PUT and of a GET reply, and the length the header announces (the
  frame's, not the value's);
- what a central server does with a frame that does not decode (the PUT is refused with the
  documented error; nothing is stored);
- version negotiation: the hello gains a flag or the protocol version is bumped, so an old
  builder and a new server refuse each other instead of storing frames as values;
- read-ahead and `HAS` are unchanged (no bodies).

The central server decompresses before chunking and compresses again for a GET reply. It could
keep a whole-value frame cached to avoid recompressing hot values; not planned.

### Normative changes (when adopted)

`ec-cache-client.md` (value encoding), `ecd-store.md` (records, hints, PUT, GET, eviction,
`live`), `ecd-remote.md` (central layout, STATS and metrics for blocks), `ec-keys.md` (the
"before compression" column), `spec/store.qnt`, and the book's storage pages.

## Phases

| Phase | Content | Status |
|---|---|---|
| B0 | `store::chunk`, `store::survey`, `dups --blocks` | done |
| B1 | measure real local and central stores; confirm the 4 KiB size and per-shard pooling | waiting for data |
| B2 | normative text (`ec-cache-client.md`, `ecd-store.md`, `spec/store.qnt`); ec raw values; store with recipes and zstd-1 blocks, local and per shard; tests | not started |
| B3 | upstream wire carries zstd-1 frames (`ecd-remote.md`, protocol version) | not started |
| B4 | a server-wide block pool, if B1 shows per-shard dedup finds too little | not started |

## Open questions

1. Whether B1 moves the block size off 4 KiB (B-D6) before the format is fixed.
2. Index memory: is about 0.8 GiB per 50 GiB of store at 4 KiB acceptable on builders? If
   not: bigger blocks for big values, or an on-disk block index.
3. Whether B2 and B3 ship together: B2 alone changes the local wire (raw values) while the
   upstream still carries raw values too, which works but sends uncompressed bytes over TCP
   until B3.
