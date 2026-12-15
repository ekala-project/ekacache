//! Write-once results (`ecd-store.md` §Write-once results, adopted 2026-12-14): in a store
//! opened with `write_once`, a PUT of a result or content-addressed key that is already stored
//! is dropped, and other keys are still replaced.

// helpers outside #[test] fns: a panic is the failure report
#![allow(clippy::unwrap_used)]

use std::io::Read;
use std::path::Path;

use ekacached::log::Logger;
use ekacached::store::{Body, QueueLimits, QueuedPut, Store, StoreConfig, Tier, is_write_once};

fn open(dir: &Path, write_once: bool) -> Store {
    let (logger, _) = Logger::capture();
    let mut cfg = StoreConfig::new(vec![Tier {
        dir: dir.as_os_str().as_encoded_bytes().to_vec(),
        budget: 0,
    }]);
    cfg.logger = logger;
    cfg.write_once = write_once;
    cfg.queue = QueueLimits {
        workers: 4,
        ..QueueLimits::default()
    };
    Store::open(cfg).unwrap()
}

fn put(s: &Store, key: &[u8], v: &[u8]) {
    s.put_reader(key, v.len() as i64, &mut &v[..]).expect("put");
}

fn read(s: &Store, key: &[u8]) -> Option<Vec<u8>> {
    let mut r = s.get(key)?;
    let mut b = Vec::new();
    r.read_to_end(&mut b).expect("read value");
    Some(b)
}

/// A value of `n` bytes, longer than `INLINE_MAX` when `n` is, different for each `seed`.
fn value(n: usize, seed: u8) -> Vec<u8> {
    (0..n).map(|i| (i as u8).wrapping_mul(31) ^ seed).collect()
}

const ONCE: [&[u8]; 6] = [b"o/k", b"e/k", b"d/k", b"r/k", b"b/k", b"go/o/k"];
const REPLACED: [&[u8]; 4] = [b"m/k", b"m/rs/k", b"go/a/k", b"user-key"];

#[test]
fn which_keys_are_write_once() {
    for k in ONCE {
        assert!(is_write_once(k), "{k:?}");
    }
    for k in REPLACED {
        assert!(!is_write_once(k), "{k:?}");
    }
    // a prefix must start the key
    assert!(!is_write_once(b"xo/k"));
}

#[test]
fn results_keep_their_first_value() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path(), true);
    let (big1, big2) = (value(3000, 1), value(3000, 2));
    for k in ONCE.iter().chain(REPLACED.iter()) {
        put(&s, k, b"first");
        put(&s, k, b"second");
    }
    put(&s, b"o/big", &big1);
    put(&s, b"o/big", &big2);
    for k in ONCE {
        assert_eq!(read(&s, k).unwrap(), b"first", "{k:?}");
    }
    for k in REPLACED {
        assert_eq!(read(&s, k).unwrap(), b"second", "{k:?}");
    }
    assert_eq!(read(&s, b"o/big").unwrap(), big1);
    assert_eq!(s.puts_dropped(), 7);
    assert_eq!(s.figures().puts_dropped, 7);
    s.close().unwrap();
    drop(s);

    // a dropped PUT wrote nothing, so a restart cannot bring it back
    let s = open(dir.path(), true);
    for k in ONCE {
        assert_eq!(read(&s, k).unwrap(), b"first", "{k:?}");
    }
    assert_eq!(read(&s, b"o/big").unwrap(), big1);
    assert_eq!(s.puts_dropped(), 0);
    s.close().unwrap();
}

#[test]
fn a_store_without_write_once_replaces_every_key() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path(), false);
    for k in ONCE {
        put(&s, k, b"first");
        put(&s, k, b"second");
        assert_eq!(read(&s, k).unwrap(), b"second", "{k:?}");
    }
    assert_eq!(s.puts_dropped(), 0);
    s.close().unwrap();
}

#[test]
fn a_bad_record_can_be_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path(), true);
    put(&s, b"o/k", b"hello");
    s.close().unwrap();
    drop(s);
    let path = dir.path().join("000001.pack");
    let mut pack = std::fs::read(&path).unwrap();
    // the value starts after the 25-byte head, no writer and the 3-byte key
    pack[28 + 2] ^= 0x20;
    std::fs::write(&path, &pack).unwrap();

    let s = open(dir.path(), true);
    let mut b = Vec::new();
    assert!(s.get(b"o/k").unwrap().read_to_end(&mut b).is_err());
    // the failed read dropped the entry, so the next PUT is stored
    put(&s, b"o/k", b"fixed");
    assert_eq!(read(&s, b"o/k").unwrap(), b"fixed");
    assert_eq!(s.puts_dropped(), 0);
    s.close().unwrap();
}

#[test]
fn queued_puts_of_one_key_keep_the_first() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path(), true);
    s.pause_queue(true);
    for v in [&b"first"[..], b"second", b"third"] {
        let size = v.len() as i64;
        let p = QueuedPut::new(b"o/k", size, Body::Mem(v.to_vec()), s.claim_memory(size));
        assert!(s.queue_put(p).unwrap().is_none(), "queue full");
    }
    s.pause_queue(false);
    s.settle();
    assert_eq!(read(&s, b"o/k").unwrap(), b"first");
    assert_eq!(s.puts_dropped(), 2);
    s.close().unwrap();
}

#[test]
fn concurrent_puts_of_one_key_store_one_value() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path(), true);
    std::thread::scope(|t| {
        for i in 0..8u8 {
            let s = &s;
            t.spawn(move || put(s, b"o/k", &value(3000, i)));
        }
    });
    let got = read(&s, b"o/k").unwrap();
    assert!((0..8u8).any(|i| got == value(3000, i)));
    assert_eq!(s.puts_dropped(), 7);
    s.close().unwrap();
}
