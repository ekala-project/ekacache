# ecd remote: the network listener, protocol v2 and the central store

This document specifies the multi-client, networked side of ecd: the configuration file, the
TCP+TLS listener, protocol version 2, identities and namespaces, the central store's on-disk
layout, and the limits a network server needs. The design and its reasons are in
[`implementation/14-ecd-remote.md`](../implementation/14-ecd-remote.md). Everything here was
adopted on 2026-11-30 (decisions D1 to D7 there), and §Read-ahead on 2026-12-01, except the
section marked **R2**, which is a draft and is not implemented yet.

None of this changes the Unix socket. Without `EKACACHED_CONFIG`, ecd behaves exactly as
[ecd-daemon.md](ecd-daemon.md) and [ecd-protocol.md](ecd-protocol.md) say, apart from the two
changes that also apply locally: accept errors are retried (Q-DAEMON-5, adopted) and IDS
hashes while streaming (Q-ID-2, adopted).

The key words MUST, MUST NOT, SHOULD, SHOULD NOT and MAY are used as in RFC 2119.

---

## Roles

An ecd process has up to three roles, chosen by its arguments and its config:

| Role | Enabled by | Serves |
|---|---|---|
| local | the `<socket>` argument | protocol v0/v1 on a Unix socket: GET HAS PUT IDS SLOT DONE STATS HELLO, peer auth, local packs |
| central | one or more entries in `listen` | protocol v2 on TCP+TLS: HELLO AUTH GET HAS PUT PING STATS, identities, the central store |
| upstream | `upstream` (needs the local role) | nothing to clients: the local role's link to central servers (§Upstream) |

Roles combine freely. The local and central roles use separate stores.

## Command line and environment

```
ecd <socket>    # local role, plus whatever EKACACHED_CONFIG adds
ecd             # central role only; needs EKACACHED_CONFIG with at least one listener
```

- With exactly one argument, the behaviour of [ecd-daemon.md §Command line](ecd-daemon.md#command-line)
  is unchanged (`-h`/`--help` print the usage; anything else is the socket, Q-DAEMON-2).
- With **no** argument: if `EKACACHED_CONFIG` is set and non-empty and the config has at
  least one listener, ecd runs the central role with no Unix socket. Otherwise it prints the
  usage to stderr and exits 2, as before.
- `EKACACHED_CONFIG`: the path of the config file. Unset or empty means no config. The path
  is used as given (bytes).
- In central-only mode the local role's variables (`EKACACHED_SIZE`, `EKACACHED_COLD`,
  `EKACACHED_COLD_SIZE`, `EKACACHED_SLOTS`, `XDG_CACHE_HOME`, `NIX_STORE_DIR`) are not read.
  `$HOME` need not be set.

The usage text gains one line:

```
  EKACACHED_CONFIG     JSON file with network listeners, the central store and identities
```

## The config file

The file is JSON (RFC 8259) and is read once at startup and again on SIGHUP (§Reload).
Unknown fields anywhere are an error. All fields are optional unless the table says
otherwise.

### Top level

| Field | Type | Default | Meaning |
|---|---|---|---|
| `listen` | array of Listener | `[]` | network listeners |
| `store` | Store | none | the central store; **required** when `listen` is not empty |
| `identities` | array of Identity | `[]` | who may connect and what they may do |
| `limits` | Limits | all defaults | timeouts and caps for every listener |

### Listener

| Field | Type | Meaning |
|---|---|---|
| `address` | string, **required** | `ip:port`, `[ipv6]:port`. An IP literal: names are not resolved. Port `0` picks a free port (tests). |
| `tls` | object, **required** | `cert`: PEM file with the server certificate chain; `key`: PEM file with its private key (PKCS#8, PKCS#1 or SEC1); `client_ca` (optional): PEM file of CA certificates that client certificates are verified against. |

There is no plaintext listener. Without `client_ca`, clients can only authenticate with a
token. With it, a client certificate is **optional**: a connection without one must use a
token, and a certificate that fails verification fails the handshake.

### Store

| Field | Type | Default | Meaning |
|---|---|---|---|
| `dir` | string, **required** | | root of the central store (§Central store layout) |
| `size` | string | `"50"` | total hot budget, `<n>[M\|G\|T]` as `EKACACHED_SIZE` (no suffix = GiB, `"0"` = unbounded) |
| `shards` | integer | `16` | `1 ..= 256`; fixed when the store is created |
| `cold_dir` | string | none | root of a cold tier, sharded the same way |
| `cold_size` | string | `"0"` | cold budget, same syntax |

Each shard gets `size / shards` (integer division) of the hot budget and `cold_size / shards`
of the cold one. A non-zero budget that divides to 0 is 1 byte.

### Identity

| Field | Type | Meaning |
|---|---|---|
| `name` | string, **required** | 1 to 64 bytes of `[A-Za-z0-9._-]`; unique; appears in logs and the AUTH reply |
| `token_sha256` | string | 64 lowercase hex digits: SHA-256 of the bearer token's bytes |
| `cert_dns` | string | a client certificate valid for this DNS name (subjectAltName, as for a server name) maps to this identity |
| `cert_sha256` | string | 64 lowercase hex digits: SHA-256 of the client's end-entity certificate (DER) |
| `read` | array of namespace | `[]`: namespaces GET and HAS search, in this order |
| `write` | namespace or `null` | `null`: the one namespace PUT writes; `null` makes the identity read-only |
| `max_connections` | integer | `0` = only the global cap; else at most this many authenticated connections at once |

At least one of `token_sha256`, `cert_dns`, `cert_sha256` MUST be present. No two identities
may have the same `token_sha256` or the same `cert_sha256`. `write` need not appear in `read`:
a host that writes `pr-123` but reads only `ci` is valid.

A **namespace** is 1 to 64 bytes of `[a-z0-9._-]`, starting with a letter or digit.
Namespaces are not declared: any name used in an identity exists.

### Limits

| Field | Type | Default | Meaning |
|---|---|---|---|
| `max_connections` | integer | `1024` | open network connections, all listeners together, authenticated or not |
| `handshake_timeout_ms` | integer | `10000` | from accept until authentication is complete |
| `idle_timeout_ms` | integer | `300000` | waiting for the next request line |
| `io_timeout_ms` | integer | `30000` | one read or write inside a request (a body, a reply) making no progress |
| `max_put_memory` | string | `"1G"` | PUT bodies held in memory, all connections together, same syntax as `size` (`"0"` = unlimited) |

Integers are JSON integers in `1 ..= 2^31-1` (`max_connections` per identity also allows
`0`). A timeout of `0` is an error.

### Config errors

Every problem with `EKACACHED_CONFIG` at startup prints one line to stderr and exits **2**,
before any store is opened or socket created:

```
ecd: config <path>: <message>\n
```

`<path>` is the variable's value. The messages for the rules above are:

| Problem | `<message>` |
|---|---|
| the file cannot be read | the OS error, as Go would print it (`open <path>: no such file or directory`) |
| not JSON, wrong type, unknown field, missing required field | serde_json's message (informative, not normative) |
| `listen` not empty, no `store` | `listen needs a store` |
| bad `address` | `listen address "<a>": want ip:port` |
| bad budget string | `store size "<v>": want <n>[M\|G\|T], 0 = unbounded` (likewise `store cold_size` and `limits max_put_memory`) |
| `shards` out of range | `store shards <n>: want 1..256` |
| bad identity name | `identity "<n>": bad name` |
| duplicate identity name | `identity "<n>": duplicate name` |
| no credential | `identity "<n>": needs token_sha256, cert_dns or cert_sha256` |
| bad hex | `identity "<n>": token_sha256 must be 64 lowercase hex digits` (or `cert_sha256`) |
| duplicate token or fingerprint | `identity "<n>": token_sha256 already used by "<m>"` (or `cert_sha256`) |
| bad namespace | `identity "<n>": bad namespace "<ns>"` |
| a timeout of 0 or an integer out of range | `limits <field>: out of range` |
| PEM file unreadable or empty | `tls <field> <file>: <error>` |
| `cert_dns` not a DNS name | `identity "<n>": bad cert_dns "<v>"` |

## Central store layout

```
<dir>/SHARDS            # "<n>\n", written when the store is created
<dir>/shard-000/        # a v1 pack store (ecd-store.md), one per shard
<dir>/shard-001/
...
<cold_dir>/shard-000/   # the cold tier of shard 0, if cold_dir is set
```

- At startup, if `<dir>/SHARDS` does not exist, ecd creates `<dir>` (mode 0755, like
  `MkdirAll`) and writes `SHARDS` with the configured count. If it exists, its content MUST be
  exactly the configured count in decimal followed by `\n`; otherwise ecd logs
  `central store <dir>: has <m> shards, config says <n>` and exits 1. Changing the shard
  count needs a new, empty store.
- Each shard is an independent store as in [ecd-store.md](ecd-store.md), with tiers
  `[<dir>/shard-NNN (hot budget / n), <cold_dir>/shard-NNN (cold budget / n)]`. Shards are
  opened in order; a shard that fails to open is fatal (exit 1, the store's message).
- **Stored key.** An entry the network writes under namespace `ns` and wire key `k` is stored
  under the key `ns + "/" + k`. Namespaces contain no `/`, so the split is unambiguous.
- **Shard choice.** `shard = FNV-1a-64(stored key) mod n`, with offset basis
  `0xcbf29ce484222325` and prime `0x100000001b3`.

  | Stored key | FNV-1a-64 | shard (n = 16) |
  |---|---|---|
  | `ci/o/abc` | `0xa4314d3d3ac76c90` | 0 |
  | `a/k` | `0xe620ba190468c016` | 6 |

- Records are v1 records in R1. **R2** makes new central packs v2 (§R2: v2 records).

## Protocol version 2

Protocol v2 is spoken only on network listeners, inside TLS. A Unix socket client that sends
`HELLO 2` still gets `OK 1`: the local daemon's highest version stays 1.

### TLS

- TLS 1.3 only, with rustls' default cipher suites and key exchange groups. ALPN is
  `ekacache/2`: a client that offers ALPN without it fails the handshake; a client that
  offers no ALPN is accepted.
- The handshake counts against `handshake_timeout_ms`. A handshake that fails or times out
  closes the connection with nothing logged; STATS counts it in `tls_errors`.

### Framing

- A request is a line ending in `\n`. A line is at most 65 535 bytes plus the `\n` (the v1
  limit); a longer line is `ERR badreq` and a close.
- Fields are separated by **exactly one** space (0x20). There is no other white space:
  tab, `\r` and non-ASCII spaces are ordinary bytes. An empty field (leading, trailing or
  double space) is `ERR badreq`. A field may contain any byte except space and `\n`, which
  is also the set of bytes a v1 key may contain, so every key ec can store can be sent.
- Numbers are ASCII decimal with no sign and no leading zeros (`0` itself is allowed).
- Replies are as in v1 plus `ERR <code>\n`. The server flushes after each reply, as in v1.
  Pipelining is allowed: replies come in request order.

### Connection opening

```
-> HELLO <maxver>\n           <- OK 2\n
-> AUTH <token>\n             <- OK <identity-name>\n           (unless a certificate identified the client)
```

1. The **first** request MUST be `HELLO <maxver>` with `<maxver>` a number in `2 ..= 2^31-1`.
   The reply is `OK 2\n`. `HELLO` with `0` or `1` gets `ERR version\n` and a close; any other
   first line gets `ERR hello\n` and a close, except a line over 65 535 bytes, which is
   `ERR badreq\n` and a close (§Framing).
2. If the client presented a certificate that maps to an identity (§Identity resolution), the
   connection is authenticated from here on.
3. `AUTH <token>` is valid only as the **second** request. The token is the field's bytes.
   Its SHA-256 is compared, in constant time, against every identity's `token_sha256`. A
   match makes that identity the connection's (replacing a certificate identity) and gets
   `OK <name>\n`. No match gets `ERR denied\n`, the log line `auth <peer>: denied`, and a
   close. `AUTH` anywhere else is `ERR badreq` and a close.
4. Any other request on a connection that is not authenticated gets `ERR auth\n` and a close.
5. Authentication must complete within `handshake_timeout_ms` of accept; otherwise the
   connection is closed with no reply.
6. After authentication, if the identity has `max_connections > 0` and that many connections
   are already authenticated as it, the reply to the AUTH (or, for a certificate identity,
   to the first request after HELLO) is `ERR busy\n` and a close.

`<peer>` in log lines is the remote `ip:port` (IPv6 in brackets).

### Identity resolution from a certificate

The verified end-entity certificate is matched against the identities in config order:
first every `cert_sha256` (exact fingerprint), then every `cert_dns` (the certificate is
valid for that name). The first match wins. No match means the connection has no identity
until it sends AUTH.

### Requests

After authentication:

| Request | Reply | Notes |
|---|---|---|
| `GET <key>` | `OK <len>\n<bytes>` or `MISS\n` | the first namespace in `read` holding `<ns>/<key>`; `ERR denied\n` if `read` is empty |
| `HAS <key>` | `1\n` or `0\n` | same search; same recency side effect as v1 (Q-PROTO-1); `ERR denied\n` if `read` is empty |
| `PUT <key> <size>\n<body>` | `OK\n` | stored under `<write>/<key>`; see below |
| `PING` | `OK\n` | for health checks; no side effects |
| `STATS` | one line, §STATS | |

`SLOT`, `DONE`, `IDS` and any other verb are `ERR badreq` and a close.

**GET and HAS** search the namespaces in `read` order and stop at the first hit. A hit is
sent exactly like a v1 GET: the header is flushed, then the value is copied from the pack.
A copy that fails or comes up short closes the connection after the partial body (as v1,
Q-PROTO-8): the client sees EOF before `<len>` bytes. A key longer than 4 096 bytes, or one
that would be longer than 4 096 bytes with the namespace prefix, simply misses.

**PUT** is checked in this order:

| # | Check | Reply | Connection |
|---|---|---|---|
| 1 | `<size>` is not a number, or is above `2<<30` | `ERR toolarge\n` (number too big) or `ERR badreq\n` | closed, body not read |
| 2 | the identity has no `write` | `ERR denied\n` | open: the body is read and discarded |
| 3 | `<write>/<key>` is longer than 4 096 bytes | `ERR badkey\n` | open: body read and discarded |
| 4 | `<size>` is below 4 MiB and the bytes held for bodies would exceed `max_put_memory` | `ERR busy\n` | open: body read in pieces and discarded |
| 5 | the body ends early, or a read times out | none | closed |
| 6 | the store refuses it (closed for shutdown, disk error) | `ERR internal\n`, and the log line `put <ns>/<key>: <error>` | open |
| 6a | a body of 4 MiB or more cannot be spooled: the spool file cannot be created | `ERR internal\n` after the body is read and discarded, and the same log line | closed |
| 6b | writing the spool file fails | none | closed |
| — | otherwise | `OK\n` | open |

Bodies of 4 MiB and more are spooled to a temp file in the shard's hot tier, as in v1, and
do not count against `max_put_memory`.

### Error codes

| Code | Meaning | Connection after it |
|---|---|---|
| `hello` | first request was not HELLO | closed |
| `version` | HELLO asked for a version below 2 | closed |
| `auth` | request before authentication | closed |
| `denied` | AUTH token unknown | closed |
| `denied` | GET/HAS with an empty `read`, PUT with no `write` | open |
| `busy` | identity connection cap (at AUTH) | closed |
| `busy` | `max_put_memory` reached (PUT) | open |
| `badreq` | malformed line, wrong field count, unknown or host-local verb, misplaced AUTH | closed |
| `badkey` | PUT key too long with its namespace | open |
| `toolarge` | PUT size above `2<<30` | closed |
| `internal` | the store failed the PUT | open |

A client MUST treat any `ERR` reply to GET or HAS as a miss and to PUT as a failed upload.
A future version MAY add codes; a v2 client MUST treat an unknown code as `internal`.

### Field counts

Dispatch is on the verb and the exact field count: `HELLO` 2, `AUTH` 2, `GET` 2, `HAS` 2,
`PUT` 3, `PING` 1, `STATS` 1. Anything else is `ERR badreq` and a close.

### Limits and timeouts

- **Connection cap.** When `max_connections` connections are open, a new connection is
  accepted and closed at once, before the TLS handshake, with no reply. STATS counts it in
  `refused`.
- **Handshake.** Until the connection is authenticated, everything (the TLS handshake,
  HELLO, AUTH) must finish within `handshake_timeout_ms` of the accept.
- **Idle.** After authentication, when a request starts with no bytes of it already
  received, reading its line is under `idle_timeout_ms`: a read that makes no progress for
  that long closes the connection with no reply. This covers a line that arrives in pieces.
- **I/O.** Otherwise (a line whose first bytes arrived with an earlier read, a PUT body,
  writing a reply), a read or write that makes no progress for `io_timeout_ms` closes the
  connection with no reply.
- Timeouts are not errors and are not logged.

### STATS

```
gets=%d hits=%d puts=%d conns=%d refused=%d tls_errors=%d busy=%d denied=%d keys=%d packs=%d bytes=%d live=%d\n
```

- `gets`, `hits`: GET requests and GET hits on network connections (HAS counts neither).
- `puts`: PUTs that were stored (`OK`). Unlike v1 (Q-PROTO-2) failures are not counted.
- `conns`: network connections open now. `refused`: closed by the connection cap.
  `tls_errors`: failed or timed-out handshakes. `busy`, `denied`: `ERR busy` and
  `ERR denied` replies sent.
- `keys packs bytes live`: the store's figures summed over every shard.
- Each part is read separately: the line is not a snapshot (as Q-PROTO-10).

### Wire example

```
-> HELLO 2\n                       <- OK 2\n
-> AUTH s3cr3t-token-of-ci\n       <- OK ci\n
-> PUT o/abc 3\nxyz                <- OK\n
-> GET o/abc\n                     <- OK 3\nxyz
-> HAS nope\n                      <- 0\n
-> SLOT b\n                        <- ERR badreq\n   (closed)
```

## Signals

In addition to [ecd-daemon.md §Signals and shutdown](ecd-daemon.md#signals-and-shutdown):

- **SIGHUP with `EKACACHED_CONFIG` set and at least one listener** reloads the config file
  (§Reload) instead of terminating. Otherwise (no `EKACACHED_CONFIG`, or a config with no
  `listen` entries, where there are no identities to reload) SIGHUP keeps its old behaviour:
  the process terminates by the signal.
- **SIGINT/SIGTERM** stop every accept loop (the Unix one and every network listener), then
  close the local store and every central shard, each sealing its active pack, then exit 0.
  Open network connections are not drained (**R4**).

### Reload

On SIGHUP ecd reads and validates the whole file again.

- If it is invalid, ecd logs `reload <path>: <message>` (the messages of §Config errors) and
  keeps the old config.
- If it is valid, the new `identities` replace the old ones and ecd logs
  `reload <path>: <n> identities`. Only `identities` are reloaded. If `listen`, `store`,
  `limits` or `upstream` differ from the running config, ecd also logs
  `reload <path>: listen, store and limits need a restart` and keeps the old ones.
- A connection that is already authenticated looks its identity up again **by name** before
  each request. If the name is gone, the request gets `ERR auth\n` and the connection is
  closed. Otherwise the request uses the new permissions (Q-REMOTE-3).

## Logging

New log lines, in the format of [ecd-daemon.md §Logging](ecd-daemon.md#logging):

| When | Line |
|---|---|
| startup, a listener cannot bind (fatal, exit 1) | `listen tcp <addr>: bind: <errno text>` (as Go's `net.Listen` error) |
| startup, per listener, after the central store opened | `listening on tls <addr>, <n> shards, <stats>` (`<addr>` the bound `ip:port`; `<stats>` as STATS' store part) |
| startup, per central tier | `central tier <i> <dir> budget <b>` or `... budget unbounded` (per shard budget) |
| bad AUTH token | `auth <peer>: denied` |
| PUT refused by the store | `put <ns>/<key>: <error>` |
| SIGHUP | `reload <path>: <n> identities`, or `reload <path>: <message>` |
| upstream breaker opens / closes | `upstream <addr>: unreachable (<error>); local only for <d>` / `upstream <addr>: back` |
| upstream refuses uploads | `upstream <addr>: uploads denied` |
| upstream value cannot be stored locally | `upstream fill <key>: <error>` |
| accept error (every listener, Unix included) | `accept: <error>; retrying in <d>` (adopted Q-DAEMON-5) |

`<d>` is printed like Go's `time.Duration` (`5ms`, `10ms`, …, `1s`).

## Accept errors (adopted Q-DAEMON-5, all listeners)

An accept error other than `ECONNABORTED` or `EINTR` no longer ends the accept loop. The loop
logs `accept: <error>; retrying in <d>`, sleeps `<d>`, and tries again. `<d>` starts at 5 ms,
doubles after each consecutive error and stops growing at 1 s; a successful accept resets it.
`<error>` is the Go error text, e.g. `accept unix /run/ecd.sock: accept4: too many open files`.
The daemon now stops only on SIGINT/SIGTERM.

---

## R2 (draft, not implemented): v2 records and unlocked writes

- New packs in a central shard are v2 packs, named `%06d.pack2` with `%06d.hint2` hints.
  v1 packs in the shard stay readable and are demoted and evicted as before.
- A v2 record:

  | Offset | Size | Field |
  |---|---|---|
  | 0 | 4 | magic `EKR2` |
  | 4 | 4 | u32 LE CRC32C of bytes 8 .. end of record |
  | 8 | 4 | u32 LE key length (stored key, namespace included) |
  | 12 | 4 | u32 LE value length |
  | 16 | 8 | i64 LE write time, unix ns |
  | 24 | 1 | u8 writer-name length `w` |
  | 25 | w | writer identity name |
  | 25+w | klen | stored key |
  | … | vlen | value |

- PUT reserves its record's range in the active pack under the shard lock, writes the
  bytes with the lock released, and publishes the index entry under the lock. A pack is
  sealed only when no reservation in it is outstanding.
- A scan of an unsealed v2 pack skips a record whose CRC fails (it was torn or never
  finished) and continues at the next record by its lengths. A missing magic ends the scan
  and the pack is truncated there, as in v1.
- A GET verifies the CRC of the value before the reply header only for values below 4 MiB;
  larger values are checked by the demoter's background scrub. A mismatch is a miss and the
  log line `crc <ns>/<key>: mismatch in pack %06d`.
- Admin verbs on the network, for an identity with `"admin": true`: `PURGE NS <ns>`,
  `PURGE WRITER <name>`, `CUTOFF <unix-ns>` (entries written earlier are misses).

## Upstream (R3a, adopted 2026-11-30)

The `upstream` section links the local role to one or more central servers: local misses
are looked up upstream (read-through) and local PUTs are uploaded in the background
(write-behind). ec sees only the local protocol. An upstream hit looks like a local hit,
and every upstream problem looks like a miss. The Unix socket's bytes are unchanged, except
for the STATS fields added below.

### Config

```json
"upstream": {
  "servers": ["10.0.0.5:7643", "10.0.0.6:7643"],
  "tls": { "ca": "/etc/ekacache/ca.pem", "cert": "/etc/ekacache/host.pem",
           "key": "/etc/ekacache/host.key", "server_name": "cache.example" },
  "token_file": "/run/secrets/ekacache-token"
}
```

| Field | Type | Default | Meaning |
|---|---|---|---|
| `servers` | array of string, **required** | | 1 to 16 central servers, each `ip:port` as in `listen` (no name resolution) |
| `tls` | object, **required** | | `ca` (**required**): PEM file of the CA certificates the servers are verified against; `cert`, `key` (optional, both or neither): the client certificate; `server_name` (optional): the DNS name every server's certificate must be valid for. Without it, the certificate must be valid for the server's IP address. |
| `token_file` | string | none | file holding the bearer token sent with `AUTH`; one trailing `\n` or `\r\n` is removed. Read once at startup. |
| `upload` | bool | `true` | upload local PUTs |
| `queue_entries` | integer | `10000` | most keys waiting for upload |
| `connections` | integer | `4` | most read connections per server, `1 ..= 64` |
| `deadline_ms` | integer | `2000` | the time budget of one upstream step (below) |
| `breaker_failures` | integer | `5` | consecutive failures that open a server's breaker |

Integers are as in §Limits. `upstream` needs the local role: in central-only mode
(§Command line and environment: `listen` set, no socket argument) with `upstream` set, ecd
prints `ecd: config <path>: upstream needs the local role` and exits 2. With neither a socket
argument nor `listen`, the usage error comes first. New config errors, in the format of
§Config errors:

| Problem | `<message>` |
|---|---|
| `servers` empty or longer than 16 | `upstream servers: want 1..16 entries` |
| bad server address | `upstream server "<a>": want ip:port` |
| only one of `cert` and `key` | `upstream tls: cert and key go together` |
| bad `server_name` | `upstream tls server_name "<v>": not a DNS name` |
| integer out of range | `upstream <field>: out of range` |
| `token_file` unreadable | `upstream token_file <file>: <error>` |
| `token_file` empty (after the newline is removed), or has a space or `\n` | `upstream token_file <file>: bad token` |
| `ca`, `cert` or `key` unreadable or not PEM | `upstream tls <field> <file>: <error>` |

The upstream section is not reloaded on SIGHUP. A reload whose `upstream` differs from the
running one logs the restart line of §Reload.

### Choosing a server

A key's server is chosen by **rendezvous hashing**: for each server `i`, compute
`BLAKE3(address_i || 0x00 || key)`, where `address_i` is the configured string, and read its first 8
bytes as a little-endian u64. The server with the highest score is used; on a tie, the
earliest in `servers` wins. Only that server is asked; there is no fallback to the next
one, since it would not have the key.

### Connections

- A connection is TCP, then TLS 1.3 with ALPN `ekacache/2`, then `HELLO 2` (reply `OK 2`),
  then `AUTH <token>` (reply `OK <name>`) if `token_file` is set. Any other reply, or a
  failure, is a **failure** (§Breaker).
- Each server has a pool of at most `connections` read connections, opened when needed and
  kept open between requests, and one upload connection. Reads never wait for an upload.
- A request on a reused pooled connection that fails before its reply line is complete is
  retried once on a new connection: the server may have closed an idle connection.
- **Deadlines.** Getting a connection (opening it included) plus sending the request plus
  reading the reply line must finish within `deadline_ms`. Reading a value or writing a PUT
  body fails if a read or write makes no progress for `deadline_ms`.

### Local GET

On a local miss for a key the local store accepts (§validate_put rules of ecd-store.md):

1. If the server's breaker is open, the reply is `MISS`.
2. If the same key is already being fetched by this process, wait for that fetch to finish
   (that fetch is bounded by the deadlines of §Connections), then look the key up locally again; the
   result is the reply.
3. Otherwise send `GET <key>`. `MISS` is a local `MISS`. `OK <n>`: read the `n` bytes (into
   memory below 4 MiB, else into an unlinked spool file in tier 0, as a local PUT body), store
   them with a local PUT, then reply as for a local hit, from the local store.
4. A failure at any step is `MISS`. A local PUT that fails is logged as
   `upstream fill <key>: <error>` and is `MISS`.

The local `gets` counter counts the GET once, and `hits` counts it if it is answered `OK`.
Values fetched this way are not uploaded again.

### Local HAS

On a local miss, if the server's breaker is closed, send `HAS <key>` and reply `1` if the
answer is `1`. Nothing is stored. Any other answer or a failure is `0`. Concurrent HASes are
not merged.

### Write-behind

- After a local PUT replied `OK`, its key is added to the upload queue if `upload` is true,
  the server's uploads are not disabled, and the key is not already queued. A full queue
  (`queue_entries`) drops the key, counted in `up_dropped`.
- One uploader takes keys in order. For each key it reads the value from the local store
  (a key no longer there is skipped and counted in `up_dropped`), and sends
  `PUT <key> <n>` and the bytes on the server's upload connection. A key whose server's
  breaker is open is dropped and counted.
- Replies: `OK` counts in `up_puts`. `ERR denied` logs `upstream <addr>: uploads denied`
  and disables uploads to that server until the process restarts. `ERR busy`, `ERR badkey`
  and `ERR internal` drop the key and keep the connection, and are not failures. Anything
  else is a failure and drops the key.
- At shutdown the queue is dropped, not drained.

### Breaker

Each server has a breaker, closed at start.

- A **failure** is: a connect, TLS, HELLO or AUTH failure; a deadline passing; an I/O
  error; an unexpected reply; an `ERR` reply other than `busy`, `denied`, `badkey` and
  `internal`. Any other reply resets the server's count of consecutive failures. On GET and
  HAS, those four `ERR` replies are `MISS` and `0`, and the connection is kept.
- When the count reaches `breaker_failures`, the breaker **opens**: ecd logs
  `upstream <addr>: unreachable (<error>); local only for <d>` (`<error>` the last failure,
  informative; `<d>` printed as in §Accept errors) and asks nothing of that server for `<d>`.
  `<d>` is 1s the first time and doubles at each reopening, up to 60s.
- After `<d>`, the next request to the server is a **probe**. Requests that arrive while a
  probe is running treat the breaker as open. If the probe succeeds, the breaker closes,
  `<d>` resets to 1s and ecd logs `upstream <addr>: back`. If it fails, the breaker opens
  again with the next `<d>`.

### STATS

With `upstream` configured, the local STATS line has these fields after the store's, before
the `\n`:

```
 up_gets=%d up_hits=%d up_fails=%d up_queued=%d up_puts=%d up_dropped=%d up_open=%d
```

`up_gets`/`up_hits`: GETs sent upstream and `OK` replies. `up_fails`: failures. `up_queued`:
keys waiting now. `up_puts`, `up_dropped`: as above. `up_open`: servers whose breaker is
open now. Without `upstream` the line is unchanged.

### Read-ahead (R3b, adopted 2026-12-01)

ec pipelines lookups: a C or C++ hit sends `GET r/… o/… d/… e/…` at once, rustc sends
`o/` and `e/`, and `ec cache` sends 256 at a time. Read-ahead asks upstream for the misses
of such a run in one round trip instead of one each. Protocol v2 has no batch verb: a batch
is pipelined requests on one connection.

When a local GET misses and §Local GET would ask upstream (step 3: not waiting for another
fetch of the key), ecd first builds the **batch**:

1. The **trigger** is the GET's key. The **candidates** are the keys of the requests that
   follow it and are already complete in the connection's input buffer (ecd reads nothing
   more to find them), in order, while each is exactly `GET <key>` by the local protocol's
   field-count rule ([ecd-protocol.md](ecd-protocol.md)). The first line that is anything
   else ends the candidates, and so do 63 candidates, and so does a candidate that would
   bring the batch's requests (`GET <key>\n` each, the trigger's included) over 32 KiB. The
   cap keeps a batch well inside the socket buffers, so a server busy writing a large value
   never waits for the rest of the batch to be read.
2. A candidate is dropped if the local store would refuse it as a PUT key, if it repeats an
   earlier key of the batch, if the local store already holds it (checked with no recency
   effect), or if this process is already fetching it.
3. The trigger and the remaining candidates are grouped by server (§Choosing a server),
   keeping their order. A server whose breaker is open drops its keys; a server whose
   breaker admits a probe sends its whole group as the probe.
4. Each group goes to its server on one read connection: `GET <key>\n` for every key,
   written at once, then the replies are read in order. Groups for different servers run
   at the same time. Each reply is handled as in §Local GET step 3 (a value is stored
   locally before the next reply is read) and each key counts in `up_gets` and, on `OK`,
   in `up_hits`. `ERR busy`, `ERR denied`, `ERR badkey` and `ERR internal` are a miss for
   that key.
5. Deadlines (§Connections): getting the connection, sending the group and reading the
   first reply line must finish within `deadline_ms`; after that, every read makes progress
   within `deadline_ms`. The retry on a reused connection applies to the whole group, before
   its first reply line is complete.
6. A failure ends that server's group: it counts as one failure (§Breaker), the connection
   is closed, and the keys not yet answered get no value.
7. While a key of the batch is being fetched, it is "being fetched by this process" for
   §Local GET step 2, so other connections wait for it instead of asking again.

When every group is done, the trigger GET is answered from the local store. Every candidate
that was sent upstream is remembered on the connection: when its own GET arrives and the
local store misses, the reply is `MISS` without asking upstream again. The memory is
cleared by the first request that is not a GET.

**HAS** does the same on a local HAS miss, with these differences. The candidates are the
following `HAS <key>` lines (step 1, with `HAS <key>\n` counted against the cap). Step 2
drops only repeats and keys the local store holds, and step 7 does not apply: there is no
"being fetched" for HAS. The batch is pipelined `HAS <key>\n`, and `ERR busy`,
`ERR denied`, `ERR badkey` and `ERR internal` answer `0`. A candidate's
answer (`1`, or `0` for anything else, a failure included) is remembered until its own HAS
arrives, which replies `1` if the local store has the key or the remembered answer is `1`.
The local store's recency effect (Q-PROTO-1) applies when each HAS is answered, as without
read-ahead. The memory is cleared by the first request that is not a HAS. Concurrent HAS
batches from different connections are not merged.

The local `gets`, `hits` and every other local counter count each request when it is
answered, as without read-ahead.

### One host as both

There is no in-process upstream. A host that runs the central role and builds too points
its local role's `upstream` at its own listener (`127.0.0.1:<port>`, with `server_name` set
to a name in the listener's certificate). The local and central stores stay separate, so a
value fetched this way is held twice on that host.

---

## Quirks

### Q-REMOTE-1: HAS moves recency on the central server too

**Current behavior**: HAS on a network connection has the same side effect as a GET hit
(the pack's `used` and, at most once a minute, its mtime), as v1 HAS does (Q-PROTO-1).

**Impact**: A client that probes with HAS keeps entries alive that nobody reads.

**Recommendation**: keep as-is, for symmetry with the local protocol.

### Q-REMOTE-2: Last write wins inside a namespace

**Current behavior**: Two identities that write the same namespace overwrite each other's
entries; the newest PUT of a stored key wins (the v1 store rule). Nothing records which
identity wrote an entry before R2.

**Impact**: Within one namespace, every writer is trusted equally. That is the trust model
(D2): give writers that do not trust each other different namespaces.

**Recommendation**: keep as-is. R2 records the writer.

### Q-REMOTE-3: Rotating a token does not cut live connections

**Current behavior**: After a reload, an authenticated connection keeps its identity as long
as an identity with the same *name* exists, even if that identity's token or certificate
rule changed.

**Impact**: To revoke a leaked token at once, remove or rename the identity. Replacing only
the token cuts the attacker off at their next connection, not on their current one.

**Recommendation**: keep as-is: re-checking credentials would need the token kept in
memory per connection.

### Q-REMOTE-4: The key limit depends on the namespace

**Current behavior**: A stored key is `<ns>/<key>` and the store's limit is 4 096 bytes, so
the longest wire key is `4095 - len(ns)` bytes: a key that fits under `ci` can be `badkey`
under a longer namespace.

**Impact**: None for ec, whose keys are under 100 bytes.

**Recommendation**: keep as-is.

### Q-REMOTE-5: Connections over the cap get no reply

**Current behavior**: A connection over `max_connections` is closed before the TLS handshake.
The client sees a handshake failure, not `ERR busy`.

**Impact**: A client cannot tell a full server from a broken one. Both are a miss.

**Recommendation**: keep as-is: answering would cost a handshake per refused connection,
which is what the cap protects against.

### Q-REMOTE-6: Config paths must be UTF-8

**Current behavior**: File paths in the config are JSON strings, so they are UTF-8. A path
that is not valid UTF-8 cannot be configured. `EKACACHED_CONFIG` itself is any bytes.

**Impact**: Store and certificate paths with non-UTF-8 names cannot be used.

**Recommendation**: keep as-is.
