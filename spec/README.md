# ec / ecd Quint specification

Executable models of the parts of ec and ecd where getting the design wrong is a correctness
problem, not a cosmetic one. They are the abstract half of the rewrite contract. The concrete
half (byte layouts, messages, exit codes, environment) is in [`../behaviors/`](../behaviors/README.md).
Where the two disagree, `behaviors/` is authoritative about bytes and these models are
authoritative about which interleavings must stay safe.

Checked with Quint 0.33.1. Commands are run from the repository root. Source paths below are relative to
the original C++ and Go implementation (under `legacy/` until commit `86ea083`).

| Module | Models | Source of truth | Behaviour doc |
|---|---|---|---|
| `slots.qnt` (`slots`) | ecd's job-slot semaphore: grant rule, fewest-held-first fairness, hang-up release | `jigd/slots.go` | `ecd-slots.md` |
| `slots.qnt` (`slotNesting`) | why a child ec must not take a slot while its parent holds one (`EKACACHE_SLOT`) | `jig/src/process.cc` | `ecd-slots.md`, `environment.md` |
| `store.qnt` | the bitcask store: packs, hints, index, live accounting, tiers, demotion, reservations with deferred seals, failed writes, torn records, crash/restart | `jigd/store.go`, then `crates/ekacached/src/store/` for Q-STORE-16 | `ecd-store.md` |
| `blocks.qnt` | the block store: spans, block and recipe records, the block index, reuse at reserve, dangling recipes, torn spans and tails, eviction, crash/restart | new in the port (B2) | `ecd-store.md` |
| `ecd_protocol.qnt` | the line protocol per connection: pipelining, reply shapes, hang up on malformed input | `jigd/main.go` | `ecd-protocol.md` |
| `twokey.qnt` | soundness of the two-key (k1 manifest → k2 artifacts) cache, absent-path tracking | `jig/src/manifest.cc`, `cc_mode.cc` | `ec-keys.md`, `ec-cc-mode.md` |
| `gocache.qnt` | GOCACHEPROG put/get over ecd with concurrent go commands and eviction | `jig/src/gocache_mode.cc` | `ec-gocacheprog.md` |
| `remote.qnt` | the local ecd's upstream: namespaces and trust, read-through with backfill, read-ahead batches, coalescing, the breaker, write-behind; local sockets with their own namespaces, so untrusted builds never reach `main` | `crates/ekacached/src/upstream.rs`, `server/mod.rs` (new in the port) | `ecd-remote.md` §Upstream, §Read-ahead, §Local sockets and namespaces |
| `builder_rpc.qnt` | the `ec nix-store` client of builder-rpc-v0 (Nix worker protocol 1.38 subset) against an arbitrary daemon | `jig/src/nix_store_mode.cc` | `ec-nix-store.md` |

## Running

```sh
# scenario tests (each module's `run ...Test` definitions)
quint test --main=slots spec/slots.qnt
quint test spec/store.qnt
quint test spec/blocks.qnt
quint test spec/ecd_protocol.qnt
quint test spec/twokey.qnt
quint test spec/builder_rpc.qnt
quint test spec/remote.qnt

# random simulation against the safety invariants
quint run --main=slots       --invariant=safety       --max-steps=60 --max-samples=5000  spec/slots.qnt
quint run --main=slotNesting --invariant=noNestedWait --max-steps=20                     spec/slots.qnt
quint run --invariant=safety --max-steps=50 --max-samples=3000  spec/store.qnt
quint run --invariant=safety --max-steps=40 --max-samples=3000  spec/blocks.qnt
quint run --invariant=safety --max-steps=40 --max-samples=5000  spec/ecd_protocol.qnt
quint run --invariant=sound  --max-steps=30 --max-samples=20000 spec/twokey.qnt
quint run --invariant=entriesSound --max-steps=30 --max-samples=20000 spec/twokey.qnt
quint run --invariant=safety --max-steps=30 --max-samples=10000 spec/gocache.qnt
quint run --invariant=safety --max-steps=40 --max-samples=20000 spec/builder_rpc.qnt
quint run --invariant=safety --max-steps=40 --max-samples=10000 spec/remote.qnt
```

All of the above report no violation. `gocache.qnt` has no `run` tests; simulation alone covers it.

## Witnesses (expected to fail)

A `witness*` invariant is the negation of an interesting state. A violation proves that state
is reachable, so the safety properties are not holding vacuously.

| Module | Witness | Reached state |
|---|---|---|
| slots | `witnessQueueNonEmpty` | two or more waiters queued |
| slots | `witnessAbandonedWaiterGranted` | only with `CANCEL_ABANDONED = false` (Go): a waiter that hung up is still queued and will be granted (Q-SLOT-1) |
| store | `witnessEviction` | the last tier deleted packs |
| store | `witnessDemoted` | a pack moved to the cold tier |
| store | `witnessPowerLossFallback` | after power loss an older value is served: with `FSYNC_ON_SEAL = false` (Go) because a sealed pack's hint points past its truncated end; with fsync because a deferred seal left the key out of an older pack's hint before the newer, unsynced record was lost (Q-STORE-16) |
| store | `witnessDeferredSeal`, `witnessTornSkipped`, `witnessDead` | a pack sealed by its last publish; a scan that skipped a torn record; a failed write marked dead |
| store | `idleWithinBudgetEvenAfterStart` | only with `KICK_AT_START = false` (Go): an idle store stays over budget after a restart |
| blocks | `witnessDangling`, `witnessRecopy`, `witnessShared` | a GET of a dangling recipe; a block whose only copy was in the cold tier written again; two keys' recipes sharing a stored block |
| blocks | `witnessTornSpanBlock`, `witnessDeadSpan` | a block indexed from a span whose recipe was never written; a failed span marked dead |
| twokey | `witnessReplay`, `witnessCachedFailure` | a replayed hit, and a replayed deterministic failure |
| gocache | `witnessHit` | a get that returns a body |
| gocache | `witnessNativeHit` | a get that returns a native body (Q-GO-9) |
| builder_rpc | `witnessSubmitSuccess` | `submit` exits 0. Needs `--max-samples=200000` |
| remote | `witnessCrossHostHit`, `witnessCoalesced`, `witnessBatch`, `witnessBreakerOpen`, `witnessDropped`, `witnessDenied` | a host served another host's build; a GET waiting on another connection's fetch; a batch of two keys in flight; an open breaker; a dropped upload; a read-only host's uploads denied |
| remote | `witnessScratchHit`, `witnessReadOnlyReadThrough`, `witnessLocalDenied` | an untrusted build served its own scratch value; a read-only socket served a value read through from the central server; a PUT dropped on a read-only socket |

`remote.qnt` is new with the port, so it has no legacy source, and no trace replay yet: its
traces need a controllable clock and fault injection in the test harness. R2 modelled the
store's crash cases in `store.qnt` instead, whose traces are replayed by
`crates/ekacached/tests/store_itf.rs`. Simulation found one interleaving worth keeping (`reuploadTest`): a key
queued for upload, evicted, then backfilled from another namespace is uploaded with the
backfilled value. That is as specified, since the uploader reads values back from its local
store, and the invariant is stated in terms of the uploader's identity.
| builder_rpc | `witnessFetchSuccess` | `fetchurls` of 2 elements exits 0. Too rare for random simulation, so `fetchTwoTest` covers it deterministically |

## Flip parameters

Each one is a `pure val` at the top of its module. Set it to the other value to see the
counterexample that motivates the real design.

Adopted-change flags (signed off 2026-11-17, see `behaviors/README.md`) default to the Rust
port's behaviour. Setting one to `false` reproduces the Go daemon, and `safety` still passes
there, because the old behaviour is guarded in the invariants:

| Parameter | Adopted | Go (`false`) |
|---|---|---|
| `slots.CANCEL_ABANDONED` | waiter dequeued on hang-up; `noDeadWaiters` holds | `witnessAbandonedWaiterGranted` is reachable |
| `store.KICK_AT_START` | demoter kicked by OpenStore; `idleWithinBudgetEvenAfterStart` holds | it fails |
| `store.DROP_EMPTY_PACKS` | no empty sealed packs (`noEmptySealedPacks`) | every restart may leave an empty pack |
| `store.FSYNC_ON_SEAL` | sealed packs survive power loss; `witnessPowerLossFallback` unreachable | reachable |

Design-assumption flags:

| Parameter | Default | If flipped |
|---|---|---|
| `slotNesting.HONOR_EKACACHE_SLOT` | `true` | `false`: a child ec asks for a slot while its parent holds the only one, and `noNestedWait` is violated (deadlock) |
| `twokey.ABSENT_LOG` | `true` | `false` (stock GCC, no `EKACACHE_ABSENT_LOG`): a header that appears earlier on the search path is not noticed, and `sound` is violated |
| `remote.SEPARATE_NAMESPACES` | `true` | `false` (every socket writes `main`, as before local namespaces): an untrusted build's value reaches `main`, and `mainTrusted` is violated |
| `twokey.MUTATE_DURING_COMPILE` | `false` | `true`: an input edited between the compiler reading it and ec hashing it gets cached under the wrong identity (the TOCTOU quirk), and `sound` is violated |

The sizes (`LIMIT`, `BUDGET`, `PACK_LIMIT`, `MAX_IDS`, ...) are scaled-down stand-ins for the
real constants, which are listed in the behaviour docs. Changing them only changes how much
state is explored.

## Modelling conventions

- Ghost variables (`history`, `announced`, `kickedSinceStart`, `powerLost`, `opsCompleted`, ...)
  exist only to state properties. They have no runtime counterpart.
- Hashes are modelled as structural equality, so the models assume no collisions.
- Guards named after quirks (for example `newestWins` guarded by `not(powerLost)`) mark places
  where the current implementation is deliberately weaker than the ideal. The quirk is described
  in the matching behaviour doc, together with the recommended fix.
