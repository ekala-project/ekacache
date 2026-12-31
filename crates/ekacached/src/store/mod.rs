//! The bitcask pack store: append-only packs, an in-memory index, hint files for sealed packs,
//! tiers with byte budgets, the demoter, and crash recovery.
//!
//! Specified by `behaviors/ecd-store.md` (all of it) and `spec/store.qnt`; plan
//! `implementation/04-ecd-store.md`. Records carry a CRC32C, their write time and their writer;
//! PUT bodies are written without the lock (reserve, write, publish) and GETs check the CRC
//! (adopted Q-STORE-6, Q-STORE-16). The central store adds purge filtering
//! (`behaviors/ecd-remote.md` §Purges). Adopted changes implemented here: Q-STORE-1 (hints sorted
//! by record offset), Q-STORE-2 (empty packs dropped at open and close), Q-STORE-5 (demoter
//! kicked at open), Q-STORE-7 (fsync on seal and demotion), Q-STORE-3, -4, -9, -11, -12 (pack
//! names, load failures, rotation; seals and unlinks outside the lock, 2026-12-31), and the
//! block store (B2, adopted
//! 2026-12-05): values longer than `INLINE_MAX` are recipes over content-addressed blocks,
//! written in spans (§Cutting blocks, §Pack file format, §Put, §Get; `spec/blocks.qnt`); and
//! the PUT queue (§Put queue, adopted 2026-12-08; [`queue`]), through which the local daemon
//! stores a PUT after answering it.
//!
//! The store is synchronous (`std::fs`, `std::sync`); the server calls it from blocking-pool
//! threads. Locking mirrors Go's `mu sync.RWMutex`: `get` takes the read lock, `put`, seal,
//! victim choice and the demotion switch take the write lock.

pub mod chunk;
mod clock;
pub mod delta;
mod demote;
pub(crate) mod load;
mod naming;
mod pack;
mod queue;
mod read;
mod record;
mod spans;
pub mod survey;
mod write;
mod zpool;

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::thread::JoinHandle;

pub use clock::{Clock, SystemClock, TestClock};
pub use demote::Prepared;
pub use naming::parse_pack_name;
pub use pack::{Bloc, Loc};
pub use queue::{
    MemClaim, QUEUE_BYTES, QUEUE_MEM, QUEUE_PUTS, QUEUE_WORKERS, QueueFigures, QueueLimits,
    QueuedPut,
};
pub use read::ValueReader;
pub use read::is_crc_error;
pub use record::{
    BLOCK_HEADER, HINT_BLOCK, HINT_HEADER, HINT_MAGIC, Hash, MAGIC, MAGIC_BLOCK, MAGIC_DEAD,
    MAGIC_RECIPE, MAGIC_SPAN, MAGIC_SPAN_DEAD, REC_HEADER, SPAN_HEADER,
};
pub use write::{Body, Reservation, Written, is_write_once, validate_put};

use crate::goerr::GoErr;
use crate::log::Logger;
use pack::Pack;

/// Seal the active pack before a record would take it past this size (256 MiB).
pub const PACK_LIMIT: i64 = 256 << 20;
/// A PUT body of at least this size is spooled to a temp file instead of RAM (4 MiB).
pub const SPOOL_MIN: i64 = 4 << 20;
/// A read moves its pack's mtime at most this often (1 minute).
pub const TOUCH_EVERY_NS: i64 = 60_000_000_000;
/// Longest key a PUT may use.
pub const MAX_KEY: usize = 4096;
/// Largest value a PUT may carry (inclusive).
pub const MAX_VALUE: i64 = 2 << 30;
/// Values up to this length are one value record; longer ones a recipe over blocks (B2).
pub const INLINE_MAX: i64 = 2047;
/// Block lengths (`ecd-store.md` §Cutting blocks): `chunk::Params::with_average(4096)`.
pub const BLOCK_MIN: usize = 2048;
pub const BLOCK_MAX: usize = 16_384;

/// A directory of packs with a byte budget (`<= 0` = unbounded).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tier {
    pub dir: Vec<u8>,
    pub budget: i64,
}

/// Is an entry purged? Called with `(key, writer, write time)` under the store's lock, when a
/// PUT publishes and once every pack is loaded (`ecd-remote.md` §Purges).
pub type Filter = Arc<dyn Fn(&[u8], &[u8], i64) -> bool + Send + Sync>;

/// How the demoter runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DemoterMode {
    /// A background thread fed by kicks (the daemon).
    Thread,
    /// No thread: a kick only sets a flag, and the caller drives demotion with
    /// [`Store::demote_step`] / [`Store::demote_commit`] (the Quint replay).
    Manual,
}

/// Everything `Store::open` needs. The defaults are the Go constants; tests shrink them.
#[derive(Clone)]
pub struct StoreConfig {
    /// `tiers[0]` takes the writes; the last tier deletes.
    pub tiers: Vec<Tier>,
    pub pack_limit: i64,
    pub touch_every_ns: i64,
    pub clock: Arc<dyn Clock>,
    pub logger: Logger,
    pub demoter: DemoterMode,
    /// Never hard-link when demoting: always take the copy path (tests).
    pub force_copy: bool,
    /// the purge rules (central shards)
    pub filter: Option<Filter>,
    /// the PUT queue's workers and limits (§Put queue)
    pub queue: QueueLimits,
    /// result keys are write-once: a PUT of one already indexed is dropped (§Write-once
    /// results, adopted 2026-12-14). The local role sets it; the central store does not.
    pub write_once: bool,
    /// Seals queued under the lock wait for [`Store::run_seal`] instead of running when the
    /// lock is released (the model replay: `spec/store.qnt` `doSeal`).
    pub manual_seals: bool,
}

impl fmt::Debug for StoreConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoreConfig")
            .field("tiers", &self.tiers)
            .field("pack_limit", &self.pack_limit)
            .field("touch_every_ns", &self.touch_every_ns)
            .field("demoter", &self.demoter)
            .field("force_copy", &self.force_copy)
            .field("queue", &self.queue)
            .finish_non_exhaustive()
    }
}

impl StoreConfig {
    pub fn new(tiers: Vec<Tier>) -> StoreConfig {
        StoreConfig {
            tiers,
            pack_limit: PACK_LIMIT,
            touch_every_ns: TOUCH_EVERY_NS,
            clock: Arc::new(SystemClock),
            logger: Logger::stderr(),
            demoter: DemoterMode::Thread,
            force_copy: false,
            filter: None,
            queue: QueueLimits::default(),
            write_once: false,
            manual_seals: false,
        }
    }
}

/// `Stats()`: `keys=%d packs=%d bytes=%d live=%d`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stats {
    pub keys: usize,
    pub packs: usize,
    pub bytes: i64,
    pub live: i64,
}

/// A store's figures for `ecd-remote.md` §Metrics; a central store sums its shards.
#[derive(Debug, Clone, Default)]
pub struct StoreFigures {
    pub stats: Stats,
    /// bytes of packs per tier
    pub tier_bytes: Vec<i64>,
    /// budget per tier, 0 = unbounded
    pub budgets: Vec<i64>,
    pub crc_errors: i64,
    /// (prefix, keys, live bytes)
    pub prefixes: Vec<(Vec<u8>, i64, i64)>,
    /// block entries, their stored bytes (`s`) and raw bytes (`r`) (B2)
    pub blocks: i64,
    pub block_bytes: i64,
    pub block_raw_bytes: i64,
    /// GETs and HASes that found a recipe naming a block no longer stored
    pub dangling: i64,
    /// blocks whose frame did not decode back at PUT and were stored raw (adopted 2026-12-08)
    pub verify_errors: i64,
    /// PUTs of a write-once key already stored, dropped (adopted 2026-12-14)
    pub puts_dropped: i64,
    /// the PUT queue now (§Put queue, adopted 2026-12-08)
    pub queue: QueueFigures,
}

impl StoreFigures {
    /// Add another store's figures (a shard) to these. Prefixes are merged by name; past
    /// [`MAX_PREFIXES`] distinct names the rest count under `_other`.
    pub fn add(&mut self, o: StoreFigures) {
        self.stats.keys += o.stats.keys;
        self.stats.packs += o.stats.packs;
        self.stats.bytes += o.stats.bytes;
        self.stats.live += o.stats.live;
        self.crc_errors += o.crc_errors;
        self.blocks += o.blocks;
        self.block_bytes += o.block_bytes;
        self.block_raw_bytes += o.block_raw_bytes;
        self.dangling += o.dangling;
        self.verify_errors += o.verify_errors;
        self.puts_dropped += o.puts_dropped;
        self.queue.puts += o.queue.puts;
        self.queue.bytes += o.queue.bytes;
        self.queue.mem += o.queue.mem;
        self.queue.failed += o.queue.failed;
        sum_into(&mut self.tier_bytes, &o.tier_bytes);
        sum_into(&mut self.budgets, &o.budgets);
        for (p, k, l) in o.prefixes {
            let named = self.prefixes.iter().filter(|e| e.0 != OTHER_PREFIX).count();
            let p = if self.prefixes.iter().any(|e| e.0 == p) || named < MAX_PREFIXES {
                p
            } else {
                OTHER_PREFIX.to_vec()
            };
            match self.prefixes.iter_mut().find(|e| e.0 == p) {
                Some(e) => {
                    e.1 += k;
                    e.2 += l;
                }
                None => self.prefixes.push((p, k, l)),
            }
        }
    }
}

fn sum_into(acc: &mut Vec<i64>, add: &[i64]) {
    if acc.len() < add.len() {
        acc.resize(add.len(), 0);
    }
    for (a, b) in acc.iter_mut().zip(add) {
        *a += b;
    }
}

impl fmt::Display for Stats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "keys={} packs={} bytes={} live={}",
            self.keys, self.packs, self.bytes, self.live
        )
    }
}

/// The store's mutable state, behind `Shared::inner` (Go's fields guarded by `mu`).
#[derive(Debug, Default)]
pub(crate) struct Inner {
    /// An `Arc` key, so that a pack's seal candidates and a reader can share it without a copy.
    pub index: HashMap<Arc<[u8]>, Loc>,
    /// one copy of each block hash (B2)
    pub blocks: HashMap<Hash, Bloc>,
    /// Σ s and Σ r over `blocks`
    pub block_bytes: i64,
    pub block_raw_bytes: i64,
    /// A `BTreeMap` so that iteration is deterministic (Go's map order is random).
    pub packs: BTreeMap<u32, Pack>,
    /// `tiers[t].total`: the sizes of the packs in tier t, the active pack included
    pub totals: Vec<i64>,
    /// `None` only while `open` has not rotated yet
    pub active: Option<u32>,
    pub closed: bool,
    /// the writer names `Loc::writer` indexes; 0 is the empty name
    pub writers: Vec<Box<[u8]>>,
    pub writer_ids: HashMap<Box<[u8]>, u32>,
    /// keys and live bytes per key prefix (`ecd-remote.md` §Metrics)
    pub prefixes: Prefixes,
    /// packs whose seal was queued under the write lock, to run once it is released
    pub seal_queue: Vec<u32>,
}

/// Most distinct prefixes a store lists; later ones count under [`OTHER_PREFIX`].
pub const MAX_PREFIXES: usize = 256;
/// The prefix of keys whose prefix is not listed.
pub const OTHER_PREFIX: &[u8] = b"_other";

/// Index entries and their value bytes per key prefix: the bytes before the first `/`, if
/// they are 1 to 64 of `[A-Za-z0-9._-]`; else, and after [`MAX_PREFIXES`] distinct ones,
/// [`OTHER_PREFIX`] (`ecd-remote.md` §Metrics).
#[derive(Debug, Default)]
pub struct Prefixes {
    ids: HashMap<Box<[u8]>, usize>,
    /// (prefix, keys, live bytes), in the order first seen
    pub list: Vec<(Box<[u8]>, i64, i64)>,
}

impl Prefixes {
    fn slot(&mut self, key: &[u8]) -> usize {
        let p = match memchr_slash(key) {
            Some(i)
                if (1..=64).contains(&i)
                    && key[..i]
                        .iter()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')) =>
            {
                &key[..i]
            }
            _ => OTHER_PREFIX,
        };
        if let Some(&i) = self.ids.get(p) {
            return i;
        }
        let p = if self.list.len() >= MAX_PREFIXES {
            if let Some(&i) = self.ids.get(OTHER_PREFIX) {
                return i;
            }
            OTHER_PREFIX
        } else {
            p
        };
        let i = self.list.len();
        self.list.push((p.into(), 0, 0));
        self.ids.insert(p.into(), i);
        i
    }

    fn add(&mut self, key: &[u8], keys: i64, live: i64) {
        let i = self.slot(key);
        self.list[i].1 += keys;
        self.list[i].2 += live;
    }
}

fn memchr_slash(key: &[u8]) -> Option<usize> {
    key.iter().position(|&b| b == b'/')
}

impl Inner {
    /// The id of a writer name, added if new. Names are never removed (there are as many as
    /// identities that ever wrote).
    pub fn intern(&mut self, w: &[u8]) -> u32 {
        if let Some(id) = self.writer_ids.get(w) {
            return *id;
        }
        if self.writers.is_empty() {
            self.writers.push(Box::default());
            self.writer_ids.insert(Box::default(), 0);
            if w.is_empty() {
                return 0;
            }
        }
        let id = self.writers.len() as u32;
        self.writers.push(w.into());
        self.writer_ids.insert(w.into(), id);
        id
    }

    /// The name of a writer id (empty if unknown).
    pub fn writer(&self, id: u32) -> &[u8] {
        self.writers.get(id as usize).map_or(&[][..], |w| &w[..])
    }

    /// Drop `key`'s entry, taking its bytes out of its pack's `live`.
    pub fn unindex(&mut self, key: &[u8]) -> Option<Loc> {
        let old = self.index.remove(key)?;
        if let Some(p) = self.packs.get_mut(&old.pack) {
            p.live -= i64::from(old.len);
            p.entries = p.entries.saturating_sub(1);
        }
        self.prefixes.add(key, -1, -i64::from(old.len));
        Some(old)
    }

    /// Drop the entry of block `h`, taking its stored bytes out of its pack's `live`.
    pub fn unindex_block(&mut self, h: &Hash) -> Option<Bloc> {
        let old = self.blocks.remove(h)?;
        if let Some(p) = self.packs.get_mut(&old.pack) {
            p.live -= i64::from(old.s);
            p.entries = p.entries.saturating_sub(1);
        }
        self.block_bytes -= i64::from(old.s);
        self.block_raw_bytes -= i64::from(old.r);
        Some(old)
    }

    /// Make `b` the entry of block `h` (replacing any), adding its stored bytes to its pack's
    /// `live`.
    pub fn block_insert(&mut self, h: &Hash, b: Bloc) {
        self.unindex_block(h);
        self.blocks.insert(*h, b);
        if let Some(p) = self.packs.get_mut(&b.pack) {
            p.live += i64::from(b.s);
            p.entries += 1;
            if p.collects() {
                p.cands.blocks.push(*h);
            }
        }
        self.block_bytes += i64::from(b.s);
        self.block_raw_bytes += i64::from(b.r);
    }

    /// Make `loc` the entry of `key` (replacing any), adding its bytes to its pack's `live`.
    pub fn index_insert(&mut self, key: &[u8], loc: Loc) {
        self.index_later(key.into(), loc, |_, _| false, false);
    }

    /// Make `loc` the entry of `key`, unless `keep_later` and the key's entry is a later record
    /// (pack id, then offset); then, if `drop(key, writer name)` says so (the purge rules), the
    /// key has no entry. Replaced bytes leave their pack's `live`, new ones join theirs. The key
    /// is hashed once (`implementation/16-performance.md` D4).
    pub fn index_later(
        &mut self,
        key: Arc<[u8]>,
        loc: Loc,
        drop: impl FnOnce(&[u8], &[u8]) -> bool,
        keep_later: bool,
    ) {
        let writer = self
            .writers
            .get(loc.writer as usize)
            .map_or(&[][..], |w| &w[..]);
        let len = i64::from(loc.len);
        match self.index.entry(key) {
            Entry::Occupied(mut o) => {
                let old = *o.get();
                if keep_later && (old.pack, old.off) > (loc.pack, loc.off) {
                    return;
                }
                if let Some(p) = self.packs.get_mut(&old.pack) {
                    p.live -= i64::from(old.len);
                    p.entries = p.entries.saturating_sub(1);
                }
                let old_len = i64::from(old.len);
                if drop(o.key(), writer) {
                    let (k, _) = o.remove_entry();
                    self.prefixes.add(&k, -1, -old_len);
                    return;
                }
                *o.get_mut() = loc;
                if let Some(p) = self.packs.get_mut(&loc.pack) {
                    p.live += len;
                    p.entries += 1;
                    if p.collects() {
                        p.cands.keys.push(Arc::clone(o.key()));
                    }
                }
                self.prefixes.add(o.key(), 0, len - old_len);
            }
            Entry::Vacant(v) => {
                if drop(v.key(), writer) {
                    return;
                }
                if let Some(p) = self.packs.get_mut(&loc.pack) {
                    p.live += len;
                    p.entries += 1;
                    if p.collects() {
                        p.cands.keys.push(Arc::clone(v.key()));
                    }
                }
                self.prefixes.add(v.key(), 1, len);
                v.insert(loc);
            }
        }
    }
}

enum Kicker {
    /// the capacity-1 channel to the demoter thread; `None` once closed
    Thread(Mutex<Option<SyncSender<()>>>),
    /// a pending kick, consumed by the caller
    Manual(AtomicBool),
}

pub(crate) struct Shared {
    pub tiers: Vec<Tier>,
    pub pack_limit: i64,
    pub touch_every_ns: i64,
    pub clock: Arc<dyn Clock>,
    pub log: Logger,
    pub force_copy: bool,
    pub filter: Option<Filter>,
    /// GETs that found a bad record
    pub crc_errors: std::sync::atomic::AtomicI64,
    /// GETs and HASes that found a dangling recipe (B2)
    pub dangling: std::sync::atomic::AtomicI64,
    /// blocks whose frame did not decode back at PUT, stored raw (§Put step 2, 2026-12-08)
    pub verify_errors: std::sync::atomic::AtomicI64,
    /// §Write-once results (adopted 2026-12-14): whether they are, the PUTs dropped, and the
    /// write-once keys a PUT is storing now
    pub write_once: bool,
    /// leave queued seals for [`Store::run_seal`] (the model replay)
    pub manual_seals: bool,
    pub puts_dropped: std::sync::atomic::AtomicI64,
    pub claims: Mutex<std::collections::HashSet<Box<[u8]>>>,
    /// zstd compression contexts for block records, made at open
    pub zpool: zpool::Pool,
    /// PUTs answered but not yet stored (§Put queue)
    pub queue: queue::Queue,
    /// the demoter has picked a victim and is moving it (its unlinks run after the lock)
    pub moving: AtomicBool,
    inner: RwLock<Inner>,
    kicker: Kicker,
}

impl Shared {
    pub fn read(&self) -> RwLockReadGuard<'_, Inner> {
        self.inner.read().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn write(&self) -> RwLockWriteGuard<'_, Inner> {
        self.inner.write().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn now(&self) -> i64 {
        self.clock.now_ns()
    }

    /// `kick()`: a non-blocking send on the 1-slot channel, so kicks coalesce.
    pub fn kick(&self) {
        match &self.kicker {
            Kicker::Thread(tx) => {
                if let Some(tx) = tx.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
                    let _ = tx.try_send(());
                }
            }
            Kicker::Manual(pending) => pending.store(true, Ordering::SeqCst),
        }
    }

    /// `s.name(p, ext)` for a pack id in a tier.
    pub fn name(&self, tier: usize, id: u32, ext: &str) -> Vec<u8> {
        naming::pack_path(&self.tiers[tier].dir, id, ext)
    }

    /// `touch(p)` (`ecd-store.md` §Get, §Recency): mark the pack used now and, at most every
    /// touchEvery (CAS, so that one of several concurrent readers does it), set its mtime;
    /// errors ignored, atime unchanged.
    pub fn touch(&self, p: &Pack) {
        let now = self.now();
        p.used.store(now, Ordering::SeqCst);
        let last = p.touched.load(Ordering::SeqCst);
        if now.wrapping_sub(last) > self.touch_every_ns
            && p.touched
                .compare_exchange(last, now, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        {
            let _ = crate::gofs::set_mtime(&p.path, now);
        }
    }

    /// Is `key` purged? Always `false` without a filter.
    pub fn purged(&self, key: &[u8], writer: &[u8], time: i64) -> bool {
        self.filter.as_ref().is_some_and(|f| f(key, writer, time))
    }
}

/// The pack store. `get`, `put` and `stats` may be called from many threads at once.
pub struct Store {
    shared: Arc<Shared>,
    demoter: Mutex<Option<JoinHandle<()>>>,
}

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Store")
            .field("tiers", &self.shared.tiers)
            .finish_non_exhaustive()
    }
}

/// What one manual demoter iteration did (Quint `demoteStep`).
#[derive(Debug)]
pub enum DemoteStep {
    /// no victim: the demoter loop ends (the pending kick is consumed)
    Idle,
    /// the victim was deleted from the last tier
    Evicted(u32),
    /// the victim's files are in the next tier; [`Store::demote_commit`] switches to them
    Copied(demote::Prepared),
    /// moveDown failed and was logged; the loop ends
    Failed(u32),
}

/// A PUT of a value over `INLINE_MAX` between `putBlocks` steps 3 and 5
/// ([`Store::reserve_blocks`]; the model replay).
pub struct SpanPut {
    span: spans::Span,
    body: Body,
}

impl fmt::Debug for SpanPut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (pack, at) = self.span.place();
        f.debug_struct("SpanPut")
            .field("pack", &pack)
            .field("at", &at)
            .finish_non_exhaustive()
    }
}

impl SpanPut {
    /// The pack the span is in.
    pub fn pack(&self) -> u32 {
        self.span.place().0
    }

    /// The offset of the span header.
    pub fn offset(&self) -> u64 {
        self.span.place().1
    }

    /// The span's length, header included.
    pub fn span_len(&self) -> i64 {
        self.span.len()
    }

    /// The hashes of the block records the span holds, in order.
    pub fn fresh(&self) -> Vec<Hash> {
        self.span.fresh()
    }

    /// The span's records (its blocks, then the recipe) and how many are written.
    pub fn progress(&self) -> (usize, usize) {
        self.span.progress()
    }
}

/// A copy of the store's state for tests and the model replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub index: BTreeMap<Vec<u8>, Loc>,
    pub blocks: BTreeMap<Hash, Bloc>,
    pub packs: BTreeMap<u32, PackSnapshot>,
    pub totals: Vec<i64>,
    pub active: u32,
    pub closed: bool,
}

/// One pack in a [`Snapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackSnapshot {
    pub tier: usize,
    pub path: Vec<u8>,
    pub size: i64,
    pub live: i64,
    pub used: i64,
    pub touched: i64,
    pub outstanding: u32,
    pub sealed: bool,
    pub sealing: bool,
}

impl Store {
    /// `OpenStore`: load every tier, then start a new active pack and the demoter.
    pub fn open(cfg: StoreConfig) -> Result<Store, GoErr> {
        let (kicker, rx) = match cfg.demoter {
            DemoterMode::Thread => {
                let (tx, rx) = std::sync::mpsc::sync_channel(1);
                (Kicker::Thread(Mutex::new(Some(tx))), Some(rx))
            }
            DemoterMode::Manual => (Kicker::Manual(AtomicBool::new(false)), None),
        };
        let ntiers = cfg.tiers.len();
        let shared = Arc::new(Shared {
            tiers: cfg.tiers,
            pack_limit: cfg.pack_limit,
            touch_every_ns: cfg.touch_every_ns,
            clock: cfg.clock,
            log: cfg.logger,
            force_copy: cfg.force_copy,
            filter: cfg.filter,
            crc_errors: std::sync::atomic::AtomicI64::new(0),
            dangling: std::sync::atomic::AtomicI64::new(0),
            verify_errors: std::sync::atomic::AtomicI64::new(0),
            write_once: cfg.write_once,
            manual_seals: cfg.manual_seals,
            puts_dropped: std::sync::atomic::AtomicI64::new(0),
            claims: Mutex::new(std::collections::HashSet::new()),
            zpool: zpool::Pool::new(),
            queue: queue::Queue::new(cfg.queue),
            moving: AtomicBool::new(false),
            inner: RwLock::new(Inner {
                totals: vec![0; ntiers],
                ..Inner::default()
            }),
            kicker,
        });
        load::open_store(&shared)?;
        let demoter = rx.map(|rx| {
            let s = Arc::clone(&shared);
            std::thread::Builder::new()
                .name("ecd-demoter".into())
                .spawn(move || demote::demoter(&s, &rx))
        });
        let demoter = match demoter {
            Some(Ok(h)) => Some(h),
            Some(Err(e)) => return Err(GoErr::Msg(format!("demoter thread: {e}").into_bytes())),
            None => None,
        };
        // adopted Q-STORE-5: kick once, so a store that is over budget at start is trimmed
        // without waiting for a Put
        shared.kick();
        Ok(Store {
            shared,
            demoter: Mutex::new(demoter),
        })
    }

    /// `Get`: a reader over the value, or `None`. Moves the pack's recency (and, at most
    /// every touchEvery, its mtime). Also serves HAS. Works after `close`. A key with a queued
    /// PUT is looked up once that PUT is stored (§Put queue).
    pub fn get(&self, key: &[u8]) -> Option<ValueReader> {
        self.shared.queue.wait_for(key);
        read::get(&self.shared, key)
    }

    /// Whether `key` would be found by [`Store::get`], without its recency effect, and
    /// without waiting: a key with a queued PUT is there. Not part of Go's store: read-ahead
    /// uses it (`ecd-remote.md` §Read-ahead step 2).
    pub fn contains(&self, key: &[u8]) -> bool {
        self.shared.queue.has(key) || read::contains(&self.shared, key)
    }

    /// Room in the PUT queue's memory for a body of `size` bytes about to be read, or `None`
    /// if the body is to be spooled instead: `size` is at least `SPOOL_MIN`, or the bodies in
    /// memory would go over their limit (§Put queue).
    pub fn claim_memory(&self, size: i64) -> Option<MemClaim> {
        self.shared.queue.claim(size)
    }

    /// Queue a PUT, to be stored by the queue's workers (§Put queue): `Ok(None)` once queued,
    /// `Ok(Some(p))` if the queue is full ([`Store::queue_put_wait`] waits for room). The
    /// errors are `bad put` and `store closed`. Does not block.
    pub fn queue_put(&self, p: QueuedPut) -> Result<Option<QueuedPut>, GoErr> {
        self.shared.queue.push(&self.shared, p, false)
    }

    /// [`Store::queue_put`], waiting while the queue is full.
    pub fn queue_put_wait(&self, p: QueuedPut) -> Result<(), GoErr> {
        self.shared.queue.push(&self.shared, p, true).map(|_| ())
    }

    /// PUTs queued or being stored.
    pub fn queued(&self) -> usize {
        self.shared.queue.len()
    }

    /// Wait until every PUT queued before this call is stored or has failed.
    pub fn settle(&self) {
        self.shared.queue.settle();
    }

    /// Tests: hold the PUT queue's workers, or let them go on. `close` lets them go.
    pub fn pause_queue(&self, paused: bool) {
        self.shared.queue.pause(paused);
    }

    /// `Put` with a body already read (see [`Store::read_body`]), with an empty writer name
    /// (the local store).
    pub fn put(&self, key: &[u8], size: i64, body: Body) -> Result<(), GoErr> {
        self.put_as(key, size, body, b"")
    }

    /// `put` naming the writer (the central store: the identity).
    pub fn put_as(&self, key: &[u8], size: i64, body: Body, writer: &[u8]) -> Result<(), GoErr> {
        write::put(&self.shared, key, size, body, writer)
    }

    /// Step 1 of a PUT on its own (tests and the model replay): reserve the record's range and
    /// write its head (`ecd-store.md` §Put).
    pub fn reserve(&self, key: &[u8], size: i64, writer: &[u8]) -> Result<Reservation, GoErr> {
        write::reserve(&self.shared, key, size, writer)
    }

    /// Step 3: publish what [`Reservation::write`] wrote.
    pub fn publish(&self, w: Written) -> Result<(), GoErr> {
        write::publish(&self.shared, w)
    }

    /// Steps 0-3 of `putBlocks` on their own (the model replay: `spec/blocks.qnt` `doReserve`):
    /// cut, probe, compress, then reserve the span and write its header (`ecd-store.md` §Put).
    pub fn reserve_blocks(&self, key: &[u8], value: Vec<u8>) -> Result<SpanPut, GoErr> {
        let size = i64::try_from(value.len()).unwrap_or(i64::MAX);
        validate_put(key, size)?;
        if size <= INLINE_MAX {
            return Err(GoErr::msg("bad put"));
        }
        let body = Body::Mem(value);
        let prep = spans::prepare(&self.shared, key, size, &body)?;
        let span = spans::reserve(&self.shared, prep, key, size, b"")?;
        Ok(SpanPut { span, body })
    }

    /// Step 4 for one record of the span (`doWrite`): `Ok(true)` once the recipe is written.
    pub fn write_next(&self, p: &mut SpanPut) -> Result<bool, GoErr> {
        p.span.write_next(&p.body)
    }

    /// Step 5 (`doPublish`). A span not completely written fails as if its next write had.
    pub fn publish_blocks(&self, p: SpanPut) -> Result<(), GoErr> {
        let (n, done) = p.span.progress();
        let res = if done == n {
            Ok(())
        } else {
            Err(GoErr::msg("not written"))
        };
        spans::publish(&self.shared, p.span, res)
    }

    /// Step 5 after a failed write (`doFail`): the range is given back or the span marked dead.
    pub fn fail_blocks(&self, p: SpanPut, err: GoErr) -> GoErr {
        match spans::publish(&self.shared, p.span, Err(err)) {
            Err(e) => e,
            Ok(()) => GoErr::msg("published"),
        }
    }

    /// Rotate now if the active pack is not empty, as a reservation that does not fit would
    /// (the model replay, whose pack limit counts abstract lengths).
    pub fn rotate_now(&self) -> Result<(), GoErr> {
        let mut inner = self.shared.write();
        let Some(active) = inner.active else {
            return Err(GoErr::msg("store closed"));
        };
        if inner.packs.get(&active).is_none_or(|p| p.size == 0) {
            return Ok(());
        }
        let res = write::rotate(&self.shared, &mut inner, active.wrapping_add(1));
        write::release(&self.shared, inner);
        res
    }

    /// The packs whose seal is queued and not yet started (only with `manual_seals`).
    pub fn queued_seals(&self) -> Vec<u32> {
        self.shared.read().seal_queue.clone()
    }

    /// Run the queued seal of pack `id` (only with `manual_seals`; the model replay: `doSeal`):
    /// write its hint, without the lock. `Ok(false)` if no seal of it was queued.
    pub fn run_seal(&self, id: u32) -> Result<bool, GoErr> {
        {
            let mut inner = self.shared.write();
            let Some(i) = inner.seal_queue.iter().position(|q| *q == id) else {
                return Ok(false);
            };
            inner.seal_queue.remove(i);
        }
        write::run_seal(&self.shared, id).map(|()| true)
    }

    /// `moveDown(id)` whatever `victim()` would pick (the model replay: `demote`, `evict`).
    pub fn move_down(&self, id: u32) -> Result<(), GoErr> {
        demote::move_down(&self.shared, id)
    }

    /// GETs that found a bad record since the store opened.
    pub fn crc_errors(&self) -> i64 {
        self.shared.crc_errors.load(Ordering::Relaxed)
    }

    /// Drop every entry `rule(stored key, writer, time)` matches; the number dropped
    /// (`ecd-remote.md` §Purges step 3).
    pub fn purge(&self, rule: impl Fn(&[u8], &[u8], i64) -> bool) -> usize {
        let mut inner = self.shared.write();
        let hit: Vec<Arc<[u8]>> = inner
            .index
            .iter()
            .filter(|(k, l)| rule(k, inner.writer(l.writer), l.time))
            .map(|(k, _)| k.clone())
            .collect();
        for k in &hit {
            inner.unindex(k);
        }
        hit.len()
    }

    /// Go's `Store.Put(key, size, r)` in one call: validate, read the body (into memory, or a
    /// spool file from `SPOOL_MIN` on), then append.
    pub fn put_reader(
        &self,
        key: &[u8],
        size: i64,
        r: &mut impl std::io::Read,
    ) -> Result<(), GoErr> {
        validate_put(key, size)?;
        let body = self.read_body(size, r)?;
        self.put(key, size, body)
    }

    /// Read a PUT body of `size` bytes the way Go's `Put` does before taking the lock:
    /// `io.ReadFull` into memory below `SPOOL_MIN`, else `io.CopyN` into an unlinked
    /// `put-*.tmp` in tier 0.
    pub fn read_body(&self, size: i64, r: &mut impl std::io::Read) -> Result<Body, GoErr> {
        write::read_body(&self.shared, size, r)
    }

    /// An unlinked `put-*.tmp` spool file in tier 0 (`os.CreateTemp` + `os.Remove`), and its
    /// name, for a caller that fills a large body itself.
    pub fn create_spool(&self) -> Result<(std::fs::File, Vec<u8>), GoErr> {
        write::create_spool(&self.shared)
    }

    pub fn stats(&self) -> Stats {
        let inner = self.shared.read();
        Stats {
            keys: inner.index.len(),
            packs: inner.packs.len(),
            bytes: inner.totals.iter().sum(),
            live: inner.packs.values().map(|p| p.live).sum(),
        }
    }

    /// The tiers as configured.
    pub fn tiers(&self) -> &[Tier] {
        &self.shared.tiers
    }

    /// Bytes of packs per tier, the active pack included.
    pub fn tier_bytes(&self) -> Vec<i64> {
        self.shared.read().totals.clone()
    }

    /// (prefix, keys, live bytes) per key prefix, in the order first seen (`ecd-remote.md`
    /// §Metrics).
    pub fn prefixes(&self) -> Vec<(Vec<u8>, i64, i64)> {
        self.shared
            .read()
            .prefixes
            .list
            .iter()
            .map(|(p, k, l)| (p.to_vec(), *k, *l))
            .collect()
    }

    /// GETs and HASes that found a dangling recipe since the store opened.
    pub fn dangling(&self) -> i64 {
        self.shared.dangling.load(Ordering::Relaxed)
    }

    /// Blocks whose zstd frame did not decode back to the block at PUT, so they were stored
    /// raw, since the store opened (`ecd-store.md` §Put step 2).
    pub fn verify_errors(&self) -> i64 {
        self.shared.verify_errors.load(Ordering::Relaxed)
    }

    /// PUTs of a write-once key already stored, dropped since the store opened
    /// (`ecd-store.md` §Write-once results).
    pub fn puts_dropped(&self) -> i64 {
        self.shared.puts_dropped.load(Ordering::Relaxed)
    }

    /// Everything `ecd-remote.md` §Metrics shows of a store.
    pub fn figures(&self) -> StoreFigures {
        let (blocks, block_bytes, block_raw_bytes) = {
            let inner = self.shared.read();
            (
                inner.blocks.len() as i64,
                inner.block_bytes,
                inner.block_raw_bytes,
            )
        };
        StoreFigures {
            stats: self.stats(),
            tier_bytes: self.tier_bytes(),
            budgets: self.tiers().iter().map(|t| t.budget).collect(),
            crc_errors: self.crc_errors(),
            prefixes: self.prefixes(),
            blocks,
            block_bytes,
            block_raw_bytes,
            dangling: self.dangling(),
            verify_errors: self.verify_errors(),
            puts_dropped: self.puts_dropped(),
            queue: self.shared.queue.figures(),
        }
    }

    /// `Close`: refuse further PUTs to the queue and store the ones it holds (§Put queue),
    /// then refuse further Puts, let the demoter finish every pending demotion, then seal the
    /// active pack (adopted Q-STORE-2: delete it instead if it is empty). Descriptors stay
    /// open and `get` keeps working. A second call does nothing.
    pub fn close(&self) -> Result<(), GoErr> {
        self.shared.queue.stop(true);
        {
            let mut inner = self.shared.write();
            if inner.closed {
                return Ok(());
            }
            inner.closed = true;
        }
        match &self.shared.kicker {
            Kicker::Thread(tx) => {
                tx.lock().unwrap_or_else(PoisonError::into_inner).take();
            }
            Kicker::Manual(pending) => {
                if pending.swap(false, Ordering::SeqCst) {
                    demote::run_loop(&self.shared);
                }
            }
        }
        if let Some(h) = self
            .demoter
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            let _ = h.join();
        }
        write::close_active(&self.shared)
    }

    /// `Wait` (tests): block until no tier has a victim and no move is under way.
    pub fn wait(&self) {
        loop {
            let busy = {
                let inner = self.shared.write();
                self.shared.moving.load(Ordering::SeqCst)
                    || demote::victim(&self.shared, &inner).is_some()
            };
            if !busy {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// Manual demoter: is a kick pending? (Quint `demoting`.)
    pub fn kick_pending(&self) -> bool {
        match &self.shared.kicker {
            Kicker::Manual(p) => p.load(Ordering::SeqCst),
            Kicker::Thread(_) => false,
        }
    }

    /// Manual demoter: one iteration of the demoter's inner loop. Eviction completes here; a
    /// demotion stops after the unlocked copy and waits for [`Store::demote_commit`].
    pub fn demote_step(&self) -> DemoteStep {
        let step = demote::step(&self.shared);
        if matches!(step, DemoteStep::Idle | DemoteStep::Failed(_))
            && let Kicker::Manual(p) = &self.shared.kicker
        {
            p.store(false, Ordering::SeqCst);
        }
        step
    }

    /// Manual demoter: the locked switch of a demotion started by `demote_step`.
    pub fn demote_commit(&self, prepared: demote::Prepared) {
        demote::commit(&self.shared, prepared);
    }

    /// Manual demoter: run the demoter loop until no victim is left (what the thread does on a
    /// kick), consuming the pending kick.
    pub fn run_demoter(&self) {
        if let Kicker::Manual(p) = &self.shared.kicker {
            p.store(false, Ordering::SeqCst);
        }
        demote::run_loop(&self.shared);
    }

    /// The state as the model sees it (tests).
    pub fn snapshot(&self) -> Snapshot {
        let inner = self.shared.read();
        Snapshot {
            index: inner.index.iter().map(|(k, l)| (k.to_vec(), *l)).collect(),
            blocks: inner.blocks.iter().map(|(h, b)| (*h, *b)).collect(),
            packs: inner
                .packs
                .iter()
                .map(|(id, p)| {
                    let snap = PackSnapshot {
                        tier: p.tier,
                        path: p.path.clone(),
                        size: p.size,
                        live: p.live,
                        used: p.used(),
                        touched: p.touched.load(Ordering::SeqCst),
                        outstanding: p.outstanding,
                        sealed: p.sealed,
                        sealing: p.sealing,
                    };
                    (*id, snap)
                })
                .collect(),
            totals: inner.totals.clone(),
            active: inner.active.unwrap_or(0),
            closed: inner.closed,
        }
    }

    /// Overwrite a pack's `used` (tests: Go's `s.packs[1].used.Store(...)`).
    pub fn set_used(&self, id: u32, ns: i64) {
        if let Some(p) = self.shared.read().packs.get(&id) {
            p.used.store(ns, Ordering::SeqCst);
        }
    }
}

impl Drop for Store {
    /// Dropping without `close` is a crash as far as the disk is concerned: nothing is sealed,
    /// and the PUTs still queued are lost (the ones being stored finish). The demoter thread is
    /// only told to stop (after the work it already has).
    fn drop(&mut self) {
        self.shared.queue.stop(false);
        if let Kicker::Thread(tx) = &self.shared.kicker {
            tx.lock().unwrap_or_else(PoisonError::into_inner).take();
        }
    }
}
