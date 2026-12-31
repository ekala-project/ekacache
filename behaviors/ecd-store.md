# ecd pack store

ecd keeps cache values in a bitcask-style store. Values are appended to an active pack file,
an in-memory index maps each key to the place its value lives, and sealed packs get a hint
file so that startup does not have to scan their data. Packs live in one or two tiers, each a
directory with a byte budget. A tier that goes over its budget moves whole packs to the next
tier, and the last tier deletes them. This document specifies the on-disk formats byte for
byte, file naming, writing, sealing and rotation, startup recovery, integrity checks, `live`
and budget accounting, victim selection, demotion and eviction, and recency. The same store
holds the local daemon's packs and each shard of a central store
([ecd-remote.md](ecd-remote.md#central-store-layout)).

The record and hint formats changed on 2026-12-01 (adopted Q-STORE-6 and Q-STORE-16): every
record carries a CRC32C, its write time and its writer, and a PUT writes its value without
holding the store lock. Packs written by the Go daemon or by earlier ekacache builds are not
readable; a store directory from before that date must be emptied.

**Block store (adopted 2026-12-05;** [implementation/15](../implementation/15-block-store.md),
phase B2): values are stored raw; a value of 2 048 bytes or more is stored as a **recipe** over
**content-addressed blocks**, each compressed with zstd level 1, so identical and similar values
share space. This changes §Constants, §Cutting blocks (new), §Pack file format, §Hint file
format, §In-memory state, §Put, §Seal, §Get, §Integrity, §Recency, §load, §moveDown and
§Durability; the earlier text is at commit `5f4737e`. Packs of the 2026-12-01 format are
removed at load (§Old packs).

**PUT queue (adopted 2026-12-08):** the local daemon answers a PUT once its value is queued, and
worker threads store it afterwards (§Put queue). A lookup of a queued key waits for it. This
changes §Close and §Durability, and [ecd-protocol.md](ecd-protocol.md) §PUT and §STATS.

Sources: `jigd/store.go` (`OpenStore`, `load`, `seal`, `rotate`, `Get`, `Put`, `kick`,
`demoter`, `victim`, `moveDown`, `moveFile`, `Stats`, `Close`), `jigd/main.go:main` (tier
construction), `jigd/store_test.go` (all tests). Formal models: [`spec/store.qnt`](../spec/store.qnt) (value records, budgets, demotion,
recency) and [`spec/blocks.qnt`](../spec/blocks.qnt) (spans, blocks, recipes, the block
index, dangling recipes).

The key words MUST, MUST NOT, SHOULD, SHOULD NOT and MAY are used as in RFC 2119. Where this
document says "current behavior", that behavior is normative. The Rust implementation MUST
reproduce it unless the maintainer accepts the recommendation in the matching Quirk entry.

---

## Constants

| Name | Value | Meaning | Source |
|---|---|---|---|
| `packLimit` | 268 435 456 (256 MiB) | a non-empty active pack is sealed before a record would take it past this size | `store.go:33` |
| `recHeader` | 25 | bytes of record header before the writer (adopted Q-STORE-6) | §Pack file format |
| `spoolMin` | 4 194 304 (4 MiB) | a PUT body of at least this size is read into a temp file instead of memory | `store.go:35` |
| `touchEvery` | 1 minute | minimum interval between mtime updates of one pack on reads | `store.go:30` |
| max key length | 4 096 bytes | longer keys get `bad put` | `store.go:264` |
| max value length | 2 147 483 648 (`2<<30`), inclusive | longer values get `bad put` | `store.go:264` |
| `inlineMax` | 2 047 | values up to this length are stored in a value record; longer ones as a recipe over blocks | B2 |
| `blockMin`, `blockAvg`, `blockMax` | 2 048, 4 096, 16 384 | block lengths (§Cutting blocks) | B2 |
| `spanHeader` | 16 | bytes of span header (§Pack file format) | B2 |
| `blockHeader` | 49 | bytes of block header | B2 |

## Directory layout and naming

- **Tier 0** (writes): `$XDG_CACHE_HOME/ekacache/packs`, or `~/.cache/ekacache/packs` when
  `XDG_CACHE_HOME` is unset or empty. Its budget is `EKACACHED_SIZE` GiB.
- **Tier 1** (optional): `$EKACACHED_COLD`, used verbatim when it is non-empty. Its budget is
  `EKACACHED_COLD_SIZE` GiB. Budget parsing is in [ecd-daemon.md](ecd-daemon.md#environment).
- A budget of `<= 0` means unbounded (`store.go:44`, `store.go:363`).
- `OpenStore` creates every tier directory with `MkdirAll(dir, 0755)`, so the mode is subject
  to the umask.

| File | Name | Mode at creation | Notes |
|---|---|---|---|
| pack | `%06d.pack`: decimal id, zero-padded to at least 6 digits | `0644` &~umask, `O_RDWR\|O_CREAT\|O_EXCL` | ids above 999 999 get 7 or more digits, and are read back (adopted Q-STORE-3) |
| hint | `%06d.hint` | `0666` &~umask (`os.Create`) | written as `%06d.hint.tmp`, then renamed |
| hint temp | `%06d.hint.tmp` | `0666` &~umask, truncating | a leftover is never cleaned up, and the next seal overwrites it |
| put spool | `put-<random>.tmp` in tier 0 | `0600` (`os.CreateTemp`) | unlinked straight after creation |
| copy temp | `<dest>.tmp` in tier 1 | `0666` &~umask | only used for a cross-filesystem demotion |

Pack ids are `uint32`, assigned in increasing order, and unique across tiers. A pack keeps its
id when it is demoted.

## Cutting blocks

(B2.) A value longer than `inlineMax` is cut into blocks by content-defined chunking, so that an
insertion or deletion changes only the blocks around it. Readers MUST NOT depend on where blocks
end: any cut whose blocks are 1 ..= `blockMax` bytes is readable. Writers SHOULD cut exactly as
below, since blocks are shared only when they are cut the same way.

```
GEAR[0..256] = 256 successive outputs of SplitMix64 from state 0
               (GEAR[0] = 0xe220a8397b1dcdaf, GEAR[1] = 0x6e789e6aa1b965f4)
cut(data):                                   # the length of the first block
    n = min(len(data), blockMax)
    if n <= blockMin: return n
    h = 0                                    # u64, wrapping arithmetic
    for i in blockMin - 64 .. n - 1:
        h = (h << 1) + GEAR[data[i]]
        if i + 1 >= blockMin and h >> 53 == 0: return i + 1   # top 11 bits zero
    return n
blocks(data): repeat cut on the rest until it is empty
```

Every block is at least `blockMin` bytes except the last, and at most `blockMax`; the mean is
about `blockMin + 2^11` = 4 KiB. The code is `ekacached::store::chunk`
(`Params::with_average(4096)`).

## Pack file format

A pack is a concatenation of records and spans with no file header, footer, padding or
alignment. All integers are little-endian. The first four bytes of each item say what it is:

| Magic | Bytes | Item |
|---|---|---|
| `EKV1` | `45 4B 56 31` | value record: a key and a value of 0 ..= `inlineMax` bytes |
| `EKS1` | `45 4B 53 31` | span: the block records and the recipe record one PUT wrote |
| `EKC1` | `45 4B 43 31` | recipe record: a key and the hashes of its value's blocks; only inside a span |
| `EKB1` | `45 4B 42 31` | block record; only inside a span |
| `EKVD`, `EKSD` | | a dead value record or span: its PUT failed after its range was reserved. Only the magic changed; the item is stepped over |
| `EKR1`, `EKRD` | | a record of the 2026-12-01 format. Never written (§Old packs) |

**Value and recipe records** (`EKV1`, `EKC1`):

| Offset in record | Size | Field |
|---|---|---|
| 0 | 4 | magic |
| 4 | 4 | u32 CRC32C (Castagnoli, reflected polynomial `0x82F63B78`, as in iSCSI and ext4) of bytes 8 .. end of record |
| 8 | 4 | u32 key length `k`, 1 ..= 4 096 |
| 12 | 4 | u32 value length `v`: 0 ..= `inlineMax` for `EKV1`; `8 + 32n` with `n ≥ 1` for `EKC1` |
| 16 | 8 | i64 write time: unix ns when the PUT reserved the record (§Put) |
| 24 | 1 | u8 writer length `w` |
| 25 | `w` | writer: empty in the local store; the identity name of the PUT in a central shard |
| 25 + `w` | `k` | key |
| 25 + `w` + `k` | `v` | `EKV1`: the value, exactly as the client sent it. `EKC1`: the recipe |

Record length = `25 + w + k + v`. The **recipe** is a u64 total value length `T`
(`inlineMax` < `T` ≤ `2<<30`) followed by the `n` block hashes in value order. A hash may appear
more than once. The value is the concatenation of those blocks' raw bytes, and their raw lengths
sum to `T`.

**Block records** (`EKB1`):

| Offset in record | Size | Field |
|---|---|---|
| 0 | 4 | magic `EKB1` |
| 4 | 4 | u32 CRC32C of bytes 8 .. end of record |
| 8 | 4 | u32 stored length `s`, 1 ..= `r` |
| 12 | 4 | u32 raw length `r`, 1 ..= `blockMax` |
| 16 | 1 | u8 flags: bit 0 set = the bytes are zstd-compressed; bits 1-7 are 0 |
| 17 | 32 | BLAKE3-256 of the raw bytes: the block's **hash** |
| 49 | `s` | bit 0 clear: the raw bytes (`s == r`); bit 0 set: one zstd frame that decodes to exactly `r` bytes (`s < r`) |

Record length = `49 + s`. A block has no key, writer or write time. A writer compresses each
block with `ZSTD_compress(level = 1)` and libzstd defaults, and stores the frame only if it is
shorter than the block; readers MUST accept any valid frame.

**Spans** (`EKS1`): one PUT of a value longer than `inlineMax` writes one span.

| Offset in span | Size | Field |
|---|---|---|
| 0 | 4 | magic `EKS1` (or `EKSD`) |
| 4 | 4 | u32 CRC32C of bytes 8 .. 16 |
| 8 | 8 | u64 body length `L`, at most 2³² |
| 16 | `L` | the PUT's new block records in value order, then its recipe record |

Span length = `16 + L`. The span header is written under the store lock when the range is
reserved; what is inside it is written afterwards (§Put), so a crash can leave a span whose
inside is incomplete, and a scan steps over it by its length.

The same key may appear many times, in one pack and across packs, and so may a block hash; the
index decides which record is current.

Examples:

- local `PUT k 3` with body `abc` at time 0 is the 29-byte value record
  `45 4B 56 31 | crc | 01 00 00 00 03 00 00 00 | 00 00 00 00 00 00 00 00 | 00 | 6B | 61 62 63`.
- the central value record of `ci/o` = `xyz`, writer `ci`, time 1 ns is the 34 bytes
  `45 4B 56 31 68 98 50 7B 04 00 00 00 03 00 00 00 01 00 00 00 00 00 00 00 02 63 69 63 69 2F 6F 78 79 7A`
  (CRC `0x7B509868`; the CRC does not cover the magic, so it is the 2026-12-01 record's).
- span, block, recipe and hint vectors: `tests/vectors/ecd-store.toml`.

## Hint file format

A hint lists the index entries and block entries that pointed into its pack **at the moment it
was sealed** (since 2026-12-31: when its entries were collected, just before the hint is
written without the lock, §Seal), with no values. It starts with the 4 bytes `EKH2` (`45 4B 48 32`); a hint file
that does not is ignored, as if it did not exist (§load). Then come entries, each starting with
a u8 kind:

| Kind | Entry after the kind byte | Entry length |
|---|---|---|
| 1 (value record) or 2 (recipe record) | u64 offset of the record in the pack, u32 `k`, u32 `v`, i64 write time, u8 `w`, writer, key | `1 + 25 + w + k` |
| 3 (block record) | u64 offset of the record in the pack, u32 `s`, u32 `r`, u8 flags, hash[32] | 50 |

Offsets are of the record's magic, not of its value or bytes. Entries are sorted by record
offset (adopted Q-STORE-1); readers accept any order. Each key and each hash appears at most
once per hint. Superseded records within the pack are left out. A hint with no entries (4 bytes)
is valid.

Example: the hint of the local pack above is the 31 bytes
`45 4B 48 32 | 01 | 00 00 00 00 00 00 00 00 01 00 00 00 03 00 00 00 00 00 00 00 00 00 00 00 00 6B`.

## In-memory state

```
loc    = { pack: u32, off: u32 /* offset of the VALUE (or recipe) in the pack */, len: u32,
           kind: value | recipe, writer: interned bytes, time: i64 }
bloc   = { pack: u32, off: u32 /* offset of the block RECORD */, s: u32, r: u32, flags: u8 }
pack   = { id: u32, tier: int, file: fd, size: i64, live: i64,
           used: atomic i64 /* unix ns of last read */, touched: atomic i64 /* mtime as last set */,
           outstanding: u32 /* reservations not yet published */, sealed: bool /* has its hint */,
           sealing: bool /* its seal is queued or running (2026-12-31) */ }
Tier   = { Dir, Budget: i64, total: i64 }
Store  = { tiers, index: map<bytes, loc>, blocks: map<hash[32], bloc>, packs: map<u32, pack>,
           active: pack, closed: bool, demote: channel(cap 1), mu: RWMutex }
```

`len` of a recipe entry is the recipe's length (`8 + 32n`), not the value's; the value's length
is in the recipe. `blocks` holds one copy of each block hash.

- `size` is the pack's byte length as the daemon tracks it, reserved ranges included (a
  range whose value is still being written may extend past the file's current end).
- `live` is the sum of `len` over index entries that point into the pack plus the sum of `s`
  over block entries that point into it (`spec/store.qnt` and `spec/blocks.qnt` invariant
  `liveAccounting`).
- `tiers[t].total` is the sum of `size` over the packs in tier `t`, the active pack included
  (invariant `tierTotals`).
- `Stats()` returns `keys=len(index) packs=len(packs) bytes=Σ total live=Σ live`, unchanged by
  B2: `keys` counts keys, not blocks. The block figures are in the metrics
  ([ecd-remote.md §Metrics](ecd-remote.md#metrics)).
- `dangling` counts GETs and HASes that found a recipe whose block is not in `blocks` (§Get).
- `crc_errors` counts GETs that found a bad record since the store opened (§Integrity); only the
  central STATS line prints it ([ecd-remote.md §STATS](ecd-remote.md#stats)).
- `verify_errors` counts blocks whose zstd frame did not decode back to the block at PUT and
  were stored raw (§Put step 2; adopted 2026-12-08).

## Writing

### Put

`Put(key, size, r)` reads the body, then writes it in steps (adopted Q-STORE-16, 2026-12-01;
B2 for values longer than `inlineMax`; the Go daemon did all of it under the lock,
`store.go:263-328`):

```
if len(key)==0 or len(key)>4096 or key contains '\n' or ' ' or size<0 or size>2<<30:
    return error "bad put"
if size < spoolMin: body = read exactly size bytes from r into memory    # error -> return it
else:
    tmp = CreateTemp(tiers[0].Dir, "put-*.tmp"); unlink(tmp)             # error -> return it
    copy exactly size bytes r -> tmp; body = tmp                          # error -> return it
if size <= inlineMax: putValue() else: putBlocks()
```

A value of at most `inlineMax` bytes is one value record:

```
putValue():
# 1. reserve, under mu (exclusive)
if closed: return error "store closed"
recLen = 25 + len(writer) + len(key) + size
reserveRange(recLen)                                                     # error -> return it
pwrite(active.file, head("EKV1", time, writer, key, size) with crc 0, at)   # bytes 0 .. 25+w+k
                                       # on error: truncate(at), give the range back, return the error

# 2. write, without the lock
pwrite the body at at+25+w+k, computing crc32c(bytes 8 .. end) as it goes
if all size bytes were written: pwrite(crc, at+4)

# 3. publish, under mu (exclusive)
publish(range, failed = step 2 failed or came up short, dead magic "EKVD")  # failure -> return it
indexKey(key, { p.id, at + 25 + w + k, size, value, writer, time })
sealIfDone(p); kick if tier 0 is over budget
```

A longer value is cut into blocks (§Cutting blocks) and written as a span:

```
putBlocks():
# 0. without the lock
bs = blocks(body); hs = [BLAKE3-256(b) for b in bs]
# 1. probe, under mu (shared)
fresh = the distinct hashes of hs, in order of first appearance, that are not in blocks
        or whose block is in a pack with tier > 0
# 2. without the lock
for h in fresh: z = ZSTD_compress(block of h, level 1)
                if len(z) >= len(block): store the block with flag 0
                elif ZSTD_decompress(z) is exactly the block's bytes:          # (2026-12-08)
                    store z with flag 1; zcrc[h] = crc32c(z)
                else:                                  # z does not decode back to the block
                    store the block with flag 0; verify_errors += 1
                    log "put <key>: block <hash as 64 lowercase hex digits> does not decode, stored raw"
                # kept in memory for an in-memory body; for a spooled body, appended to a
                # second unlinked put-*.tmp spool in tier 0, so RAM per PUT stays below 4 MiB
# 3. reserve, under mu (exclusive)
if closed: return error "store closed"
for h in the distinct hashes of hs:
    if h in blocks and packs[blocks[h].pack].tier == 0:
        drop h from fresh                              # another PUT wrote it since the probe
        touch(packs[blocks[h].pack])                   # §Recency: a reference counts as a read
    elif h not in fresh:
        add h to fresh in its place, stored raw (flag 0)   # evicted or demoted since the probe
recipe = u64(size) + concat(hs)
L = Σ over fresh (49 + s) + 25 + len(writer) + len(key) + len(recipe)
reserveRange(16 + L)                                                     # error -> return it
pwrite(active.file, span head("EKS1", crc32c(L), L), at)
                                       # on error: truncate(at), give the range back, return the error

# 4. write, without the lock
at at+16, pwrite each fresh block record, then the recipe record ("EKC1", time), each with its
crc32c                    # a block stored raw is re-read from the body (or its spool)
                          # a compressed block whose bytes no longer have crc32c zcrc[h] fails
                          # this step: "block <hash as 64 lowercase hex digits> changed after its check"

# 5. publish, under mu (exclusive)
publish(range, failed = step 4 failed, dead magic "EKSD")               # failure -> return it
for each fresh block record b at offset o:
    if b.hash not in blocks or packs[blocks[b.hash].pack].tier > 0:
        if b.hash in blocks: packs[blocks[b.hash].pack].live -= blocks[b.hash].s
        blocks[b.hash] = { p.id, o, b.s, b.r, b.flags }; p.live += b.s
    # else another PUT published the same block first: this copy is never indexed
indexKey(key, { p.id, offset of the recipe, len(recipe), recipe, writer, time })
sealIfDone(p); kick if tier 0 is over budget
```

The shared steps:

```
reserveRange(n):                       # under mu (exclusive)
    if active.size + n > packLimit and active.size > 0:
        rotate(active.id + 1)                                            # error -> return it
    at = active.size; time = clock()
    active.size += n; tiers[0].total += n; active.outstanding += 1
    if tiers[0].Budget > 0 and tiers[0].total > tiers[0].Budget: kick()

publish(range [at, at+n) in pack p, failed, dead):     # under mu (exclusive)
    p.outstanding -= 1
    if failed:
        if p.tier == 0 and p.size == at + n and truncate(at) succeeds:  # nothing reserved after it
            p.size -= n; tiers[0].total -= n
        else:
            pwrite(p.file, dead, at)                                     # error ignored
        sealIfDone(p); kick if tier 0 is over budget
        return "put <key>: wrote <m> of <size>: <err>"  # <err> is <nil> for a short body (Q-DAEMON-12)

indexKey(key, l):                                      # under mu (exclusive)
    if key in index and (index[key].pack, index[key].off) > (l.pack, l.off): return   # a later record wins
    if key in index: packs[index[key].pack].live -= index[key].len
    if not purged(key, writer, time):                  # central shards only (ecd-remote.md §Purges)
        index[key] = l; packs[l.pack].live += l.len
    else: delete index[key]
```

In `putBlocks` step 4, `<m>` in the error counts the value's bytes whose blocks were written.

(Adopted 2026-12-08.) **A compressed block is checked once, when it is written.** Step 2 decodes
each frame it is about to store and compares it with the block byte for byte, then takes the
CRC32C of the frame; step 4 builds the record from bytes that still have that CRC, and the
record's CRC covers them from then on. So the bytes a block record holds are a frame that
decodes to its block, and a read needs only the record's CRC to know it still holds them
(§Integrity). A frame that does not decode back is not an error: the block is stored raw, as an
incompressible one is. A block a PUT reuses is not checked again.

`sealIfDone(p)`: if `p` is not the active pack, has `outstanding == 0` and is neither sealed
nor sealing, queue its seal (§Seal), which runs once the publish releases the lock; a seal
error is logged as `pack %06d: <err>` and the pack stays unsealed. A pack
whose only reservations all failed and were given back (`size == 0`) is deleted instead of
sealed, as an empty active pack is at Close (adopted Q-STORE-2).

- **Records are ordered by position.** Of two PUTs of one key in flight at once, the one that
  reserved later wins, whichever publishes first. That is the record a scan picks after a
  restart.
- **A record that does not fit goes in alone.** Rotation happens only when the active pack is
  non-empty. A record larger than `packLimit` is therefore written into an empty active pack
  (a fresh one if needed), and the next PUT rotates away from it. That pack holds exactly one
  record and is larger than `packLimit` (model test `oversizedRecordTest`). A pack may end up
  exactly `packLimit` bytes, because the test is `>`.
- Writing the same key again always appends a new record, even when the value is identical.
  For a value longer than `inlineMax` the new record is a recipe, and its blocks are written
  again only if they are not already in tier 0.
- **Blocks are shared, recipes are not.** A block is written once per store while a copy of it
  is in tier 0, whichever keys (and, in a central shard, whichever namespaces) refer to it. A
  block whose only copy is in a slower tier is written again into the active pack, so that the
  values that use it do not depend on a pack about to be evicted.
- **Recipes can dangle.** A block entry is dropped when its pack is evicted (§moveDown), and
  nothing counts references, so a recipe can outlive a block it names. Reading such a recipe is
  a miss (§Get). Between the probe and the publish, a block a recipe reuses can be evicted too;
  the recipe is indexed anyway and misses.
- **Work done outside the lock.** Cutting, hashing and compressing happen before the reserve and
  writing after it; under the lock a PUT only looks up its hashes, reserves one range and writes
  one header.
- `kick()` does a non-blocking send on the 1-slot `demote` channel, so repeated kicks
  coalesce. A reservation and every publish (failed or not) kick when tier 0 is over budget:
  a publish can make a pack a victim by ending its last reservation. Opening the store kicks
  once (adopted Q-STORE-5).
- The body is read before the lock is taken, and written without it. A slow uploader or a
  slow disk does not block other writers or readers, and the RAM held per PUT stays below
  4 MiB (plus the hashes of a spooled value: 32 bytes per block). The bodies the PUT queue
  holds in memory are capped as a whole (§Put queue).
- `Store::reserve` and `Store::publish` expose the reserve and publish steps (with
  `Reservation::write` as the write step) for the model replay; `Put` runs them in a row.

### Put queue

(Adopted 2026-12-08.) The local daemon does not store a PUT before it answers it
([ecd-protocol.md §PUT](ecd-protocol.md#put)). It queues the value, answers `OK`, and **worker
threads** store it with `Put` afterwards. The central store does not use the queue: a network
PUT is stored before it is answered ([ecd-remote.md](ecd-remote.md)).

| Constant | Value | Meaning |
|---|---|---|
| `queueMem` | 64 MiB | bodies held in memory, in total |
| `queueBytes` | 1 GiB | bodies queued or being stored, in total |
| `queuePuts` | 16 384 | PUTs queued or being stored |
| `queueWorkers` | 8 | worker threads at most; fewer if the machine has fewer CPUs |

```
claim(size):                          # before the body is read
    if size >= spoolMin: spool
    if size > 0 and mem + size > queueMem: spool
    mem += size; read the body into memory
push(key, size, body):                # after it is read (and decoded, at version 0 or 1)
    if closed: return error "store closed"
    room = puts == 0 or (puts < queuePuts and bytes + size <= queueBytes)
    if a PUT is waiting, or not room:
        wait behind the PUTs already waiting until this one is first and room holds
        (if closed meanwhile: return error "store closed")
    append (key, size, body) to the queue; pending[key] += 1; puts += 1; bytes += size
worker:
    take the oldest queued PUT whose key no other worker is storing
    Put(key, size, body)              # §Put, with no writer
    if it failed: log "put <key>: <err>"; failed += 1
    pending[key] -= 1; puts -= 1; bytes -= size; mem -= the body's bytes in memory
```

- **A queued PUT is pending until its `Put` returns.** `Get` (and so HAS) of a key with a
  pending PUT waits until no PUT of that key is pending, then reads the index. A key with
  nothing pending does not wait. Read-ahead's check (`contains`,
  [ecd-remote.md §Read-ahead](ecd-remote.md#read-ahead)) does not wait: a pending key counts as
  present. `settle` waits until every PUT queued before it has returned; STATS calls it.
- **One key's PUTs are stored in the order they were queued.** A worker never takes a PUT while
  another worker is storing the same key, and takes the oldest one first. PUTs of different
  keys are stored in any order, up to `queueWorkers` at once.
- **Memory is bounded.** A body is read into memory only if the bodies in memory stay within
  `queueMem` (an empty body always fits). Otherwise it is spooled to an unlinked `put-*.tmp`,
  as a body of `spoolMin` or more always is. The room is held until the PUT's `Put` returns. A
  body decoded from a framed one (versions 0 and 1) holds the room its decoded value takes.
- **The queue is bounded.** A PUT that would take the queue past `queuePuts` PUTs or
  `queueBytes` bytes waits for room before it is answered, so a client that sends faster than
  the workers store is slowed to their pace. An empty queue takes any PUT, however large.
  PUTs that wait are taken in the order they began to wait, and none is taken without waiting
  while one waits, so a large PUT is not passed for ever by smaller ones.
- **A failure after the answer is logged.** The log line has the form a failed PUT always had,
  `put <key>: <err>`, and `ekacache_store_queue_failed_total` counts it
  ([ecd-remote.md §Metrics](ecd-remote.md#metrics)). The key keeps the value it had before.
- **The work is outside the slots.** A build's slot is released after its PUTs are answered
  (ec-cc-mode.md Q-CC-2), so storing them can overlap the next compile. The workers bound it.
- The workers start with the first queued PUT, and `Close` ends them (§Close).

### Write-once results

(Adopted 2026-12-14.) In the local daemon's store, a result is never replaced. Any build that can
reach the socket can PUT (ecd-daemon.md §Peer authentication), and nothing in a value shows that
it is what the compiler would have produced. Before this change, a PUT could overwrite an entry
that every later build of the same inputs would replay. With it, a planted value can only take a
key that is not stored yet.

A key is **write-once** when it starts with one of:

| Prefix | Why it need not be replaced |
|---|---|
| `o/`, `e/`, `d/`, `r/` | a result: `k2` names one exact set of inputs (ec-keys.md §Key types and prefixes) |
| `b/`, `go/o/` | content-addressed: a rewrite has the same bytes |

Every other key may be replaced as before. That includes `m/` manifests, whose `k1` must move to
a new manifest when an input changes. It also includes `go/a/` action entries, which Go
rewrites when their output is gone, and keys chosen by `ec cache put`.

The local daemon opens its store with write-once results on. The central store does not:
namespaces are its trust boundary, and Q-REMOTE-2 is unchanged. `Put` (§Put) starts with:

```
if write_once and key is write-once:
    under claims_mu:
        if key in claims or key in index:      # index under mu (shared), either tier
            puts_dropped += 1
            return nil                          # nothing written; the PUT still succeeds
        claims += key
    defer: under claims_mu: claims -= key       # after publish, or after a failure
```

- **The PUT still succeeds.** The client gets `OK` as before, so a writer cannot tell that its
  value was dropped, and ec is unchanged.
- **Nothing is written.** A dropped PUT reserves no range, so no record of it is in any pack and
  no restart can index it. Its body has already been read (and spooled, at `spoolMin` or more)
  when the check runs.
- **Concurrent PUTs keep one value.** A key is claimed from the check until its `Put` returns.
  The claim is released after publish, so a later PUT finds either the claim or the index
  entry. Queued PUTs of one key are stored in order (§Put queue), so the first one queued wins.
  If the claiming PUT fails, the key stays absent and the next PUT is stored.
- **Repair still works.** A record that fails its CRC, and a recipe whose block is gone, are
  unindexed by the GET that finds them (§Integrity, §Get), so the next PUT of the key is stored.
  An indexed recipe whose block was evicted keeps its key until a GET or HAS finds it dangling;
  a PUT of that key before then is dropped, and the build after it recompiles and stores again.
- **One `k2` can mix runs.** If some of a result's keys were evicted and others were not, a new
  store writes the evicted ones and keeps the rest, for example a new `o/` with the old `e/`.
  Both came from the same inputs.
- **`puts_dropped`** counts dropped PUTs since the store opened
  (`ekacache_store_puts_dropped_total`, [ecd-remote.md §Metrics](ecd-remote.md#metrics)).

This narrows poisoning; it does not end it. A key that is not stored yet can still be taken
first: a compile no build on the host has run, or one whose entry was evicted, which a writer
can force by filling the budget. A cached compile can also be redirected: a manifest checks
only the inputs it names, so a writer can replace `m/<k1>` with an empty manifest (or one with a
single `!` line for a path that does not exist), which validates and gives a `k2` no honest
compile writes, and store its own `o/<k2>` there (ec-keys.md §ValidateManifest). Every later
compile with that `k1` replays it. Keeping untrusted writers out of the store that trusted
builds read is the fix ([ecd-remote.md §Local sockets and
namespaces](ecd-remote.md#local-sockets-and-namespaces-adopted-2026-12-23)).

### Seal

`seal(p)` (`store.go:199-225`) writes `%06d.hint.tmp`: the `EKH2` header, then one entry for
each index entry and each block entry whose `pack == p.id`, sorted by record offset (adopted
Q-STORE-1). The record offset of an index entry is `loc.off − 25 − w − k`. The
function then flushes, closes, and renames the file to `%06d.hint`. Write errors show up at
Flush (Go's bufio errors are sticky), and Flush, Close and Rename errors are returned. On a
Flush error the temp file stays behind. Nothing is fsynced, neither the file nor the
directory (the Rust port fsyncs, adopted Q-STORE-7). In Go, seal runs under the lock and walks
the **whole** index (Q-STORE-12).

**Seal outside the lock** (adopted 2026-12-31). A seal is queued, under the write lock, by a
rotation or by `sealIfDone`; from then on the pack is `sealing`. It runs as soon as the thread
that queued it releases the lock:

```
queueSeal(p):            # under mu (exclusive); p is not active, outstanding == 0
    p.sealing = true
runSeal(p):              # once the lock is released
    under mu (shared): hint = EKH2 + the entries of p, sorted by record offset
    without the lock:  fsync(p.file); write %06d.hint.tmp; fsync it; close;
                       rename it to %06d.hint; fsync the tier directory
    under mu (exclusive): p.sealing = false; on success p.sealed = true, else log
                          "pack %06d: <err>" (the pack stays unsealed, and the next rotation
                          queues its seal again); kick if tier 0 is over budget
```

- **A GET never waits for a seal.** Under the lock a seal only marks the pack, then reads the
  entries of that one pack (not the whole index: the store keeps, for each unsealed pack, the
  keys and hashes indexed into it, and walks the index only if those do not account for every
  entry of the pack). The fsyncs and the hint write hold no lock.
- **What the hint lists.** The entries of the pack when they are read under the shared lock.
  Nothing is indexed into a sealing pack, so an entry indexed afterwards is never missing; one
  dropped afterwards (a newer record of the key, a bad record, a dangling recipe, a purge) may
  still be listed. At load such an entry loses to the newer record as before, and a dropped
  one is checked again by its first GET.
- **Crash safety.** A pack has a hint only after the pack and the hint were fsynced and the
  hint was renamed into place, so a crash before that leaves a pack without a hint (or with a
  `.hint.tmp`), which the next start scans (§load).
- **A sealing pack is not a victim** (§victim requires `sealed`), so its files are not moved
  or deleted while the hint is written. The kick after the seal lets the demoter take it.
- Close waits for seals other threads are running, then runs the seal of the active pack the
  same way (§Close).

### Rotate

`rotate(id)` (`store.go:227-242`), as the Rust port does it since 2026-12-31 (adopted Q-STORE-11
and the seal outside the lock):

```
file = open(tiers[0].Dir/%06d.pack(id), O_RDWR|O_CREAT|O_EXCL, 0644)   # error -> return it, nothing changes
old = active
active = { id, tier 0, file, size 0, live 0, used = touched = now }
packs[id] = active
for p in packs where p != active, p.outstanding == 0, not p.sealed, not p.sealing:
    queueSeal(p)          # the old active pack, and any pack whose deferred seal failed
```

Go sealed the old active pack first (an error returned, nothing changed) and created the new
one after it (Q-STORE-11). An active pack with reservations still in flight is not sealed by
the rotation: the publish that ends its last reservation queues its seal (§Put,
`sealIfDone`). Until it is sealed a pack is not a victim, and a crash leaves it to be scanned.

`O_EXCL` means an existing file with that name makes rotate fail, and the PUT that rotated
fails with it. Since adopted Q-STORE-3 and Q-STORE-4, `last` counts every pack file, so this
needs a file created behind the daemon's back. The active pack is always in tier 0 and never
has a hint while the daemon runs normally.

## Reading

### Get

`Get(key)` (`store.go:246-260`) holds the read lock while it uses the index. A value record is
looked up in one hold; a recipe (B2) in two, with the recipe read from the pack between them, so
that no disk read happens under the lock:

```
# under mu (shared)
l = index[key] or return nil
p = packs[l.pack]; touch(p)
if l.kind == value:
    return a checking reader over p.file at [l.off, l.off + l.len)  # §Integrity
# a recipe, without the lock
read the recipe record from p.file and check it (§Integrity)     # failure -> as §Integrity, nil
T, hs = the recipe
# under mu (shared)
bs = [blocks[h] for h in hs]
if some h is not in blocks:
    dangling += 1
    under mu (exclusive): if index[key] is still l: unindex(key)   # its pack's live falls by l.len
    return nil
if Σ b.r over bs != T: a recipe failure (§Integrity), return nil
for each distinct pack of bs: touch(it)
return a reader over bs, in order                                # §Integrity

touch(p):
    now = clock(); p.used = now
    last = p.touched
    if now - last > touchEvery and CAS(p.touched, last, now):
        chtimes(path of p's .pack in its current tier, atime = unchanged, mtime = now)  # error ignored
```

The reader keeps each block's pack file, offset and lengths as they were under the lock, so an
eviction after the lookup does not affect it.

- The reader is positional (`pread`/`sendfile` with an offset), so it does not depend on the
  file position that `Put` moves.
- Readers stay valid after the pack is demoted or evicted, because the old descriptor is never
  closed explicitly. Go's finalizer closes it once it is unreachable (`store.go:51-52`,
  `TestGetSurvivesEviction`). The Rust code MUST keep the file alive while any reader exists,
  for example with `Arc<File>`.
- `HAS` goes through the same function (see [ecd-protocol.md](ecd-protocol.md#has)). For a
  value record it reads nothing from the pack, so it does not check the record. For a recipe it
  reads and checks the recipe record and looks its blocks up, as above, so a dangling recipe is
  `0` (and is unindexed); it reads no block. `Store::contains` (read-ahead) does the same
  without `touch`.
- `Get` does not check whether the store is closed.

### Integrity

(Adopted Q-STORE-6, 2026-12-01; blocks and recipes B2.) The reader `Get` returns checks the
record as the value is read:

- **Value record.** Its first read reads the record's head (bytes 0 .. `25 + w + k`) and
  compares it with the index entry: magic `EKV1`, `k`, `v`, the writer and the key. It then
  starts a CRC32C over bytes 8 .. `25 + w + k`. Every value byte read goes into the CRC. The
  read that would deliver the last bytes of the value fails instead if the CRC does not match
  the record's.
- **Recipe record.** `Get` reads the whole record before it returns and checks it the same
  way (magic `EKC1`, `k`, `v`, writer, key, CRC), and that `v = 8 + 32n` with `n ≥ 1` and
  `inlineMax < T ≤ 2<<30`. A recipe whose blocks' `r` do not sum to `T` fails the same way.
- **Block record.** The reader reads each block record whole (at most `49 + blockMax` bytes)
  before it delivers any of its bytes, and checks the magic `EKB1`, that `s`, `r`, flags and
  the hash equal the block entry and the recipe, and the CRC. The BLAKE3 hash is not recomputed.
  (Adopted 2026-12-08.) A reader that delivers raw bytes decodes a compressed block, and it must
  decode to exactly `r` bytes. A reader that frames the value (ecd-protocol.md §GET on versions
  0 and 1, ecd-remote.md §Bodies) sends the stored frame without decoding it: the frame was
  decoded and compared with its block when it was written (§Put step 2), and the CRC shows it is
  unchanged.
- A read that finds the file shorter than the record fails the same way.

A value or recipe failure drops the index entry if it still points at that record (its pack's
`live` falls by `v`), adds 1 to `crc_errors`, logs `crc <key>: mismatch in pack %06d` once per
reader, and returns an error that the servers tell apart from I/O errors. A block failure drops
the block entry if it still points at that record (its pack's `live` falls by `s`), adds 1 to
`crc_errors`, logs `crc <key>: block <hash as 64 lowercase hex digits> mismatch in pack %06d`,
and returns the same error; the key's entry stays, and its next GET finds the block missing.

On the Unix socket and the network, a bad record found before the reply header (the first chunk read, up to 256 KiB) is a
miss (`MISS\n`); one found later stops the copy before the failing chunk and hangs up, as a
short copy does (Q-PROTO-8). Values nobody reads are not checked.

### Recency

- `used` is updated on every hit (GET or HAS) and orders victims. A hit on a recipe also
  updates `used` of every pack that holds one of its blocks, and a PUT that reuses a block
  updates `used` of that block's pack (§Put step 3), with the same mtime rule (`touch`).
- The pack's **mtime** stores recency across restarts. `load` initialises both `used` and
  `touched` from the mtime (`store.go:132-133`). `Get` moves the mtime at most once per
  `touchEvery` per pack, and the CAS ensures only one of several concurrent readers does it.
  Writes to the active pack also move its mtime (the kernel does this). After a restart,
  recency therefore equals max(last write, last touch). Reads in the last minute before a
  restart may be lost.
- `chtimes` passes Go's zero `time.Time` for atime, which the toolchain in use (Go 1.25)
  treats as "leave unchanged" (`UTIME_OMIT`). The Rust code MUST set only the mtime.
- After a pack is demoted, the destination file's mtime is set to `used`
  (`store.go:416`, error ignored).
- A new active pack starts with `used = touched = now` (`store.go:238-239`), so "being written
  counts as recent".
- `TestEvictRecencySurvivesRestart` pins this: pack 1 is read one (virtual) hour after pack 2
  was written, and after a restart pack 2 is evicted, not pack 1.

## Startup: `OpenStore` and `load`

### OpenStore

```
last = 0
for t in 0 .. len(tiers)-1:                         # fast tier first
    MkdirAll(tiers[t].Dir, 0755)                    # error -> fatal
    names = sort_bytewise(glob(tiers[t].Dir + "/*.pack"))
    for name in names:
        id = parsePackName(basename(name))         # not a pack name -> skip silently (no log)
        last = max(last, id)                       # adopted Q-STORE-4: whether it loads or not
        if id in packs:                            # already known, from a faster tier
            remove(name); remove(tiers[t].Dir/%06d.hint(id))   # errors ignored
            continue
        if load(t, id) fails with err:             # adopted Q-STORE-4: nothing stays registered
            log "pack %06d: <err> (skipped)"
rotate(last + 1)                                    # error -> fatal (OpenStore returns it)
start demoter goroutine                             # NOT kicked (Q-STORE-5)
```

**Pack names** (adopted Q-STORE-3 and Q-STORE-9, 2026-12-31). `parsePackName` accepts exactly
the names ecd writes: the basename is `%06d.pack` of a `uint32` id, that is 6 to 10 ASCII
digits with no leading zero beyond the padding to 6, then `.pack`, and nothing else. Every id
has exactly one such name, so two files in one directory never name the same id. Any other
name that the glob matches is a **foreign file**: it is skipped silently, never opened, never
deleted, and its digits do not count towards `last`.

| Basename | Parsed id |
|---|---|
| `000042.pack` | 42 |
| `999999.pack` | 999 999 |
| `1000000.pack` | 1 000 000 |
| `4294967295.pack` | 4 294 967 295 |
| `42.pack`, `0000042.pack` (not the id's own name) | foreign |
| ` 00042.pack` (leading space), `000042.pack.pack`, `000042.packed` | foreign |
| `4294967296.pack` (above `uint32`), `+00042.pack`, `-00001.pack`, `abc.pack` | foreign |

The Go daemon parsed names with `Sscanf("%06d.pack")`, which reads at most 6 digits after
optional white space and ignores what follows `.pack`; the table it gave is in Q-STORE-3 and
Q-STORE-9.

**Duplicates.** If an id has already been loaded, the file is in a slower tier and is a
leftover of an interrupted demotion. The slower copy and the hint named after the id **in that
slower tier** are deleted; the loaded pack's own hint is in a faster tier and is never touched.
Because tiers are scanned fast first, the fast copy wins (`TestReopenNewestAcrossTiers`). The
check is "id is in `packs`". A pack whose load failed is not in `packs` (adopted Q-STORE-4), so
a slower tier's copy of it is loaded instead, and the failed file is left where it is.

**Load failures** (adopted Q-STORE-4, 2026-12-31). A pack whose `load` returns an error is
logged and leaves nothing behind: it is not in `packs`, none of its records or blocks are in the
index, the entries of other packs that its records had replaced are indexed again (with their
`live`), and its bytes are not in its tier's total. Its file is not removed. Its id still counts
in `last`, so `rotate(last + 1)` never names an existing pack file, and the next start tries the
pack again.

### load(tier, id)

```
file = open(Dir/%06d.pack(id), O_RDWR)              # error -> return it (nothing registered)
size = fstat(file).size                             # error -> close, return it
if size >= 4 and the first 4 bytes are EKR1 or EKRD:   # §Old packs (B2)
    log "pack %06d: old format, removed"; close
    remove Dir/%06d.pack(id) and Dir/%06d.hint(id)  # errors ignored
    return ok                                       # nothing registered; `last` is updated
p = { id, tier, file, size, live 0, used = touched = mtime }
packs[id] = p                                       # registered; a later error unregisters it (Q-STORE-4)
add(key, l):                                        # the later record wins, whatever the load order
    if key in index and (index[key].pack, index[key].off) > (l.pack, l.off): return
    if key in index: packs[index[key].pack].live -= index[key].len
    index[key] = l; p.live += l.len
addBlock(h, b):                                     # likewise, by (pack, offset)
    if h in blocks and (blocks[h].pack, blocks[h].off) > (b.pack, b.off): return
    if h in blocks: packs[blocks[h].pack].live -= blocks[h].s
    blocks[h] = b; p.live += b.s
if open(Dir/%06d.hint(id)) succeeds and its first 4 bytes are EKH2:   # sealed
    loop:
        read the kind byte                           # EOF/error -> stop silently
        kind 1 or 2:
            read 25 bytes (off, k, v, time, w)       # short/error -> stop silently
            read w bytes writer, k bytes key         # short/error -> stop silently
            if off + 25 + w + k + v > size: continue # entry past EOF: skip it
            add(key, { id, u32(off) + 25 + w + k, v, value if kind 1 else recipe, writer, time })
        kind 3:
            read 49 bytes (off, s, r, flags, hash)   # short/error -> stop silently
            if off + 49 + s > size: continue
            addBlock(hash, { id, u32(off), s, r, flags })
        other kind: stop silently
    p.sealed = true
    tiers[tier].total += size
    return ok                                        # a hinted pack is never truncated or rewritten
else:                     # unsealed: active, or its seal deferred, when the daemon stopped
    off = 0; skipped = 0
    loop:
        if size - off < 16: stop
        read the magic at off
        EKV1 or EKVD:
            if size - off < 25: stop
            read the 25-byte header
            if k == 0 or k > 4096 or v > inlineMax: stop
            end = off + 25 + w + k + v
            if end > size: stop
            if magic == EKV1:
                read the record; if crc32c(bytes 8 .. end) == crc:
                    add(key, { id, off + 25 + w + k, v, value, writer, time })
                else: skipped += 1                   # a reservation whose value never arrived
        EKS1 or EKSD:
            read the 16-byte span header
            if crc32c(L) != crc or L > 2^32: stop
            end = off + 16 + L
            if end > size: stop
            if magic == EKS1: scanSpan(off + 16, end)
        anything else: stop
        off = end                                    # dead records and spans are stepped over
    if skipped > 0: log "pack %06d: skipped %d torn records"
    if off != size:
        log "pack %06d: truncating torn tail at %d (was %d)"
        ftruncate(file, off)                         # error -> return it (unregistered, Q-STORE-4)
        p.size = off
    tiers[tier].total += p.size
    return seal(p)                                   # error -> return it (unregistered, Q-STORE-4)

scanSpan(o, end):                                    # the records one PUT wrote
    while o < end:
        EKB1, with o + 49 <= end:
            read the 49-byte header
            if not (1 <= s <= r <= blockMax) or flags not in (0, 1) or (flags == 0 and s != r)
               or o + 49 + s > end: skipped += 1; return
            read the record; if crc32c(bytes 8 .. 49 + s) == crc: addBlock(hash, { id, o, s, r, flags })
            else: skipped += 1
            o += 49 + s
        EKC1, with o + 25 <= end:
            read the 25-byte header
            if k == 0 or k > 4096 or v < 40 or (v - 8) % 32 != 0 or o + 25 + w + k + v > end:
                skipped += 1; return
            read the record; if crc32c(bytes 8 .. end of record) == crc:
                add(key, { id, o + 25 + w + k, v, recipe, writer, time })
            else: skipped += 1
            o += 25 + w + k + v
        anything else: skipped += 1; return          # the rest of the span was never written
```

Notes:

- **Torn tail truncation.** Only an unsealed pack is scanned and truncated, after the last
  record that fits (`TestTornTail`: a 9-byte half record is cut off and the file returns to
  31 bytes). The pack is then sealed and never written again. New writes go to a new pack.
- **Torn spans.** A span whose inside was not all written (the daemon died between its reserve
  and its publish) is stepped over by its length; the complete block records inside it are
  indexed, since a block is valid on its own, and the scan stops inside the span at the first
  item it cannot parse. A recipe is indexed only if its own CRC matches; its blocks were
  written before it, and a block that is not there makes it dangle (§Get).
- **Torn records.** A reservation whose value never arrived (the daemon died between steps 1
  and 3) leaves a head with a CRC of zero. If it is the last record, the file ends before the
  record does: it is the torn tail. Otherwise later bytes cover its range, the CRC does not
  match, and it is skipped and counted. A crash can leave several unsealed packs (the active
  one and those whose seal was deferred); each is scanned.
- **Hint entries past EOF are skipped.** The check uses the pack size at open time
  (`TestHintPastEOF`). Hint entries are never checked against the pack's contents.
- **The later record wins:** higher pack id, then higher offset. The replaced bytes leave the
  old pack's `live`. Blocks follow the same rule, so after a restart the indexed copy of a
  block can be one that a PUT wrote but did not index (§Put step 5); the bytes are the same.
- A run of zero bytes at the end of an unsealed pack (common after power loss) has no magic:
  the scan stops there and it is truncated. Lengths are bounded before anything is read, so a
  corrupt header allocates at most `25 + 255 + 4096` bytes plus the value or recipe it claims,
  which must fit in the file; a block record is at most `49 + blockMax` bytes. A span's body is
  not read as a whole.
- In a central shard, every entry a purge rule matches is dropped once all packs are loaded
  ([ecd-remote.md §Purges](ecd-remote.md#purges)).

### Old packs

(B2.) A pack whose first record is `EKR1` or `EKRD` was written before B2: its values are what
ec sent then (a length header and a zstd frame), which version-2 clients would take as raw
bytes. `load` removes such a pack and its hint and logs `pack %06d: old format, removed`, once
per pack. A store from before B2 therefore starts empty, without any manual step. A pack that
starts with anything else is loaded as above.

### Each start makes a new pack

(The Rust port deletes empty packs at open and at close and kicks the demoter after rotate: adopted Q-STORE-2 and Q-STORE-5.)


`rotate(last + 1)` always creates a new empty active pack, even when the newest pack is almost
empty (Q-STORE-2). Verified with the Go daemon: start, `PUT`, stop, start, stop leaves
`000001.pack`, `000001.hint`, `000002.pack` (0 bytes) and `000002.hint` (0 bytes).

## Budgets, victims, demotion and eviction

### Demoter loop

```
demoter():                                         # one goroutine, started by OpenStore
    for each receive on demote (until the channel is closed):
        loop:
            lock mu; (p, ok) = victim(); unlock mu
            if not ok: break
            if moveDown(p) fails with err: log "pack %06d: <err>"; break
    signal done
```

Victim choice and the move are not atomic. Between them, `used` may change and Puts may
happen, but only the demoter moves or deletes packs.

### victim()

Called with `mu` held (`store.go:361-386`):

```
for t in 0 .. len(tiers)-1:
    if tiers[t].Budget <= 0 or tiers[t].total <= tiers[t].Budget: continue
    cands = [p in packs where p.tier == t and p != active
             and p.outstanding == 0 and p.sealed]          # adopted Q-STORE-16
    if cands empty: continue                        # e.g. only the active pack is over budget
    stale(p) = p.live * 2 < p.size                  # strictly more than half dead
    sort cands by: stale first; then used ascending; then id ascending
    return cands[0]
return none
```

- The first over-budget tier (in tier order) that has a candidate is served first.
- A 0-byte pack is never stale (`0 < 0` is false).
- Pinned by `TestEvictOldestPack`, `TestEvictKeepsReadPack`, `TestEvictSupersededFirst` (a
  stale pack goes first even when its `used` is in the future) and `TestTiers`.

### moveDown(p)

The last tier evicts (`store.go:391-405`). In Go everything ran under `mu`, walked the whole
index and removed the files under the lock. Since 2026-12-31 (adopted with the seal outside the
lock):

```
read p's hint, without the lock                   # the keys and hashes it lists
lock mu
live = p.live
delete every index entry with pack == p.id        # those the hint lists; if any entry of p is
delete every block entry with pack == p.id        #   left, the whole index and block index (B2)
delete packs[p.id]; tiers[last].total -= p.size
unlock
remove .pack and .hint                            # without the lock; errors ignored
log "evicted pack %06d (%d MiB, %d MiB live)" (p.size>>20, live>>20)
```

The files are unlinked after the pack has left `packs` and the index, so nothing can find it
any more, and readers keep their descriptors. A crash between the unlock and the unlink leaves
the files, and the next start loads the pack again: its keys come back as if eviction had not
happened (as Q-STORE-8 brings older records back).

Older records of the same keys in other packs are **not** re-indexed. Those keys miss until a
restart brings them back (Q-STORE-8). Recipes in other packs that name an evicted block are left
in the index and miss when read (§Get). Demotion changes no block entry: they name the pack by
id.

Any other tier demotes (`store.go:406-427`):

```
to = tiers[from+1].Dir
for ext in [pack, hint]:                           # without the lock
    moveFile(from/%06d.ext, to/%06d.ext)           # error -> return it (the demoter logs and stops)
file = open(to/%06d.pack, O_RDWR)                  # error -> return it
chtimes(to/%06d.pack, atime unchanged, mtime = p.used)   # error ignored
lock mu
p.file = file; p.tier = from+1
tiers[from].total -= p.size; tiers[from+1].total += p.size
unlock
remove from/%06d.pack, from/%06d.hint              # errors ignored; without the lock (2026-12-31)
log "demoted pack %06d to %s (%d MiB, %d MiB live)" (id, to, size>>20, live>>20)
```

Go removed the old files and logged under the lock. A crash between the unlock and the unlink
leaves the pack in both tiers, as a crash before the switch does.

`moveFile(from, to)` (`store.go:430-453`):

```
if link(from, to) succeeds or fails with EEXIST: return ok       # Q-STORE-10
copy from -> to + ".tmp" (create/truncate); on copy error remove tmp
close; rename(to + ".tmp", to)
```

There is no fsync anywhere (Rust port: see adopted Q-STORE-7). Reads keep coming from the old file until the switch. A crash
between the copy and the switch leaves the pack in both tiers, and the next start deletes
the slower copy.

### Close

`Close()` (`store.go:482-491`): (adopted 2026-12-08) refuse further PUTs to the queue with
`store closed`, store every PUT the queue holds and end its workers (§Put queue). Then set
`closed` under the lock, close the `demote` channel, and
**wait until the demoter has finished every pending demotion and eviction** (its inner loop
runs until no victim is left). Then wait until no reservation is outstanding (PUTs that
reserved before Close still publish) and no seal is running, and seal the active pack (adopted
Q-STORE-2: delete it if it is empty; since 2026-12-31 its hint is written without the lock, as
any seal is, and its error is Close's). File descriptors
are not closed. A Put after Close returns `store closed` (`TestPutAfterClose`). Gets keep
working until the process exits.

## Durability

This section describes the Go daemon. The Rust port adds fsync on seal and demotion (adopted Q-STORE-7).


- **No fsync**, of data or of directories. A crash of the daemon alone loses nothing that
  `write(2)` accepted. A power loss can lose any suffix of recent writes and renames.
- (Adopted 2026-12-08.) **A crash loses the PUT queue.** A PUT that was answered but not yet
  stored (§Put queue) is lost if the daemon dies before storing it; its spooled body is an
  unlinked file and goes with it. `Close` stores the queue, so a clean shutdown loses nothing.
- **Checksums** (adopted Q-STORE-6). A scan indexes a record only if its CRC matches, and a
  GET checks the CRC of what it sends (§Integrity). Hint entries are not checked against the
  pack at load; the first GET of each entry is.
- What recovery guarantees: `Get` never promises bytes beyond EOF as seen at load. Index
  entries and block entries come only from complete-looking records or from hint entries that
  fit. Every block a GET sends is checked against its CRC, its recipe's hash and its raw length,
  and the blocks must add up to the recipe's length, so a value is either served whole or not
  at all. The model
  invariant `indexSound` holds even after power loss: every served value is one that was
  acknowledged under that key, as long as the bytes on disk are the bytes written.
- What it does not guarantee: after power loss a key can come back with an **older** value
  (Q-STORE-7). With deferred seals this can happen even with fsync on seal: a pack sealed
  after the next pack superseded one of its keys leaves the key out of its hint, and if power
  loss then takes the newer, unsynced record, the key falls back to an older pack still
  (`spec/store.qnt` `witnessPowerLossFallback`). The value served is always a complete one
  for that key.

---

## Quirks

### Q-STORE-1: Hint entries are written in nondeterministic order

**Current behavior**: `seal` iterates a Go map, so the entry order of a hint differs from run
to run for the same index contents.

**Impact**: Hint files are not byte-reproducible. The order has no meaning when the file is
read (keys are unique per hint).

**Recommendation**: **ADOPTED (signed off 2026-11-17).** Write entries sorted by record offset. Readers
MUST accept any order, so Go and Rust files remain mutually readable. "Byte-compatible" for
hints MUST mean "same set of entries".

### Q-STORE-2: Each restart leaves a new pack

**Current behavior**: `OpenStore` always rotates to `last+1`. A start followed by a stop with
no PUTs leaves a 0-byte pack and a 0-byte hint. A start with a few PUTs leaves a small sealed
pack that is never appended to again.

**Impact**: Packs pile up (`packs=` grows) for daemons that restart often. 0-byte packs are
never stale, and leave only by LRU eviction or demotion.

**Recommendation**: **ADOPTED (signed off 2026-11-17).** Two rules, which together stop empty packs piling up
without ever reusing a pack id:
1. `Close` with an active pack of size 0 removes `%06d.pack` instead of sealing it (no hint).
2. At the end of `OpenStore`'s load loop (before `rotate`), every loaded pack of size 0 is
   deleted with its hint, in any tier, and dropped from `packs`. `last` still counts it, so
   the new active pack is `last + 1` and ids stay monotonic. Each deletion is logged as
   `removed empty pack %06d`.
Small non-empty packs from short runs are kept as they are. Model: `spec/store.qnt`
`DROP_EMPTY_PACKS = true` (invariant `noEmptySealedPacks`).

### Q-STORE-3: Pack ids above 999 999 cannot be parsed and are leaked

**Current behavior**: `%06d` writes 7 digits for ids of 1 000 000 and above, but
`Sscanf("%06d.pack")` reads at most 6 digits and then fails. Such packs are skipped
**silently**. They are never indexed, counted, demoted or evicted, and they stay on disk
forever. Worse, `last` then stops at 999 999 or below, so `rotate(last+1)` can hit an existing
file through `O_EXCL`, and `OpenStore` fails. The daemon exits 1 with
`open …/1000000.pack: file exists` on every start until someone removes the files.

**Impact**: Reaching this takes about a million packs or restarts (256 TB written, or a
million restarts), so it is unlikely but permanent once it happens.

**Recommendation**: **ADOPTED (signed off 2026-12-31).** A pack name is any run of decimal
digits followed by `.pack` that is the id's own `%06d.pack` name (§OpenStore, Pack names), so
`1000000.pack` and every longer id up to 4 294 967 295 are loaded, counted, demoted and
evicted like any other pack, and `last` passes 999 999. Writing still uses `%06d`.

### Q-STORE-4: A load failure leaves partial state and does not update `last`

**Current behavior**: The failures and what they leave behind:

- `open` or `fstat` fails (for example `EACCES`): nothing is registered. `last` is not
  updated.
- `ftruncate` or `seal` fails (read-only filesystem, ENOSPC) after `packs[id]` was set: the
  pack stays in `packs` and its records stay in the index. The pack is also counted in
  `total` if the seal failed, but not if the truncate failed. `last` is not updated.

In both cases, if the failing pack has the highest id (which is typical for the unsealed pack
that was active), `rotate(last+1)` names that very file, `O_EXCL` fails, and the daemon exits
1. If a lower id fails late, the pack is half-registered with no hint. A copy of the same id
in a slower tier is then deleted as a "duplicate". Once this hintless sealed pack is chosen
as victim, demoting it fails at the hint link (`ENOENT`) after the pack file was already
linked. The demoter logs the error and stops, and every later kick retries the same victim,
so tier 0 stays over budget.

**Impact**: One unwritable or unreadable pack file can stop the daemon from starting or
disable demotion.

**Recommendation**: **ADOPTED (signed off 2026-12-31).** Unregister on failure and update
`last` from every parsed id (§OpenStore, Load failures): a pack whose load fails is not in
`packs`, its records and blocks leave the index, the older entries they had replaced come back,
and it is not counted in its tier's total. `last` counts every pack name, loaded or not, so
`rotate(last + 1)` cannot collide with a failed pack, and no half-registered hintless pack is
ever a victim. A slower tier's copy of a failed id is loaded instead of deleted.

### Q-STORE-5: The demoter is not kicked at startup and only Put kicks

**Current behavior**: `OpenStore` starts the demoter without a kick. Only a `Put` that leaves
tier 0 over budget kicks it. A store that starts over budget (after `EKACACHED_SIZE` was lowered, or
after a cold tier came back) stays over budget until such a Put. A tier 1 that is over budget
while tier 0 is not is never reduced. The model shows this with the failing invariant
`idleWithinBudgetEvenAfterStart`.

**Impact**: Disk use can exceed the configured budget indefinitely on a read-mostly host.

**Recommendation**: **ADOPTED (signed off 2026-11-17).** `OpenStore` MUST kick the demoter once after `rotate`,
so any tier that starts over budget is reduced without waiting for a Put. victim() already
covers every bounded tier, so an over-budget cold tier is handled too. Model:
`spec/store.qnt` `KICK_AT_START = true` (`idleWithinBudgetEvenAfterStart` then holds).

### Q-STORE-6: No record checksums

**Current behavior**: Records and hints carry no checksum. Garbage that parses is indexed as
data. In particular, zero-filled blocks at the end of an unsealed pack (typical after power
loss on delayed-allocation filesystems) scan as a series of 8-byte records with key `""` and an
empty value. The empty key cannot be requested over the protocol, but it counts in `keys=`
and is written to hints. A corrupt `keylen` makes the daemon allocate up to 4 GiB.

**Impact**: Silent corruption of values is possible, though values are zstd frames, so ec's
decompression usually rejects them. There is also a chance of an OOM at startup.

**Recommendation**: **ADOPTED (signed off 2026-12-01).** Every record carries a CRC32C of
bytes 8 .. end, plus its write time and writer (§Pack file format). The scan skips records
whose CRC does not match and stops at anything without a magic; a GET checks the CRC while it
streams (§Integrity). Packs of the old format are not readable.

### Q-STORE-7: Without fsync, superseded values can come back after power loss

**Current behavior**: Nothing is fsynced. After power loss, the newer pack that holds the
latest record of a key can lose that record, while an older sealed pack, long since on disk,
still has the earlier record. At load, the newer entry is missing (scan) or skipped (hint
past EOF), so the older value is served. The model shows this with the witness
`witnessPowerLossFallback`, and `newestWins` holds only without power loss. A hint renamed
into place can also be empty or short after power loss, in which case that pack's keys are
silently missing.

**Impact**: A key may return a stale value. ec's keys are content hashes in practice, so a
stale value is usually still correct.

**Recommendation**: **ADOPTED (signed off 2026-11-17).** **fsync on seal and on demotion** (not per PUT):
- `seal(p)`: `fsync` the pack file. Write `%06d.hint.tmp`, flush, `fsync` it, close, rename it
  to `%06d.hint`, then `fsync` the tier directory. An fsync error is a seal error (same
  handling as a Flush error today). A PUT that is about to rotate MAY first flush the active
  pack's data through a separate descriptor, with no lock held and its result ignored, so that
  the fsync under the write lock has little left to write (2026-11-21). The fsync in `seal`
  stays, and so does its ordering before the hint; files and errors are unchanged. Since the
  seal runs without the lock (§Seal, 2026-12-31) nothing waits for that fsync, and the Rust
  port no longer flushes ahead of it.
- `moveDown` into a non-last tier: after the copy path, `fsync` `to.tmp` before the rename.
  After both files are in place (linked or copied), `fsync` the destination directory before
  taking the lock for the switch, so the source is removed only once the destination is
  durable.
- The active pack is still not fsynced per PUT. After a power loss the most recent PUTs to it
  can be lost, and for such a key an older value from a sealed pack is served. A sealed pack
  never loses records, so the Go fallback where a sealed pack's hint points past its truncated
  end is gone. Model: `spec/store.qnt` `FSYNC_ON_SEAL = true`. Since deferred seals
  (adopted Q-STORE-16, 2026-12-01) `witnessPowerLossFallback` is reachable again: a pack whose
  seal waited for a slow PUT can be sealed after a newer pack superseded one of its keys, and
  that newer record may be lost (§Durability). `indexSound` still holds.

### Q-STORE-8: Evicting a newer pack hides older values until a restart

**Current behavior**: Eviction deletes the index entries that point into the evicted pack. It
does not look for older records of those keys in surviving packs. After a restart, those
older records are indexed again from their packs' hints (they were live when those packs were
sealed). A key that missed before the restart therefore hits after it, with an older value.
No power loss is needed for this.

**Impact**: Hit or miss behavior is not stable across restarts. The value is an old one.

**Recommendation**: keep as-is.

### Q-STORE-9: Pack name parsing is loose and can delete a live hint

**Current behavior** (the Go daemon; checked with Go 1.25): `Sscanf("%06d.pack")` skips
leading white space, reads 1 to 6 digits, needs `.pack` next and ignores anything after it:

| Basename | Parsed id |
|---|---|
| `000042.pack` | 42 |
| `42.pack` | 42 (then `load` opens `000042.pack`) |
| ` 00042.pack` (leading space) | 42 |
| `000042.pack.pack` | 42 (trailing text ignored) |
| `999999.pack` | 999 999 |
| `1000000.pack`, `0000042.pack` | skip (at most 6 digits are read, then `.pack` must follow) |
| `+00042.pack`, `-00001.pack`, `abc.pack` | skip |

So `42.pack`, ` 00042.pack` and `000042.pack.pack` all parse as id 42. If `000042.pack` also exists, it sorts first and loads. The stray file is then
treated as a duplicate, and the daemon removes the stray file **and `000042.hint`**, the hint
of the live pack. The next start scans pack 42 instead (data is kept). If no `000042.pack`
exists, `load` fails to open it and logs `(skipped)`.

**Impact**: Foreign files in the pack directory have surprising effects.

**Recommendation**: **ADOPTED (signed off 2026-12-31).** Strict parsing (§OpenStore, Pack
names): only the id's own name `%06d.pack` is a pack, with `%06d.hint` as its hint. `42.pack`,
`0000042.pack`, ` 00042.pack` and `000042.pack.pack` are foreign files: skipped silently,
never opened or deleted, and not counted in `last`. As an id has one name per directory, two
names never map to one id in a tier, and the only duplicate left is a slower tier's copy, whose
deletion removes the hint in that slower tier, never the live pack's.

### Q-STORE-10: Demotion accepts an existing destination file

**Current behavior**: `moveFile` treats `EEXIST` from `link` as success, without checking
that the existing file is the same pack. The daemon then opens the destination and points the
pack at it.

**Impact**: In normal operation the destination cannot exist, because ids are unique and
leftovers are deleted at startup. With a stale file that could not be loaded or deleted, the daemon could
serve bytes from an unrelated file.

**Recommendation**: keep as-is.

### Q-STORE-11: A rotate that fails after sealing leaves a stale hint

**Current behavior**: `rotate` seals the active pack first and then creates the new pack with
`O_EXCL`. If the create fails, the old pack is still active but now has a hint. PUTs that
would rotate fail. Smaller PUTs that still fit are appended after the point where the hint
ends. If the daemon then crashes, those records are not loaded, because a pack with a hint is
not scanned.

**Impact**: Only reachable through the collisions in Q-STORE-3 and Q-STORE-4.

**Recommendation**: **ADOPTED (signed off 2026-12-31).** `rotate` creates the new pack first
(§Rotate): if the `O_EXCL` create fails, nothing has changed, the old pack is still active
with no hint, and the PUT fails. Only once the new pack is active is the old one's seal queued,
so no pack ever has a hint while it can still grow, and a crash leaves an unsealed active pack
to be scanned whole. A seal error no longer fails the rotation: it is logged and retried at the
next one, as a deferred seal's is (§Seal).

### Q-STORE-12: Seal and eviction walk the whole index under the write lock

**Current behavior**: Both `seal` (on every rotation) and eviction iterate over the entire
index while holding `mu` exclusively, which blocks all Gets.

**Impact**: Latency spikes in proportion to the number of keys on each rotation.

**Recommendation**: keep the observable behavior. The Rust implementation MAY use a per-pack
key set, because the results are identical. **ADOPTED (signed off 2026-12-31)** together with
moving the hint write and the unlinks out of the lock: a seal reads the keys and hashes
indexed into its pack, an eviction reads the pack's hint without the lock, and either walks the
whole index only if those do not account for every entry of the pack (§Seal, §moveDown).

### Q-STORE-13: Shutdown waits for every pending demotion

**Current behavior**: `Close` waits until the demoter has no victim left. Cross-filesystem
copies of 256 MiB packs can make shutdown take minutes, and a second SIGTERM is ignored
(Q-DAEMON-6).

**Impact**: Slow shutdown. If a supervisor sends SIGKILL, the active pack is left unsealed,
which the next start handles by scanning it.

**Recommendation**: keep as-is.

### Q-STORE-14: Packs must be writable to load

**Current behavior**: `load` opens every pack, sealed ones included, with `O_RDWR`. Sealed
packs in a read-only cold tier fail to open and are skipped, with a log line.

**Impact**: A tier cannot be mounted read-only.

**Recommendation**: keep as-is.

### Q-STORE-15: Errors in a hint stop its load silently

**Current behavior**: A short read or I/O error in a hint ends the hint loop without an error.
Entries after that point are missing, the pack's `size` still counts fully, and its `live`
is low, so the pack looks stale and becomes an early victim.

**Impact**: Silent loss of index entries.

**Recommendation**: keep as-is.

### Q-STORE-16: Put holds the store lock while it copies the body

**Current behavior**: Go's `Put` takes the exclusive lock, then writes the header and copies
the whole body (up to 2 GiB from a spool file) into the active pack before it releases it.
Every GET and PUT waits for the copy.

**Impact**: One large or slow PUT stalls the whole store. On a central server with many
clients this caps throughput at one write at a time.

**Recommendation**: **ADOPTED (signed off 2026-12-01).** Three steps (§Put): reserve the range
and write the head under the lock, write the value and the CRC without it, publish under the
lock. A pack with reservations in flight is sealed by its last publish, is never a victim, and
Close waits for it. A failed write gives its range back when nothing was reserved after it, and
is marked dead (`EKRD`) otherwise. Model: `spec/store.qnt` `doReserve`, `doWrite`,
`doPublish`, `doFail` (invariants `sealAfterPublish`, `sealedHaveHints`, `diskWithinRanges`).

---

## Disagreements with `spec/store.qnt` and `spec/blocks.qnt`

- **Demotion onto an existing file.** The model's `demoteEffect` overwrites any destination
  (`files.put(...)`). The code keeps an existing destination (Q-STORE-10). This only matters
  with foreign files. The model now carries a comment explaining why the two are equivalent for
  the states it explores.
- **Write-once results.** The model's `Put` always replaces the key's value. The code drops a
  PUT of a write-once key that is indexed or claimed (§Write-once results, adopted 2026-12-14),
  so for those keys the first stored value stays where the model would keep the last. The
  replay in `tests/store_itf.rs` opens its store without write-once, as the central store does.
- **Not modeled.** The model has no I/O failures (Q-STORE-4, Q-STORE-11) other than a PUT
  body that ends early with nothing written, no file names (Q-STORE-3, Q-STORE-9), no hint
  read errors (Q-STORE-15), no writers (every record has the local, empty writer), no purges,
  and no GET-time CRC failures (the bytes on disk are the bytes written). Its `openStore`
  iterates ids `1..maxId` numerically, which matches the code's lexical order only while every
  id is at most 999 999.
- **Seals and unlinks outside the lock** (2026-12-31). `store.qnt` queues a seal (`sealing`)
  and writes the hint in one later step (`doSeal`), with the entries as they stand then; the
  code reads the entries under the shared lock and writes the file afterwards, which differs
  only by entries dropped in between (§Seal). The replay runs seals by hand (`manual_seals`). An
  eviction's unlink after the switch is one step with it in the model, so a crash between them
  (the pack loads again) is not explored. `blocks.qnt` still seals in the rotation.
- **Two models.** `store.qnt` has value records only, and its traces drive
  `tests/store_itf.rs`; `blocks.qnt` models spans, block and recipe records, the block index,
  reuse at reserve, publish, dangling recipes, torn spans and the torn tail, but not value
  records, budgets, victim order, recency or the unlocked copy of a demotion (any sealed, idle
  pack may be demoted or evicted, and a demotion is one step). Its blocks are their hashes and
  its lengths are abstract; compression and the probe of `putBlocks` steps 1 and 2 are not
  modelled, since step 3 decides what is fresh whatever the probe saw. It has no trace replay
  yet.
- **CRCs are abstract.** A record's state says whether its value and CRC were written; a CRC
  computed over a range that was never written is taken never to match. Power loss drops whole
  records, not parts of one.
- Everything else (record and hint layouts, reservations, deferred and queued seals, failed writes,
  rotation, `live`, totals, victim order, later-record-wins, torn and skipped records,
  past-EOF skipping, empty packs, the kicks, power-loss fallback) matches the code; the replay
  (`crates/ekacached/tests/store_itf.rs`) checks it step by step.

## Open questions

1. Is a hint's entry order meant to carry any meaning (for example, for a future compaction
   pass)? The code gives it none.
2. Should a key that misses because its newest pack was evicted come back after a restart
   (Q-STORE-8)? This is intended only if values are content-addressed. The store cannot tell.
3. Which Go toolchain is normative for `os.Chtimes(zero atime)`? The Go 1.25 standard
   library documents that a zero `time.Time` leaves that timestamp unchanged. `go.mod` says
   `go 1.22`, and it was not checked whether older toolchains behave the same way. This
   document assumes "unchanged".
