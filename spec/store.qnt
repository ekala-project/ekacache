// -*- mode: Bluespec; -*-
/**
 * ecd's bitcask pack store (behaviors/ecd-store.md): append-only packs, an in-memory index,
 * hint files for sealed packs, tiers with byte budgets, the demoter's victim order, crash
 * recovery, and Puts in three steps (reserve the range under the lock, write the value and its
 * CRC without it, publish under the lock) with seals deferred until a pack's last reservation
 * is published.
 *
 * Abstractions:
 *  - all keys are 1 byte long and every record has the local (empty) writer; a value is (size,
 *    version). Versions are ghosts that let us say "the index only ever serves something whose
 *    bytes were completely written under that key".
 *  - a pack file is a list of records plus `tail` bytes of a torn record. A record's `state` is
 *    "res" (head written, CRC 0, value not written), "wr" (value and CRC written, not published),
 *    "ok" (published, or found intact by a scan), "dead" (a failed write marked EKRD) or "torn"
 *    (a scan skipped it: its CRC does not match). A CRC over a hole of zeros is taken never to
 *    match.
 *  - a hint file is the set of (key, vlen, record offset) it lists; its order (Go map order)
 *    carries no meaning.
 *  - time is an integer clock; TOUCH_EVERY stands for touchEvery (1 minute).
 *  - moveDown to a slower tier is split into the unlocked copy and the locked switch so that a
 *    crash in between leaves the pack in both tiers, as on disk.
 *  - a seal (adopted 2026-12-31) is queued under the lock, when a rotation or the last publish
 *    leaves a pack idle, and its hint is written later without the lock (`doSeal`): the pack
 *    has no hint until then, and is not a victim. The hint lists the index entries of the pack
 *    as they stand when it is written. An eviction's unlink after the switch is not split off.
 *
 * Run:
 *   quint run --invariant=safety --max-steps=50 --max-samples=3000 spec/store.qnt
 *   quint test spec/store.qnt
 */
module store {
  // ---------------------------------------------------------------------------------------
  // Parameters
  // ---------------------------------------------------------------------------------------
  pure val NTIERS = 2                 // tiers[0] takes writes; the last tier deletes
  pure val BUDGET = [80, 120]         // bytes per tier, 0 = unbounded (EKACACHED_SIZE, EKACACHED_COLD_SIZE)
  pure val PACK_LIMIT = 64            // packLimit (256 MiB)
  pure val REC_HEADER = 25            // magic, crc, klen, vlen, time, w (the writer is empty)
  pure val KLEN = 1
  pure val MAX_PENDING = 2            // reservations in flight at once (concurrent PUTs)
  pure val KEYS = Set("a", "b", "c")
  pure val VLENS = Set(0, 2, 5, 9)
  pure val TOUCH_EVERY = 2
  // Adopted changes (signed off 2026-11-17); false reproduces the Go daemon.
  pure val KICK_AT_START = true       // Q-STORE-5: OpenStore kicks the demoter once
  pure val DROP_EMPTY_PACKS = true    // Q-STORE-2: 0-byte packs are deleted at open (ids are not reused)
  pure val FSYNC_ON_SEAL = true       // Q-STORE-7: a sealed pack and its hint are durable

  type Record = { key: str, vlen: int, off: int, ver: int, state: str }   // off: of the record
  type HintEnt = { key: str, vlen: int, off: int }          // .hint entry: u64 off, klen, vlen, time, w, key
  type Res = { pack: int, off: int, key: str, vlen: int, ver: int, written: bool }
  // disk: the bytes of records on disk (a range reserved but never written may end early);
  // tail: torn bytes past every record's range, left by a crash
  type File = { recs: List[Record], disk: int, tail: int, hasHint: bool, hint: Set[HintEnt], mtime: int }
  type Loc = { pack: int, off: int, len: int }              // store.go loc: off is of the VALUE
  type Pack = { tier: int, size: int, live: int, used: int, touched: int }

  // --- disk ---
  var files: (int, int) -> File       // (tier, pack id) -> the .pack (+ .hint) in that tier's dir
  // --- daemon memory (lost on crash) ---
  var index: str -> Loc
  var packs: int -> Pack
  var active: int
  var totals: List[int]
  var demoting: bool                  // the demoter was kicked and is looping
  var copying: int                    // pack being copied to the next tier, -1 = none
  var pending: List[Res]              // reservations not yet published, in reservation order
  var sealing: Set[int]               // packs whose seal is queued: no hint yet, not a victim
  // --- environment and ghosts ---
  var now: int
  var nextVer: int
  var maxId: int                      // highest pack id ever created (bounds the reload scan)
  var complete: str -> Set[int]       // versions whose value and CRC are wholly on disk, per key
  var powerLost: bool                 // some crash dropped unsynced bytes
  var kickedSinceStart: bool          // a Put kicked the demoter since the daemon (re)started

  // ---------------------------------------------------------------------------------------
  // Pure helpers
  // ---------------------------------------------------------------------------------------
  pure def recLen(vlen: int): int = REC_HEADER + KLEN + vlen
  pure def fileSize(f: File): int = f.recs.foldl(0, (acc, r) => acc + recLen(r.vlen)) + f.tail
  pure def mapWithout(m: a -> b, k: a): a -> b = m.keys().exclude(Set(k)).mapBy(x => m.get(x))
  pure def emptyFile(t: int): File = { recs: List(), disk: 0, tail: 0, hasHint: false, hint: Set(), mtime: t }
  pure def valueOff(recOff: int): int = recOff + REC_HEADER + KLEN
  pure def stale(p: Pack): bool = p.live * 2 < p.size
  pure def newPack(t: int): Pack = { tier: 0, size: 0, live: 0, used: t, touched: t }
  pure def busy(pend: List[Res], id: int): bool = pend.foldl(false, (b, r) => b or r.pack == id)
  pure def without(l: List[a], i: int): List[a] = l.slice(0, i).concat(l.slice(i + 1, l.length()))
  pure def setState(f: File, off: int, st: str): File =
    f.with("recs", f.recs.foldl(List(), (acc, r) => acc.append(if (r.off == off) r.with("state", st) else r)))
  pure def max(a: int, b: int): int = if (a > b) a else b
  pure def min(a: int, b: int): int = if (a < b) a else b
  // the file's length
  pure def diskLen(f: File): int = if (f.tail > 0) fileSize(f) else f.disk
  // later record: higher pack id, then higher offset
  pure def later(a: Loc, b: Loc): bool = a.pack > b.pack or (a.pack == b.pack and a.off > b.off)

  // seal(): the hint lists every index entry that points into pack id
  pure def hintOf(idx: str -> Loc, id: int): Set[HintEnt] =
    idx.keys().filter(k => idx.get(k).pack == id)
       .map(k => { key: k, vlen: idx.get(k).len, off: idx.get(k).off - REC_HEADER - KLEN })

  // victim(): first tier with budget > 0 and total > budget that has a non-active pack;
  // within it: stale first, then least recently used, then lowest id. -1 = none.
  pure def before(p: Pack, pid: int, q: Pack, qid: int): bool =
    if (stale(p) != stale(q)) stale(p)
    else p.used < q.used or (p.used == q.used and pid < qid)

  // packs with reservations in flight are not sealed and never victims (adopted Q-STORE-16),
  // nor are packs whose seal is queued (adopted 2026-12-31)
  pure def victimIn(ps: int -> Pack, act: int, pend: List[Res], sl: Set[int], t: int): int =
    ps.keys().filter(id => ps.get(id).tier == t and id != act and not(busy(pend, id)) and not(sl.contains(id)))
      .fold(-1, (best, id) => if (best == -1 or before(ps.get(id), id, ps.get(best), best)) id else best)

  pure def victim(ps: int -> Pack, act: int, pend: List[Res], sl: Set[int], tot: List[int]): int =
    range(0, NTIERS).foldl(-1, (found, t) =>
      if (found != -1) found
      else if (BUDGET[t] <= 0 or tot[t] <= BUDGET[t]) -1
      else victimIn(ps, act, pend, sl, t))

  // ---------------------------------------------------------------------------------------
  // OpenStore: rebuild memory from disk (also used after every crash)
  // ---------------------------------------------------------------------------------------
  type Loaded = { files: (int, int) -> File, index: str -> Loc, packs: int -> Pack, totals: List[int], last: int }

  // Q-STORE-2 (adopted): after loading, delete every pack with no bytes. `last` keeps counting
  // from the highest id seen, so the next pack never reuses a deleted id.
  pure def dropEmpty(s: Loaded): Loaded =
    if (not(DROP_EMPTY_PACKS)) s
    else s.packs.keys().filter(id => s.packs.get(id).size == 0).fold(s, (acc, id) =>
      acc.with("files", mapWithout(acc.files, (acc.packs.get(id).tier, id)))
         .with("packs", mapWithout(acc.packs, id)))

  // load()'s add: the later record (pack id, then offset) wins whatever the load order;
  // replaced bytes leave `live`
  pure def addEntry(s: Loaded, key: str, l: Loc): Loaded =
    if (s.index.keys().contains(key) and later(s.index.get(key), l)) s
    else {
      val ps1 = if (s.index.keys().contains(key)) {
        val old = s.index.get(key)
        s.packs.setBy(old.pack, p => p.with("live", p.live - old.len))
      } else s.packs
      val ps2 = ps1.setBy(l.pack, p => p.with("live", p.live + l.len))
      s.with("index", s.index.put(key, l)).with("packs", ps2)
    }

  pure def loadPack(s: Loaded, t: int, id: int): Loaded = {
    val f = s.files.get((t, id))
    val fsize = fileSize(f)
    val s0 = s.with("packs", s.packs.put(id, { tier: t, size: fsize, live: 0, used: f.mtime, touched: f.mtime }))
    if (f.hasHint) {
      // hint entries past the end of the pack (pack bytes lost, hint kept) are skipped
      val s1 = f.hint.fold(s0, (acc, e) =>
        if (e.off + REC_HEADER + KLEN + e.vlen > fsize) acc
        else addEntry(acc, e.key, { pack: id, off: valueOff(e.off), len: e.vlen }))
      s1.with("totals", s1.totals.replaceAt(t, s1.totals[t] + fsize))
        .with("last", if (id > s1.last) id else s1.last)
    } else {
      // unsealed: scan the records in order. A last record that ends past the file is the torn
      // tail. Any other unwritten record lies within the file, so its CRC is checked and fails:
      // skipped. Dead records are skipped; written ones are indexed. Then truncate the torn
      // tail and seal.
      val n = f.recs.length()
      val lastGone = n > 0 and f.tail == 0 and f.recs[n - 1].off + recLen(f.recs[n - 1].vlen) > f.disk
      val kept = if (lastGone) f.recs.slice(0, n - 1) else f.recs
      val scanned = kept.foldl(List(), (acc, r) => acc.append(
        if (r.state == "res") r.with("state", "torn")
        else if (r.state == "wr") r.with("state", "ok")
        else r))
      val s1 = scanned.foldl(s0, (acc, r) =>
        if (r.state == "ok") addEntry(acc, r.key, { pack: id, off: valueOff(r.off), len: r.vlen }) else acc)
      val truncated0 = f.with("recs", scanned).with("tail", 0)
      val newSize = fileSize(truncated0)
      val truncated = truncated0.with("disk", newSize)
      val sealed = truncated.with("hasHint", true).with("hint", hintOf(s1.index, id))
      s1.with("files", s1.files.put((t, id), sealed))
        .with("packs", s1.packs.setBy(id, p => p.with("size", newSize)))
        .with("totals", s1.totals.replaceAt(t, s1.totals[t] + newSize))
        .with("last", if (id > s1.last) id else s1.last)
    }
  }

  // tiers fast first, ids ascending; an id already loaded from a faster tier is a leftover of
  // an interrupted demotion: the slower copy (pack and hint) is deleted
  pure def openStore(fs: (int, int) -> File, upTo: int): Loaded =
    range(0, NTIERS).foldl({ files: fs, index: Map(), packs: Map(), totals: [0, 0], last: 0 }, (st, t) =>
      range(1, upTo + 1).foldl(st, (s, id) =>
        if (not(s.files.keys().contains((t, id)))) s
        else if (s.packs.keys().contains(id)) s.with("files", mapWithout(s.files, (t, id)))
        else loadPack(s, t, id)))

  // ---------------------------------------------------------------------------------------
  // Actions
  // ---------------------------------------------------------------------------------------
  action init = all {
    files' = Map((0, 1) -> emptyFile(0)),
    index' = Map(),
    packs' = Map(1 -> { tier: 0, size: 0, live: 0, used: 0, touched: 0 }),
    active' = 1,
    totals' = [0, 0],
    demoting' = false,
    copying' = -1,
    pending' = List(),
    now' = 0,
    nextVer' = 1,
    maxId' = 1,
    complete' = KEYS.mapBy(_k => Set()),
    powerLost' = false,
    kickedSinceStart' = false,
    sealing' = Set(),
  }

  // rotate(active+1) when the record would push a non-empty active pack past PACK_LIMIT: create
  // the new one in tier 0 (used = now) first (adopted Q-STORE-11), then queue the seal of the
  // old active pack unless reservations in it are still in flight (its last publish queues it)
  type Rot = { files: (int, int) -> File, packs: int -> Pack, active: int, sealing: Set[int] }
  pure def rotateFor(fs: (int, int) -> File, sl: Set[int], ps: int -> Pack, act: int,
                     pend: List[Res], t: int, rl: int): Rot = {
    val a = ps.get(act)
    if (a.size + rl > PACK_LIMIT and a.size > 0) {
      val sl1 = if (busy(pend, act)) sl else sl.union(Set(act))
      { files: fs.put((0, act + 1), emptyFile(t)), packs: ps.put(act + 1, newPack(t)), active: act + 1, sealing: sl1 }
    } else { files: fs, packs: ps, active: act, sealing: sl }
  }

  // publish's index step: the record takes the key unless the key's entry is a later record
  type Idx = { index: str -> Loc, packs: int -> Pack }
  pure def indexed(idx: str -> Loc, ps: int -> Pack, k: str, l: Loc): Idx =
    if (idx.keys().contains(k) and later(idx.get(k), l)) { index: idx, packs: ps }
    else {
      val ps1 = if (idx.keys().contains(k))
          ps.setBy(idx.get(k).pack, p => p.with("live", p.live - idx.get(k).len))
        else ps
      { index: idx.put(k, l), packs: ps1.setBy(l.pack, p => p.with("live", p.live + l.len)) }
    }

  // after a publish: a pack that is no longer active and has no reservation left has its seal
  // queued, or is deleted if failed writes gave all its bytes back
  type Sealed = { files: (int, int) -> File, packs: int -> Pack, sealing: Set[int] }
  pure def sealIfDone(fs: (int, int) -> File, sl: Set[int], ps: int -> Pack, act: int,
                      pend: List[Res], id: int): Sealed =
    if (id == act or busy(pend, id) or not(ps.keys().contains(id))) { files: fs, packs: ps, sealing: sl }
    else if (ps.get(id).size == 0) { files: mapWithout(fs, (0, id)), packs: mapWithout(ps, id), sealing: sl }
    else { files: fs, packs: ps, sealing: sl.union(Set(id)) }

  pure def overBudget(tot: List[int]): bool = BUDGET[0] > 0 and tot[0] > BUDGET[0]

  // Put with no other step in between: reserve, write, publish. Its record is the latest of
  // its key, so it always takes the index entry.
  action doPut(k: str, vlen: int): bool = {
    val rl = recLen(vlen)
    val r = rotateFor(files, sealing, packs, active, pending, now, rl)
    val off = r.packs.get(r.active).size
    val rec = { key: k, vlen: vlen, off: off, ver: nextVer, state: "ok" }
    val packs1 = r.packs.setBy(r.active, p => p.with("size", p.size + rl))
    val ix = indexed(index, packs1, k, { pack: r.active, off: valueOff(off), len: vlen })
    val tot = totals.replaceAt(0, totals[0] + rl)
    all {
      files' = r.files.setBy((0, r.active), f => f.with("recs", f.recs.append(rec)).with("disk", off + rl)),
      index' = ix.index,
      packs' = ix.packs,
      active' = r.active,
      totals' = tot,
      demoting' = (demoting or overBudget(tot)),
      kickedSinceStart' = (kickedSinceStart or overBudget(tot)),
      copying' = copying,
      pending' = pending,
      now' = now,
      nextVer' = nextVer + 1,
      maxId' = if (r.active > maxId) r.active else maxId,
      complete' = complete.setBy(k, vs => vs.union(Set(nextVer))),
      powerLost' = powerLost,
      sealing' = r.sealing,
    }
  }

  // Put step 1, under the lock: rotate if needed, write the record's head (CRC 0), take the
  // range: size and tier total grow now, `live` only at publish. Kick the demoter if tier 0 is
  // now over budget.
  action doReserve(k: str, vlen: int): bool = {
    val rl = recLen(vlen)
    val r = rotateFor(files, sealing, packs, active, pending, now, rl)
    val off = r.packs.get(r.active).size
    val rec = { key: k, vlen: vlen, off: off, ver: nextVer, state: "res" }
    val tot = totals.replaceAt(0, totals[0] + rl)
    all {
      pending.length() < MAX_PENDING,
      files' = r.files.setBy((0, r.active), f => f.with("recs", f.recs.append(rec)).with("disk", max(f.disk, off + REC_HEADER + KLEN))),
      index' = index,
      packs' = r.packs.setBy(r.active, p => p.with("size", p.size + rl)),
      active' = r.active,
      totals' = tot,
      demoting' = (demoting or overBudget(tot)),
      kickedSinceStart' = (kickedSinceStart or overBudget(tot)),
      copying' = copying,
      pending' = pending.append({ pack: r.active, off: off, key: k, vlen: vlen, ver: nextVer, written: false }),
      now' = now,
      nextVer' = nextVer + 1,
      maxId' = if (r.active > maxId) r.active else maxId,
      complete' = complete,
      powerLost' = powerLost,
      sealing' = r.sealing,
    }
  }

  // Put step 2, without the lock: the value, then the CRC
  action doWrite(i: int): bool = all {
    i < pending.length(),
    not(pending[i].written),
    {
      val r = pending[i]
      all {
        files' = files.setBy((0, r.pack), f => setState(f, r.off, "wr").with("disk", max(f.disk, r.off + recLen(r.vlen)))),
        pending' = pending.replaceAt(i, r.with("written", true)),
        complete' = complete.setBy(r.key, vs => vs.union(Set(r.ver))),
      }
    },
    index' = index, packs' = packs, active' = active, totals' = totals, demoting' = demoting,
    kickedSinceStart' = kickedSinceStart, copying' = copying, now' = now, nextVer' = nextVer,
    maxId' = maxId, powerLost' = powerLost, sealing' = sealing,
  }

  // Put step 3, under the lock: index it (a later record of the key wins), queue the pack's
  // seal if this was its last reservation and it is no longer active, kick the demoter if over
  // budget
  action doPublish(i: int): bool = all {
    i < pending.length(),
    pending[i].written,
    {
      val r = pending[i]
      val pend = without(pending, i)
      val files1 = files.setBy((0, r.pack), f => setState(f, r.off, "ok"))
      val ix = indexed(index, packs, r.key, { pack: r.pack, off: valueOff(r.off), len: r.vlen })
      val sd = sealIfDone(files1, sealing, ix.packs, active, pend, r.pack)
      all {
        files' = sd.files,
        index' = ix.index,
        packs' = sd.packs,
        sealing' = sd.sealing,
        pending' = pend,
        demoting' = (demoting or overBudget(totals)),
        kickedSinceStart' = (kickedSinceStart or overBudget(totals)),
      }
    },
    active' = active, totals' = totals, copying' = copying, now' = now, nextVer' = nextVer,
    maxId' = maxId, complete' = complete, powerLost' = powerLost,
  }

  // Put step 2 failed (the body ended early: nothing of the value was written), then step 3:
  // the last reserved range of a tier-0 pack is given back (truncated); any other is marked
  // dead. A 0-byte value cannot come up short. Like a publish, it kicks the demoter if tier 0
  // is over budget (the pack may have just become a victim).
  action doFail(i: int): bool = all {
    i < pending.length(),
    not(pending[i].written),
    pending[i].vlen > 0,
    {
      val r = pending[i]
      val pend = without(pending, i)
      val rl = recLen(r.vlen)
      val p = packs.get(r.pack)
      val last = p.tier == 0 and p.size == r.off + rl
      val files1 = if (last)
          files.setBy((0, r.pack), f => f.with("recs", f.recs.slice(0, f.recs.length() - 1)).with("disk", r.off))
        else files.setBy((0, r.pack), f => setState(f, r.off, "dead"))
      val packs1 = if (last) packs.setBy(r.pack, q => q.with("size", q.size - rl)) else packs
      val sd = sealIfDone(files1, sealing, packs1, active, pend, r.pack)
      val tot = if (last) totals.replaceAt(0, totals[0] - rl) else totals
      all {
        files' = sd.files,
        packs' = sd.packs,
        sealing' = sd.sealing,
        pending' = pend,
        totals' = tot,
        demoting' = (demoting or overBudget(tot)),
        kickedSinceStart' = (kickedSinceStart or overBudget(tot)),
      }
    },
    index' = index, active' = active,
    copying' = copying, now' = now, nextVer' = nextVer, maxId' = maxId, complete' = complete,
    powerLost' = powerLost,
  }

  // A queued seal runs once the lock is released (adopted 2026-12-31): the pack and its hint
  // (the index entries of the pack as they stand now) are written and fsynced without the lock,
  // then the pack is sealed under it. A sealed pack may be a victim, so the demoter is kicked if
  // tier 0 is over budget.
  action doSeal(id: int): bool = all {
    sealing.contains(id),
    files' = files.setBy((0, id), f => f.with("hasHint", true).with("hint", hintOf(index, id))),
    sealing' = sealing.exclude(Set(id)),
    demoting' = (demoting or overBudget(totals)),
    kickedSinceStart' = (kickedSinceStart or overBudget(totals)),
    index' = index, packs' = packs, active' = active, totals' = totals, copying' = copying,
    now' = now, nextVer' = nextVer, maxId' = maxId, complete' = complete, powerLost' = powerLost,
    pending' = pending,
  }

  // Get (also HAS): mark the pack used; move its mtime at most every TOUCH_EVERY
  action doGet(k: str): bool = all {
    index.keys().contains(k),
    getEffect(k),
    index' = index, active' = active, totals' = totals, demoting' = demoting, copying' = copying,
    now' = now, nextVer' = nextVer, maxId' = maxId, complete' = complete, powerLost' = powerLost, kickedSinceStart' = kickedSinceStart,
    pending' = pending, sealing' = sealing,
  }

  action getEffect(k: str): bool = {
    val id = index.get(k).pack
    val p = packs.get(id)
    val touch = now - p.touched > TOUCH_EVERY
    all {
      packs' = packs.set(id, p.with("used", now).with("touched", if (touch) now else p.touched)),
      files' = if (touch) files.setBy((p.tier, id), f => f.with("mtime", now)) else files,
    }
  }

  action tick = all {
    now' = now + 1,
    files' = files, index' = index, packs' = packs, active' = active, totals' = totals,
    demoting' = demoting, copying' = copying, nextVer' = nextVer, maxId' = maxId,
    complete' = complete, powerLost' = powerLost, kickedSinceStart' = kickedSinceStart,
    pending' = pending, sealing' = sealing,
  }

  // One iteration of the demoter loop: pick the victim; from the last tier delete it (with
  // its index entries), else start copying it to the next tier. No victim: the loop ends.
  action demoteStep: bool = all {
    demoting,
    copying == -1,
    demoteEffect(victim(packs, active, pending, sealing, totals)),
    active' = active, now' = now, nextVer' = nextVer, maxId' = maxId, complete' = complete,
    powerLost' = powerLost, kickedSinceStart' = kickedSinceStart, pending' = pending,
    sealing' = sealing,
  }

  action demoteEffect(v: int): bool = {
    if (v == -1) all {
      demoting' = false,
      files' = files, index' = index, packs' = packs, totals' = totals, copying' = copying,
    } else {
      val p = packs.get(v)
      if (p.tier == NTIERS - 1) all {
        index' = index.keys().filter(k => index.get(k).pack != v).mapBy(k => index.get(k)),
        files' = mapWithout(files, (p.tier, v)),
        packs' = mapWithout(packs, v),
        totals' = totals.replaceAt(p.tier, totals[p.tier] - p.size),
        demoting' = demoting, copying' = copying,
      } else all {
        // link (or copy + rename) .pack and .hint into the next tier; mtime := used.
        // moveFile treats an existing destination as success and keeps it; startup deletes
        // later-tier duplicates and pack ids are never reused, so here it would hold the same
        // pack and overwriting is equivalent (see ecd-store.md).
        files' = files.put((p.tier + 1, v), files.get((p.tier, v)).with("mtime", p.used)),
        copying' = v,
        index' = index, packs' = packs, totals' = totals, demoting' = demoting,
      }
    }
  }

  // moveDown's locked switch: the pack now lives in the next tier; the old files go
  action demoteCommit: bool = all {
    copying != -1,
    commitEffect(packs.get(copying)),
    copying' = -1,
    index' = index, active' = active, demoting' = demoting, now' = now, nextVer' = nextVer,
    maxId' = maxId, complete' = complete, powerLost' = powerLost, kickedSinceStart' = kickedSinceStart,
    pending' = pending, sealing' = sealing,
  }

  action commitEffect(p: Pack): bool = {
    all {
      packs' = packs.set(copying, p.with("tier", p.tier + 1)),
      totals' = totals.replaceAt(p.tier, totals[p.tier] - p.size).replaceAt(p.tier + 1, totals[p.tier + 1] + p.size),
      files' = mapWithout(files, (p.tier, copying)),
    }
  }

  // The daemon dies (kill -9) or the machine loses power, then starts again; reservations in
  // flight are lost. On power loss every unsealed (never fsynced) pack may lose a suffix of its
  // records (`keep` of them stay), and the active one may keep a torn partial record. In the Go
  // daemon (FSYNC_ON_SEAL = false) the newest sealed pack may also lose a suffix while its hint
  // survives; with the adopted fsync-on-seal, sealed packs and hints are durable.
  action crashAndRestart: bool = {
    val unsealed = files.keys().filter(ft => ft._1 == 0 and not(files.get(ft).hasHint)).map(ft => ft._2)
    nondet power = Set(false, true).oneOf()
    nondet keep = unsealed.setOfMaps(0.to(3)).oneOf()
    nondet torn = Set(0, 3).oneOf()
    nondet hitSealed = Set(false, true).oneOf()
    nondet keepSealed = 0.to(3).oneOf()
    crashWith(power, keep, torn, hitSealed, keepSealed)
  }

  action crashWith(power: bool, keep: int -> int, torn: int, hitSealed: bool, keepSealed: int): bool = {
    val files0 = if (power) keep.keys().fold(files, (fs, id) =>
        fs.setBy((0, id), f => {
          val kept = f.with("recs", f.recs.slice(0, min(keep.get(id), f.recs.length())))
          kept.with("disk", min(f.disk, fileSize(kept)))
        }))
      else files
    val files1 = files0.setBy((0, active), f => f.with("tail", torn))
    val prev = active - 1
    val files2 = if (power and hitSealed and not(FSYNC_ON_SEAL) and files1.keys().contains((0, prev))) {
        val pf = files1.get((0, prev))
        val n = if (keepSealed < pf.recs.length()) keepSealed else pf.recs.length()
        val kept = pf.with("recs", pf.recs.slice(0, n))
        files1.set((0, prev), kept.with("disk", fileSize(kept)))
      } else files1
    val s = dropEmpty(openStore(files2, maxId))
    val act = s.last + 1
    all {
      files' = s.files.put((0, act), emptyFile(now)),
      index' = s.index,
      packs' = s.packs.put(act, newPack(now)),
      active' = act,
      totals' = s.totals,
      demoting' = KICK_AT_START,     // Go: nobody kicks the demoter at startup
      copying' = -1,
      pending' = List(),
      now' = now,
      nextVer' = nextVer,
      maxId' = if (act > maxId) act else maxId,
      complete' = complete,
      powerLost' = (powerLost or power),
      kickedSinceStart' = KICK_AT_START,
      sealing' = Set(),             // queued seals are lost: those packs are scanned
    }
  }

  // SIGTERM: Close waits for the reservations in flight and the demoter, runs the queued seals
  // and seals the active pack; the next start reads hints.
  action cleanRestart: bool = all {
    not(demoting),
    copying == -1,
    pending.length() == 0,
    cleanEffect,
    demoting' = KICK_AT_START, copying' = -1, now' = now, nextVer' = nextVer, complete' = complete,
    powerLost' = powerLost, kickedSinceStart' = KICK_AT_START, pending' = List(), sealing' = Set(),
  }

  action cleanEffect: bool = {
    val files1 = sealing.union(Set(active)).fold(files, (fs, id) =>
      fs.setBy((0, id), f => f.with("hasHint", true).with("hint", hintOf(index, id))))
    val s = dropEmpty(openStore(files1, maxId))
    val act = s.last + 1
    all {
      files' = s.files.put((0, act), emptyFile(now)),
      index' = s.index,
      packs' = s.packs.put(act, newPack(now)),
      active' = act,
      totals' = s.totals,
      maxId' = if (act > maxId) act else maxId,
    }
  }

  action step = {
    nondet k = KEYS.oneOf()
    nondet v = VLENS.oneOf()
    nondet i = 0.to(MAX_PENDING - 1).oneOf()
    nondet sid = packs.keys().oneOf()
    any {
      doPut(k, v),
      doReserve(k, v),
      doWrite(i),
      doPublish(i),
      doFail(i),
      doSeal(sid),
      doGet(k),
      tick,
      demoteStep,
      demoteCommit,
      crashAndRestart,
      cleanRestart,
    }
  }

  // ---------------------------------------------------------------------------------------
  // Invariants
  // ---------------------------------------------------------------------------------------
  pure def fileOf(fs: (int, int) -> File, ps: int -> Pack, id: int): File = fs.get((ps.get(id).tier, id))

  // every index entry points at a published (or scanned intact) record of that key in a pack
  // that exists, and that record's value was wholly written for that key: the store never
  // serves garbage, a value still being written, or another key's bytes
  val indexSound = index.keys().forall(k => {
    val l = index.get(k)
    and {
      packs.keys().contains(l.pack),
      files.keys().contains((packs.get(l.pack).tier, l.pack)),
      fileOf(files, packs, l.pack).recs.foldl(false, (found, r) =>
        found or (r.state == "ok" and r.key == k and valueOff(r.off) == l.off and r.vlen == l.len and complete.get(k).contains(r.ver))),
    }
  })

  // live = value bytes the index still points at, per pack
  val liveAccounting = packs.keys().forall(id =>
    packs.get(id).live == index.keys().fold(0, (acc, k) => if (index.get(k).pack == id) acc + index.get(k).len else acc))

  // tier totals are the sizes of the packs the daemon counts in that tier
  val tierTotals = range(0, NTIERS).foldl(true, (ok, t) =>
    ok and totals[t] == packs.keys().fold(0, (acc, id) => if (packs.get(id).tier == t) acc + packs.get(id).size else acc))

  // the size the daemon tracks is the file's size
  val sizesMatchFiles = packs.keys().forall(id =>
    files.keys().contains((packs.get(id).tier, id)) and packs.get(id).size == fileSize(fileOf(files, packs, id)))

  // the active pack: tier 0, newest id, never has a hint, not demoted
  val activeOk = and {
    packs.keys().contains(active),
    packs.get(active).tier == 0,
    packs.keys().forall(id => id <= active),
    not(files.get((0, active)).hasHint),
    copying != active,
  }

  // the bytes on disk never run past the reserved ranges
  val diskWithinRanges = files.keys().forall(ft => files.get(ft).disk <= fileSize(files.get(ft)) - files.get(ft).tail)

  // non-active packs the daemon knows all have hints, except while reservations in them are in
  // flight (the last publish queues their seal) or their seal is queued
  val sealedHaveHints = packs.keys().forall(id =>
    (id != active and not(busy(pending, id)) and not(sealing.contains(id))) implies fileOf(files, packs, id).hasHint)

  // a queued seal is of a known pack in tier 0 that is idle, not active and has no hint yet
  // (adopted Q-STORE-11 and 2026-12-31: no hint is written while a pack can still grow)
  val sealingOk = sealing.forall(id => and {
    packs.keys().contains(id),
    packs.get(id).tier == 0,
    id != active,
    not(busy(pending, id)),
    not(files.get((0, id)).hasHint),
  })

  // a reservation in flight: its pack is known, in tier 0, has no hint, and holds its record
  val sealAfterPublish = pending.foldl(true, (ok, r) => ok and and {
    packs.keys().contains(r.pack),
    packs.get(r.pack).tier == 0,
    not(files.get((0, r.pack)).hasHint),
    files.get((0, r.pack)).recs.foldl(false, (found, x) =>
      found or (x.off == r.off and x.key == r.key and x.ver == r.ver and
                x.state == (if (r.written) "wr" else "res"))),
  })

  // a pack id is on disk in two tiers only while it is being copied
  val duplicatesOnlyWhileCopying = files.keys().forall(a => files.keys().forall(b =>
    (a._2 == b._2 and a._1 != b._1) implies copying == a._2))

  // newest wins: no known pack holds a published record of the key later than the indexed one.
  // After a power loss this can break, which is still sound (indexSound) but not "latest":
  //  - (FSYNC_ON_SEAL = false) a sealed pack's hint points past its truncated end while an
  //    earlier record of the same key in that pack survived: the key falls back to an older pack;
  //  - (deferred seals) a pack sealed after the next pack superseded one of its keys leaves the
  //    key out of its hint; if power loss then takes the newer, unsynced record, the key falls
  //    back to a pack older than the one whose record the hint left out (witnessPowerLossFallback).
  val newestWins = not(powerLost) implies newestWinsRaw

  // with the demoter idle, every bounded tier is within budget unless only the active pack is
  // left in it -- once the demoter has been kicked since startup. With KICK_AT_START (adopted
  // Q-STORE-5) that is always true after a restart. In the Go daemon (false) OpenStore does not
  // kick, so a store that starts over budget stays over until the first Put that finds tier 0
  // over budget, and `--invariant=idleWithinBudgetEvenAfterStart` fails, showing exactly that.
  val idleWithinBudget = (not(demoting) and copying == -1 and kickedSinceStart) implies
    range(0, NTIERS).foldl(true, (ok, t) =>
      ok and (BUDGET[t] <= 0 or totals[t] <= BUDGET[t] or victimIn(packs, active, pending, sealing, t) == -1))
  val idleWithinBudgetEvenAfterStart = (not(demoting) and copying == -1) implies range(0, NTIERS).foldl(true, (ok, t) =>
    ok and (BUDGET[t] <= 0 or totals[t] <= BUDGET[t] or victimIn(packs, active, pending, sealing, t) == -1))

  // Q-STORE-2 (adopted): no pack other than the active one is empty
  val noEmptySealedPacks = DROP_EMPTY_PACKS implies packs.keys().forall(id => id == active or packs.get(id).size > 0)

  val safety = and {
    indexSound, liveAccounting, tierTotals, sizesMatchFiles, activeOk, sealedHaveHints, sealingOk, sealAfterPublish,
    diskWithinRanges,
    duplicatesOnlyWhileCopying, newestWins, idleWithinBudget, noEmptySealedPacks,
  }

  // Witnesses (expected to FAIL when used as --invariant, proving the situation is reachable)
  val witnessEviction = maxId < 4 or packs.keys().size() >= maxId - 1
  val witnessDemoted = packs.keys().forall(id => packs.get(id).tier == 0)
  val witnessPowerLossFallback = not(powerLost and index.keys().size() > 0 and not(newestWinsRaw))
  val newestWinsRaw = index.keys().forall(k =>
    packs.keys().forall(id => fileOf(files, packs, id).recs.foldl(true, (ok, r) =>
      ok and not(r.key == k and r.state == "ok" and later({ pack: id, off: valueOff(r.off), len: r.vlen }, index.get(k))))))
  // a scan skipped an unwritten record that had bytes after it
  val witnessTornSkipped = files.keys().forall(ft => files.get(ft).recs.foldl(true, (ok, r) => ok and r.state != "torn"))
  // a pack stayed unsealed after rotation because a reservation in it was in flight
  val witnessDeferredSeal = packs.keys().forall(id => id == active or sealing.contains(id) or fileOf(files, packs, id).hasHint)
  // a failed write that was not the last reservation of its pack was marked dead
  val witnessDead = files.keys().forall(ft => files.get(ft).recs.foldl(true, (ok, r) => ok and r.state != "dead"))

  // ---------------------------------------------------------------------------------------
  // Scenario tests
  // ---------------------------------------------------------------------------------------
  // a 9-byte value makes a 35-byte record: the second one does not fit in PACK_LIMIT=64. The
  // rotation queues the old pack's seal; its hint is written afterwards, without the lock, and
  // until then it is not a victim
  run rotateTest =
    init
      .then(doPut("a", 9))
      .then(doPut("b", 9))
      .then(all {
        assert(active == 2),
        assert(sealing == Set(1)),
        assert(not(files.get((0, 1)).hasHint)),
        assert(victimIn(packs, active, pending, sealing, 0) == -1),
        assert(safety),
        doSeal(1),
      })
      .then(all {
        assert(files.get((0, 1)).hasHint),
        assert(files.get((0, 1)).hint == Set({ key: "a", vlen: 9, off: 0 })),
        assert(sealing == Set()),
        assert(safety),
        tick,
      })

  // a seal queued and not yet run when the daemon dies: the pack has no hint and is scanned
  run crashBeforeSealTest =
    init
      .then(doPut("a", 9))
      .then(doPut("b", 9))
      .then(crashWith(false, Map(), 0, false, 0))
      .then(all {
        assert(index.keys() == Set("a", "b")),
        assert(files.get((0, 1)).hasHint),
        assert(sealing == Set()),
        assert(safety),
        tick,
      })

  // superseding moves live bytes; a mostly superseded pack becomes stale and goes first
  run supersedeTest =
    init
      .then(doPut("a", 9))
      .then(doPut("a", 9))
      .then(all {
        assert(packs.get(1).live == 0),
        assert(packs.get(2).live == 9),
        assert(stale(packs.get(1))),
        assert(safety),
        tick,
      })

  // a crash leaves the active pack unsealed; it is scanned, its torn tail truncated, and the
  // data comes back
  run crashRecoveryTest =
    init
      .then(doPut("a", 2))
      .then(doPut("b", 2))
      .then(crashWith(false, Map(), 3, false, 0))
      .then(all { assert(index.keys() == Set("a", "b")), assert(safety), tick })

  // a single record bigger than PACK_LIMIT still goes into an (empty) pack of its own
  run oversizedRecordTest =
    init
      .then(doPut("a", 2))
      .then(doPut("b", 50))
      .then(all { assert(active == 2), assert(packs.get(2).size == 76), doPut("c", 2) })
      .then(all { assert(active == 3), assert(safety), tick })

  // rotation leaves a pack with a reservation in flight unsealed; its publish queues its seal
  run deferredSealTest =
    init
      .then(doReserve("a", 5))
      .then(doPut("b", 9))
      .then(all {
        assert(active == 2),
        assert(not(files.get((0, 1)).hasHint)),
        assert(sealing == Set()),
        assert(safety),
        doWrite(0),
      })
      .then(all { assert(not(files.get((0, 1)).hasHint)), doPublish(0) })
      .then(all { assert(sealing == Set(1)), assert(safety), doSeal(1) })
      .then(all {
        assert(files.get((0, 1)).hasHint),
        assert(files.get((0, 1)).hint == Set({ key: "a", vlen: 5, off: 0 })),
        assert(safety),
        tick,
      })

  // a later reservation wins even when it is published first
  run laterReservationWinsTest =
    init
      .then(doReserve("a", 2))
      .then(doReserve("a", 5))
      .then(doWrite(1))
      .then(doPublish(1))
      .then(doWrite(0))
      .then(doPublish(0))
      .then(all { assert(index.get("a").len == 5), assert(packs.get(1).live == 5), assert(safety), tick })

  // a crash with an unwritten reservation before a published one: the scan skips the first
  // (torn) and keeps the second; an unwritten last one is the torn tail
  run tornReservationTest =
    init
      .then(doReserve("a", 2))
      .then(doReserve("b", 2))
      .then(doWrite(1))
      .then(doPublish(1))
      .then(crashWith(false, Map(), 0, false, 0))
      .then(all {
        assert(index.keys() == Set("b")),
        assert(files.get((0, 1)).recs.length() == 2),
        assert(files.get((0, 1)).recs[0].state == "torn"),
        assert(packs.get(1).size == 56),
        assert(safety),
        doReserve("a", 2),
      })
      .then(doReserve("c", 2))
      .then(doWrite(0))
      .then(doPublish(0))
      .then(crashWith(false, Map(), 0, false, 0))
      .then(all {
        assert(index.keys() == Set("a", "b")),
        assert(files.get((0, 2)).recs.length() == 1),
        assert(packs.get(2).size == 28),
        assert(safety),
        tick,
      })

  // failed writes: the last reservation is given back, an earlier one is marked dead
  run failedWriteTest =
    init
      .then(doReserve("a", 2))
      .then(doReserve("b", 2))
      .then(doFail(1))
      .then(all { assert(packs.get(1).size == 28), doFail(0) })
      .then(all { assert(packs.get(1).size == 0), assert(safety), doReserve("a", 2) })
      .then(doReserve("b", 2))
      .then(doFail(0))
      .then(all { assert(files.get((0, 1)).recs[0].state == "dead"), assert(safety), tick })

  // a rotated pack whose only reservation fails is deleted, not sealed empty
  run emptiedPackTest =
    init
      .then(doReserve("a", 9))
      .then(doPut("b", 9))
      .then(doFail(0))
      .then(all { assert(not(packs.keys().contains(1))), assert(not(files.keys().contains((0, 1)))), assert(safety), tick })
}
