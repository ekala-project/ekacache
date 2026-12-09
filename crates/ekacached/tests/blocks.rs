//! The block store (`ecd-store.md` §Cutting blocks, §Pack file format, §Hint file format, §Put,
//! §Get, §Integrity, §load, §Old packs, §moveDown; B2, adopted 2026-12-05): values longer than
//! `inlineMax` round-trip through spans of blocks and a recipe, shared blocks are stored once,
//! blocks compress, hints and scans reload them, torn spans keep their complete blocks, lost
//! and evicted blocks make recipes dangle, bad blocks and recipes are dropped and logged (also
//! inside a coalesced read of one PUT's blocks, `implementation/16-performance.md` A1), and
//! packs of the old format are removed.

// helpers outside #[test] fns: a panic is the failure report
#![allow(
    clippy::unwrap_used,
    clippy::many_single_char_names,
    clippy::naive_bytecount
)]

use std::fmt::Write as _;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ekacached::crc32c::crc32c;
use ekacached::log::{LogCapture, Logger};
use ekacached::store::{
    DemoteStep, DemoterMode, SPOOL_MIN, Snapshot, Store, StoreConfig, TestClock, Tier, is_crc_error,
};

fn tier(dir: &Path, budget: i64) -> Tier {
    Tier {
        dir: dir.as_os_str().as_encoded_bytes().to_vec(),
        budget,
    }
}

fn config(dir: &Path, pack_limit: i64) -> (StoreConfig, LogCapture) {
    let (logger, cap) = Logger::capture();
    let mut cfg = StoreConfig::new(vec![tier(dir, 0)]);
    cfg.pack_limit = pack_limit;
    cfg.logger = logger;
    (cfg, cap)
}

fn open(dir: &Path, pack_limit: i64) -> (Store, LogCapture) {
    let (cfg, cap) = config(dir, pack_limit);
    (Store::open(cfg).unwrap(), cap)
}

fn put(s: &Store, key: &[u8], v: &[u8]) {
    put_as(s, key, v, b"");
}

fn put_as(s: &Store, key: &[u8], v: &[u8], writer: &[u8]) {
    let body = s.read_body(v.len() as i64, &mut &v[..]).unwrap();
    s.put_as(key, v.len() as i64, body, writer).unwrap();
}

fn read(s: &Store, key: &[u8]) -> Option<Vec<u8>> {
    let mut r = s.get(key)?;
    let mut b = Vec::new();
    r.read_to_end(&mut b).expect("read value");
    assert_eq!(b.len() as u64, r.len());
    Some(b)
}

/// `n` pseudo-random bytes (incompressible).
fn noise(seed: u64, n: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// `n` bytes of text-like, compressible data.
fn text(n: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(n + 64);
    let mut i = 0u64;
    while v.len() < n {
        v.extend_from_slice(format!("line {i}: /nix/store/abc-gcc/lib/libfoo.so\n").as_bytes());
        i += 1;
    }
    v.truncate(n);
    v
}

fn p(dir: &Path, name: &str) -> PathBuf {
    dir.join(name)
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

/// `live` of every pack is the sum of its index lens and its block entries' `s`
/// (`liveAccounting`), and the block figures match the block index.
fn check_accounting(s: &Store) {
    let snap = s.snapshot();
    for (id, pk) in &snap.packs {
        let lens: i64 = snap
            .index
            .values()
            .filter(|l| l.pack == *id)
            .map(|l| i64::from(l.len))
            .sum();
        let bs: i64 = snap
            .blocks
            .values()
            .filter(|b| b.pack == *id)
            .map(|b| i64::from(b.s))
            .sum();
        assert_eq!(pk.live, lens + bs, "pack {id}");
    }
    let f = s.figures();
    assert_eq!(f.blocks, snap.blocks.len() as i64);
    assert_eq!(
        f.block_bytes,
        snap.blocks.values().map(|b| i64::from(b.s)).sum::<i64>()
    );
    assert_eq!(
        f.block_raw_bytes,
        snap.blocks.values().map(|b| i64::from(b.r)).sum::<i64>()
    );
}

/// Index and block entries outside the active pack.
fn sealed_state(snap: &Snapshot) -> (Vec<(Vec<u8>, ekacached::store::Loc)>, Vec<String>) {
    let idx = snap
        .index
        .iter()
        .filter(|(_, l)| l.pack != snap.active)
        .map(|(k, l)| (k.clone(), *l))
        .collect();
    let bs = snap
        .blocks
        .iter()
        .filter(|(_, b)| b.pack != snap.active)
        .map(|(h, b)| format!("{h:?} {b:?}"))
        .collect();
    (idx, bs)
}

#[test]
fn values_above_inline_max_round_trip_as_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let (s, _cap) = open(dir.path(), 64 << 20);
    let small = noise(1, 2047);
    let edge = noise(2, 2048);
    let big = noise(3, 100_000);
    let spooled = noise(4, SPOOL_MIN as usize + 12_345);
    put(&s, b"k/small", &small);
    put(&s, b"k/edge", &edge);
    put(&s, b"k/big", &big);
    put(&s, b"k/spooled", &spooled);
    assert_eq!(read(&s, b"k/small").unwrap(), small);
    assert_eq!(read(&s, b"k/edge").unwrap(), edge);
    assert_eq!(read(&s, b"k/big").unwrap(), big);
    assert_eq!(read(&s, b"k/spooled").unwrap(), spooled);
    let snap = s.snapshot();
    assert!(!snap.index[&b"k/small".to_vec()].recipe);
    assert_eq!(snap.index[&b"k/small".to_vec()].len, 2047);
    // 2048 bytes: one block, the minimum
    let edge_loc = snap.index[&b"k/edge".to_vec()];
    assert!(edge_loc.recipe);
    assert_eq!(edge_loc.len, 8 + 32);
    let big_loc = snap.index[&b"k/big".to_vec()];
    let n = (big_loc.len - 8) / 32;
    assert!(
        (100_000 / 16_384..=100_000 / 2048).contains(&n),
        "{n} blocks"
    );
    // noise does not compress: every block is raw, 2 KiB ..= 16 KiB
    for b in snap.blocks.values() {
        assert_eq!((b.flags, b.s), (0, b.r));
        assert!(b.r <= 16_384);
    }
    check_accounting(&s);
    assert_eq!(s.stats().keys, 4);
}

#[test]
fn shared_blocks_are_stored_once() {
    let dir = tempfile::tempdir().unwrap();
    let (s, _cap) = open(dir.path(), 64 << 20);
    let a = noise(5, 200_000);
    let mut b = a.clone();
    b.splice(100_000..100_000, *b"/build/other-path");
    put(&s, b"o/a", &a);
    let after_a = s.snapshot().packs[&1].size;
    put(&s, b"o/b", &b);
    let grew = s.snapshot().packs[&1].size - after_a;
    // b's span holds the blocks around the insertion and its recipe
    assert!(grew < 3 * 16_384 + 8 * 1024, "grew {grew}");
    // the same value again: no block at all, only a recipe
    put(&s, b"o/c", &a);
    let snap = s.snapshot();
    let c = snap.index[&b"o/c".to_vec()];
    assert_eq!(
        snap.packs[&1].size - after_a - grew,
        16 + 25 + 3 + i64::from(c.len)
    );
    assert_eq!(read(&s, b"o/a").unwrap(), a);
    assert_eq!(read(&s, b"o/b").unwrap(), b);
    assert_eq!(read(&s, b"o/c").unwrap(), a);
    check_accounting(&s);
    let f = s.figures();
    assert!(f.block_raw_bytes < 200_000 + 3 * 16_384, "{f:?}");
}

#[test]
fn compressible_blocks_are_stored_as_zstd() {
    let dir = tempfile::tempdir().unwrap();
    let (s, _cap) = open(dir.path(), 64 << 20);
    let v = text(50_000);
    let spooled = text(SPOOL_MIN as usize + 1000);
    put(&s, b"o/t", &v);
    put(&s, b"o/spooled", &spooled);
    assert_eq!(read(&s, b"o/t").unwrap(), v);
    assert_eq!(read(&s, b"o/spooled").unwrap(), spooled);
    let snap = s.snapshot();
    assert!(snap.blocks.values().all(|b| b.flags == 1 && b.s < b.r));
    let f = s.figures();
    assert!(f.block_bytes * 4 < f.block_raw_bytes, "{f:?}");
    check_accounting(&s);
}

#[test]
fn hints_list_values_recipes_and_blocks_and_reload() {
    let dir = tempfile::tempdir().unwrap();
    let (s, _cap) = open(dir.path(), 64 << 20);
    put(&s, b"m/1", b"manifest");
    put(&s, b"o/big", &noise(6, 40_000));
    put_as(&s, b"o/ci", &text(30_000), b"ci");
    put(&s, b"m/1", b"newer");
    let before = sealed_state(&{
        let mut snap = s.snapshot();
        snap.active = 0;
        snap
    });
    s.close().unwrap();
    let hint = std::fs::read(p(dir.path(), "000001.hint")).unwrap();
    assert_eq!(&hint[..4], b"EKH2");
    let mut at = 4;
    let mut kinds = Vec::new();
    let mut offs = Vec::new();
    while at < hint.len() {
        let kind = hint[at];
        offs.push(u64::from_le_bytes(hint[at + 1..at + 9].try_into().unwrap()));
        kinds.push(kind);
        at += match kind {
            1 | 2 => {
                let k = u32::from_le_bytes(hint[at + 9..at + 13].try_into().unwrap()) as usize;
                1 + 25 + usize::from(hint[at + 25]) + k
            }
            3 => 50,
            _ => panic!("kind {kind}"),
        };
    }
    assert_eq!(at, hint.len());
    assert!(offs.windows(2).all(|w| w[0] < w[1]), "sorted by offset");
    assert_eq!(kinds.iter().filter(|&&k| k == 1).count(), 1);
    assert_eq!(kinds.iter().filter(|&&k| k == 2).count(), 2);
    assert_eq!(
        kinds.iter().filter(|&&k| k == 3).count(),
        before.1.len(),
        "one entry per block"
    );

    let (s, cap) = open(dir.path(), 64 << 20);
    assert!(cap.lines().is_empty(), "{:?}", cap.strings());
    assert_eq!(sealed_state(&s.snapshot()), before);
    assert_eq!(read(&s, b"o/big").unwrap(), noise(6, 40_000));
    assert_eq!(read(&s, b"o/ci").unwrap(), text(30_000));
    assert_eq!(read(&s, b"m/1").unwrap(), b"newer");
    check_accounting(&s);
    s.close().unwrap();

    // without its hint, the scan finds the same entries and writes the hint again
    std::fs::remove_file(p(dir.path(), "000001.hint")).unwrap();
    let (s, cap) = open(dir.path(), 64 << 20);
    assert!(cap.lines().is_empty(), "{:?}", cap.strings());
    assert_eq!(sealed_state(&s.snapshot()), before);
    assert_eq!(read(&s, b"o/ci").unwrap(), text(30_000));
    assert_eq!(std::fs::read(p(dir.path(), "000001.hint")).unwrap(), hint);
    check_accounting(&s);
}

// a span whose recipe never landed: its complete blocks are indexed, the key is not; a later
// PUT of the same value reuses those blocks
#[test]
fn torn_span_keeps_its_complete_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let v = noise(7, 60_000);
    let recipe_at;
    {
        let (s, _cap) = open(dir.path(), 64 << 20);
        put(&s, b"o/v", &v);
        let snap = s.snapshot();
        let l = snap.index[&b"o/v".to_vec()];
        recipe_at = u64::from(l.off) - 25 - 3;
        s.close().unwrap();
    }
    std::fs::remove_file(p(dir.path(), "000001.hint")).unwrap();
    let path = p(dir.path(), "000001.pack");
    let mut b = std::fs::read(&path).unwrap();
    let len = b.len();
    // the recipe's bytes were never written: zeros
    b[recipe_at as usize..].fill(0);
    std::fs::write(&path, &b).unwrap();
    let (s, cap) = open(dir.path(), 64 << 20);
    assert_eq!(cap.strings(), ["pack 000001: skipped 1 torn records"]);
    assert!(read(&s, b"o/v").is_none());
    let snap = s.snapshot();
    assert_eq!(
        snap.packs[&1].size, len as i64,
        "stepped over, not truncated"
    );
    let nblocks = snap.blocks.len();
    assert!(nblocks > 3);
    check_accounting(&s);
    put(&s, b"o/v", &v);
    let snap = s.snapshot();
    assert_eq!(snap.blocks.len(), nblocks, "blocks reused");
    assert!(snap.packs[&snap.active].size < 1000);
    assert_eq!(read(&s, b"o/v").unwrap(), v);
}

// a span cut short by the end of the file is a torn tail: truncated at the span's start
#[test]
fn torn_tail_inside_a_span_is_truncated() {
    let dir = tempfile::tempdir().unwrap();
    {
        let (s, _cap) = open(dir.path(), 64 << 20);
        put(&s, b"m/1", b"small");
        put(&s, b"o/v", &noise(8, 30_000));
        s.close().unwrap();
    }
    std::fs::remove_file(p(dir.path(), "000001.hint")).unwrap();
    let path = p(dir.path(), "000001.pack");
    let b = std::fs::read(&path).unwrap();
    std::fs::write(&path, &b[..b.len() - 10]).unwrap();
    let (s, cap) = open(dir.path(), 64 << 20);
    assert_eq!(
        cap.strings(),
        [format!(
            "pack 000001: truncating torn tail at 33 (was {})",
            b.len() - 10
        )]
    );
    assert_eq!(read(&s, b"m/1").unwrap(), b"small");
    assert!(read(&s, b"o/v").is_none());
    assert!(s.snapshot().blocks.is_empty());
}

// a recipe whose block's pack was lost dangles: GET and HAS miss, the key is unindexed
#[test]
fn a_lost_block_makes_its_recipe_dangle() {
    let dir = tempfile::tempdir().unwrap();
    let a = noise(9, 50_000);
    let mut b = a.clone();
    b.extend_from_slice(&noise(10, 20_000));
    {
        // a small pack limit: one pack per PUT
        let (s, _cap) = open(dir.path(), 1000);
        put(&s, b"o/a", &a);
        put(&s, b"o/b", &b);
        let snap = s.snapshot();
        assert_eq!(snap.index[&b"o/b".to_vec()].pack, 2);
        assert!(snap.blocks.values().any(|x| x.pack == 1));
        s.close().unwrap();
    }
    std::fs::remove_file(p(dir.path(), "000001.pack")).unwrap();
    std::fs::remove_file(p(dir.path(), "000001.hint")).unwrap();
    let (s, _cap) = open(dir.path(), 1000);
    assert_eq!(s.stats().keys, 1);
    // read-ahead's contains looks the blocks up too
    assert!(!s.contains(b"o/b"));
    assert_eq!(s.dangling(), 1);
    assert_eq!(s.stats().keys, 0, "unindexed");
    assert!(read(&s, b"o/b").is_none());
    assert_eq!(s.dangling(), 1, "the key is gone: a plain miss");
    assert_eq!(s.figures().dangling, 1);
    check_accounting(&s);
}

// eviction drops the evicted pack's block entries; recipes elsewhere that name them dangle
#[test]
fn eviction_drops_block_entries() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(TestClock::fixed(1_000_000_000));
    let (logger, cap) = Logger::capture();
    let mut cfg = StoreConfig::new(vec![tier(dir.path(), 60_000)]);
    cfg.pack_limit = 1000;
    cfg.logger = logger;
    cfg.clock = clock.clone();
    cfg.demoter = DemoterMode::Manual;
    let s = Store::open(cfg).unwrap();
    let a = noise(11, 50_000);
    let mut b = a.clone();
    b.extend_from_slice(&noise(12, 20_000));
    put(&s, b"o/a", &a);
    clock.set(2_000_000_000);
    put(&s, b"o/b", &b);
    clock.set(3_000_000_000);
    put(&s, b"m/c", b"rotates");
    assert!(matches!(s.demote_step(), DemoteStep::Evicted(1)));
    assert!(
        cap.strings()
            .iter()
            .any(|l| l.starts_with("evicted pack 000001")),
        "{:?}",
        cap.strings()
    );
    let snap = s.snapshot();
    assert!(snap.blocks.values().all(|x| x.pack != 1));
    assert!(snap.index.contains_key(b"o/b".as_slice()));
    check_accounting(&s);
    assert!(read(&s, b"o/a").is_none());
    assert!(read(&s, b"o/b").is_none());
    assert_eq!(s.dangling(), 1);
}

// a bad block fails the read, drops the block entry and is logged; the key stays until its
// next GET finds the block missing
#[test]
fn a_bad_block_is_dropped_and_logged() {
    let dir = tempfile::tempdir().unwrap();
    let v = noise(13, 40_000);
    let (hash, off) = {
        let (s, _cap) = open(dir.path(), 64 << 20);
        put(&s, b"o/v", &v);
        let snap = s.snapshot();
        let (h, b) = snap.blocks.iter().min_by_key(|(_, b)| b.off).unwrap();
        let r = (*h, u64::from(b.off));
        s.close().unwrap();
        r
    };
    let path = p(dir.path(), "000001.pack");
    let mut b = std::fs::read(&path).unwrap();
    b[off as usize + 49 + 100] ^= 1;
    std::fs::write(&path, &b).unwrap();
    let (s, cap) = open(dir.path(), 64 << 20);
    let mut r = s.get(b"o/v").unwrap();
    assert_eq!(r.len(), 40_000);
    let mut out = Vec::new();
    let e = r.read_to_end(&mut out).unwrap_err();
    assert!(is_crc_error(&e), "{e}");
    let hex: String = hash.iter().fold(String::new(), |mut h, x| {
        let _ = write!(h, "{x:02x}");
        h
    });
    assert_eq!(
        cap.strings(),
        [format!("crc o/v: block {hex} mismatch in pack 000001")]
    );
    assert_eq!(s.crc_errors(), 1);
    let snap = s.snapshot();
    assert!(!snap.blocks.contains_key(&hash));
    assert!(snap.index.contains_key(b"o/v".as_slice()));
    check_accounting(&s);
    assert!(s.get(b"o/v").is_none());
    assert_eq!(s.dangling(), 1);
    assert_eq!(s.stats().keys, 0);
}

/// Block `i` of `key`'s value in the store's pack 1, which one PUT wrote: its hash, record
/// offset, and the value bytes before it (a span's records are in value order).
fn nth_block(s: &Store, i: usize) -> ([u8; 32], u64, usize) {
    let snap = s.snapshot();
    let mut bs: Vec<_> = snap.blocks.iter().filter(|(_, b)| b.pack == 1).collect();
    bs.sort_by_key(|(_, b)| b.off);
    let before = bs[..i].iter().map(|(_, b)| b.r as usize).sum();
    (*bs[i].0, u64::from(bs[i].1.off), before)
}

fn hex(h: &[u8]) -> String {
    h.iter().fold(String::new(), |mut s, x| {
        let _ = write!(s, "{x:02x}");
        s
    })
}

// the blocks of one PUT are read together (implementation/16-performance.md A1), but a bad
// block among them fails the read at that block, after the bytes before it, and is the one
// dropped and logged (§Integrity)
#[test]
fn a_bad_block_inside_a_coalesced_read_is_the_one_that_fails() {
    let dir = tempfile::tempdir().unwrap();
    let v = noise(15, 150_000);
    let (hash, off, before) = {
        let (s, _cap) = open(dir.path(), 64 << 20);
        put(&s, b"o/v", &v);
        let x = nth_block(&s, 6);
        s.close().unwrap();
        x
    };
    let path = p(dir.path(), "000001.pack");
    let mut b = std::fs::read(&path).unwrap();
    b[off as usize + 49 + 5] ^= 1;
    std::fs::write(&path, &b).unwrap();
    let (s, cap) = open(dir.path(), 64 << 20);
    let mut r = s.get(b"o/v").unwrap();
    let mut out = Vec::new();
    let e = r.read_to_end(&mut out).unwrap_err();
    assert!(is_crc_error(&e), "{e}");
    assert_eq!(out, v[..before]);
    assert_eq!(
        cap.strings(),
        [format!(
            "crc o/v: block {} mismatch in pack 000001",
            hex(&hash)
        )]
    );
    assert_eq!(s.crc_errors(), 1);
    assert!(!s.snapshot().blocks.contains_key(&hash));
    check_accounting(&s);
}

// a pack that ends inside a coalesced read: the blocks before the end are delivered, and the
// first block past it fails as a block too short for its record does
#[test]
fn a_pack_cut_short_inside_a_coalesced_read_fails_at_the_first_block_past_its_end() {
    let dir = tempfile::tempdir().unwrap();
    // one pack per PUT: o/b's recipe, in pack 2, names o/a's blocks in pack 1
    let (s, cap) = open(dir.path(), 1000);
    let a = noise(16, 150_000);
    let mut b = a.clone();
    b.extend_from_slice(&noise(17, 20_000));
    put(&s, b"o/a", &a);
    put(&s, b"o/b", &b);
    assert_eq!(s.snapshot().index[&b"o/b".to_vec()].pack, 2);
    let (hash, off, before) = nth_block(&s, 9);
    std::fs::OpenOptions::new()
        .write(true)
        .open(p(dir.path(), "000001.pack"))
        .unwrap()
        .set_len(off + 49 + 100)
        .unwrap();
    let mut r = s.get(b"o/b").unwrap();
    let mut out = Vec::new();
    let e = r.read_to_end(&mut out).unwrap_err();
    assert!(is_crc_error(&e), "{e}");
    assert_eq!(out, b[..before]);
    assert_eq!(
        cap.strings(),
        [format!(
            "crc o/b: block {} mismatch in pack 000001",
            hex(&hash)
        )]
    );
    assert_eq!(s.crc_errors(), 1);
}

// a bad recipe is a miss: the entry goes, counted and logged
#[test]
fn a_bad_recipe_is_a_miss() {
    let dir = tempfile::tempdir().unwrap();
    let off = {
        let (s, _cap) = open(dir.path(), 64 << 20);
        put(&s, b"o/v", &noise(14, 40_000));
        let off = s.snapshot().index[&b"o/v".to_vec()].off;
        s.close().unwrap();
        off
    };
    let path = p(dir.path(), "000001.pack");
    let mut b = std::fs::read(&path).unwrap();
    b[off as usize + 20] ^= 1;
    std::fs::write(&path, &b).unwrap();
    let (s, cap) = open(dir.path(), 64 << 20);
    assert!(s.get(b"o/v").is_none());
    assert_eq!(cap.strings(), ["crc o/v: mismatch in pack 000001"]);
    assert_eq!((s.crc_errors(), s.dangling(), s.stats().keys), (1, 0, 0));
}

/// A record of the 2026-12-01 format.
fn old_record(key: &[u8], val: &[u8]) -> Vec<u8> {
    let mut r = b"EKR1\0\0\0\0".to_vec();
    r.extend_from_slice(&(key.len() as u32).to_le_bytes());
    r.extend_from_slice(&(val.len() as u32).to_le_bytes());
    r.extend_from_slice(&0i64.to_le_bytes());
    r.push(0);
    r.extend_from_slice(key);
    r.extend_from_slice(val);
    let crc = crc32c(&r[8..]);
    r[4..8].copy_from_slice(&crc.to_le_bytes());
    r
}

#[test]
fn packs_of_the_old_format_are_removed() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(p(dir.path(), "000004.pack"), old_record(b"k", b"v")).unwrap();
    std::fs::write(p(dir.path(), "000004.hint"), b"anything").unwrap();
    let mut dead = old_record(b"k", b"v");
    dead[..4].copy_from_slice(b"EKRD");
    std::fs::write(p(dir.path(), "000007.pack"), dead).unwrap();
    let (s, cap) = open(dir.path(), 64 << 20);
    assert_eq!(
        cap.strings(),
        [
            "pack 000004: old format, removed",
            "pack 000007: old format, removed"
        ]
    );
    assert_eq!(names(dir.path()), ["000008.pack"]);
    assert_eq!(s.stats().keys, 0);
    assert_eq!(s.snapshot().active, 8, "their ids still count");
}

// a hint without the EKH2 magic is as if it did not exist: the pack is scanned and the hint
// written again
#[test]
fn a_hint_without_its_magic_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    {
        let (s, _cap) = open(dir.path(), 64 << 20);
        put(&s, b"m/1", b"value");
        s.close().unwrap();
    }
    let good = std::fs::read(p(dir.path(), "000001.hint")).unwrap();
    // a hint of the 2026-12-01 format: the same entry with no magic and no kind byte
    std::fs::write(p(dir.path(), "000001.hint"), &good[5..]).unwrap();
    let (s, cap) = open(dir.path(), 64 << 20);
    assert!(cap.lines().is_empty(), "{:?}", cap.strings());
    assert_eq!(read(&s, b"m/1").unwrap(), b"value");
    assert_eq!(std::fs::read(p(dir.path(), "000001.hint")).unwrap(), good);
}

// a block held only in a slower tier is written again by the next PUT that names it, and the
// new copy is the one indexed
#[test]
fn blocks_in_a_slower_tier_are_copied_again() {
    let (hot, cold) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (logger, _cap) = Logger::capture();
    let mut cfg = StoreConfig::new(vec![tier(hot.path(), 30_000), tier(cold.path(), 0)]);
    cfg.pack_limit = 1000;
    cfg.logger = logger;
    cfg.demoter = DemoterMode::Manual;
    let s = Store::open(cfg).unwrap();
    let v = noise(15, 40_000);
    put(&s, b"o/a", &v);
    put(&s, b"m/x", b"rotates");
    match s.demote_step() {
        DemoteStep::Copied(prep) => s.demote_commit(prep),
        _ => panic!("pack 1 not demoted"),
    }
    let snap = s.snapshot();
    assert_eq!(snap.packs[&1].tier, 1);
    let n = snap.blocks.len();
    put(&s, b"o/b", &v);
    let snap = s.snapshot();
    let pb = snap.index[&b"o/b".to_vec()].pack;
    assert_eq!(snap.blocks.len(), n);
    assert!(
        snap.blocks.values().all(|b| b.pack == pb),
        "{:?}",
        snap.blocks
    );
    assert!(snap.packs[&pb].size > 40_000);
    assert_eq!(read(&s, b"o/a").unwrap(), v);
    assert_eq!(read(&s, b"o/b").unwrap(), v);
    check_accounting(&s);
}

/// The framed bytes of `key` as a version-0/1 GET or the network would send them.
fn framed(s: &Store, key: &[u8]) -> std::io::Result<Vec<u8>> {
    let v = s.get(key).unwrap();
    let f = ekacached::framing::frame_value(v, || s.create_spool())?;
    let mut out = vec![0u8; usize::try_from(f.len()).unwrap()];
    let mut at = 0;
    while at < out.len() {
        let n = f.read_at(&mut out[at..], at as u64).unwrap();
        assert!(n > 0);
        at += n;
    }
    Ok(out)
}

/// The zstd frames after a framed value's 4-byte header.
fn frames(wire: &[u8]) -> usize {
    let mut rest = &wire[4..];
    let mut n = 0;
    while !rest.is_empty() {
        let len = zstd::zstd_safe::find_frame_compressed_size(rest).unwrap();
        assert!(matches!(
            zstd::zstd_safe::get_frame_content_size(&rest[..len]),
            Ok(Some(_))
        ));
        rest = &rest[len..];
        n += 1;
    }
    n
}

// ecd-protocol.md §GET, ecd-remote.md §Bodies: a recipe is framed as its stored blocks, a
// compressed block as its own frame and a raw one in a raw-block frame
#[test]
fn a_recipe_is_framed_as_its_stored_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let (s, _cap) = open(dir.path(), 64 << 20);
    let mut v = text(30_000);
    v.extend(noise(21, 30_000));
    v.extend(text(10_000));
    let mut big = noise(22, SPOOL_MIN as usize / 2);
    big.extend(text(SPOOL_MIN as usize));
    put(&s, b"o/mixed", &v);
    put(&s, b"o/big", &big);
    let snap = s.snapshot();
    assert!(snap.blocks.values().any(|b| b.flags == 0));
    assert!(snap.blocks.values().any(|b| b.flags == 1));
    for (key, want) in [(&b"o/mixed"[..], &v), (b"o/big", &big)] {
        let wire = framed(&s, key).unwrap();
        assert_eq!(wire[..4], (want.len() as u32).to_le_bytes());
        assert!(frames(&wire) > 2, "{}", frames(&wire));
        assert_eq!(ekacache_core::frame::decode(&wire).as_ref(), Some(want));
    }
    assert_eq!(s.crc_errors(), 0);
}

/// Open a store holding `o/t` (compressible), break its first block record with `damage` (given
/// the pack bytes, the record's offset and its `s`), and reopen it.
fn with_damaged_block(
    dir: &Path,
    damage: impl FnOnce(&mut Vec<u8>, usize, usize),
) -> (Store, LogCapture, ekacached::store::Hash) {
    let v = text(40_000);
    let (hash, off) = {
        let (s, _cap) = open(dir, 64 << 20);
        put(&s, b"o/t", &v);
        let snap = s.snapshot();
        let (h, b) = snap.blocks.iter().min_by_key(|(_, b)| b.off).unwrap();
        assert_eq!(b.flags, 1);
        let r = (*h, b.off as usize);
        s.close().unwrap();
        r
    };
    let path = p(dir, "000001.pack");
    let mut b = std::fs::read(&path).unwrap();
    let s_len = u32::from_le_bytes(b[off + 8..off + 12].try_into().unwrap()) as usize;
    damage(&mut b, off, s_len);
    std::fs::write(&path, &b).unwrap();
    let (s, cap) = open(dir, 64 << 20);
    (s, cap, hash)
}

// ecd-store.md §Integrity (adopted 2026-12-08): framing checks a block record's CRC but does
// not decode its frame, which was checked when it was written; a raw read still decodes it and
// finds it bad
#[test]
fn framing_does_not_decode_stored_frames() {
    let dir = tempfile::tempdir().unwrap();
    // break the zstd magic, then make the record's CRC match again
    let (s, cap, hash) = with_damaged_block(dir.path(), |b, off, s_len| {
        b[off + 49] ^= 0xff;
        let crc = crc32c(&b[off + 8..off + 49 + s_len]);
        b[off + 4..off + 8].copy_from_slice(&crc.to_le_bytes());
    });
    let wire = framed(&s, b"o/t").unwrap();
    assert_eq!(ekacache_core::frame::decode(&wire), None);
    assert_eq!(s.crc_errors(), 0);
    assert!(cap.strings().is_empty());
    let mut out = Vec::new();
    let e = s.get(b"o/t").unwrap().read_to_end(&mut out).unwrap_err();
    assert!(is_crc_error(&e), "{e}");
    assert_eq!(
        cap.strings(),
        [format!(
            "crc o/t: block {} mismatch in pack 000001",
            hex(&hash)
        )]
    );
    assert_eq!(s.crc_errors(), 1);
}

// §Integrity: a block record whose CRC does not hold fails framing before anything is sent
#[test]
fn framing_checks_each_block_crc() {
    let dir = tempfile::tempdir().unwrap();
    let (s, cap, hash) = with_damaged_block(dir.path(), |b, off, s_len| {
        b[off + 49 + s_len / 2] ^= 1;
    });
    let e = framed(&s, b"o/t").unwrap_err();
    assert!(is_crc_error(&e), "{e}");
    assert_eq!(
        cap.strings(),
        [format!(
            "crc o/t: block {} mismatch in pack 000001",
            hex(&hash)
        )]
    );
    assert_eq!(s.crc_errors(), 1);
    assert!(!s.snapshot().blocks.contains_key(&hash));
}
