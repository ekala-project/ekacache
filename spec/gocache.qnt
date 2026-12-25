// -*- mode: Bluespec; -*-
/**
 * `ec gocacheprog` (jig/src/gocache_mode.cc): Go's GOCACHEPROG protocol backed by ecd.
 *
 *   put(ActionID, OutputID, body):  PUT go/o/<hex OutputID> = body, then PUT go/a/<hex ActionID> = OutputID
 *   get(ActionID):                  GET go/a/<hex ActionID> -> OutputID, GET go/o/<hex OutputID> -> body
 *
 * Adopted Q-GO-9 (ec-gocacheprog.md §Adopted: the C environment in keys): a native body (cgo
 * code) is put as go/o/ = body, go/ac/<H(action, CEnv)> = OutputID, go/a/ = "cgo" (MARKER here);
 * a get that finds MARKER follows go/ac/ under its own CEnv, and a native body reached through a
 * plain go/a/ pointer is a Miss. An older ec (legacyPut) still writes native bodies under the
 * plain layout.
 *
 * Go computes OutputID as the hash of the body, so go/o/ is content addressed; go/a/ is a
 * mutable pointer with last-writer-wins. Several `go build`s on the host run concurrently and
 * their puts and gets interleave at the granularity of single daemon requests; the daemon may
 * evict any key at any time.
 *
 * Checked:
 *  - hitIsConsistent: every hit returns an OutputID that some put announced for that ActionID
 *    and a body whose hash is that OutputID;
 *  - noTornBodies: a body whose decoded size differs from BodySize (a killed go command leaves a
 *    torn stream) is answered with Err and never stored -- storing it would poison the action
 *    for every later build;
 *  - nativeHitSameEnv: a hit on a native body returns an OutputID that a put announced for that
 *    ActionID under the reader's C environment.
 *
 * Run:
 *   quint run --invariant=safety --max-steps=30 --max-samples=10000 spec/gocache.qnt
 */
module gocache {
  pure val ACTIONS = Set("a1", "a2")
  pure val BODIES = Set(1, 2, 3, 4)      // a body; its OutputID is oid(body)
  pure val NATIVE = Set(3, 4)            // bodies holding native code (IsNative)
  pure val ENVS = Set(1, 2)              // C environments (CEnv); each process has one
  pure val PROCS = Set(1, 2)
  pure val MARKER = 0                    // the go/a/ value "cgo"; no OutputID is 0

  pure def oid(body: int): int = 100 + body
  pure def isNative(body: int): bool = NATIVE.contains(body)
  pure def penv(p: int): int = p         // process p runs in C environment p

  type PutReq = { act: str, out: int, body: int, legacy: bool }
  type GetReq = { act: str, out: int, salted: bool }
  type PState = | Idle | PutBodySent(PutReq) | PutSaltSent(PutReq) | GetAwaitSalt(str) | GetAwaitBody(GetReq)

  var kv: str -> int                     // go/a/<action> -> OutputID or MARKER
  var salted: (str, int) -> int          // go/ac/<H(action, CEnv)> -> OutputID
  var objs: int -> int                   // go/o/<OutputID> -> body
  var announced: str -> Set[int]         // OutputIDs a completed or partial put named per action (ghost)
  var announcedIn: (str, int) -> Set[int] // the same, per action and C environment (ghost)
  var proc: int -> PState
  var lastHit: { valid: bool, act: str, out: int, body: int, env: int }
  var lastErr: bool

  pure val NO_HIT = { valid: false, act: "", out: 0, body: 0, env: 0 }

  action init = all {
    kv' = Map(), salted' = Map(), objs' = Map(), announced' = ACTIONS.mapBy(_a => Set()),
    announcedIn' = tuples(ACTIONS, ENVS).mapBy(_k => Set()),
    proc' = PROCS.mapBy(_p => Idle),
    lastHit' = NO_HIT,
    lastErr' = false,
  }

  // put, first request: torn bodies are refused before anything is sent. `legacy` is an ec
  // from before Q-GO-9, which puts native bodies under the plain layout.
  action putStart(p: int, a: str, b: int, torn: bool, legacy: bool): bool = all {
    proc.get(p) == Idle,
    if (torn) all {
      // {"ID":n,"Err":"body: got X of Y bytes"}
      lastErr' = true,
      objs' = objs, proc' = proc, announced' = announced, announcedIn' = announcedIn,
    } else all {
      objs' = objs.put(oid(b), b),
      proc' = proc.set(p, PutBodySent({ act: a, out: oid(b), body: b, legacy: legacy })),
      announced' = announced.setBy(a, s => s.union(Set(oid(b)))),
      announcedIn' = announcedIn.setBy((a, penv(p)), s => s.union(Set(oid(b)))),
      lastErr' = false,
    },
    kv' = kv, salted' = salted, lastHit' = lastHit,
  }

  pure val NO_PUT = { act: "", out: 0, body: 0, legacy: false }
  pure val NO_GET = { act: "", out: 0, salted: false }
  pure def putOf(s: PState): PutReq = match s { | PutBodySent(x) => x | _ => NO_PUT }
  pure def saltOf(s: PState): PutReq = match s { | PutSaltSent(x) => x | _ => NO_PUT }
  pure def awaitSaltOf(s: PState): str = match s { | GetAwaitSalt(a) => a | _ => "" }
  pure def getOf(s: PState): GetReq = match s { | GetAwaitBody(x) => x | _ => NO_GET }

  // put, second request: a plain body points the action at the output; a native one (Q-GO-9)
  // points go/ac/ under the writer's C environment at it
  action putFinish(p: int): bool = {
    val x = putOf(proc.get(p))
    all {
      x.act != "",
      if (isNative(x.body) and not(x.legacy)) all {
        salted' = salted.put((x.act, penv(p)), x.out),
        kv' = kv,
        proc' = proc.set(p, PutSaltSent(x)),
      } else all {
        kv' = kv.put(x.act, x.out),
        salted' = salted,
        proc' = proc.set(p, Idle),
      },
      objs' = objs, announced' = announced, announcedIn' = announcedIn, lastHit' = lastHit, lastErr' = lastErr,
    }
  }

  // put, third request (native body only): the marker
  action putMarker(p: int): bool = {
    val x = saltOf(proc.get(p))
    all {
      x.act != "",
      kv' = kv.put(x.act, MARKER),
      proc' = proc.set(p, Idle),
      salted' = salted, objs' = objs, announced' = announced, announcedIn' = announcedIn,
      lastHit' = lastHit, lastErr' = lastErr,
    }
  }

  // get, first request
  action getStart(p: int, a: str): bool = all {
    proc.get(p) == Idle,
    if (not(kv.keys().contains(a))) all {
      proc' = proc,                     // {"ID":n,"Miss":true}
      lastHit' = lastHit.with("valid", false),
    } else if (kv.get(a) == MARKER) all {
      proc' = proc.set(p, GetAwaitSalt(a)),
      lastHit' = lastHit,
    } else all {
      proc' = proc.set(p, GetAwaitBody({ act: a, out: kv.get(a), salted: false })),
      lastHit' = lastHit,
    },
    kv' = kv, salted' = salted, objs' = objs, announced' = announced, announcedIn' = announcedIn,
    lastErr' = lastErr,
  }

  // get, the go/ac/ request under the reader's own C environment
  action getSalt(p: int): bool = {
    val a = awaitSaltOf(proc.get(p))
    all {
      a != "",
      if (salted.keys().contains((a, penv(p)))) all {
        proc' = proc.set(p, GetAwaitBody({ act: a, out: salted.get((a, penv(p))), salted: true })),
        lastHit' = lastHit,
      } else all {
        proc' = proc.set(p, Idle),
        lastHit' = lastHit.with("valid", false),
      },
      kv' = kv, salted' = salted, objs' = objs, announced' = announced, announcedIn' = announcedIn,
      lastErr' = lastErr,
    }
  }

  // get, the body: it may have been evicted in between -> Miss; a native body reached through a
  // plain pointer -> Miss (Q-GO-9)
  action getFinish(p: int): bool = {
    val g = getOf(proc.get(p))
    all {
      g.act != "",
      proc' = proc.set(p, Idle),
      lastHit' = if (objs.keys().contains(g.out) and (g.salted or not(isNative(objs.get(g.out)))))
                   { valid: true, act: g.act, out: g.out, body: objs.get(g.out), env: penv(p) }
                 else lastHit.with("valid", false),
      kv' = kv, salted' = salted, objs' = objs, announced' = announced, announcedIn' = announcedIn,
      lastErr' = lastErr,
    }
  }

  action unchangedButKv = all {
    salted' = salted, objs' = objs, announced' = announced, announcedIn' = announcedIn, proc' = proc,
    lastHit' = lastHit, lastErr' = lastErr,
  }
  action evictAction(a: str): bool = all {
    kv.keys().contains(a),
    kv' = kv.keys().exclude(Set(a)).mapBy(k => kv.get(k)),
    unchangedButKv,
  }
  action evictSalted(a: str, e: int): bool = all {
    salted.keys().contains((a, e)),
    salted' = salted.keys().exclude(Set((a, e))).mapBy(k => salted.get(k)),
    kv' = kv, objs' = objs, announced' = announced, announcedIn' = announcedIn, proc' = proc,
    lastHit' = lastHit, lastErr' = lastErr,
  }
  action evictObject(o: int): bool = all {
    objs.keys().contains(o),
    objs' = objs.keys().exclude(Set(o)).mapBy(k => objs.get(k)),
    kv' = kv, salted' = salted, announced' = announced, announcedIn' = announcedIn, proc' = proc,
    lastHit' = lastHit, lastErr' = lastErr,
  }

  action step = {
    nondet p = PROCS.oneOf()
    nondet a = ACTIONS.oneOf()
    nondet b = BODIES.oneOf()
    nondet e = ENVS.oneOf()
    nondet torn = Set(false, true).oneOf()
    nondet legacy = Set(false, true).oneOf()
    any {
      putStart(p, a, b, torn, legacy), putFinish(p), putMarker(p),
      getStart(p, a), getSalt(p), getFinish(p),
      evictAction(a), evictSalted(a, e), evictObject(oid(b)),
    }
  }

  val hitIsConsistent = lastHit.valid implies and {
    announced.get(lastHit.act).contains(lastHit.out),
    oid(lastHit.body) == lastHit.out,
  }
  // every stored body is the one its OutputID names (nothing torn got in)
  val noTornBodies = objs.keys().forall(o => oid(objs.get(o)) == o)
  // every action pointer names an OutputID some put announced for it, or is the marker
  val pointersAnnounced = and {
    kv.keys().forall(a => kv.get(a) == MARKER or announced.get(a).contains(kv.get(a))),
    salted.keys().forall(k => announcedIn.get(k).contains(salted.get(k))),
  }
  // Q-GO-9: native code is only ever served to a reader in the C environment it was built in
  val nativeHitSameEnv = (lastHit.valid and isNative(lastHit.body)) implies
    announcedIn.get((lastHit.act, lastHit.env)).contains(lastHit.out)

  val safety = and { hitIsConsistent, noTornBodies, pointersAnnounced, nativeHitSameEnv }

  val witnessHit = not(lastHit.valid)
  val witnessNativeHit = not(lastHit.valid and isNative(lastHit.body))
}
