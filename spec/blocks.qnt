// -*- mode: Bluespec; -*-
/**
 * ecd's block store (behaviors/ecd-store.md §Pack file format, §Put, §Get, §load, §moveDown;
 * implementation/15-block-store.md): a value longer than inlineMax is a recipe over
 * content-addressed blocks. One PUT writes one span: its header under the lock at reserve,
 * then its new block records and its recipe record without the lock, then a publish that
 * indexes the blocks and the key. Blocks are shared by every key; nothing counts references,
 * so eviction can leave a recipe dangling, and a GET of a dangling recipe is a miss that
 * unindexes it.
 *
 * What store.qnt already covers is left out here: value records (the inline path is the same
 * three steps), victim order and budgets (any sealed, idle pack may be demoted or evicted, which
 * includes every order victim() can choose), the unlocked copy of a demotion, recency, garbage
 * after the last span (a run of zeros, a half header), and the Go daemon's flip parameters.
 * Sealed packs are durable (adopted fsync on seal).
 *
 * Abstractions:
 *  - a block is its hash ("x", "y", "z"): its bytes are a function of it, so a block record
 *    with hash h holds h's bytes. Compression is not modelled (it changes lengths only).
 *  - a value is the list of its blocks' hashes; `values` remembers what each PUT (a version)
 *    stored, as a ghost.
 *  - lengths are abstract: a span header is SPAN_HDR, a block record BLOCK_REC (its stored
 *    length `s` counts 1 in `live`), a recipe record 1 + n for n hashes (`len` n in `live`).
 *  - a record is written or not; a span is dead or not. A record that was never written is a
 *    hole: a scan cannot parse it and steps to the end of its span.
 *  - the probe and the compression of putBlocks steps 1-2 are not modelled: step 3 decides
 *    which blocks are fresh whatever the probe found.
 *
 * Run:
 *   quint test spec/blocks.qnt
 *   quint run --invariant=safety --max-steps=40 --max-samples=3000 spec/blocks.qnt
 */
module blocks {
  // ---------------------------------------------------------------------------------------
  // Parameters
  // ---------------------------------------------------------------------------------------
  pure val NTIERS = 2                 // tiers[0] takes writes; the last tier deletes
  pure val PACK_LIMIT = 9             // packLimit
  pure val SPAN_HDR = 1               // spanHeader (16 bytes)
  pure val BLOCK_REC = 2              // blockHeader + s
  pure val MAX_PENDING = 2            // PUTs in flight at once
  pure val KEYS = Set("a", "b", "c")
  pure val VALUES = Set(["x"], ["x", "y"], ["y", "x"], ["z", "z"], ["y", "z"])

  type PRec = { kind: str, off: int, len: int, hash: str, key: str, hs: List[str], ver: int, written: bool }
  type Span = { off: int, len: int, dead: bool, recs: List[PRec] }
  // a hint entry: kind 2 (recipe: name = key, len = n) or 3 (block: name = hash, len = s)
  type HintEnt = { kind: str, name: str, off: int, len: int }
  // disk: the file's length (a span reserved but not all written may end past it)
  type File = { spans: List[Span], disk: int, hasHint: bool, hint: Set[HintEnt] }
  // off: of the record (ecd-store.md keeps the value's offset for keys; the same thing here)
  type Loc = { pack: int, off: int, len: int }
  type Pack = { tier: int, size: int, live: int }
  type Res = { pack: int, off: int, key: str, ver: int }

  // --- disk ---
  var files: (int, int) -> File       // (tier, pack id) -> the .pack (+ .hint) in that tier's dir
  // --- daemon memory (lost on crash) ---
  var index: str -> Loc               // key -> its recipe record
  var blocks: str -> Loc              // hash -> one block record with that hash
  var packs: int -> Pack
  var active: int
  var pending: List[Res]              // reserved spans not yet published
  // --- ghosts ---
  var nextVer: int
  var maxId: int
  var values: int -> List[str]        // what each PUT stored
  var complete: str -> Set[int]       // versions whose recipe record was written, per key
  var dropped: Set[str]               // hashes whose block entry an eviction or a power loss removed
  var powerLost: bool
  var sawDangling: bool
  var sawRecopy: bool

  // ---------------------------------------------------------------------------------------
  // Pure helpers
  // ---------------------------------------------------------------------------------------
  pure def has(l: List[str], x: str): bool = l.foldl(false, (b, y) => b or y == x)
  pure def distinct(l: List[str]): List[str] = l.foldl(List(), (acc, h) => if (has(acc, h)) acc else acc.append(h))
  pure def recsLen(recs: List[PRec]): int = recs.foldl(0, (a, r) => a + r.len)
  pure def fileSize(f: File): int = f.spans.foldl(0, (a, s) => a + SPAN_HDR + s.len)
  pure def mapWithout(m: a -> b, k: a): a -> b = m.keys().exclude(Set(k)).mapBy(x => m.get(x))
  pure val emptyFile: File = { spans: List(), disk: 0, hasHint: false, hint: Set() }
  pure val newPack: Pack = { tier: 0, size: 0, live: 0 }
  pure def busy(pend: List[Res], id: int): bool = pend.foldl(false, (b, r) => b or r.pack == id)
  pure def without(l: List[a], i: int): List[a] = l.slice(0, i).concat(l.slice(i + 1, l.length()))
  pure def max(a: int, b: int): int = if (a > b) a else b
  pure def min(a: int, b: int): int = if (a < b) a else b
  pure def later(a: Loc, b: Loc): bool = a.pack > b.pack or (a.pack == b.pack and a.off > b.off)

  pure val NO_REC: PRec = { kind: "none", off: -1, len: 0, hash: "", key: "", hs: List(), ver: 0, written: false }
  pure val NO_SPAN: Span = { off: -1, len: 0, dead: false, recs: List() }
  // records of spans that are not dead
  pure def liveRecs(f: File): List[PRec] = f.spans.foldl(List(), (acc, s) => if (s.dead) acc else acc.concat(s.recs))
  pure def recAt(f: File, off: int): PRec = liveRecs(f).foldl(NO_REC, (acc, r) => if (r.off == off) r else acc)
  pure def spanAt(f: File, off: int): Span = f.spans.foldl(NO_SPAN, (acc, s) => if (s.off == off) s else acc)
  pure def setSpan(f: File, sp: Span): File =
    f.with("spans", f.spans.foldl(List(), (acc, s) => acc.append(if (s.off == sp.off) sp else s)))
  pure def fileOf(fs: (int, int) -> File, ps: int -> Pack, id: int): File = fs.get((ps.get(id).tier, id))
  pure def nWritten(sp: Span): int = sp.recs.select(r => r.written).length()

  // seal(): one entry per index entry and per block entry that points into pack id
  pure def hintOf(idx: str -> Loc, bl: str -> Loc, id: int): Set[HintEnt] =
    idx.keys().filter(k => idx.get(k).pack == id)
       .map(k => { kind: "recipe", name: k, off: idx.get(k).off, len: idx.get(k).len })
       .union(bl.keys().filter(h => bl.get(h).pack == id)
       .map(h => { kind: "block", name: h, off: bl.get(h).off, len: bl.get(h).len }))

  // putBlocks step 3: the distinct hashes, in order of first appearance, that have no copy in
  // tier 0 (not stored, or only in a slower tier)
  pure def freshOf(hs: List[str], bl: str -> Loc, ps: int -> Pack): List[str] =
    distinct(hs).select(h => not(bl.keys().contains(h) and ps.get(bl.get(h).pack).tier == 0))

  // the span of a PUT at `off`: the fresh block records, then the recipe record
  pure def spanFor(off: int, k: str, hs: List[str], fresh: List[str], v: int): Span = {
    val bs = fresh.foldl({ recs: List(), at: off + SPAN_HDR }, (acc, h) => {
      recs: acc.recs.append({ kind: "block", off: acc.at, len: BLOCK_REC, hash: h, key: "", hs: List(), ver: v, written: false }),
      at: acc.at + BLOCK_REC,
    })
    val recipe = { kind: "recipe", off: bs.at, len: 1 + hs.length(), hash: "", key: k, hs: hs, ver: v, written: false }
    val recs = bs.recs.append(recipe)
    { off: off, len: recsLen(recs), dead: false, recs: recs }
  }

  // ---------------------------------------------------------------------------------------
  // Index updates (shared by publish and load)
  // ---------------------------------------------------------------------------------------
  type Idx = { index: str -> Loc, blocks: str -> Loc, packs: int -> Pack }

  pure def moveLive(ps: int -> Pack, old: Loc, hadOld: bool, l: Loc): int -> Pack = {
    val ps1 = if (hadOld and ps.keys().contains(old.pack)) ps.setBy(old.pack, p => p.with("live", p.live - old.len)) else ps
    ps1.setBy(l.pack, p => p.with("live", p.live + l.len))
  }

  // the later record of a key wins (publish's indexKey and load's add)
  pure def addKey(s: Idx, k: str, l: Loc): Idx =
    if (s.index.keys().contains(k) and later(s.index.get(k), l)) s
    else {
      val had = s.index.keys().contains(k)
      s.with("packs", moveLive(s.packs, if (had) s.index.get(k) else l, had, l)).with("index", s.index.put(k, l))
    }

  // load's addBlock: the later copy wins
  pure def addBlockLoad(s: Idx, h: str, l: Loc): Idx =
    if (s.blocks.keys().contains(h) and later(s.blocks.get(h), l)) s
    else {
      val had = s.blocks.keys().contains(h)
      s.with("packs", moveLive(s.packs, if (had) s.blocks.get(h) else l, had, l)).with("blocks", s.blocks.put(h, l))
    }

  // publish: a new copy is indexed only if there is none, or the indexed one is in a slower tier
  pure def addBlockPublish(s: Idx, h: str, l: Loc): Idx =
    if (s.blocks.keys().contains(h) and s.packs.get(s.blocks.get(h).pack).tier == 0) s
    else {
      val had = s.blocks.keys().contains(h)
      s.with("packs", moveLive(s.packs, if (had) s.blocks.get(h) else l, had, l)).with("blocks", s.blocks.put(h, l))
    }

  pure def recLoc(id: int, r: PRec): Loc =
    if (r.kind == "block") { pack: id, off: r.off, len: 1 } else { pack: id, off: r.off, len: r.hs.length() }

  // ---------------------------------------------------------------------------------------
  // OpenStore: rebuild memory from disk (after every crash and restart)
  // ---------------------------------------------------------------------------------------
  type Loaded = { files: (int, int) -> File, idx: Idx, last: int }

  pure def dropEmpty(s: Loaded): Loaded =
    s.idx.packs.keys().filter(id => s.idx.packs.get(id).size == 0).fold(s, (acc, id) =>
      acc.with("files", mapWithout(acc.files, (acc.idx.packs.get(id).tier, id)))
         .with("idx", acc.idx.with("packs", mapWithout(acc.idx.packs, id))))

  // scanSpan: the written records up to the first hole are indexed; the rest of the span is
  // stepped over
  pure def scanSpan(s: Idx, id: int, sp: Span): Idx =
    sp.recs.foldl({ idx: s, ok: true }, (acc, r) =>
      if (not(acc.ok) or not(r.written)) acc.with("ok", false)
      else if (r.kind == "block") acc.with("idx", addBlockLoad(acc.idx, r.hash, recLoc(id, r)))
      else acc.with("idx", addKey(acc.idx, r.key, recLoc(id, r)))).idx

  pure def loadPack(s: Loaded, t: int, id: int): Loaded = {
    val f = s.files.get((t, id))
    val s0 = s.with("idx", s.idx.with("packs", s.idx.packs.put(id, { tier: t, size: fileSize(f), live: 0 })))
    val last = if (id > s.last) id else s.last
    if (f.hasHint) {
      val i1 = f.hint.fold(s0.idx, (acc, e) =>
        if (e.kind == "block") addBlockLoad(acc, e.name, { pack: id, off: e.off, len: e.len })
        else addKey(acc, e.name, { pack: id, off: e.off, len: e.len }))
      s0.with("idx", i1).with("last", last)
    } else {
      // a last span that ends past the file is the torn tail: cut off. Dead spans are stepped
      // over. Then the pack is sealed.
      val n = f.spans.length()
      val lastGone = n > 0 and f.spans[n - 1].off + SPAN_HDR + f.spans[n - 1].len > f.disk
      val kept = f.with("spans", if (lastGone) f.spans.slice(0, n - 1) else f.spans)
      val i1 = kept.spans.foldl(s0.idx, (acc, sp) => if (sp.dead) acc else scanSpan(acc, id, sp))
      val sz = fileSize(kept)
      val sealed = kept.with("disk", sz).with("hasHint", true).with("hint", hintOf(i1.index, i1.blocks, id))
      s0.with("files", s0.files.put((t, id), sealed))
        .with("idx", i1.with("packs", i1.packs.setBy(id, p => p.with("size", sz))))
        .with("last", last)
    }
  }

  pure def openStore(fs: (int, int) -> File, upTo: int): Loaded =
    range(0, NTIERS).foldl({ files: fs, idx: { index: Map(), blocks: Map(), packs: Map() }, last: 0 }, (st, t) =>
      range(1, upTo + 1).foldl(st, (s, id) =>
        if (not(s.files.keys().contains((t, id)))) s
        else if (s.idx.packs.keys().contains(id)) s.with("files", mapWithout(s.files, (t, id)))
        else loadPack(s, t, id)))

  // ---------------------------------------------------------------------------------------
  // Actions
  // ---------------------------------------------------------------------------------------
  action init = all {
    files' = Map((0, 1) -> emptyFile),
    index' = Map(),
    blocks' = Map(),
    packs' = Map(1 -> newPack),
    active' = 1,
    pending' = List(),
    nextVer' = 1,
    maxId' = 1,
    values' = Map(),
    complete' = KEYS.mapBy(_k => Set()),
    dropped' = Set(),
    powerLost' = false,
    sawDangling' = false,
    sawRecopy' = false,
  }

  type Rot = { files: (int, int) -> File, packs: int -> Pack, active: int }
  pure def rotateFor(fs: (int, int) -> File, idx: str -> Loc, bl: str -> Loc, ps: int -> Pack, act: int,
                     pend: List[Res], n: int): Rot = {
    val a = ps.get(act)
    if (a.size + n > PACK_LIMIT and a.size > 0) {
      val fs1 = if (busy(pend, act)) fs
        else fs.setBy((0, act), f => f.with("hasHint", true).with("hint", hintOf(idx, bl, act)))
      { files: fs1.put((0, act + 1), emptyFile), packs: ps.put(act + 1, newPack), active: act + 1 }
    } else { files: fs, packs: ps, active: act }
  }

  type Sealed = { files: (int, int) -> File, packs: int -> Pack }
  pure def sealIfDone(fs: (int, int) -> File, idx: str -> Loc, bl: str -> Loc, ps: int -> Pack, act: int,
                      pend: List[Res], id: int): Sealed =
    if (id == act or busy(pend, id) or not(ps.keys().contains(id))) { files: fs, packs: ps }
    else if (ps.get(id).size == 0) { files: mapWithout(fs, (0, id)), packs: mapWithout(ps, id) }
    else { files: fs.setBy((0, id), f => f.with("hasHint", true).with("hint", hintOf(idx, bl, id))), packs: ps }

  // putBlocks step 3, under the lock: decide the fresh blocks, rotate if needed, write the span
  // header, take the range
  action doReserve(k: str, hs: List[str]): bool = {
    val fresh = freshOf(hs, blocks, packs)
    val recopy = distinct(hs).select(h => blocks.keys().contains(h) and packs.get(blocks.get(h).pack).tier > 0).length() > 0
    val sp0 = spanFor(0, k, hs, fresh, nextVer)
    val n = SPAN_HDR + sp0.len
    val r = rotateFor(files, index, blocks, packs, active, pending, n)
    val off = r.packs.get(r.active).size
    val sp = spanFor(off, k, hs, fresh, nextVer)
    all {
      pending.length() < MAX_PENDING,
      files' = r.files.setBy((0, r.active), f => f.with("spans", f.spans.append(sp)).with("disk", max(f.disk, off + SPAN_HDR))),
      packs' = r.packs.setBy(r.active, p => p.with("size", p.size + n)),
      active' = r.active,
      pending' = pending.append({ pack: r.active, off: off, key: k, ver: nextVer }),
      nextVer' = nextVer + 1,
      maxId' = max(maxId, r.active),
      values' = values.put(nextVer, hs),
      sawRecopy' = (sawRecopy or recopy),
      index' = index, blocks' = blocks, complete' = complete, dropped' = dropped, powerLost' = powerLost,
      sawDangling' = sawDangling,
    }
  }

  // putBlocks step 4, without the lock: the span's next record, with its CRC
  action doWrite(i: int): bool = all {
    i < pending.length(),
    {
      val r = pending[i]
      val f = files.get((0, r.pack))
      val sp = spanAt(f, r.off)
      val j = nWritten(sp)
      all {
        j < sp.recs.length(),
        {
          val rec = sp.recs[j]
          all {
            files' = files.set((0, r.pack), setSpan(f, sp.with("recs", sp.recs.replaceAt(j, rec.with("written", true))))
                                              .with("disk", max(f.disk, rec.off + rec.len))),
            complete' = if (rec.kind == "recipe") complete.setBy(r.key, vs => vs.union(Set(r.ver))) else complete,
          }
        },
      }
    },
    index' = index, blocks' = blocks, packs' = packs, active' = active, pending' = pending, nextVer' = nextVer,
    maxId' = maxId, values' = values, dropped' = dropped, powerLost' = powerLost, sawDangling' = sawDangling,
    sawRecopy' = sawRecopy,
  }

  // putBlocks step 5, under the lock: index the new blocks (unless a tier-0 copy is already
  // indexed), then the key (unless a later record of it is), seal if done
  action doPublish(i: int): bool = all {
    i < pending.length(),
    {
      val r = pending[i]
      val pend = without(pending, i)
      val sp = spanAt(files.get((0, r.pack)), r.off)
      val s0: Idx = { index: index, blocks: blocks, packs: packs }
      val s1 = sp.recs.foldl(s0, (acc, x) =>
        if (x.kind == "block") addBlockPublish(acc, x.hash, recLoc(r.pack, x))
        else addKey(acc, r.key, recLoc(r.pack, x)))
      val sd = sealIfDone(files, s1.index, s1.blocks, s1.packs, active, pend, r.pack)
      all {
        nWritten(sp) == sp.recs.length(),
        files' = sd.files,
        index' = s1.index,
        blocks' = s1.blocks,
        packs' = sd.packs,
        pending' = pend,
      }
    },
    active' = active, nextVer' = nextVer, maxId' = maxId, values' = values, complete' = complete,
    dropped' = dropped, powerLost' = powerLost, sawDangling' = sawDangling, sawRecopy' = sawRecopy,
  }

  // a write failed: the last range of a tier-0 pack is given back, any other span is marked
  // dead (EKSD)
  action doFail(i: int): bool = all {
    i < pending.length(),
    {
      val r = pending[i]
      val pend = without(pending, i)
      val f = files.get((0, r.pack))
      val sp = spanAt(f, r.off)
      val n = SPAN_HDR + sp.len
      val p = packs.get(r.pack)
      val last = p.tier == 0 and p.size == r.off + n
      val f1 = if (last) f.with("spans", f.spans.slice(0, f.spans.length() - 1)).with("disk", min(f.disk, r.off))
               else setSpan(f, sp.with("dead", true))
      val ps1 = if (last) packs.setBy(r.pack, q => q.with("size", q.size - n)) else packs
      val sd = sealIfDone(files.set((0, r.pack), f1), index, blocks, ps1, active, pend, r.pack)
      all {
        nWritten(sp) < sp.recs.length(),
        files' = sd.files,
        packs' = sd.packs,
        pending' = pend,
      }
    },
    index' = index, blocks' = blocks, active' = active, nextVer' = nextVer, maxId' = maxId, values' = values,
    complete' = complete, dropped' = dropped, powerLost' = powerLost, sawDangling' = sawDangling,
    sawRecopy' = sawRecopy,
  }

  // GET (or HAS) of a recipe that names a block no longer stored: a miss, and the key is
  // unindexed. A GET whose blocks are all there changes nothing modelled here.
  action doGetDangling(k: str): bool = all {
    index.keys().contains(k),
    {
      val l = index.get(k)
      val rec = recAt(fileOf(files, packs, l.pack), l.off)
      all {
        rec.hs.select(h => not(blocks.keys().contains(h))).length() > 0,
        index' = mapWithout(index, k),
        packs' = packs.setBy(l.pack, p => p.with("live", p.live - l.len)),
      }
    },
    sawDangling' = true,
    files' = files, blocks' = blocks, active' = active, pending' = pending, nextVer' = nextVer, maxId' = maxId,
    values' = values, complete' = complete, dropped' = dropped, powerLost' = powerLost, sawRecopy' = sawRecopy,
  }

  // moveDown to the next tier (the copy and the switch in one step): entries name the pack by
  // id, so none changes
  action demote(id: int): bool = all {
    packs.keys().contains(id),
    id != active,
    not(busy(pending, id)),
    packs.get(id).tier < NTIERS - 1,
    {
      val t = packs.get(id).tier
      all {
        files' = mapWithout(files, (t, id)).put((t + 1, id), files.get((t, id))),
        packs' = packs.setBy(id, p => p.with("tier", t + 1)),
      }
    },
    index' = index, blocks' = blocks, active' = active, pending' = pending, nextVer' = nextVer, maxId' = maxId,
    values' = values, complete' = complete, dropped' = dropped, powerLost' = powerLost, sawDangling' = sawDangling,
    sawRecopy' = sawRecopy,
  }

  // moveDown in the last tier: the pack goes with its index entries and its block entries
  action evict(id: int): bool = all {
    packs.keys().contains(id),
    id != active,
    not(busy(pending, id)),
    packs.get(id).tier == NTIERS - 1,
    {
      val gone = blocks.keys().filter(h => blocks.get(h).pack == id)
      all {
        index' = index.keys().filter(k => index.get(k).pack != id).mapBy(k => index.get(k)),
        blocks' = blocks.keys().exclude(gone).mapBy(h => blocks.get(h)),
        dropped' = dropped.union(gone),
        files' = mapWithout(files, (NTIERS - 1, id)),
        packs' = mapWithout(packs, id),
      }
    },
    active' = active, pending' = pending, nextVer' = nextVer, maxId' = maxId, values' = values,
    complete' = complete, powerLost' = powerLost, sawDangling' = sawDangling, sawRecopy' = sawRecopy,
  }

  // The daemon dies and starts again; spans in flight stay as far as they were written. On
  // power loss each unsealed pack keeps only its first `keep` spans, and in the last span kept
  // only the first `keepRecs` written records survive. Sealed packs are durable.
  action crashAndRestart: bool = {
    val unsealed = files.keys().filter(ft => ft._1 == 0 and not(files.get(ft).hasHint)).map(ft => ft._2)
    nondet power = Set(false, true).oneOf()
    nondet keep = unsealed.setOfMaps(0.to(3)).oneOf()
    nondet keepRecs = 0.to(2).oneOf()
    crashWith(power, keep, keepRecs)
  }

  pure def lose(f: File, keep: int, keepRecs: int): File = {
    val n = min(keep, f.spans.length())
    val spans = f.spans.slice(0, n)
    val spans1 = if (n == 0) spans else {
      val sp = spans[n - 1]
      val recs = sp.recs.indices().fold(sp.recs, (rs, j) =>
        if (j >= keepRecs) rs.replaceAt(j, rs[j].with("written", false)) else rs)
      spans.replaceAt(n - 1, sp.with("recs", recs))
    }
    val kept = f.with("spans", spans1)
    // the file ends where the last surviving written byte does, or at the last span header
    val ends = spans1.foldl(0, (a, sp) => sp.recs.foldl(max(a, sp.off + SPAN_HDR), (b, r) => if (r.written) max(b, r.off + r.len) else b))
    kept.with("disk", min(f.disk, ends))
  }

  action crashWith(power: bool, keep: int -> int, keepRecs: int): bool = {
    val files1 = if (power) keep.keys().fold(files, (fs, id) => fs.setBy((0, id), f => lose(f, keep.get(id), keepRecs)))
                 else files
    val s = dropEmpty(openStore(files1, maxId))
    val act = s.last + 1
    all {
      files' = s.files.put((0, act), emptyFile),
      index' = s.idx.index,
      blocks' = s.idx.blocks,
      packs' = s.idx.packs.put(act, newPack),
      active' = act,
      pending' = List(),
      nextVer' = nextVer,
      maxId' = max(maxId, act),
      values' = values,
      complete' = complete,
      // a power loss may take blocks; a plain crash must not take a published one
      dropped' = if (power) dropped.union(blocks.keys().exclude(s.idx.blocks.keys())) else dropped,
      powerLost' = (powerLost or power),
      sawDangling' = sawDangling,
      sawRecopy' = sawRecopy,
    }
  }

  // Close: no PUT in flight, the active pack is sealed; the next start reads hints
  action cleanRestart: bool = all {
    pending.length() == 0,
    {
      val files1 = files.setBy((0, active), f => f.with("hasHint", true).with("hint", hintOf(index, blocks, active)))
      val s = dropEmpty(openStore(files1, maxId))
      val act = s.last + 1
      all {
        files' = s.files.put((0, act), emptyFile),
        index' = s.idx.index,
        blocks' = s.idx.blocks,
        packs' = s.idx.packs.put(act, newPack),
        active' = act,
        maxId' = max(maxId, act),
      }
    },
    pending' = List(), nextVer' = nextVer, values' = values, complete' = complete, dropped' = dropped,
    powerLost' = powerLost, sawDangling' = sawDangling, sawRecopy' = sawRecopy,
  }

  action step = {
    nondet k = KEYS.oneOf()
    nondet hs = VALUES.oneOf()
    nondet i = 0.to(MAX_PENDING - 1).oneOf()
    nondet id = packs.keys().oneOf()
    any {
      doReserve(k, hs),
      doWrite(i),
      doPublish(i),
      doFail(i),
      doGetDangling(k),
      demote(id),
      evict(id),
      crashAndRestart,
      cleanRestart,
    }
  }

  // ---------------------------------------------------------------------------------------
  // Invariants
  // ---------------------------------------------------------------------------------------
  pure def onDisk(fs: (int, int) -> File, ps: int -> Pack, l: Loc): bool =
    ps.keys().contains(l.pack) and fs.keys().contains((ps.get(l.pack).tier, l.pack))

  // every block entry points at a written block record with that hash, in a span that is not
  // dead, in a pack that exists: a GET never sends other bytes for a hash
  val blocksSound = blocks.keys().forall(h => {
    val l = blocks.get(h)
    onDisk(files, packs, l) and {
      val r = recAt(fileOf(files, packs, l.pack), l.off)
      r.kind == "block" and r.hash == h and r.written and l.len == 1
    }
  })

  // every index entry points at a written recipe record of that key, written by a PUT of that
  // key, whose hashes are the value that PUT stored
  val indexSound = index.keys().forall(k => {
    val l = index.get(k)
    onDisk(files, packs, l) and {
      val r = recAt(fileOf(files, packs, l.pack), l.off)
      and {
        r.kind == "recipe", r.key == k, r.written, r.hs.length() == l.len,
        complete.get(k).contains(r.ver), r.hs == values.get(r.ver),
      }
    }
  })

  // so a GET serves either a miss or exactly the value some PUT stored under the key: the
  // recipe is that value's hashes (indexSound) and each block sent holds its hash (blocksSound)

  // a recipe dangles only after an eviction or a power loss took one of its blocks
  val danglingNeedsLoss = index.keys().forall(k => {
    val l = index.get(k)
    val r = recAt(fileOf(files, packs, l.pack), l.off)
    r.hs.foldl(true, (ok, h) => ok and (blocks.keys().contains(h) or dropped.contains(h)))
  })

  // live = recipe lengths of the keys plus stored lengths of the blocks indexed in the pack
  val liveAccounting = packs.keys().forall(id =>
    packs.get(id).live ==
      index.keys().fold(0, (acc, k) => if (index.get(k).pack == id) acc + index.get(k).len else acc)
      + blocks.keys().fold(0, (acc, h) => if (blocks.get(h).pack == id) acc + blocks.get(h).len else acc))

  val sizesMatchFiles = packs.keys().forall(id =>
    files.keys().contains((packs.get(id).tier, id)) and packs.get(id).size == fileSize(fileOf(files, packs, id)))

  val activeOk = and {
    packs.keys().contains(active),
    packs.get(active).tier == 0,
    packs.keys().forall(id => id <= active),
    not(files.get((0, active)).hasHint),
  }

  val diskWithinRanges = files.keys().forall(ft => files.get(ft).disk <= fileSize(files.get(ft)))

  // a sealed pack holds every byte of its spans: no reserved range runs past its end
  val sealedComplete = files.keys().forall(ft => files.get(ft).hasHint implies files.get(ft).disk == fileSize(files.get(ft)))

  val sealedHaveHints = packs.keys().forall(id =>
    (id != active and not(busy(pending, id))) implies fileOf(files, packs, id).hasHint)

  // a span in flight: its pack is in tier 0, unsealed, and its records are written in order
  val spansInFlight = pending.foldl(true, (ok, r) => ok and and {
    packs.keys().contains(r.pack),
    packs.get(r.pack).tier == 0,
    not(files.get((0, r.pack)).hasHint),
    {
      val sp = spanAt(files.get((0, r.pack)), r.off)
      sp.off == r.off and not(sp.dead) and
        sp.recs.indices().forall(j => sp.recs[j].written implies (j == 0 or sp.recs[j - 1].written))
    },
  })

  // no two block entries name the same record (index entries name recipe records, so none
  // shares one with a block entry: blocksSound, indexSound)
  val entriesDistinct = blocks.keys().forall(h => blocks.keys().forall(g =>
    (h != g) implies blocks.get(h) != blocks.get(g)))

  val safety = and {
    blocksSound, indexSound, danglingNeedsLoss, liveAccounting, sizesMatchFiles, activeOk,
    diskWithinRanges, sealedComplete, sealedHaveHints, spansInFlight, entriesDistinct,
  }

  // Witnesses (expected to FAIL when used as --invariant, proving the situation is reachable)
  val witnessDangling = not(sawDangling)
  val witnessRecopy = not(sawRecopy)
  // two keys' recipes share a stored block
  val witnessShared = not(index.keys().exists(k => index.keys().exists(j => k != j and {
    val a = recAt(fileOf(files, packs, index.get(k).pack), index.get(k).off)
    val b = recAt(fileOf(files, packs, index.get(j).pack), index.get(j).off)
    a.hs.foldl(false, (f, h) => f or (has(b.hs, h) and blocks.keys().contains(h)))
  })))
  // a block indexed from a span whose recipe was never written (a torn span after a crash)
  val witnessTornSpanBlock = not(blocks.keys().exists(h => {
    val f = fileOf(files, packs, blocks.get(h).pack)
    f.spans.foldl(false, (found, sp) => found or (
      sp.recs.foldl(false, (b, r) => b or r.off == blocks.get(h).off) and
      sp.recs.foldl(false, (b, r) => b or (r.kind == "recipe" and not(r.written))) and
      pending.foldl(true, (b, p) => b and p.off != sp.off)))
  }))
  val witnessDeadSpan = files.keys().forall(ft => files.get(ft).spans.foldl(true, (ok, sp) => ok and not(sp.dead)))

  // ---------------------------------------------------------------------------------------
  // Scenario tests
  // ---------------------------------------------------------------------------------------
  run shareTest =
    init
      .then(doReserve("a", ["x", "y"]))
      .then(3.reps(_ => doWrite(0)))
      .then(doPublish(0))
      .then(all { assert(blocks.keys() == Set("x", "y")), assert(safety), doReserve("b", ["y", "x"]) })
      .then(doWrite(0))
      .then(doPublish(0))
      .then(all {
        // the second span holds only its recipe; the pack rotated (8 + 4 > 9)
        assert(active == 2),
        assert(files.get((0, 2)).spans[0].recs.length() == 1),
        assert(blocks.keys() == Set("x", "y")),
        assert(blocks.get("x").pack == 1),
        assert(not(witnessShared)),
        assert(safety),
        cleanRestart,
      })
      .then(all { assert(index.keys() == Set("a", "b")), assert(blocks.keys() == Set("x", "y")), assert(safety), demote(1) })

  // a block whose only copy is in the cold tier is written again
  run recopyTest =
    init
      .then(doReserve("a", ["x"])).then(2.reps(_ => doWrite(0))).then(doPublish(0))
      .then(doReserve("b", ["z", "z"])).then(2.reps(_ => doWrite(0))).then(doPublish(0))
      .then(all { assert(active == 2), demote(1) })
      .then(doReserve("c", ["x"]))
      // x is written again, into a new pack (5 + 6 > 9)
      .then(all { assert(sawRecopy), assert(active == 3), assert(files.get((0, 3)).spans[0].recs.length() == 2), doWrite(0) })
      .then(doWrite(0))
      .then(doPublish(0))
      .then(all { assert(blocks.get("x").pack == 3), assert(packs.get(1).live == 1), assert(safety), evict(1) })
      .then(all { assert(index.keys() == Set("b", "c")), assert(blocks.keys() == Set("x", "z")), assert(safety), cleanRestart })

  // evicting the pack of a shared block leaves another key's recipe dangling; its GET misses
  // and unindexes it
  run danglingTest =
    init
      .then(doReserve("a", ["x"])).then(2.reps(_ => doWrite(0))).then(doPublish(0))
      .then(doReserve("b", ["x", "y"])).then(2.reps(_ => doWrite(0))).then(doPublish(0))
      .then(all { assert(active == 2), assert(files.get((0, 2)).spans[0].recs.length() == 2), doReserve("c", ["z"]) })
      .then(2.reps(_ => doWrite(0))).then(doPublish(0))
      .then(all { assert(active == 3), demote(1) })
      .then(evict(1))
      .then(all { assert(index.keys() == Set("b", "c")), assert(not(blocks.keys().contains("x"))), assert(safety), doGetDangling("b") })
      .then(all { assert(index.keys() == Set("c")), assert(packs.get(2).live == 1), assert(safety), cleanRestart })
      // after a restart the dangling recipe is indexed again (it is the latest record of b) and
      // misses again
      .then(all { assert(index.keys() == Set("b", "c")), assert(safety), doGetDangling("b") })

  // a block reused at reserve is evicted before the publish: the recipe is indexed and dangles
  run raceTest =
    init
      .then(doReserve("a", ["x"])).then(2.reps(_ => doWrite(0))).then(doPublish(0))
      .then(doReserve("b", ["z", "z"])).then(2.reps(_ => doWrite(0))).then(doPublish(0))
      .then(doReserve("c", ["x"]))
      .then(all { assert(files.get((0, 2)).spans[1].recs.length() == 1), demote(1) })
      .then(evict(1))
      .then(doWrite(0))
      .then(doPublish(0))
      .then(all { assert(index.keys().contains("c")), assert(safety), doGetDangling("c") })
      .then(all { assert(not(index.keys().contains("c"))), assert(safety), cleanRestart })

  // a crash in the middle of a span: its written blocks are indexed, its recipe is not, and
  // the span is stepped over. (A span at the end of the file that runs past it is the torn
  // tail and is cut off instead.)
  run tornSpanTest =
    init
      .then(doReserve("c", ["x"])).then(2.reps(_ => doWrite(0))).then(doPublish(0))
      // pack 2: a's span (block y, recipe), then b's (its recipe only)
      .then(doReserve("a", ["x", "y"]))
      .then(all { assert(active == 2), doWrite(0) })
      .then(doReserve("b", ["x"]))
      .then(all { assert(pending[1].pack == 2), doWrite(1) })
      .then(doPublish(1))
      .then(crashWith(false, Map(), 0))
      .then(all {
        assert(index.keys() == Set("b", "c")),
        assert(blocks.keys() == Set("x", "y")),
        assert(not(witnessTornSpanBlock)),
        assert(safety),
        doReserve("a", ["x", "y"]),
      })
      // both blocks are stored: the new span holds only the recipe
      .then(all { assert(files.get((0, 3)).spans[0].recs.length() == 1), doWrite(0) })
      .then(doPublish(0))
      .then(all { assert(index.keys() == Set("a", "b", "c")), assert(safety), cleanRestart })

  // a crash with the last span not all written: the span runs past the end of the file, so it
  // is the torn tail and is cut off, written blocks and all; the empty pack is removed
  run tornTailTest =
    init
      .then(doReserve("a", ["x", "y"]))
      .then(doWrite(0))
      .then(crashWith(false, Map(), 0))
      .then(all {
        assert(blocks.keys() == Set()),
        assert(index.keys() == Set()),
        assert(packs.keys() == Set(2)),
        assert(safety),
        cleanRestart,
      })

  // failed writes: a span with a later one after it is marked dead, the last one is given back
  run failedSpanTest =
    init
      .then(doReserve("c", ["x", "y"])).then(3.reps(_ => doWrite(0))).then(doPublish(0))
      // two recipe-only spans in pack 2
      .then(doReserve("a", ["x"]))
      .then(doReserve("b", ["y"]))
      .then(all { assert(active == 2), assert(pending[1].pack == 2), doFail(0) })
      .then(all { assert(not(witnessDeadSpan)), assert(safety), doFail(0) })
      .then(all { assert(files.get((0, 2)).spans.length() == 1), assert(packs.get(2).size == 3), assert(safety), crashWith(false, Map(), 0) })
      .then(all { assert(index.keys() == Set("c")), assert(blocks.keys() == Set("x", "y")), assert(safety), cleanRestart })
}
