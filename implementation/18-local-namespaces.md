# 18. Trusted and untrusted builds on one host

Status: phase N1 implemented (2026-12-23, branch `local-namespaces`). The normative bytes are
in [`behaviors/ecd-remote.md` §Local sockets and namespaces](../behaviors/ecd-remote.md); the
user-facing setup is [`book/src/setup/trusted-builds.md`](../book/src/setup/trusted-builds.md).
This doc holds the problem, the decisions and what is left.

## Problem

The central server already keeps writers apart (D2 in [14](14-ecd-remote.md)): an identity
reads an ordered list of namespaces and writes at most one. Trust there is per host. On the
host, every build that can reach the Unix socket can PUT, and nothing in a value shows that it
is what the compiler would have produced. A build therefore chooses what later builds on the
host replay, and the upstream uploads its PUTs into the host's `write` namespace, so one
untrusted build on a CI host could plant entries that the whole fleet replays.

### Write-once results do not protect a cached compile

Write-once results (ecd-store.md §Write-once results) stop a PUT from replacing `o/<k2>`. They
do not stop it from redirecting the lookup:

1. `m/<k1>` is not write-once: a manifest must move when an input changes.
2. ec accepts a manifest that names no inputs. `validate_impl`
   (`crates/ekacache-core/src/manifest.rs`) hashes only the lines it is given, so an empty
   manifest, or one with a single `!/nonexistent` line, validates, and its k2 is a key no honest
   compile writes.
3. A build PUTs that manifest under `m/<k1>` and a crafted object under `o/<that k2>`, a new key
   that write-once lets in. Every later compile with that k1 replays the object, also where an
   honest result was already cached.

ec cannot tell: a manifest cannot be checked for completeness without compiling. The only fix
is to keep untrusted writers out of what trusted builds read. The book's security page and
ecd-store.md said a manifest "cannot cause a wrong hit"; both were corrected with this change.

## Where trust comes from

A build controls its whole derivation (environment, arguments, builder) and can speak the
socket protocol itself, so nothing it says about itself counts. Nix does not tell a build, or a
`pre-build-hook`, which client asked for it. What a build cannot change is what Nix mounts in
its sandbox. Read in the Nix sources (master, 2026-12):

- `pre-build-hook` runs for sandboxed builds with the `.drv` path and the chroot directory. It
  prints `extra-sandbox-paths`, then `target=source` lines, then an empty line. Its entries are
  assigned after the global `sandbox-paths`, so an entry for a target replaces the global one.
- A trusted user can set any setting for one command (`--option pre-build-hook …`); the daemon
  runs each client connection in its own worker process, so the setting covers only the builds
  that connection starts. A user who is not trusted gets a warning and the setting is dropped.
- `--option extra-sandbox-paths` for a target the global setting already maps does **not**
  work: `appendOrSet` uses `map::insert`, so the global entry wins.
- `--option pre-build-hook` is not passed on to remote builders: a build sent to a machine in
  `builders` runs under that machine's `nix-daemon` and `nix.conf`, against that machine's
  `ecd`. A remote builder therefore has one trust level, its global mapping; one that maps
  the trusted socket must only be offered to trusted jobs (`--builders` per command, never
  the global `builders` of a host that runs untrusted builds).

Rejected as trust signals: peer uid and gid (build users are slots, not trust levels),
`/proc/<pid>/root` to the derivation (fragile across Nix versions, racy), and anything in the
derivation (`requiredSystemFeatures`, environment, name).

## Decisions (2026-12-23)

| # | Question | Decision |
|---|---|---|
| N-D1 | Model | **Sockets are identities, namespaces are stores**, as on the central server: each extra Unix socket has a `read` list and at most one `write` namespace. `main` is the store the local role always had. |
| N-D2 | Storage | **A pack store per namespace**, not prefixed keys in one store. Eviction is per pack, so a shared budget would let untrusted writes evict `main` (which also defeats write-once). Separate stores give each namespace its own budget and claims and reuse the store unchanged. Blocks are not shared across namespaces; scratch holds results `main` lacks, so little is lost. |
| N-D3 | A PUT with no `write` | **Read, drop, answer `OK`**, like a write-once drop. An error would make ec print a failed store on every compile (Q-CLIENT-9). No ec or wire change. |
| N-D4 | Upstream | **Only `main` is uploaded; fills go into `main`.** The host's upstream identity reads only what trusted builds on the host already read, so a read-only socket's miss may fill `main`. Scratch is host-local. |
| N-D5 | Choosing the socket | **Nix's sandbox mapping.** The untrusted socket's directory is the global `extra-sandbox-paths` entry at `/nix/var/nix/ekacache` (a missing hook leaves a build read-only), and a hook maps the trusted one. Who passes the hook is policy: a CI system for jobs of trusted branches, or a trusted user on a shared machine. |
| N-D6 | Command line socket | **Unchanged**: reads and writes `main`, so nothing changes without the `local` section. |

## Effectiveness

- Trusted builds lose only compiles that untrusted builds did and they did not: after a merge,
  `main` compiles each changed translation unit once.
- Untrusted builds keep every `main` hit; with a scratch namespace they also hit on their own
  earlier compiles (pushes, retries, other jobs of the same change).
- **Manifest shadowing.** With `read: ["main", "scratch"]`, a change that edits a header gets
  `main`'s `m/<k1>`, which fails validation; scratch's newer manifest is never consulted, so that
  file recompiles on every push. The fix is phase N2.

## Phases

| Phase | Ships | Status |
|---|---|---|
| N1 | `local` config, extra sockets, namespace stores, dropped PUTs, metrics, NixOS `trust` options and trusted hook, VM test, book page, `spec/remote.qnt` sockets and namespaces | done 2026-12-23 |
| N2 | manifest fall-through: the daemon returns each readable namespace's `m/<k1>` and ec uses the first that validates (local protocol version 3, ec change) | not started, needs sign-off |
| N3 | observe mode: count trusted misses that scratch would have answered, to measure the cost on real builds before enforcing | done 2026-12-31: always on, no switch, since it only reads an index on a miss; `ekacache_local_unread_hits_total` (ecd-remote.md §Unread answers) |
| N4 | per-namespace upstream credentials, so scratch can be shared between untrusted hosts through a central namespace of its own | not started |
| N5 | per-build tenant tokens mounted by the hook, so untrusted builds of different tenants cannot poison each other; a basis for quorum promotion between tenants | idea only |

## Quint model

`spec/remote.qnt` gives each host a command line socket (`cmd`), and adds a scratch socket
(`pr`, read `main` then `scratch`, write `scratch`) on h1 and a read-only one (`ro`) on h2.
Values carry the socket whose build produced them. `safety` adds:

- `mainTrusted`, `centralTrusted`: `main` on every host and the central store hold only
  values built on a socket that writes `main`;
- `trustedAnswersTrusted`: a socket that does not read scratch is only answered such values;
- `scratchLocal`: scratch holds only this host's own untrusted builds, never fills or uploads.

Values are opaque, so the manifest redirect is covered as one more untrusted value reaching
`main`. The flip `SEPARATE_NAMESPACES = false` (every socket writes `main`, as before N1)
violates `mainTrusted`. Witnesses: `witnessScratchHit`, `witnessReadOnlyReadThrough`,
`witnessLocalDenied`. Which socket a build gets is Nix's sandbox mapping and is outside the
model.

Not done in N1: macOS, where the sandbox is off by default and only separate hosts separate
builds.
