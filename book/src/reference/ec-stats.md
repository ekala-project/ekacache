# ec stats

Show what `ecd` is doing: lookups and hit rate, slots in use, and how full the store is.

```text
usage: ec stats [--admin <ip:port>]
```

```console
$ ec stats
ecd 0.2.0 at 127.0.0.1:9643, up 3d 4h

Lookups:  18234 gets, 15022 hits (82.4%), 3480 puts
Slots:    6 of 16 in use, 0 waiting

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
| `Lookups` | lookups (`gets`), the ones that found their entry (`hits`) and stores (`puts`). Each compile makes several lookups, so the rate is not the share of compiles that hit; the [per-compile log](../operating/monitoring.md#per-compile-log) has that |
| `Slots` | compile slots in use, of the limit (`EKACACHED_SLOTS`), and requests waiting for one |
| `Entries` | entries in the index, and the pack files holding them |
| `Main tier`, `Cold tier` | bytes of pack files in each [tier](../operating/store.md), against its budget (`EKACACHED_SIZE`, `EKACACHED_COLD_SIZE`) |
| `Live` | bytes of stored values (and blocks) still in use, out of all pack bytes. The rest is record framing and entries since replaced, freed when their pack is evicted |
| `Write queue` | stores answered but not yet written. It should drain within moments |
| `Duplicates` | stores of a result that was already stored, dropped ([write-once results](../setup/security.md#results-are-write-once)) |
| `Errors` | checksum errors (a disk going bad), dangling lookups (a value whose block was evicted), verify errors (a compressed block that did not decode back) and failed writes (usually a full disk). See [Monitoring](../operating/monitoring.md#the-daemon-log) |

A central server shows a `Central store:` section, with no lookups, slots, write queue or
duplicates.

## Exit status

| Case | Exit |
|---|---|
| the report was printed, from either source | 0 |
| the socket could not be reached, hung up, or sent a bad reply | 1, with a message |
| a usage error, or an `--admin` address that is not `ip:port` | 2 |
