# The store on disk

## Layout

| Path | Contents |
|---|---|
| `$XDG_CACHE_HOME/ekacache/packs/` (default `~/.cache/ekacache/packs/` of `ecd`'s user) | the main tier |
| `$EKACACHED_COLD/` | the cold tier, if configured |
| `NNNNNN.pack` | data: an append-only file of up to about 256 MiB |
| `NNNNNN.hint` | the index of a sealed pack |

`ecd` writes new entries to one *active* pack at a time. When it is full, `ecd` seals it,
writes its hint file, and starts a new one. Each start of `ecd` also begins a new active
pack.

Limits: a single value can be at most 2 GiB, and a key at most 4096 bytes.

Values of up to 2047 bytes are stored whole. A longer value is cut into blocks of 2 to 16 KiB
at points chosen by its content, and the store keeps each distinct block once: a value that
shares most of its bytes with one already stored (an object rebuilt after a small change, the
same file under another key) costs only its new blocks and a short list of their hashes. Each
block is compressed with zstd when that makes it shorter. A block is shared only within the
main tier: a value that needs a block held only in the cold tier writes it again.

`ecd` answers a write as soon as it has received the value, and stores it in the
background: cutting, compressing and writing do not hold up the compile that sent it. A read
of a value still waiting to be stored waits for it. At most 64 MiB of waiting values are kept
in memory; beyond that they wait in unlinked temporary files in the main tier. If `ecd` falls
more than 1 GiB (or 16 384 values) behind, new writes wait for room before they are answered.
The `ekacache_store_queue_*` metrics show the backlog ([Monitoring](monitoring.md)).

**Keep the pack directories for `ecd` alone.** Don't put other files in them. Stray files
whose names look like packs can confuse startup or stop eviction.

## Staying within budget

When a write takes the main tier over `EKACACHED_SIZE`, a background task moves whole
packs out, never the active one. It picks:

1. packs that are more than half superseded by newer values;
2. then the least recently read;
3. then the oldest.

They move to the cold tier, or are deleted if there is none. The cold tier is trimmed the
same way, by deletion. Read recency is kept in the packs' modification times, so it
survives restarts.

Eviction works on whole packs. After a restart, a key whose newest value was evicted can
come back with an older value, if an older copy survives in a pack that was kept. That
older value is still validated like any other entry.

Evicting a pack also evicts the blocks in it. A value in another pack that needs one of them
is then a miss, and its key is dropped the first time it is looked up; the
`ekacache_store_dangling_total` metric counts these.

## Crashes and power loss

- A sealed pack is synced to disk, along with its hint and the directory. Moves to the cold
  tier are synced too.
- Individual writes to the active pack are **not** synced. After a power loss, the latest
  entries can be lost, and an older value of a key can come back.
- Values that `ecd` has answered but not yet stored are lost if `ecd` is killed or crashes.
  A clean stop (SIGINT or SIGTERM) stores them first.
- Every record and block carries a checksum. At startup, `ecd` checks each pack that was
  still being written, skips records whose write was cut off (`pack N: skipped M torn
  records`), truncates a partial last record (`pack N: truncating torn tail …`) and seals it.
  The complete blocks of a value whose write was cut off are kept for later values.
- A compressed block is decoded and compared with its bytes once, when it is written; a
  block that does not decode back is stored uncompressed instead. Reads then rely on the
  checksum.
- Every read checks the checksums as the value is sent. A value that fails is dropped from
  the index and logged as `crc <key>: mismatch in pack N`; a block that fails is dropped and
  logged as `crc <key>: block <hash> mismatch in pack N`. Either way the client sees a miss.

None of this affects build correctness: every lookup is validated, and a lost entry is a
miss.

## Disk full

- A write that fails is rolled back and logged as `put <key>: <error>`. `ec` was answered
  before the write, so it reports nothing and the build carries on; the value is just not
  cached. `ekacache_store_queue_failed_total` counts these failures.
- A full disk while `ecd` is starting can make it fail to start, or stop eviction. Free
  some space or lower `EKACACHED_SIZE`. An over-budget store is trimmed at startup.

## Wiping the cache

The store is only a cache. Builds never depend on it for correctness. To start over:

```console
# systemctl stop ecd
# rm -rf /var/lib/ekacache/ekacache/packs     # i.e. $XDG_CACHE_HOME/ekacache/packs
# rm -rf "$EKACACHED_COLD"/*.pack "$EKACACHED_COLD"/*.hint   # if you use a cold tier
# systemctl start ecd
```

Stop `ecd` first. `ecd` creates the directories again when it starts. There is no command to
delete individual entries on a build host; a central server has
[purges](../setup/central-cache.md#purging-entries).

Packs written by an `ecd` from before the block store use an older format. This `ecd`
removes them when it starts, logging `pack N: old format, removed` for each, so the cache
starts empty after the upgrade with no manual step. Packs from an `ecd` built before
2026-12-01 are older still: wipe the store as above when upgrading from such a build.

## Restarts and counters

The `STATS` counters start at zero after a restart. The entries themselves survive.
