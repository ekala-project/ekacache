//! Replay of `spec/blocks.qnt` ITF traces against the real block store (implementation/15
//! §Tests, implementation/12 §Model-based tests; `behaviors/ecd-store.md` §Pack file format,
//! §Put, §Get, §load, §moveDown).
//!
//! Traces are generated locally and not committed (`/tests/itf/*/` is ignored), through the
//! wrapper `tests/itf-wrappers/blocks_long.qnt`, whose `longStep` restarts less often than the
//! model's `step` so that PUTs get published:
//!
//! ```text
//! quint run tests/itf-wrappers/blocks_long.qnt --step=longStep --invariant=safety --mbt \
//!     --out-itf='tests/itf/blocks/t{seq}.itf.json' --n-traces=200 --max-steps=60 \
//!     --max-samples=200 --seed=1
//! ```
//!
//! With no traces the test passes and says so. Each trace drives one store in two temporary
//! tier directories with no budgets and the demoter manual. The model's PUTs in flight are real
//! [`SpanPut`]s: `doReserve` is [`Store::reserve_blocks`] (`putBlocks` steps 0-3), `doWrite`
//! writes the span's next record, `doPublish` and `doFail` are step 5. `demote` and `evict`
//! are [`Store::move_down`] of the pack the model picked. After every step the store's index,
//! block index, packs (tier, size, live bytes, spans in flight, sealed), totals and active pack,
//! and the files on disk (names, sizes, hint entries as a set), must equal the model's, and a
//! GET of every key whose blocks are all indexed must return the value its recipe names.
//!
//! The model's lengths are abstract (a span header 1, a block record 2, a recipe record 1 + n,
//! a pack limit of 9). The replay maps them to bytes instead of changing the model:
//!  - each model hash ("x", "y", "z") is a 16 KiB block of pseudo-random bytes in which the
//!    chunker finds no cut (it cuts at `BLOCK_MAX`), so a value cuts at exactly its blocks'
//!    boundaries in any order. The bytes do not compress, so every block is stored raw:
//!    `s = r = 16384`, flags 0;
//!  - a model offset maps to a byte offset by walking the model file's spans: a span header
//!    is [`SPAN_HEADER`] bytes, a block record [`BLOCK_HEADER`] + 16384, a recipe record
//!    [`REC_HEADER`] + 1 (the key) + 8 + 32n. An index entry's offset is its recipe record's
//!    plus `REC_HEADER + 1` and its length `8 + 32n`; a model `live` counts a block 1 and a
//!    recipe `n`, the store 16384 and `8 + 32n`;
//!  - the store's pack limit is out of reach; where the model rotates at `doReserve` the replay
//!    rotates first ([`Store::rotate_now`]).
//!
//! Model pack ids are mapped to real ones, as in `store_itf`: adopted Q-STORE-2 rule 1 deletes
//! an empty active pack at `Close` where the model seals it and drops it at the next open, and
//! the store then reuses the id.
//!
//! `crashAndRestart` drops the store and its spans in flight; with `power` each unsealed tier-0
//! pack the model picked is truncated where the model's `lose` ends it.
//!
//! Witnesses (spec/blocks.qnt), evaluated on the replayed model states: `witnessDangling`,
//! `witnessRecopy`, `witnessShared`, `witnessTornSpanBlock` and `witnessDeadSpan` must all be
//! reached.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use ekacache_testkit::itf::{self, State, Trace, Value};
use ekacached::goerr::GoErr;
use ekacached::log::Logger;
use ekacached::store::chunk::{self, Params};
use ekacached::store::{
    BLOCK_HEADER, BLOCK_MAX, DemoterMode, HINT_BLOCK, HINT_HEADER, Hash, REC_HEADER, SPAN_HEADER,
    SpanPut, Store, StoreConfig, Tier,
};

/// The stored (and raw) length of every block.
const BLOCK: u64 = BLOCK_MAX as u64;
const KLEN: u64 = 1;

type Res<T> = Result<T, String>;

fn e(x: itf::ItfError) -> String {
    x.0
}

fn int(v: &Value, f: &str) -> Res<i64> {
    v.field(f).and_then(Value::int).map_err(e)
}

fn string(v: &Value, f: &str) -> Res<String> {
    Ok(v.field(f).and_then(Value::str).map_err(e)?.to_owned())
}

fn strs(v: &Value) -> Res<Vec<String>> {
    v.elems()
        .map_err(e)?
        .iter()
        .map(|h| h.str().map(str::to_owned).map_err(e))
        .collect()
}

fn n(x: usize) -> u64 {
    x as u64
}

#[derive(Debug, Clone)]
struct MRec {
    kind: String,
    off: i64,
    len: i64,
    hash: String,
    key: String,
    hs: Vec<String>,
    written: bool,
}

impl MRec {
    /// The record's length in bytes.
    fn real_len(&self) -> u64 {
        if self.kind == "block" {
            n(BLOCK_HEADER) + BLOCK
        } else {
            n(REC_HEADER) + KLEN + recipe_len(self.hs.len())
        }
    }
}

/// A recipe's value length: `T` and the hashes.
fn recipe_len(hashes: usize) -> u64 {
    8 + 32 * n(hashes)
}

#[derive(Debug, Clone)]
struct MSpan {
    off: i64,
    len: i64,
    dead: bool,
    recs: Vec<MRec>,
}

#[derive(Debug, Clone)]
struct MFile {
    spans: Vec<MSpan>,
    disk: i64,
    has_hint: bool,
    /// (kind, name, off, len)
    hint: BTreeSet<(String, String, i64, i64)>,
}

impl MFile {
    fn size(&self) -> i64 {
        self.spans.iter().map(|s| 1 + s.len).sum()
    }

    /// Model offsets of span and record boundaries to byte offsets.
    fn layout(&self) -> Res<BTreeMap<i64, u64>> {
        let mut m = BTreeMap::from([(0, 0)]);
        let (mut at, mut real) = (0i64, 0u64);
        for sp in &self.spans {
            if sp.off != at {
                return Err(format!("span at {} after {at}", sp.off));
            }
            real += n(SPAN_HEADER);
            at += 1;
            m.insert(at, real);
            for r in &sp.recs {
                if r.off != at {
                    return Err(format!("record at {} after {at}", r.off));
                }
                real += r.real_len();
                at += r.len;
                m.insert(at, real);
            }
            if at != sp.off + 1 + sp.len {
                return Err(format!("span at {} ends at {at}", sp.off));
            }
        }
        Ok(m)
    }

    /// The record at `off` in a span that is not dead (`recAt`).
    fn rec_at(&self, off: i64) -> Option<&MRec> {
        self.spans
            .iter()
            .filter(|s| !s.dead)
            .flat_map(|s| &s.recs)
            .find(|r| r.off == off)
    }

    /// `lose(f, keep, keepRecs).disk`
    fn lost_disk(&self, keep: i64, keep_recs: i64) -> i64 {
        let n = usize::try_from(keep.max(0))
            .unwrap_or(0)
            .min(self.spans.len());
        let mut ends = 0;
        for (i, sp) in self.spans[..n].iter().enumerate() {
            ends = ends.max(sp.off + 1);
            for (j, r) in sp.recs.iter().enumerate() {
                let survives = i + 1 < n || i64::try_from(j).unwrap_or(i64::MAX) < keep_recs;
                if r.written && survives {
                    ends = ends.max(r.off + r.len);
                }
            }
        }
        self.disk.min(ends)
    }
}

fn at(layout: &BTreeMap<i64, u64>, off: i64) -> Res<u64> {
    layout
        .get(&off)
        .copied()
        .ok_or_else(|| format!("model offset {off} is not a boundary"))
}

#[derive(Debug, Clone, Copy)]
struct MLoc {
    pack: i64,
    off: i64,
    len: i64,
}

#[derive(Debug, Clone, Copy)]
struct MPack {
    tier: i64,
    size: i64,
    live: i64,
}

#[derive(Debug, Clone)]
struct MRes {
    pack: i64,
    off: i64,
    key: String,
}

/// The model variables a replay needs.
#[derive(Debug, Clone)]
struct Model {
    files: BTreeMap<(i64, i64), MFile>,
    index: BTreeMap<String, MLoc>,
    blocks: BTreeMap<String, MLoc>,
    packs: BTreeMap<i64, MPack>,
    active: i64,
    pending: Vec<MRes>,
}

fn loc(l: &Value) -> Res<MLoc> {
    Ok(MLoc {
        pack: int(l, "pack")?,
        off: int(l, "off")?,
        len: int(l, "len")?,
    })
}

impl Model {
    fn parse(s: &State) -> Res<Model> {
        let mut files = BTreeMap::new();
        for (k, f) in s.var("files").and_then(Value::map).map_err(e)? {
            let kt = k.elems().map_err(e)?;
            let key = (kt[0].int().map_err(e)?, kt[1].int().map_err(e)?);
            let mut spans = Vec::new();
            for sp in f.field("spans").and_then(Value::elems).map_err(e)? {
                let mut recs = Vec::new();
                for r in sp.field("recs").and_then(Value::elems).map_err(e)? {
                    recs.push(MRec {
                        kind: string(r, "kind")?,
                        off: int(r, "off")?,
                        len: int(r, "len")?,
                        hash: string(r, "hash")?,
                        key: string(r, "key")?,
                        hs: strs(r.field("hs").map_err(e)?)?,
                        written: r.field("written").and_then(Value::bool).map_err(e)?,
                    });
                }
                spans.push(MSpan {
                    off: int(sp, "off")?,
                    len: int(sp, "len")?,
                    dead: sp.field("dead").and_then(Value::bool).map_err(e)?,
                    recs,
                });
            }
            let mut hint = BTreeSet::new();
            for h in f.field("hint").and_then(Value::elems).map_err(e)? {
                hint.insert((
                    string(h, "kind")?,
                    string(h, "name")?,
                    int(h, "off")?,
                    int(h, "len")?,
                ));
            }
            files.insert(
                key,
                MFile {
                    spans,
                    disk: int(f, "disk")?,
                    has_hint: f.field("hasHint").and_then(Value::bool).map_err(e)?,
                    hint,
                },
            );
        }
        let mut index = BTreeMap::new();
        for (k, l) in s.var("index").and_then(Value::map).map_err(e)? {
            index.insert(k.str().map_err(e)?.to_owned(), loc(l)?);
        }
        let mut blocks = BTreeMap::new();
        for (h, l) in s.var("blocks").and_then(Value::map).map_err(e)? {
            blocks.insert(h.str().map_err(e)?.to_owned(), loc(l)?);
        }
        let mut packs = BTreeMap::new();
        for (k, p) in s.var("packs").and_then(Value::map).map_err(e)? {
            packs.insert(
                k.int().map_err(e)?,
                MPack {
                    tier: int(p, "tier")?,
                    size: int(p, "size")?,
                    live: int(p, "live")?,
                },
            );
        }
        let mut pending = Vec::new();
        for r in s.var("pending").and_then(Value::elems).map_err(e)? {
            pending.push(MRes {
                pack: int(r, "pack")?,
                off: int(r, "off")?,
                key: string(r, "key")?,
            });
        }
        Ok(Model {
            files,
            index,
            blocks,
            packs,
            active: s.var("active").and_then(Value::int).map_err(e)?,
            pending,
        })
    }

    fn file(&self, id: i64) -> Res<&MFile> {
        let p = self
            .packs
            .get(&id)
            .ok_or_else(|| format!("unknown pack {id}"))?;
        self.files
            .get(&(p.tier, id))
            .ok_or_else(|| format!("no file for pack {id}"))
    }

    /// The recipe record an index entry points at.
    fn recipe(&self, l: MLoc) -> Res<&MRec> {
        self.file(l.pack)?
            .rec_at(l.off)
            .filter(|r| r.kind == "recipe")
            .ok_or_else(|| format!("no recipe at {} in pack {}", l.off, l.pack))
    }

    /// The span a PUT in flight writes.
    fn span(&self, r: &MRes) -> Res<&MSpan> {
        self.files
            .get(&(0, r.pack))
            .and_then(|f| f.spans.iter().find(|s| s.off == r.off))
            .ok_or_else(|| format!("no span at {} in pack {}", r.off, r.pack))
    }
}

/// Which of the model's witnesses hold in a state.
#[derive(Debug, Default, Clone, Copy)]
struct Witnesses {
    dangling: usize,
    recopy: usize,
    shared: usize,
    torn_span_block: usize,
    dead_span: usize,
}

impl Witnesses {
    fn add(&mut self, st: &State) -> Res<()> {
        let m = Model::parse(st)?;
        if st.var("sawDangling").and_then(Value::bool).map_err(e)? {
            self.dangling += 1;
        }
        if st.var("sawRecopy").and_then(Value::bool).map_err(e)? {
            self.recopy += 1;
        }
        let mut shared = false;
        for (k, lk) in &m.index {
            for (j, lj) in &m.index {
                if k == j {
                    continue;
                }
                let (Ok(a), Ok(b)) = (m.recipe(*lk), m.recipe(*lj)) else {
                    continue;
                };
                if a.hs
                    .iter()
                    .any(|h| b.hs.contains(h) && m.blocks.contains_key(h))
                {
                    shared = true;
                }
            }
        }
        if shared {
            self.shared += 1;
        }
        let torn = m.blocks.values().any(|l| {
            m.file(l.pack).is_ok_and(|f| {
                f.spans.iter().any(|sp| {
                    sp.recs.iter().any(|r| r.off == l.off)
                        && sp.recs.iter().any(|r| r.kind == "recipe" && !r.written)
                        && m.pending.iter().all(|p| p.off != sp.off)
                })
            })
        });
        if torn {
            self.torn_span_block += 1;
        }
        if m.files.values().any(|f| f.spans.iter().any(|s| s.dead)) {
            self.dead_span += 1;
        }
        Ok(())
    }
}

/// The bytes of the model's blocks.
struct Blocks {
    bytes: BTreeMap<String, Vec<u8>>,
    hashes: BTreeMap<String, Hash>,
}

impl Blocks {
    fn new() -> Blocks {
        let p = Params::with_average(4096);
        assert_eq!(p.max, BLOCK_MAX, "the store's block parameters");
        let mut bytes = BTreeMap::new();
        let mut hashes = BTreeMap::new();
        for (i, name) in ["x", "y", "z"].into_iter().enumerate() {
            let b = block(p, 0x5eed_0000 + i as u64);
            hashes.insert(name.to_owned(), *blake3::hash(&b).as_bytes());
            bytes.insert(name.to_owned(), b);
        }
        Blocks { bytes, hashes }
    }

    fn hash(&self, h: &str) -> Res<Hash> {
        self.hashes
            .get(h)
            .copied()
            .ok_or_else(|| format!("unknown block {h}"))
    }

    /// The value whose blocks are `hs`.
    fn value(&self, hs: &[String]) -> Res<Vec<u8>> {
        let mut v = Vec::new();
        for h in hs {
            v.extend_from_slice(
                self.bytes
                    .get(h)
                    .ok_or_else(|| format!("unknown block {h}"))?,
            );
        }
        Ok(v)
    }
}

/// `BLOCK_MAX` pseudo-random bytes the chunker does not cut: each time it would, the byte it
/// would cut after is changed (which changes the hash from there on only).
fn block(p: Params, seed: u64) -> Vec<u8> {
    let mut x = seed;
    let mut b: Vec<u8> = (0..p.max)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect();
    loop {
        let c = chunk::cut(&b, p);
        if c == p.max {
            return b;
        }
        b[c - 1] = b[c - 1].wrapping_add(1);
    }
}

struct Replay {
    dirs: [tempfile::TempDir; 2],
    store: Option<Store>,
    ids: BTreeMap<i64, u32>,
    /// the model's `pending`, in order
    slots: Vec<SpanPut>,
}

impl Replay {
    fn new() -> Res<Replay> {
        let mut r = Replay {
            dirs: [
                tempfile::tempdir().map_err(|x| x.to_string())?,
                tempfile::tempdir().map_err(|x| x.to_string())?,
            ],
            store: None,
            ids: BTreeMap::new(),
            slots: Vec::new(),
        };
        r.open()?;
        let active = r.store()?.snapshot().active;
        r.ids.insert(1, active);
        Ok(r)
    }

    fn dir(&self, t: i64) -> &Path {
        self.dirs[usize::try_from(t).unwrap_or(0)].path()
    }

    fn open(&mut self) -> Res<()> {
        let tiers = (0..2)
            .map(|t| Tier {
                dir: self.dir(t).as_os_str().as_encoded_bytes().to_vec(),
                budget: 0,
            })
            .collect();
        let mut cfg = StoreConfig::new(tiers);
        cfg.pack_limit = 1 << 40;
        cfg.logger = Logger::capture().0;
        cfg.demoter = DemoterMode::Manual;
        self.store = Some(Store::open(cfg).map_err(|x| format!("open: {x}"))?);
        Ok(())
    }

    fn store(&self) -> Res<&Store> {
        self.store.as_ref().ok_or_else(|| "no store".to_string())
    }

    fn real(&self, id: i64) -> Res<u32> {
        self.ids
            .get(&id)
            .copied()
            .ok_or_else(|| format!("model pack {id} has no real id"))
    }

    fn path(&self, t: i64, real: u32, ext: &str) -> PathBuf {
        self.dir(t).join(format!("{real:06}.{ext}"))
    }

    fn map_active(&mut self, post: &Model) -> Res<()> {
        let real = self.store()?.snapshot().active;
        if let Some(old) = self.ids.insert(post.active, real)
            && old != real
        {
            return Err(format!("model pack {} was {old}, now {real}", post.active));
        }
        Ok(())
    }

    /// The PUT in flight an action picked.
    fn slot_pick(&self, st: &State, pre: &Model) -> Res<usize> {
        let i = pick(st, "i")?.int().map_err(e)?;
        let i = usize::try_from(i).map_err(|x| x.to_string())?;
        if i >= self.slots.len() || self.slots.len() != pre.pending.len() {
            return Err(format!(
                "span {i}: {} in flight, model {}",
                self.slots.len(),
                pre.pending.len()
            ));
        }
        Ok(i)
    }

    fn step(&mut self, bl: &Blocks, pre: &Model, post: &Model, st: &State) -> Res<()> {
        let action = st.action().map_err(e)?;
        match action {
            "doReserve" => {
                let k = pick(st, "k")?.str().map_err(e)?.to_owned();
                let hs = strs(pick(st, "hs")?)?;
                if post.active != pre.active {
                    self.store()?
                        .rotate_now()
                        .map_err(|x| format!("rotate: {x}"))?;
                    self.map_active(post)?;
                }
                let p = self
                    .store()?
                    .reserve_blocks(k.as_bytes(), bl.value(&hs)?)
                    .map_err(|x| format!("reserve: {x}"))?;
                let want = post
                    .pending
                    .last()
                    .ok_or("doReserve left nothing pending")?;
                let sp = post.span(want)?;
                let layout = post.files[&(0, want.pack)].layout()?;
                let start = at(&layout, want.off)?;
                let got = (p.pack(), p.offset(), p.span_len());
                let want_place = (
                    self.real(want.pack)?,
                    start,
                    i64::try_from(at(&layout, want.off + 1 + sp.len)? - start)
                        .map_err(|x| x.to_string())?,
                );
                if got != want_place {
                    return Err(format!(
                        "reserved (pack,off,len) {got:?}, model {want_place:?}"
                    ));
                }
                let fresh: Vec<Hash> = sp
                    .recs
                    .iter()
                    .filter(|r| r.kind == "block")
                    .map(|r| bl.hash(&r.hash))
                    .collect::<Res<_>>()?;
                if p.fresh() != fresh {
                    return Err(format!(
                        "fresh blocks differ: {} written, model {:?}",
                        p.fresh().len(),
                        sp.recs.iter().map(|r| &r.hash).collect::<Vec<_>>()
                    ));
                }
                self.slots.push(p);
            }
            "doWrite" => {
                let i = self.slot_pick(st, pre)?;
                let store = self.store.as_ref().ok_or("no store")?;
                let done = store.write_next(&mut self.slots[i]);
                let sp = post.span(&post.pending[i])?;
                let want = sp.recs.iter().all(|r| r.written);
                match done {
                    Ok(got) if got == want => {}
                    other => {
                        return Err(format!("write: {other:?}, model complete {want}"));
                    }
                }
            }
            "doPublish" => {
                let i = self.slot_pick(st, pre)?;
                let p = self.slots.remove(i);
                self.store()?
                    .publish_blocks(p)
                    .map_err(|x| format!("publish: {x}"))?;
            }
            "doFail" => {
                let i = self.slot_pick(st, pre)?;
                let p = self.slots.remove(i);
                let err = self.store()?.fail_blocks(p, GoErr::msg("injected"));
                let got = String::from_utf8_lossy(&err.text()).into_owned();
                let want = format!("put {}: wrote ", pre.pending[i].key);
                if !got.starts_with(&want) || !got.ends_with(": injected") {
                    return Err(format!("failed span: {got:?}"));
                }
            }
            "doGetDangling" => {
                let k = pick(st, "k")?.str().map_err(e)?.to_owned();
                if self.store()?.get(k.as_bytes()).is_some() {
                    return Err(format!("get {k} of a dangling recipe: a hit"));
                }
            }
            "demote" | "evict" => {
                let id = pick(st, "id")?.int().map_err(e)?;
                self.store()?
                    .move_down(self.real(id)?)
                    .map_err(|x| format!("move down: {x}"))?;
            }
            "crashAndRestart" => {
                let power = pick(st, "power")?.bool().map_err(e)?;
                let keep_recs = pick(st, "keepRecs")?.int().map_err(e)?;
                let mut keep = BTreeMap::new();
                for (id, n) in pick(st, "keep")?.map().map_err(e)? {
                    keep.insert(id.int().map_err(e)?, n.int().map_err(e)?);
                }
                // kill -9: nothing sealed, spans in flight stay as far as they were written
                self.store = None;
                self.slots.clear();
                if power {
                    for (id, k) in &keep {
                        let f = &pre.files[&(0, *id)];
                        let len = at(&f.layout()?, f.lost_disk(*k, keep_recs))?;
                        let path = self.path(0, self.real(*id)?, "pack");
                        std::fs::OpenOptions::new()
                            .write(true)
                            .open(&path)
                            .and_then(|f| f.set_len(len))
                            .map_err(|x| format!("{}: {x}", path.display()))?;
                    }
                }
                self.open()?;
                self.map_active(post)?;
            }
            "cleanRestart" => {
                self.store()?.close().map_err(|x| format!("close: {x}"))?;
                self.store = None;
                self.open()?;
                self.map_active(post)?;
            }
            other => return Err(format!("unknown action {other}")),
        }
        Ok(())
    }

    fn compare(&self, bl: &Blocks, m: &Model) -> Res<()> {
        let store = self.store()?;
        let snap = store.snapshot();
        let mut layouts = BTreeMap::new();
        for ((_, id), f) in &m.files {
            layouts.insert(*id, f.layout()?);
        }
        // packs
        let want_ids: BTreeSet<u32> = m
            .packs
            .keys()
            .map(|id| self.real(*id))
            .collect::<Res<_>>()?;
        let got_ids: BTreeSet<u32> = snap.packs.keys().copied().collect();
        if want_ids != got_ids {
            return Err(format!(
                "packs {got_ids:?}, model {want_ids:?} (map {:?})",
                self.ids
            ));
        }
        let mut totals = vec![0i64; 2];
        for (id, mp) in &m.packs {
            let f = m.file(*id)?;
            if f.size() != mp.size {
                return Err(format!("model pack {id}: size {} of {}", mp.size, f.size()));
            }
            let size = i64::try_from(at(&layouts[id], mp.size)?).map_err(|x| x.to_string())?;
            totals[usize::try_from(mp.tier).map_err(|x| x.to_string())?] += size;
            // live: each block entry s, each recipe 8 + 32n
            let nblocks = m.blocks.values().filter(|l| l.pack == *id).count();
            let recipes: Vec<i64> = m
                .index
                .values()
                .filter(|l| l.pack == *id)
                .map(|l| l.len)
                .collect();
            if mp.live != i64::try_from(nblocks).unwrap_or(0) + recipes.iter().sum::<i64>() {
                return Err(format!("model pack {id}: live {} of its entries", mp.live));
            }
            let live = n(nblocks) * BLOCK
                + recipes
                    .iter()
                    .map(|n| recipe_len(usize::try_from(*n).unwrap_or(0)))
                    .sum::<u64>();
            let p = &snap.packs[&self.real(*id)?];
            let outstanding = m.pending.iter().filter(|r| r.pack == *id).count();
            let got = (
                p.tier as i64,
                p.size,
                p.live as u64,
                p.outstanding as usize,
                p.sealed,
            );
            let want = (mp.tier, size, live, outstanding, f.has_hint);
            if got != want {
                return Err(format!(
                    "pack {id}: (tier,size,live,outstanding,sealed) {got:?}, model {want:?}"
                ));
            }
        }
        if snap.totals != totals {
            return Err(format!("totals {:?}, model {totals:?}", snap.totals));
        }
        if snap.active != self.real(m.active)? {
            return Err(format!("active {}, model {}", snap.active, m.active));
        }
        // index
        let rec_head = n(REC_HEADER) + KLEN;
        let mut want_index = BTreeMap::new();
        for (k, l) in &m.index {
            let off = at(&layouts[&l.pack], l.off)? + rec_head;
            let len = recipe_len(usize::try_from(l.len).unwrap_or(0));
            want_index.insert(k.as_bytes().to_vec(), (self.real(l.pack)?, off, len, true));
        }
        let got_index: BTreeMap<Vec<u8>, (u32, u64, u64, bool)> = snap
            .index
            .iter()
            .map(|(k, l)| {
                let v = (l.pack, u64::from(l.off), u64::from(l.len), l.recipe);
                (k.clone(), v)
            })
            .collect();
        if want_index != got_index {
            return Err(format!("index {got_index:?}, model {want_index:?}"));
        }
        // block index
        let mut want_blocks = BTreeMap::new();
        for (h, l) in &m.blocks {
            let off = at(&layouts[&l.pack], l.off)?;
            want_blocks.insert(bl.hash(h)?, (self.real(l.pack)?, off, BLOCK, BLOCK, 0u8));
        }
        let got_blocks: BTreeMap<Hash, (u32, u64, u64, u64, u8)> = snap
            .blocks
            .iter()
            .map(|(h, b)| {
                let v = (
                    b.pack,
                    u64::from(b.off),
                    u64::from(b.s),
                    u64::from(b.r),
                    b.flags,
                );
                (*h, v)
            })
            .collect();
        if want_blocks != got_blocks {
            return Err(format!(
                "block index {:?}, model {:?}",
                got_blocks.values().collect::<Vec<_>>(),
                m.blocks
            ));
        }
        // disk
        for t in 0..2i64 {
            let mut want = BTreeSet::new();
            for ((ft, id), f) in &m.files {
                if *ft != t {
                    continue;
                }
                let real = self.real(*id)?;
                want.insert(format!("{real:06}.pack"));
                let path = self.path(t, real, "pack");
                let size = std::fs::metadata(&path)
                    .map_err(|x| format!("{}: {x}", path.display()))?
                    .len();
                let disk = at(&layouts[id], f.disk)?;
                if size != disk {
                    return Err(format!(
                        "{}: size {size}, model {disk} ({})",
                        path.display(),
                        f.disk
                    ));
                }
                if f.has_hint {
                    want.insert(format!("{real:06}.hint"));
                    let hint =
                        std::fs::read(self.path(t, real, "hint")).map_err(|x| x.to_string())?;
                    let got = parse_hint(&hint)?;
                    let mut want_hint = BTreeSet::new();
                    for (kind, name, off, len) in &f.hint {
                        let off = at(&layouts[id], *off)?;
                        want_hint.insert(if kind == "block" {
                            (3, bl.hash(name)?.to_vec(), off, BLOCK)
                        } else {
                            let len = recipe_len(usize::try_from(*len).unwrap_or(0));
                            (2, name.as_bytes().to_vec(), off, len)
                        });
                    }
                    if got != want_hint {
                        return Err(format!(
                            "hint of {real:06} in tier {t}: {got:?}, model {:?}",
                            f.hint
                        ));
                    }
                }
            }
            let got: BTreeSet<String> = std::fs::read_dir(self.dir(t))
                .map_err(|x| x.to_string())?
                .filter_map(Result::ok)
                .map(|d| d.file_name().to_string_lossy().into_owned())
                .collect();
            if got != want {
                return Err(format!("tier {t} holds {got:?}, model {want:?}"));
            }
        }
        // a GET of a key whose blocks are all indexed returns the value its recipe names
        for (k, l) in &m.index {
            let r = m.recipe(*l)?;
            if r.key != *k || !r.written {
                return Err(format!("index entry of {k} at {r:?}"));
            }
            if !r.hs.iter().all(|h| m.blocks.contains_key(h)) {
                continue;
            }
            let mut v = store
                .get(k.as_bytes())
                .ok_or_else(|| format!("get {k}: miss"))?;
            let mut got = Vec::new();
            std::io::Read::read_to_end(&mut v, &mut got).map_err(|x| format!("get {k}: {x}"))?;
            if got != bl.value(&r.hs)? {
                return Err(format!("get {k}: {} bytes, not {:?}", got.len(), r.hs));
            }
        }
        Ok(())
    }
}

fn pick<'a>(st: &'a State, name: &str) -> Res<&'a Value> {
    st.pick(name)
        .map_err(e)?
        .ok_or_else(|| format!("no {name} pick"))
}

/// A hint entry: (kind, key or hash, record offset, value length or `s`).
type HintEntry = (u8, Vec<u8>, u64, u64);

/// A hint's entries.
fn parse_hint(b: &[u8]) -> Res<BTreeSet<HintEntry>> {
    let mut out = BTreeSet::new();
    if b.get(..4) != Some(&b"EKH2"[..]) {
        return Err("hint without its EKH2 magic".into());
    }
    let u32_at = |i: usize| u64::from(u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]));
    let u64_at = |i: usize| {
        let mut x = [0u8; 8];
        x.copy_from_slice(&b[i..i + 8]);
        u64::from_le_bytes(x)
    };
    let mut i = 4;
    while i < b.len() {
        let kind = b[i];
        i += 1;
        let entry = match kind {
            2 => {
                if i + HINT_HEADER > b.len() {
                    return Err("hint ends mid-header".into());
                }
                let klen = usize::try_from(u32_at(i + 8)).map_err(|x| x.to_string())?;
                let w = usize::from(b[i + 24]);
                if w != 0 {
                    return Err(format!("hint entry with a {w}-byte writer"));
                }
                let key = b
                    .get(i + HINT_HEADER..i + HINT_HEADER + klen)
                    .ok_or("hint ends mid-key")?;
                let entry = (2, key.to_vec(), u64_at(i), u32_at(i + 12));
                i += HINT_HEADER + klen;
                entry
            }
            3 => {
                if i + HINT_BLOCK > b.len() {
                    return Err("hint ends mid-block entry".into());
                }
                let (s, r, flags) = (u32_at(i + 8), u32_at(i + 12), b[i + 16]);
                if (r, flags) != (s, 0) {
                    return Err(format!("block hint entry with r {r}, flags {flags}"));
                }
                let entry = (3, b[i + 17..i + 49].to_vec(), u64_at(i), s);
                i += HINT_BLOCK;
                entry
            }
            k => return Err(format!("hint entry of kind {k}")),
        };
        if !out.insert(entry.clone()) {
            return Err(format!("hint lists {entry:?} twice"));
        }
    }
    Ok(out)
}

fn replay(bl: &Blocks, trace: &Trace) -> Res<usize> {
    let first = trace.states.first().ok_or("empty trace")?;
    if first.action().map_err(e)? != "init" {
        return Err("trace does not start with init".into());
    }
    let mut r = Replay::new()?;
    let mut pre = Model::parse(first)?;
    r.compare(bl, &pre)
        .map_err(|x| format!("state 0 (init): {x}"))?;
    for (i, st) in trace.states.iter().enumerate().skip(1) {
        let post = Model::parse(st)?;
        let action = st.action().map_err(e)?.to_owned();
        r.step(bl, &pre, &post, st)
            .map_err(|x| format!("state {i} ({action}): {x}"))?;
        r.compare(bl, &post)
            .map_err(|x| format!("state {i} ({action}): {x}"))?;
        pre = post;
    }
    Ok(trace.states.len())
}

#[test]
fn blocks_traces_replay() {
    let files = itf::trace_files("blocks");
    if files.is_empty() {
        eprintln!(
            "note: no traces under tests/itf/blocks/; generate them with quint (see this file's header). Skipping."
        );
        return;
    }
    let bl = Blocks::new();
    let mut actions: BTreeMap<String, usize> = BTreeMap::new();
    let mut states = 0;
    let mut w = Witnesses::default();
    for path in &files {
        let trace = Trace::read(path).unwrap_or_else(|x| panic!("{x}"));
        for st in &trace.states {
            *actions
                .entry(st.action().unwrap_or("?").to_owned())
                .or_default() += 1;
            w.add(st)
                .unwrap_or_else(|x| panic!("{}: {x}", path.display()));
        }
        states += replay(&bl, &trace).unwrap_or_else(|x| panic!("{}: {x}", path.display()));
    }
    eprintln!(
        "replayed {} traces, {states} states: {actions:?}; witnesses {w:?}",
        files.len()
    );
    assert!(w.dangling > 0, "witnessDangling never reached");
    assert!(w.recopy > 0, "witnessRecopy never reached");
    assert!(w.shared > 0, "witnessShared never reached");
    assert!(w.torn_span_block > 0, "witnessTornSpanBlock never reached");
    assert!(w.dead_span > 0, "witnessDeadSpan never reached");
}

#[test]
fn model_blocks_are_not_cut() {
    let bl = Blocks::new();
    let p = Params::with_average(4096);
    let v = bl
        .value(&["y".into(), "x".into(), "z".into(), "z".into()])
        .unwrap();
    let cuts: Vec<usize> = chunk::blocks(&v, p).map(<[u8]>::len).collect();
    assert_eq!(cuts, vec![BLOCK_MAX; 4]);
}
