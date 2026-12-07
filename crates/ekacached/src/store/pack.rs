//! In-memory pack, index entry and block entry (`ecd-store.md` §In-memory state; reservations
//! and seals: §Put, §Rotate; adopted Q-STORE-16; blocks: B2).

use std::fs::File;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

/// Where a key's current value lives: `off` is the offset of the VALUE in the pack, not of
/// the record. The first three are `u32` as in Go, with Go's wrapping arithmetic where it is
/// built. `time` and `writer` (an index into the store's writer names) are the record's;
/// `writer` 0 is the empty writer of the local store. `recipe` says the record is a recipe
/// (`EKC1`, `len` is the recipe's length) rather than a value record (`EKV1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Loc {
    pub pack: u32,
    pub off: u32,
    pub len: u32,
    pub writer: u32,
    pub time: i64,
    pub recipe: bool,
}

/// Where a block lives: `off` is the offset of its RECORD in the pack; `s` its stored length,
/// `r` its raw length, `flags` bit 0 = zstd.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Bloc {
    pub pack: u32,
    pub off: u32,
    pub s: u32,
    pub r: u32,
    pub flags: u8,
}

/// One pack file the store knows about. Lives in `Inner::packs` and changes only under the
/// store's write lock, except `used`/`touched`, which `get` moves under the read lock.
#[derive(Debug)]
pub(crate) struct Pack {
    /// index into the tier list
    pub tier: usize,
    /// `%06d.pack` in the tier's directory (`s.name(p, "pack")`)
    pub path: Vec<u8>,
    /// An `Arc` so a reader handed out by `get` keeps the descriptor alive after demotion or
    /// eviction (Go relies on the finalizer, `store.go:51-52`).
    pub file: Arc<File>,
    pub size: i64,
    /// bytes of values and recipes the index still points at, plus `s` of the block entries
    /// that point into the pack
    pub live: i64,
    /// Unix ns of the last read served from this pack
    pub used: AtomicI64,
    /// what the file's mtime says, moved at most every touchEvery
    pub touched: AtomicI64,
    /// reservations not published yet (`ecd-store.md` §Put)
    pub outstanding: u32,
    /// the pack has its hint; the demoter takes only sealed packs
    pub sealed: bool,
}

impl Pack {
    pub fn new(tier: usize, path: Vec<u8>, file: File, size: i64, stamp: i64) -> Pack {
        Pack {
            tier,
            path,
            file: Arc::new(file),
            size,
            live: 0,
            used: AtomicI64::new(stamp),
            touched: AtomicI64::new(stamp),
            outstanding: 0,
            sealed: false,
        }
    }

    pub fn used(&self) -> i64 {
        self.used.load(Ordering::SeqCst)
    }

    /// `p.live*2 < p.size`: strictly more than half dead. A 0-byte pack is never stale.
    pub fn stale(&self) -> bool {
        self.live.wrapping_mul(2) < self.size
    }
}
