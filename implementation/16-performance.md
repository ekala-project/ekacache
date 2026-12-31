# 16. Performance review

Status: review done 2026-12-08 against main at `4d1150d`, with the benchmark suite of
[doc/benchmarks.md](../doc/benchmarks.md). Done, each with its numbers: the pipelined PUTs
(§E), A1 and B4 ("Decided on 2026-12-08" below), D6 another way, D8, part of D2 and part of B1.
Decoding a large GET on several threads was tried and declined ("Decided on 2026-12-10"), and
masking the name of `$out` was prototyped and not proposed ("Decided on 2026-12-31").
Done on 2026-12-31 without numbers yet (each paragraph says how): the rest of B1, B2, B3, B5,
C1 to C4 and the ec part of D7. The rest is not implemented. Items marked
**needs sign-off** change something a behaviour doc specifies and wait for adoption
(`behaviors/README.md` §Adopted changes). The rest leave every byte, key, message and on-disk
format as it is.

## Where a hit spends its time

Measured on an otherwise quiet Ryzen AI 9 HX 370 (`scripts/bench.sh`, medians):

| Benchmark | Time | Reading |
|---|---|---|
| `e2e/baseline/spawn-true` | 0.86 ms | the floor: fork, exec and the loader, for any process |
| `e2e/cc/hit/trivial` | 1.20 ms | so ec's own work on a trivial hit is about 0.35 ms |
| `e2e/cc/hit/300-headers` | 2.16 ms | 300 tree headers read and hashed |
| `e2e/rustc/hit/lib` (1.6 MiB rlib + 0.45 MiB rmeta) | 12.4 ms | almost all of it waiting for ecd to send the value |
| `daemon/connect+hello` | 28 µs | per ec process |
| `daemon/get/64B` vs `daemon/get/4K` | 18.5 µs vs 25.9 µs | an inline record vs the smallest block recipe |
| `store/get/2047B` | 1.5 µs | one inline record |
| `store/get/4K` | 6.8 µs | the smallest recipe: 4.6× the time for 2× the bytes |
| `store/get/1M` (object-like) | 1.89 ms, 528 MiB/s | |
| `store/get/1M-random` (raw blocks) | 0.48 ms, 2.0 GiB/s | same reads without zstd: decompression setup is ~75% of the cost |
| `daemon/get/1M` | 2.5 ms, 396 MiB/s | |
| `daemon/get/4K`, 64 pipelined | 9.4 µs per GET | STATUS.md had 4 µs before B2 |
| `store/rotate/worst-concurrent-get` | 2.9 ms | a GET that overlaps a seal waits for all of it |

The block store (B2) made every value above 2047 B a recipe. Most objects, and every rlib, are
above it. The recipe read path is now the largest cost on a hit, and the rustc hit shows it
end to end: strace shows ec's reads arriving at about 64 KiB per millisecond.

## A. ecd: the recipe read path (largest gain on hits)

**A1. One `pread`, three allocations and a new zstd context per 4 KiB block**
(`store/read.rs` `load_block`, `read_blocks`).

- `zstd::bulk::decompress` builds and frees a `DCtx` on every call (`bulk::decompress` is
  `Decompressor::new()?.decompress()`). `load_block` also allocates `vec![0; 49 + s]` and the
  output `Vec`, drains the header off raw blocks (a memmove), and `read_blocks` copies the
  result once more into the caller's buffer.
- **Change:**
  - Keep one `zstd::bulk::Decompressor` per `ValueReader` (or thread-local), and
    `decompress_to_buffer` straight into the caller's buffer when it has room.
  - Read runs of blocks that are contiguous in one pack (a fresh PUT writes a value's blocks
    back to back) with one `pread` into a reused buffer of up to 256 KiB. Still check each
    block's header, hash and CRC on its own slice, so a failure is still attributed per block.
    Fall back to per-block reads when a coalesced read comes up short.
- **Expected:** `store/get/1M` towards `store/get/1M-random` (about 4×), `store/get/4K` about
  2×, and the rustc hit roughly halved.
- **Spec:** `ecd-store.md` §Integrity requires that each block is read whole and checked
  before its bytes are delivered. This keeps that. Recency is unchanged.
- **Benchmarks:** `store/get/*`, `daemon/get/*`, `e2e/rustc/hit/*`.

**A2. `contains` (HAS, read-ahead) resolves the whole recipe** (`read.rs` `contains` →
`resolve_recipe`). `store/contains/recipe-1M` costs about 25–40 µs, against 0.15 µs for an
inline value. The recipe read is spec'd (§Get looks the blocks up). A1's reused buffers make
it cheaper, but it stays proportional to the block count. Benchmark: `store/contains/*`.

**A3. The GET header and body go out in two writes** (`server/mod.rs` `get`: `write`,
`flush`, then `write_all(&buf)`; the same in `net/mod.rs` for TLS).

- **Change:** send `OK n\n` and the first chunk in one `write_vectored`.
- **Expected:** one syscall, and often one client wakeup, per hit: about 1–3 µs.
- **Spec:** `ecd-protocol.md` §GET says "write and flush the header". The bytes and their
  order are identical, and Q-PROTO-8 (a hang-up after the header) still happens the same way.
  Arguably not observable; **ask for a wording sign-off.**
- **Done (2026-12-31):** wording signed off; `GoBufWriter::write_through` sends the buffered
  replies, the header and the first chunk (or the first piece of a framed value) in one
  `write_vectored`, on the Unix socket and through TLS (`Timed` passes vectored writes on).

**A4. Per-GET allocations.** `lookup` copies the key (`key.to_vec()`), `read_chunk` zero-fills
a fresh buffer of up to 256 KiB on every GET, and `format!("OK {}\n")` allocates. Keep a chunk
buffer on `Conn`, read into its spare capacity, and format the length into a stack buffer.
Expected 0.2–0.5 µs on small values, about 10 µs of zeroing on large ones. **Done
(2026-12-31), the server half:** each connection keeps its GET chunk buffer, zero-filled once
as it grows, and `OK <n>\n` is formatted on the stack (`server::ok_len`), on the Unix socket
and the network. `lookup` still copies the key, which the blocking call needs.
Expected 0.2–0.5 µs on small values, about 10 µs of zeroing on large ones. **Store half done
(2026-12-31):** `get` shares the index's `Arc<[u8]>` key with its reader instead of copying it.
The chunk buffer, its zero-filling and the `OK` line are in the server (`server/mod.rs`
`read_chunk`) and are left to that side; the store's own buffers are reused (`Recipe::run`,
`cur`) or sized to one record.

**A5. `block_in_place` for every GET, HAS and PUT** (`server::blocking`). It hands the worker
core to another thread (a futex wake) even for a page-cache hit. A fast path could do the
index lookup and the first `pread` inline with `preadv2(RWF_NOWAIT)`, and fall back to
`blocking` on `EAGAIN`. Expected about 3 µs per GET, more pipelined. It is a threading-model
change (decision 6 in STATUS.md), so measure it with `daemon/get/*-concurrent-*` before and
after. No behaviour change. **Not done (2026-12-31):** a useful fast path needs more than a
non-blocking read entry point: the index lookup takes the store lock, which a seal holds for
milliseconds (D1), so it needs a try-lock variant too, and `RWF_NOWAIT` has to reach every
`pread` of the coalesced block reads in `store/read.rs`. That is not the minimal store change
this could be done with while the store is being reworked, and the shared benchmark host was
too noisy to show that the concurrent GET benches would not regress. Worth doing after A6,
with the store work settled.

**A6. A small hit does two `pread`s** (`read.rs` `start` reads the head, then the value is read
separately). When the whole record fits in a chunk, read head and value in one `pread`, check,
and hand back the slice. About 0.5–1 µs. §Integrity is unchanged. **Done (2026-12-31):** the
first read of a value record whose buffer takes the whole value reads head and value with one
`pread` (`read::read_whole`) and checks the head and the CRC before it delivers anything. A
pack shorter than the record falls back to the two reads, so a cut pack fails where it did.

## B. ec: receiving and restoring values

**B1. `Client::recv_exactly` grows its `Vec` by doubling from 1 MiB** and copies every byte
through the 64 KiB staging buffer (`client.rs`). `ec/client/get/64M` runs at 2.0 GiB/s against
6.8 GiB/s for 1 MiB.

- **Change:** drain the staging buffer, then `read` straight into the `Vec`'s spare capacity,
  growing geometrically from a larger first step (4–16 MiB). Keep the 1 MiB cap on the
  *first* allocation so a hostile length still cannot reserve 2 GiB up front.
- **Expected:** about 2 fewer copies of each value: several ms on a large rlib hit.
- **Benchmark:** `ec/client/get/*`.
- **Done in part (2026-12-10):** `recv_exactly` reserves the length the reply gives (at most
  `MAX_OBJECT_SIZE`) once, and grows from 1 MiB as before only if that cannot be reserved.
  `ec/client/get/64M` 29.95 → 24.8 ms; 16M and smaller unchanged. The bytes still go through
  the 64 KiB buffer, as `ec-cache-client.md` specifies for `Fill()`. A lying daemon can now make
  ec reserve up to 2 GiB of address space, which is not touched unless the bytes arrive.
  Reading straight into the `Vec` is still open.
- **Done (2026-12-31):** once the staging buffer is drained and at least 64 KiB of the value
  is still due, `recv_exactly` reads straight into the `Vec`'s spare capacity, never past the
  value's end, so no byte of the next reply is read early. A shorter tail still goes through
  `Fill`, so small pipelined replies still arrive in one `read`. The bytes, the short-read
  failure and the connection handling are unchanged (`client::tests::large_values_read_directly`);
  only the `read` sizes differ, which no caller or daemon can see.

**B2. `unmask_out(…).into_owned()` copies the object, the depfile and stderr** even when the
`Cow` is borrowed, which it always is in path mode (`cc/lookup.rs`). Take the `Vec` back when
borrowed. About 60–100 µs per MB of object. The bytes are unchanged.
**Done (2026-12-31):** `cc/lookup.rs` `reuse` hands the fetched `Vec` back when `unmask_out`
(or `UnmaskBuildTop` on the depfile) borrows it.

**B3. `unpack_files` sets permissions by path after the rename** (`rustc/pack.rs`,
`util::write_file`). `fchmod` on the open fd before the rename saves a path lookup per file and
gives the same final mode. Small; benchmark `ec/rustc/unpack_files/28M`.
**Done (2026-12-31):** `util::write_file_with_mode` sets `mode & 0777` (Q-RS-11) with
`fchmod` on the temp file after the write and before the rename, errors still ignored. The
final file and its mode are those of the `chmod` after the rename (`pack::tests::unpack_modes`
covers modes without write permission and replacing a read-only file). The one difference is
the temp file a failed rename leaves behind, which now has the record's mode.

**B4. Static linking of `ec`** (`default.nix`, release flags). On every invocation the dynamic
loader maps libzstd and libgcc_s, applies about 540 relocations and probes about 22 hwcaps
paths, roughly 100–150 µs. That is a third of ec's own 0.35 ms on a trivial hit. ec does no
NSS lookups or `dlopen`, so `+crt-static` with a static libzstd is safe. It is a build change
only; benchmark `e2e/cc/hit/trivial` and `e2e/ec/help`.

**B5. Read the HELLO reply later** (`client.rs` `connect`, `cc/mod.rs`). Send `HELLO 2` on
connect, and read its reply just before the first request, so the round trip overlaps the
toolchain canonicalisation and k1 hashing. `ec-cache-client.md` §Version negotiation forbids
pipelining requests behind HELLO, not delaying the read. Up to the full 28 µs
(`daemon/connect+hello`). Every failure path must still reach the uncached run.
**Done (2026-12-31):** `Client::connect_deferred` sends `HELLO 2` and returns; `finish_hello`,
or failing that the first request, reads the reply with `connect`'s outcomes (version, the
version-0 reconnect on EOF, or a failed connect). cc and rustc modes read it once k1 is
computed and take the same uncached run on failure as a failed connect; an IDS request
(content mode) reads it first, so nothing is pipelined behind HELLO. A failed `getcwd` still
aborts only once the HELLO has succeeded. The `deferred_hello*` tests in `client.rs`,
`tests/cc_mode.rs` and `tests/rustc_mode.rs` cover the outcomes and pass on the code before the
change too.

## C. ec: keys and manifests (content mode, large builds)

**C1. `mask_hashes` and `resolve_all` are quadratic** (`store_path.rs`: `t.splice` per hit
moves the whole tail). `mask/hashes/depfile-300` runs at 192 MiB/s, against 7 GiB/s for
`mask_random_names` over the same text. A C++ depfile naming about 1000 store paths costs
milliseconds per hit in content mode. Build the output in one pass. A 32-character hash never
contains `/`, so resuming at `h + 1` gives the same result as skipping the hash. Check with the
`ec-keys.md` vectors plus a proptest against the old function.
**Done (2026-12-31):** both build their output in one pass (`resolve_all` one pass per root,
resuming at the end of the masked root as before). Proptests compare them with the splicing
versions, kept in the tests (`store_path::tests::*_matches_splicing`).

**C2. Validation costs about 0.8 µs per manifest line** (`manifest/validate/300-store-paths`:
232 µs). Each line allocates a resolved path (`parse`), an id (`S:` + path), and
`Hasher::field` makes a `to_string` for the length prefix. Format lengths into a stack buffer,
borrow the path when `resolve` returns it unchanged, and compare the `S:` id without building
it. Expected about 2× on validation, which is 10% of a hit with 300 store headers.
**Done (2026-12-31):** `Hasher::field` formats the length into a stack buffer
(`len_prefix`, tested against `format!`); `manifest::Entry::path` is a `Cow` that borrows the
line when `resolve` returns it unchanged; validation compares with `Store::input_id_is`, which
checks an `S:` id (and a remembered id) in place (`input_id_is_agrees_with_input_id`).

**C3. rustc `--extern` files are read whole and, in content mode, copied again by `mask_out`
before hashing** (`rustc/key.rs` → `Store::input_id_with` → `content_id`).

- **Change:** stream the file through a reused buffer, and feed `mask_out`'s pieces straight
  into the hasher (the placeholder in place of each hit, carrying `needle.len() - 1` bytes
  across chunk ends). The digest is unchanged, because BLAKE3 is incremental.
- **Expected:** removes an allocation the size of the file and one or two copies of it per
  extern.
- **Needs sign-off:** an IDS prefetch for store-path externs (a bigger IDS request).
- **Done (2026-12-31):** `Store::input_id_streamed` reads an extern 64 KiB at a time through
  one buffer reused for all externs, and hashes `MaskOut` of each piece as it goes, holding
  back `needle.len() - 1` bytes at each read's end. `streamed_ids_match_content_id` checks it
  against `content_id` on random data with the needle across read boundaries. A `.so` or
  `.dylib` extern is still read whole for `ElfDylibId`/`MachoDylibId` (Q-RS-12, §Relocatable
  keys items 7 and 8) and streamed only when it does not parse. The IDS prefetch is not done.

**C4. Smaller allocations, worth taking together:**
- `Env::raw_entries` copies every `k=v` for `key_environment`;
- `Store::key` builds three `Vec`s per argument (`mask/key/store-arg` takes 1.2 µs);
- `replace_all` allocates when nothing matches;
- `build_with_env` stats each `!` path before deduplicating it.

Each costs microseconds.
**Done (2026-12-31):** cc mode builds `env=` with `keys::key_environment_pairs`, which spells
`NAME=value` only for the entries it keeps (a proptest checks it against `key_environment`);
`Store::key` chains `Cow`s, so an argument no step changes is copied once at the end
(`key_is_the_steps_in_turn`); `replace_all_cow`, `mask_hashes_cow`, `mask_out` and
`unmask_out` borrow when nothing matches; `build_with_env` skips an `!` line already written
before its `stat`, and a path that exists is never marked seen, so the lines and their order
are unchanged (`absent_lines_deduplicated_before_stat`).

## D. ecd: throughput, tail latency, start-up

**D1. Rotation and eviction hold the write lock through the seal** (`write.rs` `write_hint`,
`demote.rs`). That covers the fsyncs and a walk of the whole index and block map.
`store/rotate/worst-concurrent-get` equals the whole seal (2.9 ms with 200k keys) and grows
with the key count. Q-STORE-12 allows a per-pack key set, which removes the map walk.
**Needs sign-off:** moving the hint write or the unlink outside the lock changes what a hint
may contain and the order in §moveDown. **Done (2026-12-31, signed off):** a rotation creates
the new pack, then queues the old one's seal (adopted Q-STORE-11). The seal runs when the
thread releases the write lock: it builds the hint under the shared lock from the keys and
hashes indexed into that pack (each unsealed pack keeps them, with an entry count; a walk of
the whole index only if they fall short), then fsyncs, writes and renames with no lock, and
marks the pack sealed under the write lock. Eviction reads the pack's hint without the lock to
find its entries, and eviction and demotion unlink files after releasing the lock. The flush
ahead of a rotation (`presync_before_rotate`) is gone, as nothing waits for the seal's fsync.
`ecd-store.md` §Seal, §Rotate, §moveDown; `spec/store.qnt` `doSeal`.

**D2. The PUT block path** (`spans.rs`) builds a new zstd `CCtx` per block and makes one
`pwrite` per block record. A reused `bulk::Compressor` at level 1 gives the same frames, and
batched pwrites of consecutive records give the same bytes. Expected 1.5–3× on
`store/put/64K` and `store/put/1M`. It is off the hit path. **Done in part (2026-12-08):**
step 2 of `putBlocks` takes one `Compressor` for all its blocks from a pool made at open
(`store/zpool.rs`); the frames are byte-identical (`zpool` tests, the `ecd-store.toml` vectors). `store/put/*` moved 1–4%,
inside its spread, so the context was not the cost; batched pwrites are still open.
**Batched pwrites done (2026-12-31):** step 4 of a PUT (`Span::write_all`) gathers the block
records, and then the recipe, into `pwrite`s of up to 256 KiB. The pack's bytes, the errors and
the `<m>` of a failed PUT are those of one write per record (a record counts once all its
bytes are written; one that cannot be built is met after the records before it are written),
which a test compares; the model replay still writes one record per step.

**D3. Start-up hint load** (`load.rs`): per-entry `Vec`s for writer and key, a key copy into the
index, the writer interned (and hashed) for every entry, and no `reserve`.
`store/load/200k-keys` takes 146 ms, so a store of a few million keys takes seconds to open.
Read the hint in large buffers, build each key once, cache the last writer and reserve from
the hint size. §load and Q-STORE-15 still hold. **Done (2026-12-31):** a hint is read whole
(an I/O error keeps the bytes before it) and parsed in place by `load::hint_entries`, which
eviction uses too; each key becomes its `Arc<[u8]>` once, straight from those bytes; a run of
entries by one writer is interned once; and the index and block map reserve room for the
hint's entries, counted in a first pass over the bytes, before they are indexed.

**D4. Index hashing:** SipHash on every map, and a publish hashes the key four or five times
(`get`, `unindex`, `remove`, `insert`, prefixes). Use the `entry` API. A seeded faster hasher
(foldhash) needs a new dependency and an `01-workspace.md` row. Central-store keys are
client-chosen, so keep the hasher seeded. **Done (2026-12-31):** index keys are `Arc<[u8]>`,
and a publish or a load indexes a key through one `HashMap::entry` (`Inner::index_later`), so
the key is hashed once in the index and once in the prefix table; the purge check and the
later-record rule run on the entry. The hasher is still the seeded SipHash, with no new
dependency.

**D5. Cold IDS hashes files one at a time** in one blocking call (`server/mod.rs`,
`identity.rs`). Hashing the batch on a few threads keeps the answer order and the output.
`hash_reader` also zero-fills a 64 KiB buffer per file. `daemon/ids/100-cold`: 1.3 ms. **Done
(2026-12-31):** `Identities::of_many` answers a batch in turn for 200 µs (a warm batch never
gets further) and shares the rest among up to four threads, answers in order; files are hashed
through a per-thread buffer.

**D6. The central server re-frames every GET hit** at zstd level 1 (`net/mod.rs`,
`framing::frame_value`: `framing/frame_value/1M` takes 5.8 ms). An LRU of framed bytes keyed
by record location would give the same bytes, because level-1 one-shot compression is
deterministic. **Needs sign-off:** a network protocol version with raw bodies would change
§Bodies. **Done another way (2026-12-08):** `frame_value` sends a recipe as its stored
blocks, one zstd frame each (a raw-block frame around a block stored raw), which §Bodies
already allows. Nothing is recompressed. **Done (2026-12-31), the signed-off way:** network
protocol version 2 carries raw bodies (`ecd-remote.md` §Bodies), so a version-2 GET is
streamed from the store with no framing at all. Since the write-time check (`ecd-store.md` §Put,
adopted 2026-12-08), a compressed block is decoded once when it is written, so framing checks
only each block's entry and CRC and decodes nothing; a raw (v2) read still decodes.
Measured against main (`6ceb571`), with main run again after to check drift:
`framing/frame_value/1M` 2.04 ms → 71 µs, `4K` 11.1 → 0.84 µs; `store/get/*` unchanged
(within 1%). The cost moved to PUT: `store/put/4K`, `64K` and `1M` are 16–20% slower at the
median (about 0.55 ms on `1M`, a level-1 decode and compare of every compressed block), while
the repeat run of main matched the first within 2%. `framing/decode_body`, which this does not
touch, moved ±12–15% between runs, so the load was not quiet throughout.

**D8. A local PUT waited for its store.** Its `OK` came after blocking, compressing, the
write-time check and the append, so `daemon/put/1M` took 4.2 ms of the client's time.
**Done (2026-12-08):** the daemon answers once the body is read and queued, and queue workers
store it (`ecd-store.md` §Put queue, `store/queue.rs`). Measured with the release ecd of
`3c39eba` before and after, then the old one again, each run started at a load under 1.5:
`daemon/put/1M` 4.35 → 0.53 ms, `64K` 266 → 38 µs, `4K` 29.6 → 10.0 µs, `64B` 14.1 → 8.4 µs;
the repeat of the old one matched the first within 5% on every PUT. An earlier run under load
(up to 7.6) gave the same `1M` and `64K` gains. The bench sends one PUT at a time, so this is
the answer's latency; sustained throughput is still the workers' (up to eight stores at once,
then the queue fills and PUTs wait). GET, HAS and connect stay within the spread of the two old
runs (`daemon/get/1M` 1.06 → 1.10 ms, the rest within 15%); the repeat of the old daemon gets
`get/1M` about 35% faster than its first run, in both runs, an effect of run order.

**D7. Small items:**
- `bufio::memchr` and gocache's `LineReader` scan byte by byte; the `memchr` crate is already
  a dependency, and Go bodies can be megabytes on one line. **Done for ec (2026-12-31):**
  `LineReader::next` and the cache client's `recv_line` find `\n` with
  `ekacache_core::bytes::find_byte_from` (memchr), so ec needs no new dependency.
- `frame::encode` compresses into a temporary and copies it.
- `framing::read_all` zero-fills 64 KiB for any value.
- Each connection allocates and zero-fills a 64 KiB read buffer.

**Done (2026-12-31), ecd's items:** the connection's line scan uses the `memchr` crate; the
reader reads into the spare capacity of its 64 KiB `Vec` and the reply buffer appends to its
4 KiB one, so neither is zero-filled; `frame::encode` compresses straight after the header;
`frame_value` reads a small value with `read_to_end` into its own buffer. gocache's
`LineReader` is ec's and is not changed here.

## E. Needs sign-off (larger, behaviour-visible)

| Change | Saves | Spec it touches |
|---|---|---|
| Coalesce replies to pipelined requests | ~1 µs per reply | `ecd-protocol.md` §Replies and flushing; **done (2026-12-31)**: no flush while the next line is buffered, on both protocols |
| A stat-keyed persistent id cache for rustc externs | re-hashing every extern on every invocation | new on-disk state. **Adopted and done (2026-12-31):** `rustc/id_cache.rs`, ec-rustc-mode.md §Extern id cache |
| Raw bodies on the network protocol | the central's per-GET zstd | `ecd-remote.md` §Bodies; **done (2026-12-31)**: network protocol version 2, negotiated by HELLO |
| Hint write and pack unlink outside the store lock (adopted and done 2026-12-31, D1) | p99 GET during rotation/eviction | `ecd-store.md` §seal, §moveDown |

Decided on 2026-12-08:

- **Adopted and done:** the PUTs of a cc or rustc store are pipelined in one `PutMany`
  (`behaviors/ec-cc-mode.md` §Pipelined PUTs). That saves 2–3 round trips per miss, so tens
  of µs against a compile of tens of ms; no benchmark resolves it.
- **Declined:** sending `GET r/…` before the manifest is validated. It would have saved a
  round trip in content mode, but on `inputs-changed` the daemon would serve GETs for a
  result that is not used. That changes the hit counters, recency and read-through.
- **Done: A1** (`store/read.rs`). Each thread keeps one zstd `DCtx`, and a block decodes
  straight into the caller's buffer when it has room. Records that lie back to back in one pack
  are read with one `pread` of up to 128 KiB, and each block is still checked on its own slice.
  A coalesced read that comes up short falls back to one block at a time. The bytes, errors and
  reads are those of the block-by-block reader, which the unit tests and `tests/blocks.rs`
  check, including a bad block and a cut pack in the middle of a run.
  - Runs are capped at 128 KiB, not 256. With 256 KiB, `store/get/1M-random` was slower than
    before (171–182 µs). From 32 KiB to 256 KiB, compressed values gain the same.
  - These are medians of three alternating runs, pinned to the Zen 5 cores (store to one,
    daemon and e2e to four). Each pair is before → after:
    - `store/get/4K`: 2.14 → 1.68 µs (−21%)
    - `store/get/64K`: 28.3 → 22.9 µs (−19%)
    - `store/get/1M`: 602 → 499 µs (−17%)
    - `store/get/16M`: 10.5 → 8.6 ms (−18%)
    - `store/get/1M-random`: 169 → 148 µs (−12%)
    - `daemon/get/4K`: 17.5 → 16.2 µs; 64 pipelined: 9.9 → 8.5 µs per GET
    - `daemon/get/64K`: 105 → 86 µs
    - `daemon/get/1M`: 1.30 → 1.19 ms
    - `e2e/rustc/hit/lib`: 3.35 → 3.06 ms (−9%)
    - Inline values and `e2e/cc/*` are unchanged.
  - The gain is a fifth, not the expected 2–4×. The table above reads `1M` against
    `1M-random` as decompression setup, but setup was small. Before the change,
    `ZSTD_createDCtx` was 2.4% of a `store/get/1M` profile, and allocation, the memmove and the
    syscalls a few percent more. After it, decoding the frames themselves is about 47% (zstd
    sequences and FSE tables) and CRC32C about a third.
  - The next gain on this path would come from that work, for example a CRC32C over three
    interleaved streams. "Already good" below keeps the CRC as it is, so that is a new
    decision.
  - These numbers are 1.5–3× below the table above (`store/get/1M` 0.60 ms before A1, against
    1.89 ms). The HX 370 mixes four Zen 5 cores with eight slower Zen 5c ones, and unpinned
    medians move by up to 2× between runs ([doc/benchmarks.md](../doc/benchmarks.md)).
- **Done: B4** (`default.nix`). On glibc the packaged `ec` is a static PIE with no
  interpreter and no NEEDED entries. It is built by a second cargo build of
  `-p ekacache --bin ec` with `+crt-static`, `glibc.static` and a static-only zstd, which the
  pkg-config probe of `zstd-sys` then links as `libzstd.a`. An install check fails the build if
  `bin/ec` has an interpreter or a NEEDED entry. `ecd` stays dynamic. ec has no NSS or `dlopen`
  calls; static glibc links its own `dlopen` (for gconv) and the resolver, but ec never reaches
  them.
  - The store path still references glibc and libgcc through path strings in `libc.a`, so the
    runtime closure is unchanged.
  - The dev shell's `ec` is dynamic, so the e2e benchmarks gained `EC_RUST_EC` to time another
    one. These are medians of three runs pinned to the Zen 5 cores, comparing the dev shell's
    dynamic `ec`, the same build with `+crt-static`, and the packaged `ec` (with frame
    pointers):
    - `e2e/ec/help`: 254 → 131 µs (packaged 126)
    - `e2e/cc/hit/trivial`: 472 → 318 µs (packaged 313)
    - `e2e/cc/hit/300-headers`: 923 → 772 µs
    - `e2e/cc/hit/trivial-content-mode`: 504 → 357 µs
    - `e2e/rustc/hit/lib`: 3.06 → 2.93 ms
    - `e2e/rustc/hit/lib-with-extern`: 1.98 → 1.69 ms
  - Each ec process saves 125–150 µs, the top of the estimate. On a trivial cc hit that is a
    third of the time.

Decided on 2026-12-10:

- **Declined: decoding a large GET's chunks on several threads.** In a profile of an 80 MiB
  rlib GET, ecd was 100% busy on one core: zstd's per-block table setup about a third of it,
  decoding about a third, CRC 4%. A version that decoded the next four 256 KiB chunks at once
  (three pool threads, the bytes and failures those of reading in turn) passed every test, and
  its best raw GET fell from 82 to 65 ms. Under sustained GETs it lost: ecd ran the same
  instructions per GET, but on a Ryzen AI 9 HX 370 four busy cores clocked at about 1.7 GHz
  against 5 GHz for one, so `ec`'s GET went from about 100 to 150 ms. On a build host the other
  cores are compiling anyway. Worth measuring again only on a central server with idle cores.

Decided on 2026-12-31:

- **Not proposed: masking the name of `$out` in keys** (`behaviors/ec-keys.md` Q-KEY-14). The
  idea was to make version bumps hit where `$out`, which carries the version, reaches the
  compile flags (openssl's `-DOPENSSLDIR`). A prototype (`EKACACHE_MASK_OUT_NAME`, branch
  `proto/mask-out-name`) masked the name too, at the same width, and replayed soundly. On
  openssl 3.6.2 → 3.6.3 it got the same 4691/6958 hits as no masking, in path and content
  mode, all of them within the build. The version also reaches the compiles through generated
  headers (`opensslv.h`, autoconf's `confdefs.h`, likely LLVM's `llvm-config.h`) and the
  sources themselves change (177 files in openssl), so a bumped package recompiles
  regardless. Cross-version reuse has to come from the packaging side, e.g. a version-free
  Rust vendor directory in corepkgs (just: 6 → 123 of 228 hits).

## Already good

Leave these as they are:
- CRC32C is hardware-accelerated (`crc32c/1M`: 12.6 GiB/s).
- BLAKE3 uses SIMD (3 GiB/s single-threaded).
- Request parsing does not allocate.
- The four result GETs go out in one write.
- IDS is batched.
- Path mode never opens store files.
- A hit spawns no process.
- There is no fsync on the ec side.
- Counters are relaxed atomics.
- Logging costs nothing unless enabled.

## Suggested order

1. A1, measured with `store/get/*` and `e2e/rustc/*`: the largest hit-path gain, and it
   restores the pre-B2 latency for objects above 2 KiB. (Done; it gained a fifth.)
2. B1 and B2, the cheap copies on ec's side. (B1 done in part: a 64 MiB GET is 17% faster.)
3. A3, A4, A6 and C2, small per-hit costs.
4. B4, a build-only change worth a third of ec's own hit time. (Done; it saves 125–150 µs
   per ec process.)
5. D1 and D3, tail latency and start-up as stores grow.
