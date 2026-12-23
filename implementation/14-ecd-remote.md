# 14. ecd as a multi-client, networked cache

Status: design, written 2026-11-30. R1 to R4 are implemented on branch `ecd-remote`
([STATUS.md](STATUS.md) has the details and the load test); R5 has not started and needs its
own sign-off. Since 2026-12-01 there is one protocol version (1)
and one record format (§R2 decisions); until then the drafts called the network protocol
"v2" and the new records "v2 records". The normative bytes are in
[`behaviors/ecd-remote.md`](../behaviors/ecd-remote.md). This doc holds the reasoning, the
requirements, the architecture and the plan.

## Goal

Today every build host runs its own ecd, and a compile done on one host is never reused on
another. The goal is a shared cache: one (or a few) central ecd servers that many hosts read
and write, safe on an untrusted network and fast enough for a fleet of builders.

The **Nix sandbox has no network**, so this does not touch ec. A build still reaches only
the host's Unix socket. The topology is therefore:

```
 build sandbox ── ec ──unix──▶ local ecd ──TLS (network protocol)──▶ central ecd ──▶ sharded packs
   (no network)                (slots, IDS,   read-through,          (auth, namespaces,
                                local packs)  write-behind            limits)
```

- The **local ecd** keeps everything host-local: SLOT/DONE (compile slots), IDS (store file
  identities) and its own packs. From R3 on it forwards local misses to the central server
  and uploads local PUTs in the background.
- The **central ecd** serves GET, HAS and PUT (plus PING, STATS and AUTH) over TCP with TLS.
  It never serves SLOT or IDS: those answer questions about one host.
- Roles are **composable** (decision D6). One process can run the local socket, a network
  listener and (R3) an upstream link at once, so a small team can make one big builder the
  cache server.

## Decisions (2026-11-30)

Asked and answered in the design session. Each is the recommended option.

| # | Question | Decision |
|---|---|---|
| D1 | Protocol between local and central ecd | **The ecd line protocol over TCP + TLS** (version 1, `HELLO 1`, ALPN `ekacache/1`; drafted as "v2" until 2026-12-01): the Unix socket's framing plus AUTH, error replies, BUSY and (R3) pipelined batches of GET/HAS. Rejected: gRPC REAPI (tonic/prost/h2 weight, two reads per lookup), HTTP/2 REST (hyper, and no byte-exact spec style). |
| D2 | Trust model | **Writers + namespaces.** Each identity reads an ordered list of namespaces, trusted first (e.g. `[ci, host-a]`), and writes at most one. CI writes the shared namespace; PR and developer hosts write only their own. Rejected for now: CAS split (value format change), ed25519 signing (R5 candidate). |
| D3 | Authentication | **mTLS and bearer tokens.** Either maps a connection to one identity. Tokens are stored as SHA-256 hashes and compared in constant time; certificates are matched by DNS SAN or by fingerprint. |
| D4 | Configuration | **`EKACACHED_CONFIG` names a JSON file** (serde_json). `ecd <socket>` is unchanged. With no argument and a config that has a listener, ecd runs without a Unix socket (central only). SIGHUP reloads the identities. |
| D5 | Hardening | **Network listeners get everything** (timeouts, connection and memory limits, per-identity limits, error replies). **Everywhere**: accept errors are retried with backoff (Q-DAEMON-5) and IDS hashes while streaming (Q-ID-2); neither changes wire bytes. The Unix protocol otherwise stays byte for byte. |
| D6 | Central store | **Pack store, sharded, with checksummed records.** N independent shards chosen by key hash; body writes outside the lock (reserve, pwrite, publish); a record with CRC32C, write time and writer (the namespace is the stored key's prefix). R1 shipped the sharding on the Go record format; R2 replaced that format with the checksummed one for every store, local included, and added the unlocked writes (see §Why the store work is split, §R2 decisions). |
| D7 | Composable roles | **Yes**: any combination of local socket, network listener and upstream, chosen in the config. |

## Prior art

Read for this design, summarised here so that the requirements below can cite it.

**Bazel / REAPI.** The Remote Execution API splits the cache in two: the Action Cache (AC)
maps an action digest to an `ActionResult`, and the CAS maps a digest to bytes. CAS entries
verify themselves, so the trust boundary is the AC write: an AC entry can name any output.
Servers make AC writes a separate permission (BuildBuddy roles `CACHE_WRITE` vs `CAS_WRITE`;
Buildbarn's per-store authorizers, typically "CI writes AC, everyone writes CAS"). Bazel's
client uses `--disk_cache` with `--remote_cache` (a local tier in front of the remote one,
which is our local ecd + central ecd), `--remote_upload_local_results`,
`--remote_local_fallback` and a circuit breaker that stops talking to a failing remote.
Retries are only for `UNAVAILABLE` and `RESOURCE_EXHAUSTED`.

**bazel-remote.** One process, HTTP and gRPC, a disk LRU, optional S3/GCS proxy. Uploads to
the proxy are asynchronous through a bounded queue (`max_queued_uploads`); a full queue drops
the upload rather than blocking the build. Auth is htpasswd or mTLS, with an optional
"unauthenticated reads" mode. Writes can be disabled per server.

**Buildbarn.** A storage stack that composes: `LocalBlobAccess` (a ring of blocks with an
in-memory index, close to our bitcask packs), sharding across nodes by rendezvous hashing
(adding a node moves 1/N of the keys), mirroring, read caching, and an authorizer per store
and per instance name. Instance names play the role of our namespaces.

**Buck2.** `buckd` is already a multi-client daemon: clients connect over a local socket and
authenticate with a token file that only the user can read. It keeps one shared RE session
per daemon, not per client. Its remote dep-file cache is a two-level lookup like our k1/k2
scheme. Cache uploads are off by default and gated by a write-permission probe at startup,
so a read-only host does not spam failing uploads.

**sccache.** Its "client-side" mode is the same split as ec/ecd: a local server process that
the compiler wrapper talks to, which talks to a remote storage backend (S3, GCS, Redis,
memcached, WebDAV). Remote failures degrade to local compiles.

**ccache.** A remote storage helper protocol with sharding (`|shards=a,b,c`), a read-only
flag and per-entry XXH3 checksums. Corruption is detected on read and the entry is treated
as a miss.

**Turborepo / Nx.** Remote caches over HTTP with a bearer token per team; Turborepo can sign
artifacts with HMAC so a compromised store cannot serve forged entries. Nx documents the
"CI writes, developers read" pattern as the baseline against poisoning.

**Nix binary caches.** `narinfo` files are signed with ed25519 and clients trust a list of
public keys; content-addressed derivations add *realisations* (input hash to output path),
which are the analogue of our action entries and are likewise signed.

**Incidents.** CREEP (CVE-2025-36852) showed remote caches in Nx/Turborepo-style setups that
let any branch's CI write the shared namespace, so a PR could plant an artifact that `main`
later consumed. GitHub Actions cache poisoning is the same class: a workflow with a weaker
trust level writes a cache scope that a stronger one reads. Both are fixed by keeping writes
from less trusted builds out of the namespaces that trusted builds read. That is D2.

## Our keys and what they mean for trust

| Key | Content-addressed? | Trust |
|---|---|---|
| `m/<k1>` (manifest) | no: last write wins | a manifest checks only the inputs it names: an empty one validates and points at a k2 its writer can fill, so whoever writes `m/` in a namespace also chooses what its readers replay (corrected 2026-12-23, [18](18-local-namespaces.md#write-once-results-do-not-protect-a-cached-compile)) |
| `o/<k2>`, `e/<k2>`, `d/<k2>`, `r/<k2>` (results) | no: the key is the hash of the *inputs* | **AC-like**: whoever writes them chooses the object code every reader gets |
| `go/a/…` (Go action) | no | AC-like |
| `go/o/<hash>` (Go output), `b/<hash>` (blobs) | yes | CAS-like, but nobody re-hashes the value on read today |

Nothing in a value says who wrote it, and ec cannot check that a result matches its key. A
shared server must therefore **restrict who can write what readers trust**. The namespace
model does that with no change to keys or values. A server-side CAS check (re-hash
`b/<hash>` on PUT) is possible later but buys little while the AC-like keys exist.

## Requirements catalogue

Each requirement says what a production central cache needs, where it comes from, what ecd
does today, and which phase closes the gap.

### Security

| ID | Requirement | Source | ecd today | Phase |
|---|---|---|---|---|
| S1 | Encrypted, server-authenticated transport | all servers | Unix socket only | R1: TLS 1.3 (rustls, ring) |
| S2 | Client authentication | all servers | `SO_PEERCRED` uid/gid rules | R1: mTLS and bearer tokens |
| S3 | Authorization: read vs write, by namespace | REAPI AC/CAS split, BuildBuddy, Nx | anyone allowed can write | R1: identities with `read` list and `write` namespace |
| S4 | Untrusted builds cannot poison trusted namespaces | CREEP, GHA cache poisoning | n/a | R1 (D2); documented deployment pattern in the book |
| S5 | Secrets never stored in clear on the server | Buck2, bazel-remote htpasswd | n/a | R1: `token_sha256` |
| S6 | Credential rotation without downtime | ops | n/a | R1: SIGHUP reloads identities; TLS cert reload R4 |
| S7 | Integrity: corruption is detected, not served | ccache XXH3, Q-STORE-6 | no checksums | R2: CRC32C in every record |
| S8 | Provenance: who wrote an entry; purge by writer | BuildBuddy, Buildbarn | none | R2: writer in every record, purge verbs |
| S9 | Signed entries, so the server need not be trusted | Nix narinfo, Turborepo HMAC | none | R5 (optional) |
| S10 | No amplification of a single host's mistake: a bad namespace can be dropped | ops | n/a | R2: `PURGE NS`, `PURGE WRITER`, `CUTOFF` (done) |

### Throughput and latency

| ID | Requirement | Source | ecd today | Phase |
|---|---|---|---|---|
| T1 | Parallel writes | Buildbarn, bazel-remote | one global write lock held while a whole body (up to 2 GiB) is copied (`store/write.rs`) | R1: N shards; R2: body written outside the lock |
| T2 | GETs never wait for PUT bodies | | a GET waits for the write lock | R1 (per shard), R2 (gone) |
| T3 | Pipelining and batching | REAPI `FindMissingBlobs`, `BatchReadBlobs` | pipelining on the Unix socket | R1: pipelining over TLS; R3: `GETS`/`HASS` |
| T4 | Large values streamed, not buffered | REAPI ByteStream | yes (chunked reads, spool files) | R1 keeps it |
| T5 | Bounded memory under load | | PUT bodies under 4 MiB are held in RAM per connection, unbounded count | R1: `max_put_memory`, `ERR busy` |
| T6 | Builds never stall on the remote | Bazel circuit breaker, sccache fallback | n/a | R3: per-op deadlines, circuit breaker, local fallback |
| T7 | Uploads off the build's critical path | bazel-remote async proxy | n/a | R3: write-behind queue that drops when full |
| T8 | Duplicate in-flight lookups coalesced | Buildbarn, Buck2 | n/a | R3 (local ecd) |
| T9 | Remote hits fill the local cache | Bazel disk+remote | n/a | R3: read-through backfill |
| T10 | Horizontal scale | Buildbarn rendezvous sharding | one host | R3: client-side rendezvous hashing over several servers |

### Availability and operations

| ID | Requirement | Source | ecd today | Phase |
|---|---|---|---|---|
| O1 | Survives fd exhaustion and other accept errors | every server | exits 0 (Q-DAEMON-5) | R1: retry with backoff, everywhere |
| O2 | Timeouts and connection limits | every server | none (Q-PROTO-9) | R1: network listeners |
| O3 | Bounded work per request on the local socket | | IDS reads a whole file into RAM (Q-ID-2) | R1: streaming hash |
| O4 | Config reload without restart | | SIGHUP kills the daemon unsealed | R1: identities; R4: TLS material, limits |
| O5 | Metrics | Prometheus everywhere | STATS line | R1: STATS on the network; R4: `/metrics` |
| O6 | Health and readiness checks | k8s, load balancers | none | R1: `PING`; R4: HTTP health |
| O7 | Graceful drain on shutdown | | the accept loop stops, connections are cut at exit | R4 |
| O8 | Admin operations: purge, stats per namespace | BuildBuddy, Buildbarn | none | R4 |
| O9 | Per-identity rate limits | BuildBuddy | none | R1: connections per identity; R4: token buckets |
| O10 | Deployment docs: NixOS, systemd, TLS, a CI/PR namespace layout | | book covers the local daemon | R1 (book); R4 (NixOS module) |

## Architecture

### Process shape

```
                       ┌──────────── ecd process ─────────────────────────────┐
 ecd <socket> ───────▶ │ local front-end (Unix, protocol v0/v1, peer auth)     │──▶ local Store (packs)
                       │                                                       │
 EKACACHED_CONFIG ───▶ │ network front-end(s) (TCP+TLS, network protocol,      │──▶ CentralStore
   listen[]            │   identities, limits)                                 │     (N shards of packs)
                       │                                                       │
   upstream (R3) ────▶ │ upstream client: pool, read-ahead, coalescing,        │──▶ remote central ecd(s)
                       │   write-behind queue, breaker                         │
                       └───────────────────────────────────────────────────────┘
```

- `ecd <socket>` alone behaves exactly as today. `EKACACHED_CONFIG` adds roles.
- With both the socket and a listener (D7), the two front-ends share the process but not a
  store in R1: the local socket keeps `$XDG_CACHE_HOME/ekacache/packs`, and the network uses
  `store.dir`. The planned in-process upstream (`"upstream": {"local": "<identity>"}`) was
  dropped on 2026-12-01: pointing `upstream` at the process's own listener on loopback does
  the same at the cost of a TLS hop, with no second upstream code path. Either way a value
  is held in both stores (`ecd-remote.md` §One host as both).
- The central store is a `CentralStore` of N `Store`s, one per shard directory, each with its
  own lock, active pack, demoter and budget (`size / N`). A key's shard is
  `FNV-1a-64(<ns>/<key>) mod N`. N is fixed when the store is created and recorded in a
  `SHARDS` file.

### Why the store work is split (R1 / R2)

Writing a body outside the lock means reserving `[at, at+len)` in the active pack, releasing
the lock, writing the bytes, and publishing the index entry under the lock again. With the
Go record format (lengths, key, value; no checksum) this is not crash-safe: if the daemon dies mid-write, a scan of the unsealed pack
finds a complete-looking header followed by a half-written body and indexes it, so a later
GET serves garbage. That breaks the store model's `indexSound` invariant on a plain daemon
crash, not only on power loss. Holes left by a failed write cannot be truncated either,
because later reservations may already sit after them.

Checksummed records fix both: a CRC32C over header, key and value lets a scan reject a torn
record, and a record whose CRC fails is skipped by its length (or, if the lengths are
implausible, ends the scan as before). A failed write that cannot be truncated is marked dead
(`EKRD`). So the unlocked writes depend on the new format, and both change the store model.
R1 therefore got parallel writes from sharding alone, which changed nothing in the modelled
store. R2 added the new records, unlocked writes and the `spec/store.qnt` changes together.

### R2 decisions (2026-12-01)

- **No protocol versions before a release.** Nothing has been released, so the network
  protocol is not a "v2": it is version 1 like the Unix socket's (`HELLO n` with `n ≥ 1` gets
  `OK 1`; `HELLO 0` is `ERR version`), with ALPN `ekacache/1`. A future incompatible change
  bumps it.
- **One record format everywhere.** The CRC32C/time/writer record (drafted as "v2 records")
  is the only format, under the plain `.pack`/`.hint` names, for the local store and every
  central shard alike (ecd-store.md, adopted Q-STORE-6 and Q-STORE-16). The writer is empty
  locally. Old packs are not read: the store directory is emptied.
- **The local store gets unlocked writes too.** It is the same code, and a local daemon serving
  many parallel compiles benefits as much.
- **Namespaces are not a record field.** The namespace is the stored key's prefix
  (`<ns>/<key>`), so the record holds the writer and the time only.
- **Purges are index rules,** persisted in `PURGES`; the bytes stay until the demoter reclaims
  them. They are in R2, not R4.
- **The GET CRC is checked while streaming,** with the first chunk read before the header so
  most bad records become misses.
- **Model first.** `spec/store.qnt` was extended with reservations, deferred seals, failed
  writes and torn records, and its traces are replayed against the real store
  (`tests/store_itf.rs`). The model found two bugs before review: the demoter was not kicked
  when a publish ended a pack's last reservation (`idleWithinBudget`), and a pack whose only
  reservations all failed was sealed empty instead of deleted. It also shows that with
  deferred seals a key can fall back to an older value after power loss
  (`witnessPowerLossFallback`), even with fsync on seal; the value is still a complete one for
  that key (`indexSound`).

### R4 decisions (2026-12-02)

- **Admin endpoint: a separate plain HTTP listener** (`admin_listen`) with `/metrics`
  (Prometheus text 0.0.4), `/healthz` and `/readyz`, hand-written (one request per
  connection, no hyper). It works in any role, so a build host's local ecd can be scraped too.
  Rejected: HTTP inside the TLS port by ALPN (scrapers would need TLS config, and the network
  code a second protocol); a bearer token on `/metrics` (more scraper setup; bind to loopback
  instead).
- **Rate limits throttle, then reject.** Token buckets per identity for requests and bytes;
  a request waits up to `throttle_max_ms` (default 1 s, below the upstream's 2 s deadline),
  past that it gets `ERR busy`. Rejecting at once would turn every GET over the rate into a
  miss and a wasted compile; throttling alone could hold a client near its timeouts.
- **Drain covers network connections and the upload queue.** `/readyz` turns 503, accept
  loops stop, connections finish what they have received and close at the next request
  boundary, and a local ecd keeps uploading its queue, all within `drain_timeout_ms`. The Unix
  socket keeps Go's shutdown (cut at exit): ec treats a cut connection as a miss.
- **SIGHUP reloads TLS files and limits** as well as identities. Listener addresses, the
  store, the upstream and the admin address still need a restart.
- **Per-namespace stats are metrics,** not a wire verb: each store keeps keys and live bytes
  per key prefix (namespace centrally, entry kind locally), capped at 256 prefixes.
- **No Quint model for R4.** Drain, throttling and reload are timing behaviour without new
  shared-state invariants; they are covered by integration tests.

### The network protocol in one paragraph

After the TLS handshake the client sends `HELLO 1`, then `AUTH <token>` unless its client
certificate already names an identity. GET, HAS and PUT keep their Unix socket shapes. The server
picks the namespaces: GET and HAS search the identity's `read` list in order, PUT writes its
`write` namespace. Errors that leave the stream in a known state get `ERR <code>\n` and the
connection stays open (`denied`, `busy`, `badkey`, `internal`); errors that do not get
`ERR <code>\n` and a close (`hello`, `auth`, `badreq`, `toolarge`). Bytes are in
[`behaviors/ecd-remote.md`](../behaviors/ecd-remote.md).

### Upstream client (R3)

What the local ecd does with a central server, following Bazel's disk+remote cache and
bazel-remote's proxy. R3 is split: R3a (`upstream.rs`, adopted 2026-11-30) is items 1 and
3–6; R3b (adopted 2026-12-01) is item 2 and `spec/remote.qnt`. Where the code differs from
this outline, the behaviour doc wins; the differences are noted inline.

1. **Read-through.** A local GET miss asks upstream. A hit is read into memory (below 4 MiB)
   or a spool file, stored with a local PUT, then served from the local store, so the next
   GET is local (T9). Teeing to ec while writing was dropped: serving from the store keeps
   one GET path and a failed fetch is still a plain `MISS`. HAS misses ask upstream too.
2. **Read-ahead.** ec pipelines GETs (`r/ o/ d/ e/` on a cc hit, the rustc `o/`+`e/` pair,
   256 at a time in `ec cache`). The misses already buffered behind a local miss go upstream
   as one batch per server, and replies are kept in request order (T3). R3b sends a batch as
   pipelined GETs (or HASes) on one connection rather than a new `GETS`/`HASS` verb:
   the network protocol already pipelines, so a batch verb would add wire rules for no fewer round
   trips (decided 2026-12-01). A batch is capped at 64 keys and 32 KiB of requests.
3. **Coalescing.** Identical keys in flight share one upstream request (T8).
4. **Write-behind.** A local PUT is acknowledged after the local write, as today, then
   queued for upload. The queue is bounded in entries and bytes; a full queue drops the
   upload and counts it (T7). R3a bounds the queue in entries only, since it queues keys
   and the uploader reads values back from the local store. Uploads to a server stop after
   its first `ERR denied`, rather than after a startup probe.
5. **Deadlines and breaker.** Each upstream op has a deadline (default 2 s for GET/HAS
   up to the reply line; a body fails after `deadline_ms` without progress rather than on a
   size-scaled deadline). After K consecutive failures the breaker opens for a
   backoff period and every request is local-only; a half-open probe closes it (T6). ec sees
   only local behaviour: a miss is a miss.
6. **Several servers.** Keys are spread by rendezvous hashing over the configured servers
   (T10), so adding a server moves 1/N of the keys and no coordinator is needed.

### Failure model

The cache is an optimisation: every failure becomes a miss or a dropped upload, never a
build failure. The two exceptions are configuration errors at startup (exit 2) and a fatal
store error (exit 1), as today. A central server that is down costs the fleet its shared
hits, nothing else.

## Quint model outline (`spec/remote.qnt`, R2 and R3)

R3b wrote the R3 half (2026-12-01): hosts with identities, the central map, local stores,
upload queues, read-ahead batches, coalescing, the breaker, and server outages, with
`noCrossNamespacePoisoning`, `centralSound`, `queueBounded`, `fetchingOwned`,
`oneFetchPerKey` and `progress` (the safety form of `buildNeverBlocks`), checked by
simulation in CI. `readOrder` and `localFirst` hold by construction in the model, so they
are scenario tests. R2 put the store's reservations and torn records in `spec/store.qnt` (with
`indexSound`, `sealAfterPublish` and a replay against the real store) rather than here. Still
to come: `reloadIdentities`, and replaying `remote.qnt` traces against the daemons. Local
sockets and namespaces (2026-12-23) added `mainTrusted`, `centralTrusted`,
`trustedAnswersTrusted` and `scratchLocal`; see [18](18-local-namespaces.md#quint-model). The
original outline:

- **State.** Namespaces; identities with `read: List[NS]` and `write: NS | none`; a central
  map `(ns, key) -> (value, writer)`; per-host local maps; per-host upload queues with a
  bound; in-flight upstream requests; a breaker state per host.
- **Actions.** `localPut(h, k, v)`, `enqueue`, `uploadOk`, `uploadDrop` (queue full),
  `remoteGet(h, k)` with read-through backfill, `coalesce`, `breakerOpen/Probe/Close`,
  `serverCrash`/`restart` (R2 store with reserve/publish and torn records),
  `reloadIdentities` (an identity loses write permission while a PUT is in flight).
- **Invariants.**
  - `noCrossNamespacePoisoning`: a value a host gets from upstream was written by an
    identity whose write namespace is in that host's read list.
  - `readOrder`: a hit is served from the first namespace in the read list that has the key.
  - `queueBounded`: no upload queue exceeds its bound; drops are counted.
  - `localFirst`: a key present locally is never fetched upstream.
  - `buildNeverBlocks`: every ec request gets a reply within the deadline plus local time,
    whatever the upstream does (modelled as fairness on the breaker).
  - `indexSound` (store, R2): after any crash, an indexed record is a complete record that
    was written under that key; a torn reservation is never indexed.
  - `sealAfterPublish` (store, R2): a pack is sealed only when it has no reservations in
    flight.

## Phases

| Phase | Ships | Exit criterion |
|---|---|---|
| **R1** | `EKACACHED_CONFIG`; sharded central store (on the Go record format until R2); TCP+TLS listener; network protocol GET/HAS/PUT/PING/STATS with AUTH; identities, namespaces, mTLS and token auth; network hardening (handshake/idle/IO timeouts, connection caps total and per identity, `max_put_memory` with `ERR busy`); accept-error retry everywhere (Q-DAEMON-5); streaming IDS hash (Q-ID-2); SIGHUP identity reload in config mode; book pages | tests for every rule in `ecd-remote.md` R1 sections pass; the local protocol tests are unchanged and pass; clippy clean |
| **R2** | one record format (CRC32C, writer, timestamp) for every store, protocol version 1 kept (§R2 decisions); body writes outside the shard lock; `spec/store.qnt` extended (reservations, torn records); purge by namespace or writer; min-timestamp invalidation | Quint traces replay against the store; crash tests with torn reservations |
| **R3a** | upstream client in the local ecd: pool, read-through and backfill, coalescing, HAS forwarding, write-behind, breaker, rendezvous hashing, `up_*` STATS | a two-host test (two local ecds, one central) shows cross-host hits; killing the central server never fails or stalls a build |
| **R3b** | read-ahead as pipelined batches; `spec/remote.qnt` with CI simulation; no in-process upstream (loopback instead) | timing tests show a pipelined run of misses costs one round trip; `remote.qnt` safety holds and its witnesses are reached |
| R4 | operations: Prometheus `/metrics` and HTTP health on an admin listener, graceful drain, TLS certificate reload, token-bucket rate limits per identity, admin verbs (per-namespace stats; purges shipped in R2), NixOS module and deployment guide | load test: N clients pipelining GET/PUT at line rate with bounded RSS |
| R5 (optional) | ed25519-signed entries (writer signs `(ns, key, BLAKE3(value))`, readers verify against trusted keys); object-storage cold tier | needs its own sign-off |

## Dependencies added in R1

Rows for [01-workspace.md §Dependencies](01-workspace.md#dependencies):

| Crate | Why |
|---|---|
| `rustls` (`default-features = false`, features `ring`, `std`, `tls12` off) | TLS 1.3 for the network listener. `ring` rather than `aws-lc-rs`: no cmake or C toolchain beyond what ring needs. |
| `tokio-rustls` | the rustls adaptor for tokio streams |
| `rustls-pki-types` | PEM parsing of certificates and keys (`PemObject`), so `rustls-pemfile` is not needed (re-exported by rustls) |
| `rustls-webpki` | `cert_dns`: a verified client certificate's DNS subjectAltName (already a rustls dependency) |
| `serde`, `serde_json` | the config file (already in the workspace for ec) |
| `sha2` | token hashes and certificate fingerprints (already in the workspace for ec) |
| dev: `rcgen` | throwaway CA, server and client certificates in tests |

`ring`, `rustls-webpki` and `untrusted` are under ISC, which `deny.toml` gains (a permissive,
MIT-compatible licence).

## Tests in R1

- `crates/ekacached/tests/remote.rs`: an in-process central server on `127.0.0.1:0` with
  rcgen certificates. Covers HELLO and AUTH (good token, bad token, cert identity by SAN
  and by fingerprint, no credentials), namespace read order and write isolation, `ERR`
  codes and which ones close the connection, `PUT` bodies consumed after `denied`/`busy`,
  pipelining, large (spooled) values, idle and handshake timeouts, connection caps,
  SIGHUP-style reload (through the API), and STATS.
- `crates/ekacached/src/config.rs` unit tests: every config validation message.
- Central store: shard choice is stable; `SHARDS` mismatch refused; budgets split.
- Q-DAEMON-5: `tests/accept_retry.rs` runs out of descriptors and the accept loop keeps going.
- Q-ID-2: the identity of a file larger than the hashing buffer matches the vector.
