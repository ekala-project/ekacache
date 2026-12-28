# ec stats

Show what `ecd` is doing: lookups, how many compiles hit and why the others missed, how much
compiler time the hits saved, slots in use, and how full the store is.

```text
usage: ec stats [--admin <ip:port>]
```

```console
$ ec stats
ecd 0.3.0 at 127.0.0.1:9643, up 3d 4h

Lookups:  18234 gets, 15022 hits (82.4%), 3480 puts
Slots:    6 of 16 in use, 0 waiting

Queries:
  C/C++:        3120 queries, 2580 hits (82.7%)
                540 misses: 410 new-key, 110 inputs-changed, 20 object-gone
                saved 12h 34m CPU, 9h 2m wall over 2400 timed hits
  Rust:         610 queries, 402 hits (65.9%)
                208 misses: 150 new-key, 52 inputs-changed, 6 object-gone
                saved 1d 1h CPU, 4h 10m wall over 402 timed hits

Store:
  Entries:      41877 in 37 packs
  Main tier:    8.2 GiB of 50.0 GiB (16.4%)
  Live:         7.8 GiB of 8.2 GiB (95.4%)
  Write queue:  empty
  Duplicates:   120 dropped
  Errors:       none
```

## Where the figures come from

`ec stats` prefers the [admin endpoint](../operating/monitoring.md#metrics-and-health-checks),
and falls back to the socket.

1. **The admin endpoint** (`/metrics`). Its address is `--admin`, or else `admin_listen` in
   the file `EKACACHED_CONFIG` names, or else in `/etc/ekacache/ecd.json`, which is where the
   [NixOS module](../setup/nixos.md) puts the config. That last file describes the system
   daemon, so it is skipped when `EKACACHE_SOCK` points somewhere else. An address on every
   interface (`0.0.0.0` or `[::]`) is reached on loopback. The endpoint has no
   authentication, so any user can run `ec stats` this way.
2. **The socket** (`STATS`, at `EKACACHE_SOCK`), when there is no admin address or the
   endpoint cannot be reached. This works without `admin_listen`, but it shows fewer figures:
   no version, uptime, slot limit, tiers, write queue or errors. On Linux, `ecd` answers only
   root, its own user and build users, so you need `sudo`:

   ```console
   $ sudo ec stats
   ecd at /nix/var/nix/ekacache/socket

   Lookups:  18234 gets, 15022 hits (82.4%), 3480 puts
   Slots:    6 in use, 0 waiting

   Queries:
     C/C++:        3120 queries, 2580 hits (82.7%)
                   540 misses: 410 new-key, 110 inputs-changed, 20 object-gone
                   saved 12h 34m CPU, 9h 2m wall over 2400 timed hits
     Rust:         610 queries, 402 hits (65.9%)
                   208 misses: 150 new-key, 52 inputs-changed, 6 object-gone
                   saved 1d 1h CPU, 4h 10m wall over 402 timed hits

   Store:
     Entries:      41877 in 37 packs
     On disk:      8.2 GiB
     Live:         7.8 GiB of 8.2 GiB (95.4%)
   ```

If the endpoint fails, `ec stats` says why on stderr and asks the socket instead:

```text
ec: stats: http://127.0.0.1:9643/metrics: Connection refused (os error 111); asking the socket
```

## Reading the report

| Line | Meaning |
|---|---|
| `up` | time since `ecd` started; the counters below count from then. `, draining` follows during a [shutdown with a config](../setup/central-cache.md#shutting-down) |
| `Lookups` | lookups (`gets`), the ones that found their entry (`hits`) and stores (`puts`). Each compile makes several lookups, and some miss even when the compile hits, so this rate is not the share of compiles that hit. `Queries` has that |
| `Slots` | compile slots in use, of the limit (`EKACACHED_SLOTS`), and requests waiting for one |
| `Queries` | per tool (C/C++, Rust, Go), the compiles that asked the cache and how many hit. The misses are split by reason, named as in the [per-compile log](../operating/monitoring.md#per-compile-log): `new-key` (never stored; expected for new code or flags), `inputs-changed` (a file the stored compile read has changed, or for Rust an environment variable), `object-gone` (the result was evicted; a store that is too small shows here). Invocations that never ask the cache (`uncacheable`, links that run) are not counted; `Queries:  none` means none yet |
| `saved` | the compiler time the hits did not spend, as CPU time and as wall-clock time, from what each entry's compile cost when it was stored. A hit counts only if its entry records a cost, so entries stored by an earlier version count as hits but save nothing; the number of timed hits says how many counted. Hits that run in parallel each count in full, so this is machine time saved, not build time. Rust's CPU time can be well above its wall time, because rustc generates code on several threads. Go has no `saved` line |
| `Entries` | entries in the index, and the pack files holding them |
| `Main tier`, `Cold tier` | bytes of pack files in each [tier](../operating/store.md), against its budget (`EKACACHED_SIZE`, `EKACACHED_COLD_SIZE`) |
| `Live` | bytes of stored values (and blocks) still in use, out of all pack bytes. The rest is record framing and entries since replaced, freed when their pack is evicted |
| `Write queue` | stores answered but not yet written. It should drain within moments |
| `Duplicates` | stores of a result that was already stored, dropped ([write-once results](../setup/security.md#results-are-write-once)) |
| `Errors` | checksum errors (a disk going bad), dangling lookups (a value whose block was evicted), verify errors (a compressed block that did not decode back) and failed writes (usually a full disk). See [Monitoring](../operating/monitoring.md#the-daemon-log) |

A central server shows a `Central store:` section, with no lookups, slots, queries, write
queue or duplicates.

## Exit status

| Case | Exit |
|---|---|
| the report was printed, from either source | 0 |
| the socket could not be reached, hung up, or sent a bad reply | 1, with a message |
| a usage error, or an `--admin` address that is not `ip:port` | 2 |
