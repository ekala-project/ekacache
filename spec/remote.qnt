// -*- mode: Bluespec; -*-
/**
 * The local ecd's upstream (behaviors/ecd-remote.md §Upstream and §Read-ahead) and its local
 * sockets (§Local sockets and namespaces): several hosts, each a local ecd with its own store
 * and identity, share one central server that keeps each writer's entries in a namespace. On a
 * host, the command line's socket reads and writes `main`; extra sockets read `main` (and a
 * scratch namespace) and write scratch or nothing. What the model pins:
 *
 *  - no cross-namespace poisoning: a value a host holds came from its own builds or from a
 *    namespace in its read list, and the central store holds a value under a namespace only
 *    if an identity with that write namespace uploaded it. An upload is the uploader's word,
 *    not the builder's: a dev host that backfilled a CI value and had the key queued uploads
 *    that value under `dev` (the uploader reads values back from its local store);
 *  - no local poisoning: whatever builds on an untrusted socket do, `main` on every host, the
 *    central store and every answer on a socket that does not read scratch hold only values
 *    built on a trusted (command line) socket; scratch holds only this host's untrusted builds.
 *    A read-only socket's miss still reads through and fills `main` (N-D4);
 *  - the upload queue stays within its bound and holds each key once;
 *  - read-ahead and coalescing: within one process a key is fetched by at most one batch at a
 *    time, every key marked "being fetched" belongs to a batch in flight, and every request
 *    can make progress (a GET waits only on a batch that can itself finish or fail), whatever
 *    the server and the breaker do;
 *  - a run of pipelined GETs is answered in order, each from the local store after the batch,
 *    and a key the batch already asked about is not asked again.
 *
 * Abstractions:
 *  - One central server: rendezvous hashing sends each key to one server and every server is
 *    independent, so several servers are several copies of this model.
 *  - Time is abstract: a deadline passing is the action `batchFail`/`uploadFail`, allowed at
 *    any moment, and the breaker's period ending is `breakerTimer`.
 *  - Local PUTs are an action of a connection's socket (`ecPut`), not pipelined requests;
 *    `Other` stands for every request that is not a GET (it clears the read-ahead memory).
 *  - Values are opaque: a manifest is a value like any other, so the manifest redirect
 *    (implementation/18) is one more untrusted value reaching `main`, which `mainTrusted`
 *    rules out. Which socket a build gets is Nix's choice (the sandbox mapping), outside the
 *    model: a connection's socket is fixed.
 *  - HAS read-ahead has the same shape without the backfill and is not modelled. Identity
 *    reloads and the central store's crash recovery belong to R2.
 *
 * Run:
 *   quint test spec/remote.qnt
 *   quint run --invariant=safety --max-steps=40 --max-samples=10000 spec/remote.qnt
 */
module remote {
  // ---- constants --------------------------------------------------------------------------

  // Flip parameter: false is ecd before local namespaces, where every socket wrote `main`
  // (as if an untrusted build reached the command line's socket); `mainTrusted` then fails
  pure val SEPARATE_NAMESPACES = true

  pure val HOSTS = Set("h1", "h2", "h3")
  // connections to each local ecd: h2 has two on one socket, so two GETs of one key can
  // coalesce; h1p is an untrusted build with scratch on CI host h1, h2r a read-only one on h2
  pure val CONN_HOST = Map(
    "h1a" -> "h1", "h1p" -> "h1", "h2a" -> "h2", "h2b" -> "h2", "h2r" -> "h2", "h3a" -> "h3")
  pure val CONNS = CONN_HOST.keys()
  // §Local sockets and namespaces: "cmd" is the command line's socket, "pr" a `local` socket
  // with read ["main", "scratch"] and write "scratch", "ro" one with the defaults
  pure val CONN_SOCK = Map(
    "h1a" -> "cmd", "h1p" -> "pr", "h2a" -> "cmd", "h2b" -> "cmd", "h2r" -> "ro", "h3a" -> "cmd")
  pure val SOCK_READ = Map("cmd" -> ["main"], "pr" -> ["main", "scratch"], "ro" -> ["main"])
  pure val SOCK_WRITE = Map("cmd" -> "main", "pr" -> "scratch", "ro" -> "")
  // identities: h1 is trusted CI; h2 a developer reading CI first; h3 read-only
  pure val READ = Map("h1" -> ["ci"], "h2" -> ["ci", "dev"], "h3" -> ["ci"])
  pure val WRITE = Map("h1" -> "ci", "h2" -> "dev", "h3" -> "")
  pure val NAMESPACES = Set("ci", "dev")
  pure val KEYS = Set("k1", "k2", "k3")
  pure val QMAX = 2          // queue_entries
  pure val FAILS = 2         // breaker_failures
  pure val AHEAD = 2         // candidates per batch (63 in ecd)
  pure val MAXPEND = 3       // requests pipelined on a connection at once
  pure val MAXV = 6          // local PUTs in a trace

  // ---- types ------------------------------------------------------------------------------

  // a value, the host whose build produced it, the namespace it was fetched from ("" for the
  // host's own build), and the socket that build used
  type Val = { v: int, origin: str, via: str, built: str }
  // a central entry and the host that uploaded it
  type Entry = { value: Val, by: str }
  type MaybeVal = Some(Val) | None
  type Req = Get(str) | Other
  type Resp = RVal(Val) | RMiss | ROk
  type Br = Closed(int) | Open | HalfOpen | Probing

  // ---- state ------------------------------------------------------------------------------

  var pending: str -> List[Req]          // per connection: pipelined, not yet answered
  var answered: str -> List[Resp]        // per connection, in order
  var memo: str -> Set[str]              // per connection: keys already asked (§Read-ahead)
  var inflight: str -> List[str]         // per connection: its batch's keys not yet answered
  var fetching: str -> Set[str]          // per host: keys "being fetched by this process"
  var local: str -> (str -> Val)         // per host: the local store (`main`)
  var scratch: str -> (str -> Val)       // per host: the scratch namespace's store
  var ldenied: str -> int                // per host: local_puts_denied
  var central: str -> (str -> Entry)     // per namespace: the central store
  var queue: str -> List[str]            // per host: the write-behind queue
  var dropped: str -> int                // per host: up_dropped
  var denied: str -> bool                // per host: uploads denied
  var breaker: str -> Br                 // per host: its breaker for the one server
  var up: bool                           // the server is reachable
  var nextV: int

  // ---- helpers ----------------------------------------------------------------------------

  pure def isGet(r: Req): bool = match r { | Get(_k) => true | Other => false }
  pure def keyOf(r: Req): str = match r { | Get(k) => k | Other => "" }
  pure def toSet(l: List[str]): Set[str] = l.foldl(Set(), (s, x) => s.union(Set(x)))
  pure def has(m: str -> Val, k: str): bool = m.keys().contains(k)
  pure def readsScratch(c: str): bool = {
    val r = SOCK_READ.get(CONN_SOCK.get(c))
    r.indices().exists(i => r[i] == "scratch")
  }
  pure def without(m: str -> Val, k: str): str -> Val =
    m.keys().exclude(Set(k)).mapBy(x => m.get(x))

  // §Requests of the network protocol: the first namespace in the read list holding the key
  pure def firstHit(c: str -> (str -> Entry), reads: List[str], k: str): MaybeVal =
    reads.foldl(None, (acc, ns) => match acc {
      | Some(_v) => acc
      | None =>
          if (c.get(ns).keys().contains(k)) Some({ ...c.get(ns).get(k).value, via: ns }) else None
    })

  // the breaker lets a request through (Closed) or lets one probe through (HalfOpen)
  pure def admits(b: Br): bool = match b {
    | Closed(_n) => true | HalfOpen => true | Open => false | Probing => false
  }
  pure def admitted(b: Br): Br = match b { | HalfOpen => Probing | _ => b }
  pure def onSuccess(b: Br): Br = match b { | Open => Open | _ => Closed(0) }
  pure def onFailure(b: Br): Br = match b {
    | Closed(n) => if (n + 1 >= FAILS) Open else Closed(n + 1)
    | Probing => Open
    | HalfOpen => Open
    | Open => Open
  }

  // §Read-ahead step 1: the keys of the GETs right behind the trigger, at most AHEAD
  pure def candidates(rest: List[Req]): List[str] =
    rest.foldl({ out: List(), stop: false }, (acc, r) =>
      if (acc.stop or not(isGet(r)) or acc.out.length() >= AHEAD) { out: acc.out, stop: true }
      else { out: acc.out.append(keyOf(r)), stop: false }
    ).out

  // the connection's head request is a GET of k, and it is not in the middle of a batch
  def headGet(c: str, k: str): bool =
    pending.get(c).length() > 0 and pending.get(c).head() == Get(k) and inflight.get(c) == List()

  def blocked(h: str): bool = not(admits(breaker.get(h)))

  // the guards of startBatch, coalesce and answerGet
  def canStartBatch(c: str, k: str): bool = {
    val h = CONN_HOST.get(c)
    and {
      headGet(c, k),
      not(local.get(h).has(k)), not(memo.get(c).contains(k)), not(fetching.get(h).contains(k)),
      admits(breaker.get(h)),
    }
  }
  def canCoalesce(c: str, k: str): bool = {
    val h = CONN_HOST.get(c)
    headGet(c, k) and not(local.get(h).has(k)) and not(memo.get(c).contains(k))
      and fetching.get(h).contains(k)
  }
  def canAnswerGet(c: str, k: str): bool = {
    val h = CONN_HOST.get(c)
    headGet(c, k) and (local.get(h).has(k)
      or (not(fetching.get(h).contains(k)) and (memo.get(c).contains(k) or blocked(h))))
  }

  // ---- actions: ec ------------------------------------------------------------------------

  action ecSend(c: str, r: Req): bool = all {
    pending.get(c).length() < MAXPEND,
    pending' = pending.set(c, pending.get(c).append(r)),
    answered' = answered, memo' = memo, inflight' = inflight, fetching' = fetching,
    local' = local, central' = central, queue' = queue, dropped' = dropped, denied' = denied,
    breaker' = breaker, up' = up, nextV' = nextV,
    scratch' = scratch, ldenied' = ldenied,
  }

  // a PUT on c's socket: stored in its write namespace, or read and dropped (N-D3). Only a PUT
  // into `main` is queued (§Write-behind: queued unless queued already, denied, or full)
  action ecPut(c: str, k: str): bool = {
    val h = CONN_HOST.get(c)
    val w = if (SEPARATE_NAMESPACES) SOCK_WRITE.get(CONN_SOCK.get(c)) else "main"
    val v = { v: nextV, origin: h, via: "", built: CONN_SOCK.get(c) }
    all {
      nextV < MAXV,
      nextV' = nextV + 1,
      pending' = pending, answered' = answered, memo' = memo, inflight' = inflight,
      fetching' = fetching, central' = central, denied' = denied, breaker' = breaker, up' = up,
      if (w == "main") all {
        local' = local.set(h, local.get(h).put(k, v)),
        scratch' = scratch, ldenied' = ldenied,
        if (denied.get(h) or queue.get(h).indices().exists(i => queue.get(h)[i] == k)) all {
          queue' = queue, dropped' = dropped,
        } else if (queue.get(h).length() >= QMAX) all {
          queue' = queue, dropped' = dropped.set(h, dropped.get(h) + 1),
        } else all {
          queue' = queue.set(h, queue.get(h).append(k)), dropped' = dropped,
        },
      } else if (w == "scratch") all {
        local' = local, scratch' = scratch.set(h, scratch.get(h).put(k, v)), ldenied' = ldenied,
        queue' = queue, dropped' = dropped,
      } else all {
        local' = local, scratch' = scratch, ldenied' = ldenied.set(h, ldenied.get(h) + 1),
        queue' = queue, dropped' = dropped,
      },
    }
  }

  action evict(h: str, k: str): bool = all {
    local.get(h).has(k),
    local' = local.set(h, without(local.get(h), k)),
    pending' = pending, answered' = answered, memo' = memo, inflight' = inflight,
    fetching' = fetching, central' = central, queue' = queue, dropped' = dropped,
    denied' = denied, breaker' = breaker, up' = up, nextV' = nextV,
    scratch' = scratch, ldenied' = ldenied,
  }

  action evictScratch(h: str, k: str): bool = all {
    scratch.get(h).has(k),
    scratch' = scratch.set(h, without(scratch.get(h), k)),
    pending' = pending, answered' = answered, memo' = memo, inflight' = inflight,
    fetching' = fetching, local' = local, central' = central, queue' = queue,
    dropped' = dropped, denied' = denied, breaker' = breaker, up' = up, nextV' = nextV,
    ldenied' = ldenied,
  }

  // ---- actions: the local ecd's connections -----------------------------------------------

  // §Read-ahead: a local miss that would ask upstream sends itself and its candidates
  action startBatch(c: str, k: str): bool = {
    val h = CONN_HOST.get(c)
    val cands = candidates(pending.get(c).tail()).foldl(List(), (l, x) =>
      if (local.get(h).has(x) or fetching.get(h).contains(x) or x == k or toSet(l).contains(x)) l
      else l.append(x))
    val batch = List(k).concat(cands)
    all {
      canStartBatch(c, k),
      inflight' = inflight.set(c, batch),
      fetching' = fetching.set(h, fetching.get(h).union(toSet(batch))),
      // the trigger too: once the batch is done it is answered from the local store
      memo' = memo.set(c, memo.get(c).union(toSet(batch))),
      breaker' = breaker.set(h, admitted(breaker.get(h))),
      pending' = pending, answered' = answered, local' = local, central' = central,
      queue' = queue, dropped' = dropped, denied' = denied, up' = up, nextV' = nextV,
      scratch' = scratch, ldenied' = ldenied,
    }
  }

  // §Local GET step 2: the key is being fetched by another connection of this process
  action coalesce(c: str, k: str): bool = {
    val h = CONN_HOST.get(c)
    all {
      canCoalesce(c, k),
      memo' = memo.set(c, memo.get(c).union(Set(k))),
      pending' = pending, answered' = answered, inflight' = inflight, fetching' = fetching,
      local' = local, central' = central, queue' = queue, dropped' = dropped,
      denied' = denied, breaker' = breaker, up' = up, nextV' = nextV,
      scratch' = scratch, ldenied' = ldenied,
    }
  }

  // the server answers the batch's next key; a value is stored locally first (backfill)
  action batchReply(c: str): bool = {
    val h = CONN_HOST.get(c)
    val k = inflight.get(c).head()
    val rest = inflight.get(c).tail()
    all {
      up, inflight.get(c).length() > 0,
      match firstHit(central, READ.get(h), k) {
        | Some(v) => local' = local.set(h, local.get(h).put(k, v))
        | None => local' = local
      },
      inflight' = inflight.set(c, rest),
      fetching' = fetching.set(h, fetching.get(h).exclude(Set(k))),
      breaker' = if (rest == List()) breaker.set(h, onSuccess(breaker.get(h))) else breaker,
      pending' = pending, answered' = answered, memo' = memo, central' = central,
      queue' = queue, dropped' = dropped, denied' = denied, up' = up, nextV' = nextV,
      scratch' = scratch, ldenied' = ldenied,
    }
  }

  // §Read-ahead step 6: a failure (connection, deadline, bad reply) ends the batch
  action batchFail(c: str): bool = {
    val h = CONN_HOST.get(c)
    all {
      inflight.get(c).length() > 0,
      inflight' = inflight.set(c, List()),
      fetching' = fetching.set(h, fetching.get(h).exclude(toSet(inflight.get(c)))),
      breaker' = breaker.set(h, onFailure(breaker.get(h))),
      pending' = pending, answered' = answered, memo' = memo, local' = local,
      central' = central, queue' = queue, dropped' = dropped, denied' = denied, up' = up,
      nextV' = nextV,
      scratch' = scratch, ldenied' = ldenied,
    }
  }

  // a GET answered locally: a hit, or MISS when upstream was asked already or is skipped.
  // The read list is walked in order: `main` (with read-through) first, then scratch
  action answerGet(c: str, k: str): bool = {
    val h = CONN_HOST.get(c)
    val hit = local.get(h).has(k)
    val scratchHit = readsScratch(c) and scratch.get(h).has(k)
    all {
      canAnswerGet(c, k),
      answered' = answered.set(c, answered.get(c).append(
        if (hit) RVal(local.get(h).get(k))
        else if (scratchHit) RVal(scratch.get(h).get(k))
        else RMiss)),
      pending' = pending.set(c, pending.get(c).tail()),
      memo' = memo.set(c, memo.get(c).exclude(Set(k))),
      inflight' = inflight, fetching' = fetching, local' = local, central' = central,
      queue' = queue, dropped' = dropped, denied' = denied, breaker' = breaker, up' = up,
      nextV' = nextV,
      scratch' = scratch, ldenied' = ldenied,
    }
  }

  // any other request clears the read-ahead memory
  action answerOther(c: str): bool = all {
    pending.get(c).length() > 0, pending.get(c).head() == Other, inflight.get(c) == List(),
    answered' = answered.set(c, answered.get(c).append(ROk)),
    pending' = pending.set(c, pending.get(c).tail()),
    memo' = memo.set(c, Set()),
    inflight' = inflight, fetching' = fetching, local' = local, central' = central,
    queue' = queue, dropped' = dropped, denied' = denied, breaker' = breaker, up' = up,
    nextV' = nextV,
    scratch' = scratch, ldenied' = ldenied,
  }

  // ---- actions: the uploader --------------------------------------------------------------

  // §Write-behind: the queue's first key; the value is read back from the local store
  action upload(h: str): bool = {
    val k = queue.get(h).head()
    all {
      queue.get(h).length() > 0,
      queue' = queue.set(h, queue.get(h).tail()),
      pending' = pending, answered' = answered, memo' = memo, inflight' = inflight,
      fetching' = fetching, local' = local, up' = up, nextV' = nextV,
      scratch' = scratch, ldenied' = ldenied,
      if (denied.get(h)) all {
        central' = central, dropped' = dropped, denied' = denied, breaker' = breaker,
      } else if (not(local.get(h).has(k)) or blocked(h)) all {
        central' = central, dropped' = dropped.set(h, dropped.get(h) + 1), denied' = denied,
        breaker' = breaker,
      } else if (not(up)) all {
        central' = central, dropped' = dropped.set(h, dropped.get(h) + 1), denied' = denied,
        breaker' = breaker.set(h, onFailure(admitted(breaker.get(h)))),
      } else if (WRITE.get(h) == "") all {
        // ERR denied: not a failure, and no more uploads from this host
        central' = central, dropped' = dropped.set(h, dropped.get(h) + 1),
        denied' = denied.set(h, true), breaker' = breaker.set(h, onSuccess(admitted(breaker.get(h)))),
      } else all {
        // Q-REMOTE-2: a later PUT of the key in the namespace replaces the earlier one
        central' = central.set(WRITE.get(h),
          central.get(WRITE.get(h)).put(k, { value: local.get(h).get(k), by: h })),
        dropped' = dropped, denied' = denied,
        breaker' = breaker.set(h, onSuccess(admitted(breaker.get(h)))),
      },
    }
  }

  // ---- actions: the environment -----------------------------------------------------------

  action breakerTimer(h: str): bool = all {
    breaker.get(h) == Open,
    breaker' = breaker.set(h, HalfOpen),
    pending' = pending, answered' = answered, memo' = memo, inflight' = inflight,
    fetching' = fetching, local' = local, central' = central, queue' = queue,
    dropped' = dropped, denied' = denied, up' = up, nextV' = nextV,
    scratch' = scratch, ldenied' = ldenied,
  }

  action setUp(u: bool): bool = all {
    up != u, up' = u,
    pending' = pending, answered' = answered, memo' = memo, inflight' = inflight,
    fetching' = fetching, local' = local, central' = central, queue' = queue,
    dropped' = dropped, denied' = denied, breaker' = breaker, nextV' = nextV,
    scratch' = scratch, ldenied' = ldenied,
  }

  action init = all {
    pending' = CONNS.mapBy(_c => List()),
    answered' = CONNS.mapBy(_c => List()),
    memo' = CONNS.mapBy(_c => Set()),
    inflight' = CONNS.mapBy(_c => List()),
    fetching' = HOSTS.mapBy(_h => Set()),
    local' = HOSTS.mapBy(_h => Map()),
    scratch' = HOSTS.mapBy(_h => Map()),
    ldenied' = HOSTS.mapBy(_h => 0),
    central' = NAMESPACES.mapBy(_ns => Map()),
    queue' = HOSTS.mapBy(_h => List()),
    dropped' = HOSTS.mapBy(_h => 0),
    denied' = HOSTS.mapBy(_h => false),
    breaker' = HOSTS.mapBy(_h => Closed(0)),
    up' = true,
    nextV' = 0,
  }

  action step = any {
    nondet c = CONNS.oneOf()
    nondet h = HOSTS.oneOf()
    nondet k = KEYS.oneOf()
    any {
      ecSend(c, Get(k)),
      ecSend(c, Other),
      ecPut(c, k),
      evict(h, k),
      evictScratch(h, k),
      startBatch(c, k),
      coalesce(c, k),
      batchReply(c),
      batchFail(c),
      answerGet(c, k),
      answerOther(c),
      upload(h),
      breakerTimer(h),
      setUp(true),
      setUp(false),
    },
  }

  // ---- invariants -------------------------------------------------------------------------

  pure def reads(h: str, ns: str): bool = READ.get(h).indices().exists(i => READ.get(h)[i] == ns)

  // a value a host holds or is answered is its own build, or came from a namespace it reads
  pure def soundFor(h: str, v: Val): bool = if (v.via == "") v.origin == h else reads(h, v.via)

  val noCrossNamespacePoisoning = HOSTS.forall(h =>
    local.get(h).keys().forall(k => soundFor(h, local.get(h).get(k)))
      and scratch.get(h).keys().forall(k => soundFor(h, scratch.get(h).get(k))))

  // §Local sockets and namespaces: only builds on a trusted socket reach `main`, so only they
  // reach the central store and the answers of sockets that do not read scratch
  pure def trusted(v: Val): bool = SOCK_WRITE.get(v.built) == "main"

  val mainTrusted = HOSTS.forall(h =>
    local.get(h).keys().forall(k => trusted(local.get(h).get(k))))

  val centralTrusted = NAMESPACES.forall(ns =>
    central.get(ns).keys().forall(k => trusted(central.get(ns).get(k).value)))

  val trustedAnswersTrusted = CONNS.forall(c => not(readsScratch(c)) implies
    answered.get(c).indices().forall(i =>
      match answered.get(c)[i] { | RVal(v) => trusted(v) | _ => true }))

  // scratch is host-local: never uploaded, never filled from upstream
  val scratchLocal = HOSTS.forall(h => scratch.get(h).keys().forall(k => {
    val v = scratch.get(h).get(k)
    v.origin == h and v.via == "" and SOCK_WRITE.get(v.built) == "scratch"
  }))

  val answersSound = CONNS.forall(c => answered.get(c).indices().forall(i =>
    match answered.get(c)[i] { | RVal(v) => soundFor(CONN_HOST.get(c), v) | _ => true }))

  // the central store holds a value under a namespace only if that namespace's writer
  // uploaded it
  val centralSound = NAMESPACES.forall(ns =>
    central.get(ns).keys().forall(k => WRITE.get(central.get(ns).get(k).by) == ns))

  // with these identities, every value a host holds was built by itself or by a writer whose
  // namespace it reads (true here because each writer reads only namespaces its readers read;
  // in general trust is transitive through uploads, as above)
  val trustedOrigin = HOSTS.forall(h => local.get(h).keys().forall(k => {
    val o = local.get(h).get(k).origin
    o == h or reads(h, WRITE.get(o))
  }))

  val queueBounded = HOSTS.forall(h =>
    queue.get(h).length() <= QMAX and toSet(queue.get(h)).size() == queue.get(h).length())

  // every key "being fetched" belongs to exactly one batch in flight on that host
  val fetchingOwned = HOSTS.forall(h =>
    fetching.get(h) == CONNS.filter(c => CONN_HOST.get(c) == h)
                            .fold(Set(), (s, c) => s.union(toSet(inflight.get(c)))))

  val oneFetchPerKey = CONNS.forall(c1 => CONNS.forall(c2 =>
    (c1 != c2 and CONN_HOST.get(c1) == CONN_HOST.get(c2)) implies
      toSet(inflight.get(c1)).intersect(toSet(inflight.get(c2))) == Set()))
    and CONNS.forall(c => toSet(inflight.get(c)).size() == inflight.get(c).length())

  // every request can be answered: the connection can act now, or it waits for a key whose
  // batch is in flight (and a batch can always finish or fail)
  val progress = CONNS.forall(c => pending.get(c).length() > 0 implies {
    val h = CONN_HOST.get(c)
    val r = pending.get(c).head()
    val k = keyOf(r)
    or {
      inflight.get(c).length() > 0,
      r == Other,
      local.get(h).has(k),
      not(fetching.get(h).contains(k)) and (memo.get(c).contains(k) or blocked(h)),
      not(fetching.get(h).contains(k)) and admits(breaker.get(h)),
      fetching.get(h).contains(k) and CONNS.exists(o => inflight.get(o).length() > 0
        and CONN_HOST.get(o) == h and toSet(inflight.get(o)).contains(k)),
    }
  })

  val safety = noCrossNamespacePoisoning and answersSound and centralSound and trustedOrigin
    and mainTrusted and centralTrusted and trustedAnswersTrusted and scratchLocal
    and queueBounded
    and fetchingOwned and oneFetchPerKey and progress

  // ---- witnesses (expected to be violated) ------------------------------------------------

  // h2 or h3 is served a value that h1 built
  val witnessCrossHostHit = not(CONNS.exists(c => CONN_HOST.get(c) != "h1" and
    answered.get(c).indices().exists(i => match answered.get(c)[i] {
      | RVal(v) => v.origin == "h1" | _ => false })))
  // a connection waits on another connection's fetch of the same key
  val witnessCoalesced = not(CONNS.exists(c => KEYS.exists(k =>
    headGet(c, k) and memo.get(c).contains(k) and fetching.get(CONN_HOST.get(c)).contains(k))))
  // a batch of two or more keys is in flight
  val witnessBatch = not(CONNS.exists(c => inflight.get(c).length() >= 2))
  val witnessBreakerOpen = not(HOSTS.exists(h => breaker.get(h) == Open))
  val witnessDropped = not(HOSTS.exists(h => dropped.get(h) > 0))
  val witnessDenied = not(denied.get("h3"))
  // an untrusted build is served its own earlier scratch value
  val witnessScratchHit = not(answered.get("h1p").indices().exists(i =>
    match answered.get("h1p")[i] { | RVal(v) => v.built == "pr" | _ => false }))
  // a read-only socket is served a value read through from the central server
  val witnessReadOnlyReadThrough = not(answered.get("h2r").indices().exists(i =>
    match answered.get("h2r")[i] { | RVal(v) => v.via != "" | _ => false }))
  val witnessLocalDenied = not(HOSTS.exists(h => ldenied.get(h) > 0))

  // ---- scenario tests ---------------------------------------------------------------------

  // h1 builds k1 and uploads it; h2's GET reads it through and keeps it
  run crossHostHitTest =
    init
      .then(ecPut("h1a", "k1"))
      .then(upload("h1"))
      .then(ecSend("h2a", Get("k1")))
      .then(startBatch("h2a", "k1"))
      .then(batchReply("h2a"))
      .then(answerGet("h2a", "k1"))
      .then(all {
        assert(answered.get("h2a") == [RVal({ v: 0, origin: "h1", via: "ci", built: "cmd" })]),
        assert(local.get("h2").get("k1").origin == "h1"),
        assert(safety),
        ecSend("h2a", Get("k1")),
      })
      // the second GET is local
      .then(answerGet("h2a", "k1"))
      .then(all {
        assert(answered.get("h2a").length() == 2),
        assert(central.get("ci").get("k1").by == "h1"),
        ecSend("h2a", Other),
      })

  // the dev host reads ci first: ci's value wins over its own namespace's
  run readOrderTest =
    init
      .then(ecPut("h2a", "k1"))
      .then(upload("h2"))
      .then(evict("h2", "k1"))
      .then(ecPut("h1a", "k1"))
      .then(upload("h1"))
      .then(ecSend("h2a", Get("k1")))
      .then(startBatch("h2a", "k1"))
      .then(batchReply("h2a"))
      .then(answerGet("h2a", "k1"))
      .then(all {
        assert(answered.get("h2a") == [RVal({ v: 1, origin: "h1", via: "ci", built: "cmd" })]),
        ecSend("h2a", Other),
      })

  // three pipelined GETs go up as one batch; the missing one is not asked again
  run readAheadTest =
    init
      .then(ecPut("h1a", "k1"))
      .then(ecPut("h1a", "k2"))
      .then(upload("h1"))
      .then(upload("h1"))
      .then(ecSend("h2a", Get("k1")))
      .then(ecSend("h2a", Get("k2")))
      .then(ecSend("h2a", Get("k3")))
      .then(startBatch("h2a", "k1"))
      .then(all { assert(inflight.get("h2a") == ["k1", "k2", "k3"]), batchReply("h2a") })
      .then(batchReply("h2a"))
      .then(batchReply("h2a"))
      .then(answerGet("h2a", "k1"))
      .then(answerGet("h2a", "k2"))
      .then(all {
        // k3 cannot start a batch of its own: it was asked
        assert(not(canStartBatch("h2a", "k3"))),
        answerGet("h2a", "k3"),
      })
      .then(all {
        assert(answered.get("h2a").length() == 3),
        assert(answered.get("h2a")[2] == RMiss),
        assert(memo.get("h2a") == Set()),
        ecSend("h2a", Other),
      })

  // a second connection's GET of a key in flight waits, then is answered from the backfill
  run coalesceTest =
    init
      .then(ecPut("h1a", "k1"))
      .then(upload("h1"))
      .then(ecSend("h2a", Get("k1")))
      .then(ecSend("h2b", Get("k1")))
      .then(startBatch("h2a", "k1"))
      .then(all { assert(not(canStartBatch("h2b", "k1"))), coalesce("h2b", "k1") })
      .then(all { assert(not(canAnswerGet("h2b", "k1"))), batchReply("h2a") })
      .then(answerGet("h2b", "k1"))
      .then(all {
        assert(answered.get("h2b") == [RVal({ v: 0, origin: "h1", via: "ci", built: "cmd" })]),
        answerGet("h2a", "k1"),
      })

  // two failures open the breaker; GETs then miss without asking; the timer allows a probe
  run breakerTest =
    init
      .then(setUp(false))
      .then(ecSend("h1a", Get("k1")))
      .then(startBatch("h1a", "k1"))
      .then(batchFail("h1a"))
      .then(answerGet("h1a", "k1"))
      .then(ecSend("h1a", Get("k2")))
      .then(startBatch("h1a", "k2"))
      .then(batchFail("h1a"))
      .then(answerGet("h1a", "k2"))
      .then(all { assert(breaker.get("h1") == Open), ecSend("h1a", Get("k3")) })
      .then(all { assert(not(canStartBatch("h1a", "k3"))), answerGet("h1a", "k3") })
      .then(breakerTimer("h1"))
      .then(setUp(true))
      .then(ecSend("h1a", Get("k1")))
      .then(startBatch("h1a", "k1"))
      .then(all { assert(breaker.get("h1") == Probing), batchReply("h1a") })
      .then(all { assert(breaker.get("h1") == Closed(0)), answerGet("h1a", "k1") })

  // found by simulation: a queued key backfilled from ci before its upload is uploaded under
  // dev with ci's value; dev vouches for it, and readers of dev trust dev
  run reuploadTest =
    init
      .then(ecPut("h1a", "k1"))
      .then(upload("h1"))
      .then(ecPut("h2a", "k1"))
      .then(evict("h2", "k1"))
      .then(ecSend("h2a", Get("k1")))
      .then(startBatch("h2a", "k1"))
      .then(batchReply("h2a"))
      .then(upload("h2"))
      .then(all {
        assert(central.get("dev").get("k1") == { value: { v: 0, origin: "h1", via: "ci", built: "cmd" }, by: "h2" }),
        assert(safety),
        answerGet("h2a", "k1"),
      })

  // a read-only host stops uploading after the first ERR denied
  run deniedTest =
    init
      .then(ecPut("h3a", "k1"))
      .then(upload("h3"))
      .then(all { assert(denied.get("h3")), ecPut("h3a", "k2") })
      .then(all {
        assert(queue.get("h3") == List()),
        assert(NAMESPACES.forall(ns => central.get(ns) == Map())),
        ecSend("h3a", Other),
      })

  // §Local sockets and namespaces: an untrusted build on h1's scratch socket stores into scratch
  // and hits on it; the trusted socket never sees it, and it is never uploaded
  run scratchTest =
    init
      .then(ecPut("h1p", "k1"))
      .then(all {
        assert(local.get("h1") == Map() and queue.get("h1") == List()),
        ecSend("h1a", Get("k1")),
      })
      .then(startBatch("h1a", "k1"))
      .then(batchReply("h1a"))
      .then(answerGet("h1a", "k1"))
      .then(all { assert(answered.get("h1a") == [RMiss]), ecSend("h1p", Get("k1")) })
      .then(startBatch("h1p", "k1"))
      .then(batchReply("h1p"))
      .then(answerGet("h1p", "k1"))
      .then(all {
        assert(answered.get("h1p") == [RVal({ v: 0, origin: "h1", via: "", built: "pr" })]),
        // the trusted build compiles k1 itself; main comes first in the scratch socket's order
        ecPut("h1a", "k1"),
      })
      .then(ecSend("h1p", Get("k1")))
      .then(answerGet("h1p", "k1"))
      .then(all {
        assert(answered.get("h1p")[1] == RVal({ v: 1, origin: "h1", via: "", built: "cmd" })),
        assert(safety),
        upload("h1"),
      })
      .then(all {
        assert(central.get("ci").get("k1").value.built == "cmd"),
        ecSend("h1a", Other),
      })

  // a read-only socket's PUTs are dropped; its misses read through and fill main (N-D4)
  run readOnlyTest =
    init
      .then(ecPut("h1a", "k1"))
      .then(upload("h1"))
      .then(ecPut("h2r", "k1"))
      .then(all {
        assert(ldenied.get("h2") == 1),
        assert(local.get("h2") == Map() and scratch.get("h2") == Map()),
        assert(queue.get("h2") == List()),
        ecSend("h2r", Get("k1")),
      })
      .then(startBatch("h2r", "k1"))
      .then(batchReply("h2r"))
      .then(answerGet("h2r", "k1"))
      .then(all {
        assert(answered.get("h2r") == [RVal({ v: 0, origin: "h1", via: "ci", built: "cmd" })]),
        ecSend("h2a", Get("k1")),
      })
      // the trusted socket hits on the fill
      .then(answerGet("h2a", "k1"))
      .then(all {
        assert(answered.get("h2a") == answered.get("h2r")),
        assert(safety),
        ecSend("h2a", Other),
      })
}
