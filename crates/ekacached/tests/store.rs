//! Store behaviour beyond the ported Go tests (`ecd-store.md`; implementation/04 §Tests): the
//! adopted changes (Q-STORE-1 sorted hints, Q-STORE-2 empty packs, Q-STORE-5 kick at start,
//! Q-STORE-7 copy path, Q-STORE-3 and Q-STORE-9 pack names), the loader quirks (Q-STORE-4,
//! duplicate ids), recency, put
//! validation and error texts, and the manual demoter the Quint replay drives.

// helpers outside #[test] fns: a panic is the failure report
#![allow(clippy::unwrap_used)]

use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ekacached::crc32c::crc32c;
use ekacached::log::{LogCapture, Logger};
use ekacached::store::{
    Body, DemoteStep, DemoterMode, HINT_HEADER, MAX_VALUE, Store, StoreConfig, TestClock, Tier,
    validate_put,
};

fn tier(dir: &Path, budget: i64) -> Tier {
    Tier {
        dir: dir.as_os_str().as_encoded_bytes().to_vec(),
        budget,
    }
}

fn config(tiers: Vec<Tier>, pack_limit: i64) -> (StoreConfig, LogCapture) {
    let (logger, cap) = Logger::capture();
    let mut cfg = StoreConfig::new(tiers);
    cfg.pack_limit = pack_limit;
    cfg.logger = logger;
    (cfg, cap)
}

fn putb(s: &Store, key: &[u8], v: &[u8]) {
    s.put_reader(key, v.len() as i64, &mut &v[..]).expect("put");
}

fn read(s: &Store, key: &[u8]) -> Option<Vec<u8>> {
    let mut r = s.get(key)?;
    let mut b = Vec::new();
    r.read_to_end(&mut b).expect("read value");
    Some(b)
}

/// A record with no writer, written at time 0, with its CRC.
fn record(key: &[u8], val: &[u8]) -> Vec<u8> {
    let mut r = Vec::new();
    r.extend_from_slice(b"EKV1\0\0\0\0");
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

/// A kind-1 (value record) hint entry with no writer, written at time 0.
fn hint_entry(key: &[u8], vlen: u32, off: u64) -> Vec<u8> {
    let mut r = vec![1u8];
    r.extend_from_slice(&off.to_le_bytes());
    r.extend_from_slice(&(key.len() as u32).to_le_bytes());
    r.extend_from_slice(&vlen.to_le_bytes());
    r.extend_from_slice(&0i64.to_le_bytes());
    r.push(0);
    r.extend_from_slice(key);
    r
}

/// A hint file: `EKH2`, then the entries.
fn hint_file(entries: &[Vec<u8>]) -> Vec<u8> {
    [b"EKH2".to_vec(), entries.concat()].concat()
}

/// `(record offset, key, vlen)` of every entry of a hint file (value entries with no writer).
fn parse_hint(b: &[u8]) -> Vec<(u64, Vec<u8>, u32)> {
    assert_eq!(&b[..4], b"EKH2", "hint magic");
    let mut out = Vec::new();
    let mut at = 4;
    while at + 1 + HINT_HEADER <= b.len() {
        assert_eq!(b[at], 1, "kind");
        at += 1;
        let off = u64::from_le_bytes(b[at..at + 8].try_into().unwrap());
        let klen = u32::from_le_bytes(b[at + 8..at + 12].try_into().unwrap()) as usize;
        let vlen = u32::from_le_bytes(b[at + 12..at + 16].try_into().unwrap());
        assert_eq!(b[at + 24], 0, "writer");
        out.push((
            off,
            b[at + HINT_HEADER..at + HINT_HEADER + klen].to_vec(),
            vlen,
        ));
        at += HINT_HEADER + klen;
    }
    assert_eq!(at, b.len(), "hint ends mid-entry");
    out
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

fn p(dir: &Path, name: &str) -> PathBuf {
    dir.join(name)
}

// adopted Q-STORE-1: a hint lists its entries by record offset, whatever the index order; only
// the newest record of a key is listed
#[test]
fn seal_writes_hint_sorted_by_offset() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, _cap) = config(vec![tier(dir.path(), 0)], 1 << 20);
    let s = Store::open(cfg).unwrap();
    for i in 0..300u32 {
        putb(
            &s,
            format!("k/{}", i * 7919 % 300).as_bytes(),
            &i.to_le_bytes(),
        );
    }
    for i in (0..300u32).step_by(3) {
        putb(&s, format!("k/{i}").as_bytes(), b"again");
    }
    s.close().unwrap();
    let pack = std::fs::read(p(dir.path(), "000001.pack")).unwrap();
    let hint = parse_hint(&std::fs::read(p(dir.path(), "000001.hint")).unwrap());
    assert_eq!(hint.len(), 300);
    assert!(
        hint.windows(2).all(|w| w[0].0 < w[1].0),
        "hint not sorted by offset"
    );
    for (off, key, vlen) in &hint {
        let off = *off as usize;
        assert_eq!(&pack[off..off + 4], b"EKV1");
        assert_eq!(&pack[off + 8..off + 12], &(key.len() as u32).to_le_bytes());
        assert_eq!(&pack[off + 12..off + 16], &vlen.to_le_bytes());
        assert_eq!(&pack[off + 25..off + 25 + key.len()], &key[..]);
    }
    assert!(
        !p(dir.path(), "000001.hint.tmp").exists(),
        "temp hint left behind"
    );
}

// Go writes hints in map order: any order loads the same
#[test]
fn loads_unsorted_hint() {
    let dir = tempfile::tempdir().unwrap();
    let recs = [
        (&b"a"[..], &b"one"[..]),
        (b"bb", b"two"),
        (b"a", b"three"),
        (b"c", b""),
    ];
    let mut pack = Vec::new();
    let mut offs = Vec::new();
    for (k, v) in recs {
        offs.push(pack.len() as u64);
        pack.extend_from_slice(&record(k, v));
    }
    std::fs::write(p(dir.path(), "000001.pack"), &pack).unwrap();
    // newest record of each key, in a scrambled order
    let hint = hint_file(&[
        hint_entry(b"c", 0, offs[3]),
        hint_entry(b"a", 5, offs[2]),
        hint_entry(b"bb", 3, offs[1]),
    ]);
    std::fs::write(p(dir.path(), "000001.hint"), &hint).unwrap();
    let (cfg, _cap) = config(vec![tier(dir.path(), 0)], 1 << 20);
    let s = Store::open(cfg).unwrap();
    assert_eq!(read(&s, b"a").as_deref(), Some(&b"three"[..]));
    assert_eq!(read(&s, b"bb").as_deref(), Some(&b"two"[..]));
    assert_eq!(read(&s, b"c").as_deref(), Some(&b""[..]));
    let snap = s.snapshot();
    assert_eq!(
        (snap.packs[&1].size, snap.packs[&1].live),
        (pack.len() as i64, 8)
    );
    assert_eq!(snap.active, 2);
    // a hinted pack is not rewritten
    assert_eq!(std::fs::read(p(dir.path(), "000001.hint")).unwrap(), hint);
}

// a hint that ends mid-entry loads the entries before the cut (Q-STORE-15)
#[test]
fn short_hint_stops_silently() {
    let dir = tempfile::tempdir().unwrap();
    let mut pack = record(b"x", b"1");
    pack.extend_from_slice(&record(b"y", b"2"));
    std::fs::write(p(dir.path(), "000003.pack"), &pack).unwrap();
    let hint = hint_file(&[
        hint_entry(b"x", 1, 0),
        hint_entry(b"y", 1, 10)[..=HINT_HEADER].to_vec(),
    ]);
    std::fs::write(p(dir.path(), "000003.hint"), &hint).unwrap();
    let (cfg, cap) = config(vec![tier(dir.path(), 0)], 1 << 20);
    let s = Store::open(cfg).unwrap();
    assert_eq!(read(&s, b"x").as_deref(), Some(&b"1"[..]));
    assert!(read(&s, b"y").is_none());
    assert!(cap.lines().is_empty(), "{:?}", cap.strings());
    assert_eq!(s.snapshot().active, 4);
}

// adopted Q-STORE-2: packs with no bytes are removed at open, with their hints, in any tier;
// their ids still count for the next one. An empty active pack is deleted at close
#[test]
fn empty_packs_are_dropped() {
    let (hot, cold) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(p(hot.path(), "000001.pack"), b"").unwrap(); // unsealed, empty
    std::fs::write(p(hot.path(), "000002.pack"), record(b"k", b"v")).unwrap();
    std::fs::write(p(cold.path(), "000007.pack"), b"").unwrap(); // sealed, empty
    std::fs::write(p(cold.path(), "000007.hint"), b"").unwrap();
    let (cfg, cap) = config(vec![tier(hot.path(), 0), tier(cold.path(), 0)], 1 << 20);
    let s = Store::open(cfg).unwrap();
    assert_eq!(
        cap.strings(),
        ["removed empty pack 000001", "removed empty pack 000007"]
    );
    assert_eq!(
        names(hot.path()),
        ["000002.hint", "000002.pack", "000008.pack"]
    );
    assert!(names(cold.path()).is_empty());
    let snap = s.snapshot();
    assert_eq!(snap.active, 8);
    assert_eq!(snap.packs.keys().copied().collect::<Vec<_>>(), [2, 8]);
    assert_eq!(s.stats().to_string(), "keys=1 packs=2 bytes=27 live=1");
    s.close().unwrap();
    // the active pack never got a byte: it is deleted, not sealed
    assert_eq!(names(hot.path()), ["000002.hint", "000002.pack"]);
    // so the next start reuses its id (behaviors/ecd-store.md Q-STORE-2 says ids are never
    // reused; rule 1 leaves no trace of the deleted id to count)
    let (cfg, cap) = config(vec![tier(hot.path(), 0), tier(cold.path(), 0)], 1 << 20);
    let s = Store::open(cfg).unwrap();
    assert!(cap.lines().is_empty());
    assert_eq!(s.snapshot().active, 3);
}

// adopted Q-STORE-5: a store over budget at start is trimmed without waiting for a Put
#[test]
fn over_budget_at_start_is_trimmed() {
    let dir = tempfile::tempdir().unwrap();
    for id in 1..=3u32 {
        std::fs::write(
            p(dir.path(), &format!("{id:06}.pack")),
            record(format!("k{id}").as_bytes(), &[0u8; 100]),
        )
        .unwrap();
    }
    // 127-byte packs: 381 bytes, one eviction brings the tier under 300
    let (cfg, cap) = config(vec![tier(dir.path(), 300)], 1 << 20);
    let s = Store::open(cfg).unwrap();
    s.wait();
    let snap = s.snapshot();
    assert_eq!(snap.packs.keys().copied().collect::<Vec<_>>(), [2, 3, 4]);
    assert_eq!(cap.strings(), ["evicted pack 000001 (0 MiB, 0 MiB live)"]);
    assert!(read(&s, b"k1").is_none() && read(&s, b"k2").is_some());
}

// two tiers holding the same id (a demotion interrupted between link and cleanup): the fast
// tier's copy wins, the slow tier's pack and its hint are deleted
#[test]
fn duplicate_id_in_slower_tier_is_deleted() {
    let (hot, cold) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let pack = record(b"k", b"v");
    std::fs::write(p(hot.path(), "000004.pack"), &pack).unwrap();
    std::fs::write(
        p(hot.path(), "000004.hint"),
        hint_file(&[hint_entry(b"k", 1, 0)]),
    )
    .unwrap();
    std::fs::write(p(cold.path(), "000004.pack"), &pack).unwrap();
    std::fs::write(
        p(cold.path(), "000004.hint"),
        hint_file(&[hint_entry(b"k", 1, 0)]),
    )
    .unwrap();
    let (cfg, _cap) = config(vec![tier(hot.path(), 0), tier(cold.path(), 0)], 1 << 20);
    let s = Store::open(cfg).unwrap();
    assert!(names(cold.path()).is_empty());
    assert_eq!(s.snapshot().packs[&4].tier, 0);
    assert_eq!(read(&s, b"k").as_deref(), Some(&b"v"[..]));
}

// adopted Q-STORE-4 (2026-12-31): a pack that cannot be opened is logged and skipped, and its
// id still counts, so the new active pack does not collide with it
#[test]
fn a_pack_that_fails_to_open_counts_for_the_next_id() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(p(dir.path(), "000009.pack")).unwrap();
    let (cfg, cap) = config(vec![tier(dir.path(), 0)], 1 << 20);
    let s = Store::open(cfg).unwrap();
    let path = |n: &str| p(dir.path(), n).display().to_string();
    assert_eq!(
        cap.strings(),
        [format!(
            "pack 000009: open {}: is a directory (skipped)",
            path("000009.pack")
        )]
    );
    let snap = s.snapshot();
    assert_eq!(snap.active, 10);
    assert_eq!(snap.packs.keys().copied().collect::<Vec<_>>(), [10]);
    putb(&s, b"k", b"v");
    assert_eq!(read(&s, b"k").as_deref(), Some(&b"v"[..]));
}

// adopted Q-STORE-4 (2026-12-31): an unsealed pack whose seal fails at load is taken out again:
// not in `packs` or the tier total, its keys not indexed, and the older entries its records had
// replaced are back. Its id counts, and its file is left as it was.
#[test]
fn a_pack_whose_load_fails_late_is_unregistered() {
    let dir = tempfile::tempdir().unwrap();
    let old = [record(b"k", b"old"), record(b"only2", b"2")].concat();
    std::fs::write(p(dir.path(), "000002.pack"), &old).unwrap();
    std::fs::write(
        p(dir.path(), "000002.hint"),
        hint_file(&[
            hint_entry(b"k", 3, 0),
            hint_entry(b"only2", 1, record(b"k", b"old").len() as u64),
        ]),
    )
    .unwrap();
    let new = [record(b"k", b"new"), record(b"only3", b"3")].concat();
    std::fs::write(p(dir.path(), "000003.pack"), &new).unwrap();
    // the seal's temp file cannot be created
    std::fs::create_dir(p(dir.path(), "000003.hint.tmp")).unwrap();
    let (cfg, cap) = config(vec![tier(dir.path(), 0)], 1 << 20);
    let s = Store::open(cfg).unwrap();
    let lines = cap.strings();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].starts_with("pack 000003: ")
            && lines[0].contains("000003.hint.tmp")
            && lines[0].ends_with(" (skipped)"),
        "{lines:?}"
    );
    assert_eq!(read(&s, b"k").as_deref(), Some(&b"old"[..]));
    assert_eq!(read(&s, b"only2").as_deref(), Some(&b"2"[..]));
    assert!(read(&s, b"only3").is_none());
    let snap = s.snapshot();
    assert_eq!(snap.packs.keys().copied().collect::<Vec<_>>(), [2, 4]);
    assert_eq!(snap.active, 4);
    assert_eq!(snap.totals, [old.len() as i64]);
    assert_eq!(snap.packs[&2].live, 4);
    assert_eq!(s.stats().keys, 2);
    assert_eq!(std::fs::read(p(dir.path(), "000003.pack")).unwrap(), new);
}

// adopted Q-STORE-3 (2026-12-31): a pack id of seven digits is loaded, counted and read, and the
// next pack follows it
#[test]
fn pack_ids_above_999_999_are_loaded() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(p(dir.path(), "1000000.pack"), record(b"seven", b"1")).unwrap();
    let (cfg, cap) = config(vec![tier(dir.path(), 0)], 1 << 20);
    let s = Store::open(cfg).unwrap();
    assert!(cap.lines().is_empty());
    assert_eq!(read(&s, b"seven").as_deref(), Some(&b"1"[..]));
    let snap = s.snapshot();
    assert_eq!(snap.active, 1_000_001);
    assert!(snap.packs[&1_000_000].sealed);
    putb(&s, b"eight", b"2");
    s.close().unwrap();
    assert_eq!(
        names(dir.path()),
        [
            "1000000.hint",
            "1000000.pack",
            "1000001.hint",
            "1000001.pack"
        ]
    );
    // and again from the hints
    let (cfg, _cap) = config(vec![tier(dir.path(), 0)], 1 << 20);
    let s = Store::open(cfg).unwrap();
    assert_eq!(read(&s, b"seven").as_deref(), Some(&b"1"[..]));
    assert_eq!(read(&s, b"eight").as_deref(), Some(&b"2"[..]));
    assert_eq!(s.snapshot().active, 1_000_002);
}

// adopted Q-STORE-9 (2026-12-31): a name that is not exactly `%06d.pack` of an id is a foreign
// file: it is not loaded, not deleted, does not count for the next id, and the live pack's hint
// stays
#[test]
fn foreign_pack_names_are_ignored() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(p(dir.path(), "000005.pack"), record(b"k", b"v")).unwrap();
    std::fs::write(
        p(dir.path(), "000005.hint"),
        hint_file(&[hint_entry(b"k", 1, 0)]),
    )
    .unwrap();
    let foreign = [
        "5.pack",
        " 00005.pack",
        "0000005.pack",
        "000005.pack.pack",
        "0000099.pack",
        "4294967296.pack",
    ];
    for f in foreign {
        std::fs::write(p(dir.path(), f), record(b"stray", b"x")).unwrap();
    }
    let (cfg, cap) = config(vec![tier(dir.path(), 0)], 1 << 20);
    let s = Store::open(cfg).unwrap();
    assert!(cap.lines().is_empty());
    assert_eq!(read(&s, b"k").as_deref(), Some(&b"v"[..]));
    assert!(read(&s, b"stray").is_none());
    assert_eq!(s.snapshot().active, 6);
    s.close().unwrap();
    let mut want: Vec<String> = foreign.iter().map(|f| (*f).to_owned()).collect();
    want.extend(["000005.hint".into(), "000005.pack".into()]);
    want.sort();
    assert_eq!(names(dir.path()), want);
}

// recency: `used` moves on every Get, the mtime at most every touchEvery
#[test]
fn get_touches_mtime_at_most_every_touch_every() {
    let dir = tempfile::tempdir().unwrap();
    let base: i64 = 1_700_000_000_000_000_000;
    let clock = Arc::new(TestClock::fixed(base));
    let (mut cfg, _cap) = config(vec![tier(dir.path(), 0)], 1 << 20);
    cfg.clock = clock.clone();
    cfg.touch_every_ns = 10;
    let s = Store::open(cfg).unwrap();
    putb(&s, b"k", b"v");
    let mtime = || {
        let m = std::fs::metadata(p(dir.path(), "000001.pack")).unwrap();
        m.mtime() * 1_000_000_000 + m.mtime_nsec()
    };
    let before = mtime();
    clock.set(base + 10);
    read(&s, b"k");
    assert_eq!(s.snapshot().packs[&1].used, base + 10);
    assert_eq!(mtime(), before, "touched at exactly touchEvery");
    clock.set(base + 11);
    read(&s, b"k");
    assert_eq!(mtime(), base + 11);
    clock.set(base + 20);
    read(&s, b"k");
    assert_eq!(s.snapshot().packs[&1].used, base + 20);
    assert_eq!(mtime(), base + 11, "touched again within touchEvery");
}

#[test]
fn put_validation() {
    assert!(validate_put(b"k", 0).is_ok());
    assert!(validate_put(b"k", MAX_VALUE).is_ok(), "2<<30 is allowed");
    assert!(validate_put(&[b'x'; 4096], 1).is_ok());
    for (key, size) in [
        (&b""[..], 1),
        (&[b'x'; 4097][..], 1),
        (b"a b", 1),
        (b"a\nb", 1),
        (b"k", -1),
        (b"k", MAX_VALUE + 1),
    ] {
        assert_eq!(
            validate_put(key, size).map_err(|e| e.to_string()),
            Err("bad put".into()),
            "{key:?} {size}"
        );
    }
    // a key that is not UTF-8 is fine
    assert!(validate_put(b"\xff\xfe", 1).is_ok());
}

// the body errors Go's io.ReadFull and io.CopyN give, before anything is written
#[test]
fn put_body_errors() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, _cap) = config(vec![tier(dir.path(), 0)], 1 << 20);
    let s = Store::open(cfg).unwrap();
    let err = |size: i64, body: &[u8]| {
        s.put_reader(b"k", size, &mut &body[..])
            .unwrap_err()
            .to_string()
    };
    assert_eq!(err(5, b""), "EOF");
    assert_eq!(err(5, b"abc"), "unexpected EOF");
    assert_eq!(err(4 << 20, b"abc"), "EOF");
    assert_eq!(s.snapshot().packs[&1].size, 0);
    // a spool shorter than announced is a short copy: Q-DAEMON-12's `<nil>`
    let (mut spool, name) = s.create_spool().unwrap();
    std::io::Write::write_all(&mut spool, b"abc").unwrap();
    let res = s.put(b"k", 5, Body::Spool { file: spool, name });
    assert_eq!(
        res.map_err(|e| e.to_string()),
        Err("put k: wrote 3 of 5: <nil>".into())
    );
    assert_eq!(s.snapshot().packs[&1].size, 0, "torn record not truncated");
    assert!(
        std::fs::read_dir(dir.path()).unwrap().all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".tmp"))
    );
}

// adopted Q-STORE-7: the copy path (no hard link) gives the same files and leaves no temp files
#[test]
fn demotion_by_copy() {
    let (hot, cold) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (mut cfg, cap) = config(vec![tier(hot.path(), 300), tier(cold.path(), 0)], 200);
    cfg.force_copy = true;
    let s = Store::open(cfg).unwrap();
    for i in 0..3u8 {
        putb(&s, &[b'k', b'0' + i], &[i; 150]);
    }
    s.wait();
    let snap = s.snapshot();
    assert_eq!(snap.packs[&1].tier, 1);
    assert_eq!(snap.packs[&2].tier, 1);
    assert_eq!(
        names(cold.path()),
        ["000001.hint", "000001.pack", "000002.hint", "000002.pack"]
    );
    let copied = std::fs::read(p(cold.path(), "000001.pack")).unwrap();
    assert_eq!((copied.len(), &copied[..4]), (25 + 2 + 150, &b"EKV1"[..]));
    assert_eq!(read(&s, b"k0").as_deref(), Some(&[0u8; 150][..]));
    let cold_dir = cold.path().display().to_string();
    assert_eq!(
        cap.strings()[0],
        format!("demoted pack 000001 to {cold_dir} (0 MiB, 0 MiB live)")
    );
    // the copied pack keeps the source's recency in its mtime
    let used = snap.packs[&1].used;
    let m = std::fs::metadata(p(cold.path(), "000001.pack")).unwrap();
    assert_eq!(m.mtime() * 1_000_000_000 + m.mtime_nsec(), used);
}

// the split demotion the model replay drives: the copy happens without the lock, the switch is
// a separate step; reads go to the old file until then
#[test]
fn manual_demoter_steps() {
    let (hot, cold) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (mut cfg, _cap) = config(vec![tier(hot.path(), 50), tier(cold.path(), 0)], 40);
    cfg.demoter = DemoterMode::Manual;
    let s = Store::open(cfg).unwrap();
    assert!(s.kick_pending(), "adopted Q-STORE-5: kicked at open");
    assert!(matches!(s.demote_step(), DemoteStep::Idle));
    assert!(!s.kick_pending());
    putb(&s, b"a", &[1; 9]); // 35 bytes in pack 1
    assert!(!s.kick_pending(), "35 <= 50");
    putb(&s, b"b", &[2; 9]); // rotates: pack 2, tier 0 holds 70
    assert!(s.kick_pending());
    let DemoteStep::Copied(prep) = s.demote_step() else {
        panic!("expected a copy")
    };
    assert_eq!(prep.id(), 1);
    assert!(p(hot.path(), "000001.pack").exists() && p(cold.path(), "000001.pack").exists());
    assert_eq!(s.snapshot().packs[&1].tier, 0);
    assert!(s.kick_pending(), "the loop is still running");
    s.demote_commit(prep);
    assert_eq!(s.snapshot().packs[&1].tier, 1);
    assert!(!p(hot.path(), "000001.pack").exists());
    assert_eq!(s.snapshot().totals, [35, 35]);
    assert!(matches!(s.demote_step(), DemoteStep::Idle));
    assert!(!s.kick_pending());
    assert_eq!(read(&s, b"a").as_deref(), Some(&[1u8; 9][..]));
}

/// A value that names its key and version and is otherwise filler derived from both, so a
/// reader can tell a right value from bytes of another record.
fn stress_value(key: u32, ver: u32) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(&key.to_le_bytes());
    v.extend_from_slice(&ver.to_le_bytes());
    v.resize(8 + 40 + (key % 60) as usize, key.wrapping_add(ver) as u8);
    v
}

/// GET (which also serves HAS) racing rotation, demotion (by link and by copy) and eviction
/// from the last tier, with the real demoter thread: a GET finds a key or not, and a value it
/// finds reads in full as one that was stored under that key. Bounded by the number of PUTs,
/// with no timing assumptions.
#[test]
fn get_races_demotion_and_eviction() {
    use std::sync::atomic::{AtomicBool, Ordering};
    const KEYS: u32 = 64;
    const ROUNDS: u32 = 12;
    for force_copy in [false, true] {
        let (hot, cold) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        // packs of a few records, a hot tier of a couple of packs, a cold tier that evicts
        let (mut cfg, _cap) = config(vec![tier(hot.path(), 900), tier(cold.path(), 1800)], 400);
        cfg.force_copy = force_copy;
        // every GET also sets the mtime, through the pack's current path
        cfg.touch_every_ns = 0;
        let s = Arc::new(Store::open(cfg).unwrap());
        let done = Arc::new(AtomicBool::new(false));
        let readers: Vec<_> = (0..4u32)
            .map(|t| {
                let (s, done) = (Arc::clone(&s), Arc::clone(&done));
                std::thread::spawn(move || {
                    let (mut found, mut i) = (0u64, t);
                    loop {
                        let last = done.load(Ordering::SeqCst);
                        for _ in 0..KEYS {
                            i = i.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                            let k = (i >> 8) % KEYS;
                            let key = format!("k{k}");
                            let Some(mut r) = s.get(key.as_bytes()) else {
                                continue;
                            };
                            let mut got = Vec::new();
                            r.read_to_end(&mut got).expect("read value");
                            assert!(got.len() >= 8, "{key}: short value");
                            let ver = u32::from_le_bytes(got[4..8].try_into().unwrap());
                            assert!(ver < ROUNDS, "{key}: version {ver}");
                            assert_eq!(got, stress_value(k, ver), "{key}");
                            found += 1;
                        }
                        if last {
                            return found;
                        }
                    }
                })
            })
            .collect();
        for ver in 0..ROUNDS {
            for k in 0..KEYS {
                putb(&s, format!("k{k}").as_bytes(), &stress_value(k, ver));
            }
        }
        done.store(true, Ordering::SeqCst);
        let found: u64 = readers.into_iter().map(|h| h.join().unwrap()).sum();
        assert!(found > 0, "no GET ever hit");
        s.wait();
        // once the demoter is idle: the budgets hold (the active pack is never a victim), and
        // whatever is left reads back as the newest value
        let snap = s.snapshot();
        assert!(
            snap.totals[0] <= 900 + 400 && snap.totals[1] <= 1800,
            "{snap:?}"
        );
        // the race really happened: early packs were evicted, later ones demoted
        assert!(!snap.packs.contains_key(&1), "pack 1 never evicted");
        assert!(snap.packs.values().any(|p| p.tier == 1), "nothing demoted");
        let mut left = 0;
        for k in 0..KEYS {
            let key = format!("k{k}");
            if let Some(v) = read(&s, key.as_bytes()) {
                assert_eq!(v, stress_value(k, ROUNDS - 1), "{key}");
                left += 1;
            }
        }
        assert!(left > 0, "the newest values were all evicted");
    }
}

// ecd-store.md §Put, §load(tier, id): reserved ranges that never got their value

fn logged(cap: &LogCapture, want: &str) -> bool {
    cap.lines().iter().any(|l| l == want.as_bytes())
}

#[test]
fn a_reservation_cut_off_by_a_crash_is_a_torn_tail() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, _) = config(vec![tier(dir.path(), 0)], 1 << 20);
    let s = Store::open(cfg).unwrap();
    putb(&s, b"k/x", b"xx");
    let r = s.reserve(b"k/a", 3, b"").unwrap();
    assert_eq!((r.pack(), r.offset()), (1, 30));
    // the head is on disk, the value is not
    assert_eq!(
        std::fs::metadata(p(dir.path(), "000001.pack"))
            .unwrap()
            .len(),
        58
    );
    drop(s);

    let (cfg, cap) = config(vec![tier(dir.path(), 0)], 1 << 20);
    let s = Store::open(cfg).unwrap();
    assert!(
        logged(&cap, "pack 000001: truncating torn tail at 30 (was 58)"),
        "{:?}",
        cap.lines()
    );
    assert_eq!(read(&s, b"k/x").unwrap(), b"xx");
    assert_eq!(read(&s, b"k/a"), None);
    drop(r);
}

#[test]
fn an_unfinished_reservation_before_a_published_one_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, _) = config(vec![tier(dir.path(), 0)], 1 << 20);
    let s = Store::open(cfg).unwrap();
    let a = s.reserve(b"k/a", 3, b"").unwrap();
    let b = s.reserve(b"k/b", 3, b"").unwrap();
    s.publish(b.write(Body::Mem(b"bbb".to_vec()))).unwrap();
    assert_eq!(read(&s, b"k/b").unwrap(), b"bbb");
    drop(s);

    let (cfg, cap) = config(vec![tier(dir.path(), 0)], 1 << 20);
    let s = Store::open(cfg).unwrap();
    assert!(
        logged(&cap, "pack 000001: skipped 1 torn records"),
        "{:?}",
        cap.lines()
    );
    assert_eq!(read(&s, b"k/a"), None);
    assert_eq!(read(&s, b"k/b").unwrap(), b"bbb");
    drop(a);
}

#[test]
fn a_failed_write_that_is_not_last_is_marked_dead() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, _) = config(vec![tier(dir.path(), 0)], 1 << 20);
    let s = Store::open(cfg).unwrap();
    let a = s.reserve(b"k/a", 3, b"").unwrap();
    let b = s.reserve(b"k/b", 3, b"").unwrap();
    let e = s.publish(a.write(Body::Mem(b"aa".to_vec()))).unwrap_err();
    assert_eq!(
        String::from_utf8_lossy(&e.text()),
        "put k/a: wrote 2 of 3: <nil>"
    );
    s.publish(b.write(Body::Mem(b"bbb".to_vec()))).unwrap();
    let pack = std::fs::read(p(dir.path(), "000001.pack")).unwrap();
    assert_eq!(&pack[..4], b"EKVD");
    assert_eq!(&pack[31..35], b"EKV1");
    drop(s);

    // the scan steps over it without counting it as torn
    let (cfg, cap) = config(vec![tier(dir.path(), 0)], 1 << 20);
    let s = Store::open(cfg).unwrap();
    assert_eq!(read(&s, b"k/a"), None);
    assert_eq!(read(&s, b"k/b").unwrap(), b"bbb");
    assert!(
        !cap.lines()
            .iter()
            .any(|l| l.windows(4).any(|w| w == b"torn")),
        "{:?}",
        cap.lines()
    );
}

#[test]
fn a_pack_with_outstanding_reservations_is_sealed_by_its_last_publish() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, _) = config(vec![tier(dir.path(), 0)], 40);
    let s = Store::open(cfg).unwrap();
    let a = s.reserve(b"k/a", 3, b"").unwrap();
    // rotates: pack 1 is no longer active but cannot be sealed yet
    putb(&s, b"k/b", b"bbb");
    let snap = s.snapshot();
    assert_eq!(snap.active, 2);
    assert_eq!(
        (snap.packs[&1].outstanding, snap.packs[&1].sealed),
        (1, false)
    );
    assert!(!p(dir.path(), "000001.hint").exists());

    s.publish(a.write(Body::Mem(b"aaa".to_vec()))).unwrap();
    let snap = s.snapshot();
    assert_eq!(
        (snap.packs[&1].outstanding, snap.packs[&1].sealed),
        (0, true)
    );
    let hint = std::fs::read(p(dir.path(), "000001.hint")).unwrap();
    assert_eq!(parse_hint(&hint), vec![(0, b"k/a".to_vec(), 3)]);
    assert_eq!(read(&s, b"k/a").unwrap(), b"aaa");
    s.close().unwrap();
}

#[test]
fn the_later_reservation_wins_whatever_the_publish_order() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, _) = config(vec![tier(dir.path(), 0)], 1 << 20);
    let s = Store::open(cfg).unwrap();
    let one = s.reserve(b"k", 3, b"").unwrap();
    let two = s.reserve(b"k", 3, b"").unwrap();
    s.publish(two.write(Body::Mem(b"two".to_vec()))).unwrap();
    s.publish(one.write(Body::Mem(b"one".to_vec()))).unwrap();
    assert_eq!(read(&s, b"k").unwrap(), b"two");
    assert_eq!(s.snapshot().packs[&1].live, 3);
    drop(s);

    // the scan agrees
    let (cfg, _) = config(vec![tier(dir.path(), 0)], 1 << 20);
    let s = Store::open(cfg).unwrap();
    assert_eq!(read(&s, b"k").unwrap(), b"two");
    s.close().unwrap();
}

#[test]
fn a_corrupt_value_fails_its_read_and_drops_the_entry() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, _) = config(vec![tier(dir.path(), 0)], 1 << 20);
    let s = Store::open(cfg).unwrap();
    putb(&s, b"k", b"hello");
    s.close().unwrap();
    drop(s);
    let path = p(dir.path(), "000001.pack");
    let mut pack = std::fs::read(&path).unwrap();
    pack[26 + 2] ^= 0x20;
    std::fs::write(&path, &pack).unwrap();

    let (cfg, cap) = config(vec![tier(dir.path(), 0)], 1 << 20);
    let s = Store::open(cfg).unwrap();
    let mut r = s.get(b"k").unwrap();
    let mut b = Vec::new();
    let e = r.read_to_end(&mut b).unwrap_err();
    assert!(ekacached::store::is_crc_error(&e), "{e}");
    // the last read failed: the bytes before it were delivered, the end never was
    assert!(b.len() < 5);
    assert!(
        logged(&cap, "crc k: mismatch in pack 000001"),
        "{:?}",
        cap.lines()
    );
    assert_eq!(s.crc_errors(), 1);
    assert!(s.get(b"k").is_none());
    // further reads of the same reader fail without logging again
    assert!(r.read(&mut [0u8; 8]).is_err());
    assert_eq!(s.crc_errors(), 1);
}

// §Integrity when one read asks for a whole value record (16-performance A6: head and value in
// one pread): a good record is delivered whole; a bad value or a bad head fails that read,
// delivering nothing, and drops the entry; a pack cut short is read as before (the bytes there,
// then the failure), as reading piece by piece does
#[test]
fn a_whole_value_read_checks_as_piecewise_reads_do() {
    for mangle in ["none", "value", "head", "short"] {
        let dir = tempfile::tempdir().unwrap();
        let (cfg, _) = config(vec![tier(dir.path(), 0)], 1 << 20);
        let s = Store::open(cfg).unwrap();
        putb(&s, b"k", &[7; 100]);
        s.close().unwrap();
        drop(s);
        let path = p(dir.path(), "000001.pack");
        let mut pack = std::fs::read(&path).unwrap();
        match mangle {
            "value" => pack[26 + 50] ^= 1,
            "head" => pack[25] = b'j',
            _ => {}
        }
        std::fs::write(&path, &pack).unwrap();
        let (cfg, cap) = config(vec![tier(dir.path(), 0)], 1 << 20);
        let s = Store::open(cfg).unwrap();
        if mangle == "short" {
            // cut after load, so the entry is indexed
            let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            f.set_len(26 + 60).unwrap();
        }
        let mut r = s.get(b"k").unwrap();
        let mut buf = [0u8; 4096];
        if mangle == "short" {
            // the bytes there are delivered, as before, and the read after them fails
            assert_eq!(r.read(&mut buf).unwrap(), 60);
        }
        match (mangle, r.read(&mut buf)) {
            ("none", Ok(n)) => {
                assert_eq!(&buf[..n], &[7; 100][..]);
                assert_eq!(r.read(&mut buf).unwrap(), 0);
            }
            (_, Err(e)) => {
                assert!(ekacached::store::is_crc_error(&e), "{mangle}: {e}");
                assert!(logged(&cap, "crc k: mismatch in pack 000001"), "{mangle}");
                assert!(s.get(b"k").is_none(), "{mangle}");
            }
            (m, Ok(n)) => panic!("{m}: read {n} bytes"),
        }
    }
}

#[test]
fn close_waits_for_outstanding_reservations() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, _) = config(vec![tier(dir.path(), 0)], 1 << 20);
    let s = Arc::new(Store::open(cfg).unwrap());
    let r = s.reserve(b"k", 3, b"").unwrap();
    let closer = {
        let s = Arc::clone(&s);
        std::thread::spawn(move || s.close())
    };
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert!(!closer.is_finished());
    assert!(!p(dir.path(), "000001.hint").exists());
    s.publish(r.write(Body::Mem(b"val".to_vec()))).unwrap();
    closer.join().unwrap().unwrap();
    let hint = std::fs::read(p(dir.path(), "000001.hint")).unwrap();
    assert_eq!(parse_hint(&hint), vec![(0, b"k".to_vec(), 3)]);
    // a reservation after close is refused
    let e = s.reserve(b"k2", 1, b"").unwrap_err();
    assert_eq!(String::from_utf8_lossy(&e.text()), "store closed");
}

#[test]
fn a_rotated_pack_emptied_by_a_failed_write_is_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, _) = config(vec![tier(dir.path(), 0)], 40);
    let s = Store::open(cfg).unwrap();
    let a = s.reserve(b"k/a", 9, b"").unwrap();
    putb(&s, b"k/b", b"bbb");
    assert!(s.publish(a.write(Body::Mem(Vec::new()))).is_err());
    let snap = s.snapshot();
    assert!(!snap.packs.contains_key(&1));
    assert_eq!(snap.totals, vec![31]);
    assert_eq!(names(dir.path()), ["000002.pack"]);
    s.close().unwrap();
}

// adopted Q-STORE-11 (2026-12-31): the new pack is created before the old one is sealed, so a
// rotation that cannot create it fails the PUT and writes no hint: the active pack stays as it
// was, and after a crash it is scanned whole
#[test]
fn a_failed_rotation_writes_no_hint() {
    let dir = tempfile::tempdir().unwrap();
    let (cfg, _cap) = config(vec![tier(dir.path(), 0)], 64);
    let s = Store::open(cfg).unwrap();
    putb(&s, b"k1", &[1; 30]); // 57 bytes in pack 1
    std::fs::create_dir(p(dir.path(), "000002.pack")).unwrap();
    let e = s.put_reader(b"k2", 30, &mut &[2u8; 30][..]).unwrap_err();
    let text = String::from_utf8_lossy(&e.text()).into_owned();
    assert!(text.ends_with("000002.pack: file exists"), "{text}");
    let snap = s.snapshot();
    assert_eq!(snap.active, 1);
    assert!(!snap.packs[&1].sealed && !snap.packs[&1].sealing);
    assert!(!p(dir.path(), "000001.hint").exists());
    assert_eq!(read(&s, b"k1").as_deref(), Some(&[1u8; 30][..]));
    drop(s); // a crash
    std::fs::remove_dir(p(dir.path(), "000002.pack")).unwrap();
    let (cfg, _cap) = config(vec![tier(dir.path(), 0)], 64);
    let s = Store::open(cfg).unwrap();
    assert_eq!(read(&s, b"k1").as_deref(), Some(&[1u8; 30][..]));
    assert!(p(dir.path(), "000001.hint").exists());
}

// adopted 2026-12-31 (ecd-store.md §Seal): a rotation queues the old pack's seal; until it runs
// the pack is readable, has no hint and is not a victim, and its hint lists the entries of the
// pack as they stand when it is written
#[test]
fn a_queued_seal_runs_after_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let (mut cfg, _cap) = config(vec![tier(dir.path(), 1)], 64);
    cfg.demoter = DemoterMode::Manual;
    cfg.manual_seals = true;
    let s = Store::open(cfg).unwrap();
    assert!(matches!(s.demote_step(), DemoteStep::Idle));
    putb(&s, b"a", &[1; 9]); // 35 bytes
    putb(&s, b"b", &[2; 9]); // 35 more: rotates
    let snap = s.snapshot();
    assert_eq!(snap.active, 2);
    assert!(snap.packs[&1].sealing && !snap.packs[&1].sealed);
    assert_eq!(s.queued_seals(), [1]);
    assert!(!p(dir.path(), "000001.hint").exists());
    assert_eq!(read(&s, b"a").as_deref(), Some(&[1u8; 9][..]));
    // over budget, but the only candidate is not sealed yet
    assert!(matches!(s.demote_step(), DemoteStep::Idle));
    // `a` moves to pack 2 before the hint is written: the hint leaves it out
    putb(&s, b"a", &[3; 9]);
    assert!(s.run_seal(1).unwrap());
    assert!(!s.run_seal(1).unwrap(), "run once");
    let hint = std::fs::read(p(dir.path(), "000001.hint")).unwrap();
    assert_eq!(parse_hint(&hint), Vec::new());
    let snap = s.snapshot();
    assert!(snap.packs[&1].sealed && !snap.packs[&1].sealing);
    assert!(s.kick_pending(), "a sealed pack may be a victim");
    assert!(matches!(s.demote_step(), DemoteStep::Evicted(1)));
    assert_eq!(read(&s, b"a").as_deref(), Some(&[3u8; 9][..]));
    s.close().unwrap();
}

// adopted 2026-12-31 (ecd-store.md §moveDown): eviction finds the pack's entries through its
// hint; with the hint gone it walks the index, and either way every entry of the pack leaves
// the index and the files go
#[test]
fn eviction_drops_every_entry_with_or_without_the_hint() {
    for keep_hint in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let (mut cfg, cap) = config(vec![tier(dir.path(), 70)], 64);
        cfg.demoter = DemoterMode::Manual;
        let s = Store::open(cfg).unwrap();
        assert!(matches!(s.demote_step(), DemoteStep::Idle));
        putb(&s, b"x", &[1; 9]);
        putb(&s, b"y", &[2; 9]); // rotates: pack 1 holds x
        putb(&s, b"z", &[3; 9]); // rotates: pack 2 holds y; 105 > 70
        if !keep_hint {
            std::fs::remove_file(p(dir.path(), "000001.hint")).unwrap();
        }
        assert!(matches!(s.demote_step(), DemoteStep::Evicted(1)));
        assert!(read(&s, b"x").is_none());
        assert_eq!(s.stats().keys, 2);
        assert!(!p(dir.path(), "000001.pack").exists());
        assert!(
            cap.strings()
                .contains(&"evicted pack 000001 (0 MiB, 0 MiB live)".to_owned())
        );
        s.close().unwrap();
    }
}
