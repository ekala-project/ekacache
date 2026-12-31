# ecd remote: the network listener, the network protocol and the central store

This document specifies the multi-client, networked side of ecd: the configuration file, the
TCP+TLS listener, the network protocol, identities and namespaces, the central store's on-disk
layout, and the limits a network server needs. The design and its reasons are in
[`implementation/14-ecd-remote.md`](../implementation/14-ecd-remote.md). Everything here was
adopted on 2026-11-30 (decisions D1 to D7 there), §Read-ahead and §Central store (R2) on
2026-12-01, §Operations (R4) on 2026-12-02, the block store on 2026-12-05, and §Local sockets
and namespaces on 2026-12-23.

**Block store (adopted 2026-12-05;** phase B2 of
[`implementation/15-block-store.md`](../implementation/15-block-store.md)): every shard keeps
its values in blocks with its own block pool (§Central store layout), network bodies are framed
values that the server decodes and builders encode (§Bodies), the error code `badvalue`, the
upstream changes in §Local GET and §Write-behind, and the block metrics.

None of this changes the Unix socket. Without `EKACACHED_CONFIG`, ecd behaves exactly as
[ecd-daemon.md](ecd-daemon.md) and [ecd-protocol.md](ecd-protocol.md) say, apart from the two
changes that also apply locally: accept errors are retried (Q-DAEMON-5, adopted) and IDS
hashes while streaming (Q-ID-2, adopted). (2026-12-31: the Unix sockets also have a
connection cap and timeouts, adopted Q-PROTO-9, set in `local`, ecd-protocol.md §Limits and
timeouts.)

The key words MUST, MUST NOT, SHOULD, SHOULD NOT and MAY are used as in RFC 2119.

---

## Roles

An ecd process has up to three roles, chosen by its arguments and its config:

| Role | Enabled by | Serves |
|---|---|---|
| local | the `<socket>` argument | protocol v0/v1 on a Unix socket: GET HAS PUT IDS SLOT DONE STATS HELLO, peer auth, local packs; with `local`, more sockets and local namespaces (§Local sockets and namespaces) |
| central | one or more entries in `listen` | the network protocol (versions 1 and 2) on TCP+TLS: HELLO AUTH GET HAS PUT PING STATS PURGE CUTOFF, identities, the central store |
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
| `upstream` | Upstream | none | the local role's central servers (§Upstream) |
| `admin_listen` | string | none | `ip:port` of the plain HTTP endpoint for metrics and health checks (§Admin endpoint) |
| `local` | Local | none | more Unix sockets of the local role and the local namespaces they read and write (§Local sockets and namespaces) |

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
| `admin` | boolean | `false`: may send the purge verbs (§Purges) |
| `requests_per_second` | integer | `0` = unlimited; else the rate of GET, HAS and PUT requests (§Rate limits) |
| `bytes_per_second` | string | `"0"` = unlimited; else the rate of value bytes sent and received, `<n>[M\|G\|T]` as `size` (§Rate limits) |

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
| `throttle_max_ms` | integer | `1000` | the longest a request waits for its identity's rate limit before it gets `ERR busy` (§Rate limits) |
| `drain_timeout_ms` | integer | `10000` | the longest shutdown waits for connections and uploads (§Drain) |

Integers are JSON integers in `1 ..= 2^31-1` (`max_connections` and `requests_per_second` per
identity also allow `0`). A timeout of `0` is an error.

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
| bad `admin_listen` | `admin_listen address "<a>": want ip:port` |
| `requests_per_second` out of range | `identity "<n>": requests_per_second out of range` |
| bad `bytes_per_second` | `identity "<n>" bytes_per_second "<v>": want <n>[M\|G\|T], 0 = unbounded` |
| the `local` section | the messages of §Local sockets and namespaces |

## Central store layout

```
<dir>/SHARDS            # "<n>\n", written when the store is created
<dir>/PURGES            # the purge rules, if any purge was sent (§Purges)
<dir>/shard-000/        # a pack store (ecd-store.md), one per shard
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

- Records carry the identity that wrote them (ecd-store.md §Pack file format). Stores
  written before 2026-12-01 are not readable and must be started again empty.
- (B2.) **Blocks are pooled per shard.** Each shard stores values longer than 2 047 bytes as
  recipes over its own blocks (ecd-store.md §Pack file format). The pool is shared by every
  namespace in the shard: a block is stored once whichever namespaces' values contain it.
  Blocks carry no writer and no namespace, and no request reads or lists them, so a namespace
  cannot learn what another stores. Identical values under keys in different shards are
  stored once per shard. Packs written before B2 are removed when the shard opens
  (ecd-store.md §Old packs).

## Network protocol

The network protocol is spoken only on network listeners, inside TLS. Its version is 1, like
the Unix socket protocol's, and it reuses that protocol's framing and replies; the verbs
differ (§Requests). Below, "the Unix socket" means
[ecd-protocol.md](ecd-protocol.md). (Until 2026-12-01 this was called protocol v2, with
`HELLO 2`, `OK 2` and ALPN `ekacache/2`; no release used it.)

(Adopted 2026-12-31.) **Version 2** is version 1 with **raw bodies** (§Bodies): a PUT body and
the bytes of a GET hit are the value itself, and `<size>` and `<len>` its length. Everything
else is version 1. The version is negotiated by HELLO (§Connection opening), as on the Unix
socket, not by ALPN, which stays `ekacache/1` for both: a server from before 2026-12-31
answers every HELLO with `OK 1`, so a new client falls back to version 1 with it, and an old
client, which sends `HELLO 1`, gets version 1 from a new server. Builders and servers of either
age therefore work together in both directions.

### TLS

- TLS 1.3 only, with rustls' default cipher suites and key exchange groups. ALPN is
  `ekacache/1`: a client that offers ALPN without it fails the handshake; a client that
  offers no ALPN is accepted.
- The handshake counts against `handshake_timeout_ms`. A handshake that fails or times out
  closes the connection with nothing logged; STATS counts it in `tls_errors`.

### Framing

- A request is a line ending in `\n`. A line is at most 65 535 bytes plus the `\n` (the Unix
  socket's limit); a longer line is `ERR badreq` and a close.
- Fields are separated by **exactly one** space (0x20). There is no other white space:
  tab, `\r` and non-ASCII spaces are ordinary bytes. An empty field (leading, trailing or
  double space) is `ERR badreq`. A field may contain any byte except space and `\n`, which
  is also the set of bytes a Unix socket key may contain, so every key ec can store can be sent.
- Numbers are ASCII decimal with no sign and no leading zeros (`0` itself is allowed).
- Replies are as on the Unix socket plus `ERR <code>\n`. The server flushes after each reply,
  as there.
  Pipelining is allowed: replies come in request order.
- (Adopted 2026-12-31.) Replies to pipelined requests are coalesced as on the Unix socket
  ([ecd-protocol.md §Replies and flushing](ecd-protocol.md#replies-and-flushing)): no flush
  (of the reply buffer, then of TLS) while the next request line is already complete in the
  input buffer, and always before the server waits for request bytes (a line or a PUT body),
  before a rate-limit wait (§Rate limits), and with a GET hit's header. An `ERR` that closes
  the connection is sent after the replies before it; a close with no reply (a timeout, a
  body that ends early, the drain) sends the replies of the requests answered before it.

### Connection opening

```
-> HELLO <maxver>\n           <- OK <ver>\n
-> AUTH <token>\n             <- OK <identity-name>\n           (unless a certificate identified the client)
```

1. The **first** request MUST be `HELLO <maxver>` with `<maxver>` a number in `1 ..= 2^31-1`.
   The reply is `OK 1\n`. (Adopted 2026-12-31.) The reply is `OK <ver>\n` with
   `<ver>` = min(`<maxver>`, 2), the version the connection speaks from the next request on
   (§Bodies). `HELLO 0` gets `ERR version\n` and a close; any other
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
| `HAS <key>` | `1\n` or `0\n` | same search; same recency side effect as on the Unix socket (Q-PROTO-1); `ERR denied\n` if `read` is empty |
| `PUT <key> <size>\n<body>` | `OK\n` | stored under `<write>/<key>`; see below |
| `PING` | `OK\n` | for health checks; no side effects |
| `STATS` | one line, §STATS | |
| `PURGE NS <ns>`, `PURGE WRITER <name>`, `CUTOFF <unix-ns>` | `OK <n>\n` | admin identities only (§Purges) |

`SLOT`, `DONE`, `IDS` and any other verb are `ERR badreq` and a close.

**GET and HAS** search the namespaces in `read` order and stop at the first hit. A hit is
sent exactly like a GET on the Unix socket: the header is flushed, then the value is copied
(adopted 2026-12-31: the header and the first chunk in one write, ecd-protocol.md §GET)
from the pack, checked as ecd-store.md §Integrity says (a bad record is a miss before the
header and a hang-up after it). A copy that fails or comes up short closes the connection
after the partial body (Q-PROTO-8): the client sees EOF before `<len>` bytes. A key longer than 4 096 bytes, or one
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

Bodies of 4 MiB and more are spooled to a temp file in the shard's hot tier, as on the Unix
socket, and
do not count against `max_put_memory`.

### Bodies

(B2.) A PUT body and the bytes of a GET hit are a **framed value** on every network protocol
version: a u32 little-endian raw length and one or more zstd frames that decode to exactly that
many bytes ([ec-cache-client.md §Value encoding](ec-cache-client.md#value-encoding)). `<size>`
and `<len>` are the framed length. Before B2 the server stored bodies opaquely; since every
builder's body was what ec framed, the format on the wire is unchanged, and builders and servers
from either side of B2 work together.

- **PUT.** After the body is read (check 5 above), the server decodes it. Fewer than 4 bytes, a
  raw length over `2<<30`, or frames that do not decode to exactly the raw length are
  `ERR badvalue\n`, with the log line `put <ns>/<key>: bad value`, and the connection stays
  open; nothing is stored. An I/O error while decoding (writing the spool) is
  `ERR internal\n`, logged as `put <ns>/<key>: <err>`, and the connection stays open.
  Otherwise the decoded value is stored, so check 6 applies to it.
- **GET.** The server reads the value from the shard (ecd-store.md §Get) and frames it, with
  `ZSTD_compress` level 1 or by sending the stored compressed blocks as frames, then writes
  `OK <len>\n` and the framed value. It builds the framed value before the header (in memory
  below 4 MiB, else in a spool file), so a bad record found while reading is always a `MISS`.
  Any other failure while building it (an I/O error reading the pack or writing the spool)
  closes the connection before the header, with nothing logged; `gets` was counted, `hits`
  was not.
- `HAS` is unchanged.

**Version 2: raw bodies (adopted 2026-12-31;** `implementation/16-performance.md` §D6, §E).
On a connection at version 2 the bodies are the values themselves; nothing is framed,
compressed or decoded on either side:

- **PUT.** `<size>` is the value's length, with the checks of §Requests in the same order
  (check 1: above `2<<30` is `toolarge`). The body is read exactly as at version 1 (memory below
  4 MiB, else a spool; check 5: a body that ends early or times out closes the connection and
  nothing is stored) and stored as it is: there is no `badvalue`. The store computes the
  record's CRC32C over the bytes it received (ecd-store.md §Pack file format).
- **GET.** `<len>` is the value's length. The server reads the value as a Unix-socket GET at
  version 2 does (ecd-protocol.md §GET): the lookup and the first chunk (up to 256 KiB), checked
  against the record's CRC, before the header; a bad record found there is `MISS\n`
  (`hits` not counted). The header leaves with that first chunk in one write, then the rest
  follows chunk by chunk, each checked before it is sent. A bad record or a read error found
  after the header closes the connection before the failing chunk (as Q-PROTO-8): the client
  reads EOF before `<len>` bytes. Nothing has to be built before the header, so there is no
  spool and no failure before the header other than the first chunk's.
- **Integrity end to end.** Version 1 relied on the framing: a body whose frames did not decode
  to the raw length in its header was refused. At version 2 the same guarantees come from
  three checks: (1) TLS protects the bytes in transit (each record is authenticated, and a
  truncation shows as a close); (2) the length is in the header line, and a receiver MUST treat
  a body that ends before `<len>` or `<size>` bytes as a failure and store nothing (the server's
  check 5; for the upstream, §Local GET step 3); (3) the sender never sends a byte its store
  did not check: a GET's chunks are CRC-checked before they are written, and an upload's value
  is read and checked in full before its PUT line (§Write-behind). The receiving store then
  writes its own CRC over what it received. A bad record therefore never travels as a whole
  value: it is a `MISS`, a cut connection, or a skipped upload.
- `ekacache_net_received_bytes_total` and `ekacache_net_sent_bytes_total` count the body bytes
  as they are on the wire: framed at version 1, raw at version 2.

### Error codes

| Code | Meaning | Connection after it |
|---|---|---|
| `hello` | first request was not HELLO | closed |
| `version` | HELLO asked for version 0 | closed |
| `auth` | request before authentication | closed |
| `denied` | AUTH token unknown | closed |
| `denied` | GET/HAS with an empty `read`, PUT with no `write`, a purge verb from an identity that is not an admin | open |
| `busy` | identity connection cap (at AUTH) | closed |
| `busy` | `max_put_memory` reached (PUT), or the identity's rate limit would make the request wait longer than `throttle_max_ms` (GET, HAS, PUT) | open |
| `badreq` | malformed line, wrong field count, unknown or host-local verb, misplaced AUTH | closed |
| `badkey` | PUT key too long with its namespace | open |
| `toolarge` | PUT size above `2<<30` | closed |
| `badvalue` | (B2) the PUT body is not a framed value (§Bodies); version 1 only | open |
| `internal` | the store failed the PUT, or a purge rule could not be written | open |

A client MUST treat any `ERR` reply to GET or HAS as a miss and to PUT as a failed upload.
A future version MAY add codes; a client MUST treat an unknown code as `internal`.

### Field counts

Dispatch is on the verb and the exact field count: `HELLO` 2, `AUTH` 2, `GET` 2, `HAS` 2,
`PUT` 3, `PING` 1, `STATS` 1, `PURGE` 3, `CUTOFF` 2. Anything else is `ERR badreq` and a close.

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
gets=%d hits=%d puts=%d conns=%d refused=%d tls_errors=%d busy=%d denied=%d crc_errors=%d keys=%d packs=%d bytes=%d live=%d\n
```

- `gets`, `hits`: GET requests and GET hits on network connections (HAS counts neither).
- `puts`: PUTs that were stored (`OK`). Failures are not counted, as on the Unix socket since
  Q-PROTO-2 was adopted (2026-12-31).
- `conns`: network connections open now. `refused`: closed by the connection cap.
  `tls_errors`: failed or timed-out handshakes. `busy`, `denied`: `ERR busy` and
  `ERR denied` replies sent. `crc_errors`: GETs that found a bad record, summed over every
  shard (ecd-store.md §Integrity).
- `keys packs bytes live`: the store's figures summed over every shard.
- Each part is read separately: the line is not a snapshot (as Q-PROTO-10).

### Wire example

```
-> HELLO 1\n                       <- OK 1\n          (HELLO 2 gets OK 2: raw bodies, §Bodies)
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
- **SIGINT/SIGTERM** with `EKACACHED_CONFIG` set: the drain of §Drain, then close the local
  store and every central shard, each sealing its active pack, then exit 0. Without
  `EKACACHED_CONFIG`, shutdown is exactly ecd-daemon.md's: stop accepting, close the store,
  exit.

### Reload

On SIGHUP ecd reads and validates the whole file again (amended 2026-12-02, R4).

1. If it is invalid, ecd logs `reload <path>: <message>` (the messages of §Config errors) and
   keeps the old config.
2. If the new `listen` has the same addresses in the same order as the running one, ecd reads
   each listener's `tls` files again, even where the paths did not change (a rotated
   certificate is a new file under the old name). If any of them fails, ecd logs
   `reload <path>: tls <field> <file>: <error>` and keeps the old config: nothing below
   happens.
3. The new `identities`, the new `limits` and (from step 2) the new TLS configurations replace
   the old ones, and ecd logs `reload <path>: <n> identities`.
4. If the `listen` addresses, `store`, `upstream` or `admin_listen` differ from the running
   config, ecd also logs `reload <path>: listen addresses, store, upstream and admin_listen
   need a restart` and keeps the old ones.
5. (2026-12-23.) If `local` differs from the running config, ecd also logs
   `reload <path>: local needs a restart` and keeps the old one.

What changes when:

- **Identities.** A connection that is already authenticated looks its identity up again **by
  name** before each request. If the name is gone, the request gets `ERR auth\n` and the
  connection is closed. Otherwise the request uses the new permissions and rates (Q-REMOTE-3).
  An identity whose `requests_per_second` or `bytes_per_second` changed gets full buckets at
  the new rates; the others keep their buckets.
- **TLS.** New handshakes use the new certificate, key and `client_ca`. Open connections keep
  their session.
- **Limits.** `max_connections` applies to the next accept, `handshake_timeout_ms` to new
  connections, `idle_timeout_ms` and `io_timeout_ms` from a connection's next request,
  `max_put_memory` to the next PUT, and `throttle_max_ms` and `drain_timeout_ms` the next time
  they are used. Connections over a lowered cap are not closed.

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
| (B2) a value to upload cannot be framed locally | `upstream upload <key>: <error>` |
| accept error (every listener, Unix included) | `accept: <error>; retrying in <d>` (adopted Q-DAEMON-5) |
| startup, the admin endpoint is listening | `admin listening on http <addr>` |
| startup, the admin endpoint cannot bind (fatal, exit 1) | `listen tcp <addr>: bind: <errno text>` |
| SIGINT/SIGTERM with a config | `draining for up to <d>`, then `drained` or `drain timed out: <n> connections, <m> uploads left` (§Drain) |
| startup, per local namespace, after the local store's tier lines | `namespace <name> <dir> budget <b>` or `... budget unbounded` (§Local sockets and namespaces) |
| startup, per socket of `local.sockets`, after the command line socket's `listening on` line | `listening on <path>, read <ns> <ns>…, write <ns>` (§Local sockets and namespaces) |
| the central store (R2) | the lines in §STATS and logging under §Central store |

`<d>` is printed like Go's `time.Duration` (`5ms`, `10ms`, …, `1s`).

## Accept errors (adopted Q-DAEMON-5, all listeners)

An accept error other than `ECONNABORTED` or `EINTR` no longer ends the accept loop. The loop
logs `accept: <error>; retrying in <d>`, sleeps `<d>`, and tries again. `<d>` starts at 5 ms,
doubles after each consecutive error and stops growing at 1 s; a successful accept resets it.
`<error>` is the Go error text, e.g. `accept unix /run/ecd.sock: accept4: too many open files`.
The daemon now stops only on SIGINT/SIGTERM.

---

## Central store (R2, adopted 2026-12-01)

R2 made the store fit for many concurrent clients. These changes are in
[ecd-store.md](ecd-store.md) and apply to the local store and to every central shard alike:

- Each record carries a CRC32C, its write time and its writer: the identity name of the PUT in
  a central shard, empty in the local store (ecd-store.md §Pack file format, adopted
  Q-STORE-6). The stored key `<ns>/<key>` is the record's key.
- A PUT writes its body without holding the shard lock; a pack with PUTs in flight is sealed by
  the last of them and is never a victim (ecd-store.md §Put, adopted Q-STORE-16).
- A scan skips records whose CRC does not match, and a GET checks the CRC as it streams
  (ecd-store.md §Integrity).
- (B2.) Purges drop index entries (recipes and small values). Blocks stay until their pack is
  evicted, as superseded records do.

What is particular to the central store is purges and the STATS and log lines below.

### Purges

An identity with `"admin": true` may send:

| Request | Reply | Effect |
|---|---|---|
| `PURGE NS <ns>` | `OK <n>\n` | entries stored under `<ns>/` and written before now become misses |
| `PURGE WRITER <name>` | `OK <n>\n` | entries written by identity `<name>` before now become misses |
| `CUTOFF <unix-ns>` | `OK <n>\n` | entries written before `<unix-ns>` become misses |

`<n>` is the number of entries the purge dropped from the indexes. Field counts: `PURGE` 3,
`CUTOFF` 2. They are checked in this order:

| # | Check | Reply | Connection |
|---|---|---|---|
| 1 | the identity is not an admin | `ERR denied\n` | open |
| 2 | `PURGE` with a second field other than `NS` or `WRITER`; `<ns>` not a namespace; `<name>` not an identity name (it need not be configured); `<unix-ns>` not a number, or later than the server's clock | `ERR badreq\n` | closed |
| 3 | the rule cannot be appended to `PURGES` | `ERR internal\n`, log `purge: <error>` | open |
| — | otherwise | `OK <n>\n` | open |

A purge is a **rule** with a time: the server's clock when the request is handled, or for
`CUTOFF` its argument. A rule matches a record written strictly before the rule's time: for
`NS` when the stored key starts with `<ns>/`, for `WRITER` when the record's writer is
`<name>`, for `CUTOFF` always. A purge:

1. appends the rule to `<dir>/PURGES` and fsyncs the file (and `<dir>` when the file was
   created);
2. makes the rule active, so a PUT that publishes from now on is not indexed if the rule
   matches it (a PUT that reserved before the purge and publishes after it is purged);
3. walks the index of every shard, one shard at a time under its lock, and drops every entry
   the rule matches, lowering its pack's `live`;
4. replies.

The records stay in their packs as dead bytes, which the demoter reclaims as with any dead
record. At startup, once every pack of a shard is loaded (the later record wins), every entry a rule
matches is dropped, so a purged entry stays purged after a restart and an older record of the
same key does not come back. Local caches that already hold a purged value keep it.

**`PURGES`** holds one rule per line:

```
<time> ns <ns>\n
<time> writer <name>\n
<time> cutoff\n
```

`<time>` is decimal unix ns. At startup ecd reads the file (a missing file means no rules). A
last line without `\n` is the remains of an append that was not acknowledged: ecd truncates
the file before it and logs `PURGES: dropped torn last line`. Any other line that is not one
of the three forms is fatal: ecd logs `central store <dir>: PURGES line <n>: bad rule` (lines
counted from 1) and exits 1. Rules are never removed: the file grows by one line per purge.

### STATS and logging

The central STATS line has `crc_errors=%d` after `denied=%d` (§STATS). Log lines:

| When | Line |
|---|---|
| startup, a bad PURGES line (fatal, exit 1) | `central store <dir>: PURGES line <n>: bad rule` |
| startup, a torn last PURGES line | `PURGES: dropped torn last line` |
| startup, records skipped for their CRC | `pack %06d: skipped <n> torn records` |
| a deferred seal failed | `pack %06d: <error>` |
| a GET found a bad record | `crc <stored key>: mismatch in pack %06d` |
| a purge rule could not be written | `purge: <error>` |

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

- A connection is TCP, then TLS 1.3 with ALPN `ekacache/1`, then `HELLO 1` (reply `OK 1`),
  then `AUTH <token>` (reply `OK <name>`) if `token_file` is set. Any other reply, or a
  failure, is a **failure** (§Breaker).
- (Adopted 2026-12-31.) The HELLO is `HELLO 2`, and the reply may be `OK 1` (a server from
  before version 2) or `OK 2`; the connection speaks that version (§Bodies), and any other
  reply is a failure. Each connection keeps its own version, so a server upgraded or
  downgraded while ecd runs is followed as its connections are replaced.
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
   memory below 4 MiB, else into an unlinked spool file in tier 0, as a local PUT body), decode
   them as a framed value (§Bodies; B2), store the value with a local PUT, then reply as for a
   local hit, from the local store. A body that does not decode is logged as `upstream fill <key>: bad value` and is `MISS`.
   (Adopted 2026-12-31.) On a version-2 connection the `n` bytes are the value: nothing is
   decoded, and the local PUT stores them as they are. A body that ends before `n` bytes (the
   server cut it on a bad record, or the connection failed) is a failure, as at version 1, and
   nothing is stored.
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
  (a key no longer there is skipped and counted in `up_dropped`), frames it with
  `ZSTD_compress` level 1 (§Bodies; B2), and sends `PUT <key> <n>` and the framed value on the
  server's upload connection, `<n>` being its length. `ERR badvalue` drops the key like
  `ERR internal`. A key whose server's
  breaker is open is dropped and counted.
- (B2.) The value is read and framed before a connection is taken. A key whose local record
  fails its check (logged and dropped as in ecd-store.md §Integrity) is skipped and counted in
  `up_dropped`, like a key no longer there. Any other error while framing (an I/O error
  reading the pack or writing the spool) drops the key, counted in `up_dropped`, with the log
  line `upstream upload <key>: <error>`. Neither touches the server's breaker: nothing was
  sent.
- (Adopted 2026-12-31.) Before a connection is taken, the value is read in full and checked
  (in memory below 4 MiB, else in an unlinked spool file in tier 0), with the skips and drops of
  the previous item. On a version-2 connection the PUT is `PUT <key> <n>` with `<n>` the value's
  length, then the value as it is. On a version-1 connection the value is framed as above,
  read again from the local store (a key gone or bad by then is dropped the same way, without
  touching the breaker). A retry on a new connection (§Connections) sends whatever that
  connection's version asks for.
- Replies: `OK` counts in `up_puts`. `ERR denied` logs `upstream <addr>: uploads denied`
  and disables uploads to that server until the process restarts. `ERR busy`, `ERR badkey`
  and `ERR internal` drop the key and keep the connection, and are not failures. Anything
  else is a failure and drops the key.
- At shutdown, with a config, the uploader keeps going during the drain (§Drain); what is
  left when it ends is dropped.

### Breaker

Each server has a breaker, closed at start.

- A **failure** is: a connect, TLS, HELLO or AUTH failure; a deadline passing; an I/O
  error; an unexpected reply; an `ERR` reply other than `busy`, `denied`, `badkey`,
  `internal` and (B2) `badvalue`. Any other reply resets the server's count of consecutive
  failures; nothing else resets it. On GET and HAS, those five `ERR` replies are `MISS` and
  `0`, and the connection is kept.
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
the query counts and the time saved (2026-12-27 and 2026-12-28, ecd-protocol.md §STATS):

```
 up_gets=%d up_hits=%d up_fails=%d up_queued=%d up_puts=%d up_dropped=%d up_open=%d
```

`up_gets`/`up_hits`: GETs sent upstream and `OK` replies. `up_fails`: failures. `up_queued`:
keys waiting now. `up_puts`, `up_dropped`: as above. `up_open`: servers whose breaker is
open now. Without `upstream` the line is unchanged.

### Read-ahead (R3b, adopted 2026-12-01)

ec pipelines lookups: a C or C++ hit sends `GET r/… o/… d/… e/…` at once, rustc sends
`o/` and `e/`, and `ec cache` sends 256 at a time. Read-ahead asks upstream for the misses
of such a run in one round trip instead of one each. The network protocol has no batch verb: a batch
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

## Operations (R4, adopted 2026-12-02)

Metrics and health checks over plain HTTP, graceful drain on shutdown, per-identity rate
limits, and the reload of TLS files and limits (§Reload). Decisions are in
`implementation/14-ecd-remote.md` §R4 decisions.

### Admin endpoint

With `admin_listen` set, ecd serves plain HTTP on that address, in any role. It has no TLS
and no authentication: bind it to loopback or a private network. It is bound after the stores
open and the other listeners are bound (a bind error is fatal, exit 1, logged as
`listen tcp <addr>: bind: <errno text>`), logs `admin listening on http <addr>`, and serves
until the process exits, through the drain.

- One request per connection. ecd reads the request head, up to and including the first empty
  line (`\r\n\r\n` or `\n\n`), within 5 s of the accept; it reads no body. A head over 8 192
  bytes, or one whose first line is not `<method> <target> HTTP/1.<digit>` (single spaces),
  gets `400`. A head that does not arrive within 5 s, or a connection closed first, is closed
  with no reply.
- At most 16 admin connections are open at once; more are closed at accept with no reply.
  Accept errors are retried as in §Accept errors.
- The method must be `GET` or `HEAD` (`HEAD` gets the headers of a `GET` and no body); any
  other gets `405` with an `Allow: GET, HEAD` header. The target's path is the part before
  the first `?`.
- Every reply is `HTTP/1.1 <code> <reason>\r\n`, then `Content-Type: <type>\r\n`,
  `Content-Length: <n>\r\n`, `Connection: close\r\n`, any extra header, `\r\n` and the body;
  then the write side is shut down, input is read and discarded until the client closes (at
  most 1 s and 64 KiB), and the connection is closed. Closing with unread input (a head over
  8192 bytes, a body) would send a reset that can make the client lose the reply.

| Path | Code and body | Content-Type |
|---|---|---|
| `/metrics` | `200 OK`, §Metrics | `text/plain; version=0.0.4; charset=utf-8` |
| `/healthz` | `200 OK`, `ok\n` | `text/plain; charset=utf-8` |
| `/readyz` | `200 OK`, `ready\n`; during the drain `503 Service Unavailable`, `draining\n` | `text/plain; charset=utf-8` |
| anything else | `404 Not Found`, `not found\n` | `text/plain; charset=utf-8` |

The other replies are `400 Bad Request` with `bad request\n` and `405 Method Not Allowed`
with `method not allowed\n`, both `text/plain; charset=utf-8`.

### Metrics

The Prometheus text format, version 0.0.4. Each family is `# HELP <name> <help>\n`,
`# TYPE <name> <type>\n`, then one line per series, `<name>{<labels>} <value>\n` (no braces
without labels). Families come in the order of the tables below; a family whose role is not
running is left out entirely. Within a family, series are sorted by their label values, bytes
compared. Label values are escaped as the format says (`\\`, `\"`, `\n`). Values are decimal
integers, except `_seconds` values, printed with exactly three decimals. Counters start at 0
when the process starts, as STATS does.

Every process:

| Name | Type | Labels | Value |
|---|---|---|---|
| `ekacache_build_info` | gauge | `version` | 1; `version` the package version, e.g. `0.2.0` |
| `ekacache_start_time_seconds` | gauge | | the unix time the process started |
| `ekacache_draining` | gauge | | 1 during the drain, else 0 |

Each running store, with `role` `local` or `central` (a central value sums its shards), and
(2026-12-23) `local/<name>` for each local namespace (§Local sockets and namespaces):

| Name | Type | Labels | Value |
|---|---|---|---|
| `ekacache_store_keys` | gauge | `role` | STATS `keys` |
| `ekacache_store_packs` | gauge | `role` | STATS `packs` |
| `ekacache_store_bytes` | gauge | `role`, `tier` | bytes of packs in tier `tier` (`0`, `1`) |
| `ekacache_store_budget_bytes` | gauge | `role`, `tier` | that tier's budget, 0 = unbounded |
| `ekacache_store_live_bytes` | gauge | `role` | STATS `live` |
| `ekacache_store_crc_errors_total` | counter | `role` | GETs that found a bad record (ecd-store.md §Integrity) |
| `ekacache_store_namespace_keys` | gauge | `role`, `namespace` | index entries whose key's prefix is `namespace` |
| `ekacache_store_namespace_live_bytes` | gauge | `role`, `namespace` | their value bytes; for a recipe, the recipe's bytes (its blocks are shared and counted below) |
| `ekacache_store_blocks` | gauge | `role` | (B2) block entries |
| `ekacache_store_block_bytes` | gauge | `role` | (B2) their stored bytes (`s`, compressed or not) |
| `ekacache_store_block_raw_bytes` | gauge | `role` | (B2) their raw bytes (`r`) |
| `ekacache_store_dangling_total` | counter | `role` | (B2) GETs and HASes that found a recipe naming a block no longer stored |
| `ekacache_store_verify_errors_total` | counter | `role` | (2026-12-08) blocks whose zstd frame did not decode back to the block at PUT and were stored raw (ecd-store.md §Put) |
| `ekacache_store_puts_dropped_total` | counter | `role` | (2026-12-14) PUTs of a write-once key already stored, dropped (ecd-store.md §Write-once results); always 0 for `central` |
| `ekacache_store_queue_puts` | gauge | `role` | (2026-12-08) PUTs answered and not yet stored (ecd-store.md §Put queue); always 0 for `central` |
| `ekacache_store_queue_bytes` | gauge | `role` | (2026-12-08) their value bytes |
| `ekacache_store_queue_memory_bytes` | gauge | `role` | (2026-12-08) bytes of PUT bodies held in memory for the queue, including bodies being read |
| `ekacache_store_queue_failed_total` | counter | `role` | (2026-12-08) queued PUTs whose store failed after they were answered (logged as `put <key>: <err>`) |

A key's **prefix** is its bytes before the first `/`: the namespace in a central store, the
entry kind (`o`, `r`, `m`, …) in a local one. A prefix that is not 1 to 64 bytes of
`[A-Za-z0-9._-]`, a key with no `/`, and every prefix after the first 256 distinct ones a
store has indexed since it opened count under `namespace="_other"`. A prefix stays listed (with
0) once its entries are gone.

The local role:

| Name | Type | Labels | Value |
|---|---|---|---|
| `ekacache_local_gets_total` | counter | | STATS `gets` |
| `ekacache_local_hits_total` | counter | | STATS `hits` |
| `ekacache_local_puts_total` | counter | | STATS `puts` |
| `ekacache_local_ids` | gauge | | STATS `ids` |
| `ekacache_local_slots` | gauge | | STATS `slots` |
| `ekacache_local_slots_waiting` | gauge | | STATS `waiting` |
| `ekacache_local_slots_limit` | gauge | | the slot limit |
| `ekacache_local_queries_total` | counter | `tool`, `outcome` | (2026-12-27) front-end queries by how they ended (ecd-protocol.md §Query outcomes): `tool` `cc`, `rustc`, `go`; `outcome` `hit`, `new_key`, `inputs_changed`, `object_gone`. All twelve series, zeros included |
| `ekacache_local_timed_hits_total` | counter | `tool` | (2026-12-28) hits whose compile cost was known (ecd-protocol.md §Time saved): STATS `<tool>_timed`; `tool` `cc`, `rustc`, both series, zeros included, as for the next two |
| `ekacache_local_saved_cpu_seconds_total` | counter | `tool` | (2026-12-28) compiler CPU time the hits replayed: STATS `<tool>_saved_cpu_us`, in seconds with six decimals |
| `ekacache_local_saved_wall_seconds_total` | counter | `tool` | (2026-12-28) compiler wall-clock time the hits replayed: STATS `<tool>_saved_wall_us`, in seconds with six decimals |
| `ekacache_local_puts_denied_total` | counter | | (2026-12-23) PUTs dropped on a socket with no `write` namespace; only when `local.sockets` is not empty |
| `ekacache_local_unread_hits_total` | counter | `namespace`, `tool` | (2026-12-31) query GETs that missed on their socket and that this namespace, which the socket does not read, holds (§Unread answers); one series per namespace (`main` first, then the declared ones in name order) and tool (`cc`, `rustc`, `go`); only when `local.sockets` is not empty |
| `ekacache_local_connections` | gauge | | (2026-12-31, adopted Q-PROTO-9) connections open on the local role's Unix sockets, from accept to close |
| `ekacache_local_refused_total` | counter | | (2026-12-31) connections closed at accept by `local.max_connections` |
| `ekacache_local_timeouts_total` | counter | | (2026-12-31) connections closed by `local.idle_timeout_ms` or `local.io_timeout_ms` |
| `ekacache_upstream_gets_total` | counter | | `up_gets` (only with `upstream`, as are the next six) |
| `ekacache_upstream_hits_total` | counter | | `up_hits` |
| `ekacache_upstream_failures_total` | counter | | `up_fails` |
| `ekacache_upstream_queued` | gauge | | `up_queued` |
| `ekacache_upstream_puts_total` | counter | | `up_puts` |
| `ekacache_upstream_dropped_total` | counter | | `up_dropped` |
| `ekacache_upstream_open_servers` | gauge | | `up_open` |

The central role:

| Name | Type | Labels | Value |
|---|---|---|---|
| `ekacache_net_connections` | gauge | | STATS `conns` |
| `ekacache_net_refused_total` | counter | | STATS `refused` |
| `ekacache_net_tls_errors_total` | counter | | STATS `tls_errors` |
| `ekacache_net_denied_total` | counter | | STATS `denied` |
| `ekacache_net_busy_total` | counter | | STATS `busy` |
| `ekacache_net_put_memory_bytes` | gauge | | PUT body bytes held in memory now |
| `ekacache_net_requests_total` | counter | `identity`, `verb` | GET, HAS and PUT requests read from authenticated connections, `verb` `get`, `has`, `put`, whatever the reply |
| `ekacache_net_hits_total` | counter | `identity` | GETs answered `OK` |
| `ekacache_net_received_bytes_total` | counter | `identity` | PUT body bytes read, stored or not (framed bytes at version 1, B2; raw at version 2, 2026-12-31) |
| `ekacache_net_sent_bytes_total` | counter | `identity` | GET value bytes written (framed at version 1, raw at version 2) |
| `ekacache_net_rate_busy_total` | counter | `identity` | `ERR busy` from the rate limit |
| `ekacache_net_throttled_seconds_total` | counter | `identity` | time requests waited for the rate limit |

Per-identity series exist for every identity that has authenticated since the process
started, including identities a reload removed. The help texts are the Value column's first
clause, as in the example; they are informative.

```
# HELP ekacache_draining 1 during the drain, else 0
# TYPE ekacache_draining gauge
ekacache_draining 0
# HELP ekacache_net_requests_total GET, HAS and PUT requests read from authenticated connections
# TYPE ekacache_net_requests_total counter
ekacache_net_requests_total{identity="ci",verb="get"} 12
ekacache_net_requests_total{identity="ci",verb="put"} 3
```

Series with a value of 0 are printed, except per-identity `verb` series never used.

### Rate limits

An identity with `requests_per_second` (R) or `bytes_per_second` (B) has token buckets, shared
by all its connections. Each bucket starts full, holds at most one second's worth (R requests,
B bytes) and refills continuously at its rate.

- A GET, HAS or PUT costs one request token. The value bytes a GET sends and the body bytes a
  PUT reads cost byte tokens, taken once the request is done; the byte bucket may go negative
  (a debt that later requests wait for). PING, STATS and the purge verbs cost nothing.
- After a GET, HAS or PUT line is read and the identity looked up (§Reload), ecd computes the
  wait: until the request bucket holds 1 token and the byte bucket is not negative.
  - No wait: the request runs and takes its token.
  - A wait up to `throttle_max_ms`: the connection sleeps (no timeout runs meanwhile), then
    the request runs and takes its token. The wait is added to
    `ekacache_net_throttled_seconds_total`.
  - A longer wait: the reply is `ERR busy\n` and the connection stays open; a PUT's body is
    read and discarded first, and costs nothing. No tokens are taken. Counted in STATS
    `busy` and `ekacache_net_rate_busy_total`.
- Requests on one connection run in order, so a throttled request delays the ones pipelined
  behind it.

The local role's upstream sees a throttled request as a slow server: a wait past its
`deadline_ms` is a failure (§Breaker). Keep `throttle_max_ms` below the clients' deadline.

### Drain

On the first SIGINT or SIGTERM, with `EKACACHED_CONFIG` set:

1. ecd logs `draining for up to <d>` (`<d>` is `drain_timeout_ms`, printed as in §Accept
   errors), `/readyz` answers `503` and `ekacache_draining` is 1.
2. Every accept loop stops, the Unix one included (its socket is removed as before). The
   admin endpoint keeps serving.
3. Network connections that are not authenticated yet are closed. An authenticated connection
   finishes the request it is in, and the requests whose whole line it has already received;
   at the next point where it would wait for request bytes, it closes (with a TLS
   `close_notify`). A connection waiting for its next request closes at once.
4. The local role's uploader keeps uploading the queue. Open Unix socket connections keep being
   served, and their PUTs are still queued.
5. The drain ends when no network connection is open and the upload queue is empty with no
   upload in flight; ecd logs `drained`. Or it ends when `drain_timeout_ms` has passed since
   step 1; ecd logs `drain timed out: <n> connections, <m> uploads left` (network connections
   open, keys queued or in flight).
6. Then the stores close as before (ecd-daemon.md §Signals and shutdown) and ecd exits 0.
   Unix socket connections still open are cut, as before.

Later SIGINT/SIGTERM signals are ignored, during the drain too (Q-DAEMON-6). Without
`EKACACHED_CONFIG` nothing changes: no drain, no new log lines.

## Local sockets and namespaces (adopted 2026-12-23)

Without this section every build that can reach the socket is trusted alike: any of them can
store a value that every later build replays, and the upstream uploads it into the host's
`write` namespace. The `local` section lets one host serve builds of different trust. Each
extra Unix socket has its own `read` list and at most one `write` namespace, like an identity
(§Identity), and each local namespace is a store of its own. Which socket a build sees is
decided by what Nix mounts at `/nix/var/nix/ekacache` in its sandbox, outside the build's
control. The design is in
[`implementation/18-local-namespaces.md`](../implementation/18-local-namespaces.md).

### Config

```json
"local": {
  "namespaces": { "untrusted": { "size": "20G" } },
  "sockets": [
    { "path": "/nix/var/nix/ekacache-untrusted/socket",
      "read": ["main", "untrusted"], "write": "untrusted" },
    { "path": "/run/ekacache/readers/socket" }
  ]
}
```

| Field | Type | Default | Meaning |
|---|---|---|---|
| `namespaces` | object, name to Namespace | `{}` | the local namespaces |
| `sockets` | array of Socket | `[]` | Unix sockets besides the command line's |
| `max_connections` | integer | `8192` | (adopted Q-PROTO-9, 2026-12-31) open connections on every Unix socket of the local role together ([ecd-protocol.md §Limits and timeouts](ecd-protocol.md#limits-and-timeouts-adopted-q-proto-9-2026-12-31)) |
| `idle_timeout_ms` | integer | `3600000` | (adopted Q-PROTO-9) waiting for the next request line, while the connection holds no slot token |
| `io_timeout_ms` | integer | `60000` | (adopted Q-PROTO-9) one read or write inside a request, or of a reply, making no progress |

The three integers are as in §Limits (`1 ..= 2^31-1`; a timeout of `0` is an error), and apply
without `EKACACHED_CONFIG` too, with these defaults.

A Namespace has one field, `size` (string, default `"10"`): its budget, as `EKACACHED_SIZE`
(`<n>[M|G|T]`, no suffix = GiB, `"0"` = unbounded). A namespace name is a namespace as in
§Identity. `main` is reserved: it names the local store the role always had (`EKACACHED_SIZE`,
`EKACACHED_COLD`), which the command line's socket reads and writes.

| Socket field | Type | Default | Meaning |
|---|---|---|---|
| `path` | string, **required** | | the socket's path, used as the command line's socket is |
| `read` | array of namespace | `["main"]` | namespaces GET and HAS search, in this order |
| `write` | namespace or `null` | `null` | the namespace PUT stores into; `null` makes the socket read-only |

`local` needs the local role. With no socket argument (central only), ecd prints
`ecd: config <path>: local needs the local role` and exits 2; with neither a socket argument
nor `listen`, the usage error comes first. New config errors, in the format of §Config errors:

| Problem | `<message>` |
|---|---|
| a namespace named `main` | `local namespace "main": reserved` |
| a bad namespace name | `local namespace "<n>": bad name` |
| a bad `size` | `local namespace "<n>" size "<v>": want <n>[M\|G\|T], 0 = unbounded` |
| an empty `path`, or one with a NUL | `local socket "<p>": bad path` |
| two sockets with one `path` | `local socket "<p>": duplicate path` |
| a `read` or `write` name that is neither `main` nor declared | `local socket "<p>": unknown namespace "<n>"` |
| a `path` equal to the socket argument (bytes) | `local socket "<p>": same path as the command line's socket` |
| `max_connections`, `idle_timeout_ms` or `io_timeout_ms` out of range | `local <field>: out of range` |

The last is checked before any store is opened, like the others. `local` is not reloaded
(§Reload step 5).

### Startup and shutdown

- After the local store opens and logs its tiers, each namespace opens a store with one tier,
  `$XDG_CACHE_HOME/ekacache/namespaces/<name>` (the same cache directory as `packs`) with its
  `size` as budget, write-once like the local store (ecd-store.md §Write-once results), and
  logs `namespace <name> <dir> budget <b>` (or `budget unbounded`). A store that fails to open
  is fatal (exit 1, its message), in name order.
- Then the command line's socket is made as ecd-daemon.md §Startup order says (directory,
  remove, bind, `chmod 0666`), then each socket of `sockets` in config order, the same way and
  with the same fatal errors.
- The command line's socket logs its `listening on` line first. Each other socket then logs
  `listening on <path>, read <ns> <ns>…, write <ns>`: the `read` names separated by single
  spaces (`none` if empty) and the `write` name (`none` if `null`).
- Every socket checks its peers as ecd-daemon.md §Peer authentication says.
- SIGINT/SIGTERM closes every socket and unlinks every path that does not start with `@`, then
  shutdown continues as before. Every namespace store is closed after the local store.

### Requests on a socket

A socket's connections speak the local protocol unchanged ([ecd-protocol.md](ecd-protocol.md)),
with these differences:

- **GET** counts once in `gets`, then looks the key up in each `read` namespace in order and
  answers from the first that has it (counted once in `hits`); `MISS` if none does. The lookup
  in `main` is the local role's GET, read-through and read-ahead included (§Local GET,
  §Read-ahead); a fill is stored in `main`. A lookup in another namespace is a store lookup
  (ecd-store.md §Get), with the integrity rules of a local GET. An empty `read` misses.
- **HAS** looks the same way and answers `1` at the first namespace that has the key, with the
  recency side effect in that namespace's store (Q-PROTO-1); `main` asks upstream on a local
  miss (§Local HAS).
- **PUT** with a `write` namespace is the local PUT (ecd-protocol.md §PUT, ecd-store.md §Put
  queue), stored in that namespace's store. Only a PUT into `main` is queued for upload
  (§Write-behind); other namespaces are never uploaded.
- **PUT** with no `write` namespace: the key and size are checked as for a stored PUT (a hang-up
  where that would hang up), then exactly `<size>` body bytes are read and dropped, without
  decoding them on versions 0 and 1, and the reply is `OK\n`. Nothing is stored or uploaded.
  The PUT counts in `puts` (it is answered `OK`, adopted Q-PROTO-2) and in
  `ekacache_local_puts_denied_total`. A body that
  ends early is a hang-up with the log line `put <key>: <error>`, as for a stored PUT.
- **STATS** first waits for the PUTs queued before it in `main` and in the socket's `write`
  namespace (§STATS), then sends the same line as on the command line's socket (the `main`
  store's figures).
- **IDS, SLOT, DONE, HELLO** are unchanged: identities and slots are the host's, shared by
  every socket.

Answering a dropped PUT `OK` keeps ec unchanged: ec prints a failed store on the compiler's
stderr (Q-CLIENT-9), and a read-only socket is not a failure.

### Unread answers

Added 2026-12-31 (phase N3 of
[`implementation/18-local-namespaces.md`](../implementation/18-local-namespaces.md)). It
measures what keeping untrusted writes out costs trusted builds before anyone relies on it.
When a GET of a query key (`m/…` or `go/a/…`, the keys that open a query in ecd-protocol.md
§Query outcomes) gets `MISS` on a socket, ecd looks the key up in each local namespace, `main`
included, that the socket's `read` list does not name. Each one that holds the key, or has a
PUT of it queued, adds 1 to `ekacache_local_unread_hits_total{namespace,tool}` (§Metrics).
The lookup has no recency effect, never asks the upstream, and changes no reply or other
counter. A hit and other keys are not looked up. On a socket that reads every namespace
there is nothing to count.

### What it guarantees

- A connection on a socket whose `read` list holds only `main` never gets a value that a socket
  without `main` as its `write` namespace stored, from this host or through the upstream
  (whose `write` namespace only `main`'s PUTs reach).
- A namespace's budget, eviction and write-once claims are its own: PUTs into one namespace
  cannot evict or claim keys in another.
- Nix decides which socket a build sees (`extra-sandbox-paths`, and a `pre-build-hook`, whose
  entry for a target replaces the global one). A build that is not sandboxed sees the host's
  file system and can reach every socket, so the separation needs `sandbox = true`.

## Quirks

### Q-REMOTE-1: HAS moves recency on the central server too

**Current behavior**: HAS on a network connection has the same side effect as a GET hit
(the pack's `used` and, at most once a minute, its mtime), as HAS on the Unix socket does (Q-PROTO-1).

**Impact**: A client that probes with HAS keeps entries alive that nobody reads.

**Recommendation**: keep as-is, for symmetry with the local protocol.

### Q-REMOTE-2: Last write wins inside a namespace

**Current behavior**: Two identities that write the same namespace overwrite each other's
entries: of two PUTs of one stored key, the one whose record reserved later wins
(ecd-store.md §Put). Each record names its writer, so an admin can purge one writer's entries
(§Purges).

**Impact**: Within one namespace, every writer is trusted equally. That is the trust model
(D2): give writers that do not trust each other different namespaces.

**Recommendation**: keep as-is.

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
