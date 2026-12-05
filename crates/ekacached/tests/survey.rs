//! The duplicate-value survey (`ekacached::store::survey`, `examples/dups.rs`) over stores the
//! real store code wrote: live versus superseded records, duplicates by stored and decoded
//! bytes, classes, namespaces across central shards and tiers, and a torn tail.

// helpers outside #[test] fns: a panic is the failure report
#![allow(clippy::unwrap_used, clippy::many_single_char_names)]

use std::path::Path;

use ekacached::store::survey::{Decoder, Row, Survey};
use ekacached::store::{Store, StoreConfig, Tier};

fn store(dirs: &[&Path], pack_limit: i64) -> Store {
    let tiers = dirs
        .iter()
        .map(|d| Tier {
            dir: d.as_os_str().as_encoded_bytes().to_vec(),
            budget: 0,
        })
        .collect();
    let mut cfg = StoreConfig::new(tiers);
    cfg.pack_limit = pack_limit;
    cfg.logger = ekacached::log::Logger::capture().0;
    Store::open(cfg).unwrap()
}

fn put(s: &Store, key: &[u8], v: &[u8], writer: &[u8]) {
    let body = s.read_body(v.len() as i64, &mut &v[..]).unwrap();
    s.put_as(key, v.len() as i64, body, writer).unwrap();
}

fn row<'a>(rows: &'a [Row], name: &str) -> &'a Row {
    rows.iter().find(|r| r.name == name).unwrap()
}

#[test]
fn local_store_duplicates_and_superseded_values() {
    let d = tempfile::tempdir().unwrap();
    let obj = vec![b'x'; 2000];
    {
        // a small pack limit, so the values spread over several packs
        let s = store(&[d.path()], 4096);
        put(&s, b"o/k2a", &obj, b"");
        put(&s, b"o/k2b", &obj, b"");
        put(&s, b"o/k2c", &obj, b"");
        put(&s, b"e/k2a", b"", b"");
        put(&s, b"e/k2b", b"", b"");
        put(&s, b"m/k1", b"old manifest", b"");
        put(&s, b"m/k1", b"new manifest", b"");
        put(&s, b"mykey", b"verbatim", b"");
        s.close().unwrap();
    }
    let mut sv = Survey::new(None);
    sv.add_dir(d.path()).unwrap();
    let r = sv.report(5);
    assert_eq!(r.live_keys, 7);
    assert_eq!(r.survey.records, 8);
    assert_eq!((r.survey.superseded, r.survey.superseded_bytes), (1, 12));
    assert_eq!(r.live_bytes, 3 * 2000 + 12 + 8);
    // one copy of the object, one empty stderr, the manifest and the verbatim value
    assert_eq!((r.unique_values, r.unique_bytes), (4, 2000 + 12 + 8));
    assert_eq!(r.dup_bytes(), 4000);
    let o = row(&r.classes, "o");
    assert_eq!((o.values, o.dup_values, o.dup_bytes), (3, 2, 4000));
    let e = row(&r.classes, "e");
    assert_eq!((e.values, e.dup_values, e.dup_bytes), (2, 1, 0));
    assert_eq!(row(&r.classes, "other").values, 1);
    assert_eq!(r.classes[0].name, "o", "sorted by duplicate bytes");
    assert_eq!(row(&r.sizes, "1 - 16 KiB").dup_bytes, 4000);
    assert_eq!(r.top[0].copies, 3);
    assert_eq!(r.top[0].len, 2000);
    assert_eq!(r.top[0].keys.len(), 3);
    assert_eq!(r.namespaces, 1);
    let text = r.to_string();
    assert!(text.contains("duplicates 3.9 KiB (66.4%)"), "{text}");
    assert!(text.contains("o/k2a"), "{text}");
}

#[test]
fn decoded_bytes_find_differently_compressed_copies() {
    let d = tempfile::tempdir().unwrap();
    {
        let s = store(&[d.path()], 1 << 20);
        // the same 5 bytes as two different "frames": a toy decoder strips a 1-byte tag
        put(&s, b"o/a", b"1hello", b"");
        put(&s, b"o/b", b"2hello", b"");
        s.close().unwrap();
    }
    let decoder: Decoder = Box::new(|v: &[u8]| Some(v[1..].to_vec()));
    let mut sv = Survey::new(Some(decoder));
    sv.add_dir(d.path()).unwrap();
    let r = sv.report(0);
    assert_eq!(r.unique_values, 2);
    assert_eq!(r.decoded_unique_values, Some(1));
    assert_eq!(r.decoded_unique_bytes, Some(6));
    assert!(r.top.is_empty());
    assert!(r.to_string().contains("distinct (decoded)"));
}

#[test]
fn central_shards_tiers_and_namespaces() {
    let hot = tempfile::tempdir().unwrap();
    let cold = tempfile::tempdir().unwrap();
    let obj = vec![b'y'; 500];
    for (shard, keys) in [
        ("shard-000", &[&b"ci/o/1"[..], b"dev/o/1"][..]),
        ("shard-001", &[&b"ci/o/2"[..]][..]),
    ] {
        let (h, c) = (hot.path().join(shard), cold.path().join(shard));
        std::fs::create_dir_all(&h).unwrap();
        std::fs::create_dir_all(&c).unwrap();
        let s = store(&[&h, &c], 1 << 20);
        for k in keys {
            let ns = k.split(|&b| b == b'/').next().unwrap();
            put(&s, k, &obj, ns);
        }
        s.close().unwrap();
    }
    // move shard 0's pack to its cold tier: still the same store
    let h0 = hot.path().join("shard-000");
    for e in std::fs::read_dir(&h0).unwrap() {
        let p = e.unwrap().path();
        std::fs::rename(
            &p,
            cold.path().join("shard-000").join(p.file_name().unwrap()),
        )
        .unwrap();
    }
    let mut sv = Survey::new(None);
    sv.add_dir(hot.path()).unwrap();
    sv.add_dir(cold.path()).unwrap();
    let r = sv.report(1);
    assert_eq!(r.live_keys, 3);
    assert_eq!(r.unique_values, 1);
    assert_eq!(r.dup_bytes(), 1000);
    assert_eq!(r.namespaces, 2);
    // within ci: o/1 and o/2 are one value; dev's copy is only a duplicate across namespaces
    assert_eq!(r.per_namespace_dup_bytes, 500);
    assert_eq!(row(&r.classes, "o").values, 3);
    assert!(r.to_string().contains("within namespaces"));
}

#[test]
fn a_torn_tail_and_a_bad_crc() {
    let d = tempfile::tempdir().unwrap();
    {
        let s = store(&[d.path()], 1 << 20);
        put(&s, b"o/a", b"aaaa", b"");
        put(&s, b"o/b", b"bbbb", b"");
        s.close().unwrap();
    }
    let pack = std::fs::read_dir(d.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|x| x == "pack"))
        .unwrap();
    let mut b = std::fs::read(&pack).unwrap();
    // flip the last byte of the first record's value (record length 25 + 3 + 4)
    b[31] ^= 1;
    b.extend_from_slice(b"EKR1 torn");
    std::fs::write(&pack, &b).unwrap();
    let mut sv = Survey::new(None);
    sv.add_dir(d.path()).unwrap();
    let r = sv.report(0);
    assert_eq!(r.live_keys, 1);
    assert_eq!(r.survey.bad_crc, 1);
    assert_eq!((r.survey.tail_packs, r.survey.tail_bytes), (1, 9));
}

#[test]
fn blocks_find_similar_values_that_whole_values_miss() {
    let d = tempfile::tempdir().unwrap();
    // two 64 KiB "objects" that differ by an insertion near the middle, plus a manifest
    let mut s = 1u64;
    let a: Vec<u8> = (0..65_536)
        .map(|_| {
            s = s.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (s >> 56) as u8
        })
        .collect();
    let mut b = a.clone();
    b.splice(30_000..30_000, *b"/build/other-path");
    {
        let st = store(&[d.path()], 1 << 20);
        put(&st, b"o/one", &a, b"");
        put(&st, b"o/two", &b, b"");
        put(&st, b"m/k1", b"manifest", b"");
        st.close().unwrap();
    }
    let mut sv = Survey::new(None);
    sv.add_dir(d.path()).unwrap();
    let half = |x: &[u8]| x.len() / 2;
    let r = sv.blocks(&[0, 4096], Some(&half)).unwrap();
    assert!(!r.decoded && r.compressed);
    let (whole, b4) = (&r.objects[0], &r.objects[1]);
    assert_eq!(
        (whole.avg, whole.values, whole.refs, whole.distinct),
        (0, 2, 2, 2)
    );
    assert_eq!(whole.raw_bytes, 2 * 65_536 + 17);
    assert_eq!(whole.today_bytes, whole.raw_bytes);
    assert_eq!(whole.distinct_bytes, whole.raw_bytes);
    assert_eq!(whole.compressed_bytes, whole.raw_bytes / 2);
    assert_eq!(b4.avg, 4096);
    // the second object shares all but the blocks around the insertion
    assert!(b4.distinct_bytes < 65_536 + 20_000, "{b4:?}");
    assert_eq!(b4.block_store_bytes(), b4.distinct_bytes + 32 * b4.refs);
    assert_eq!(r.all[0].values, 3);
    assert_eq!(r.all[0].raw_bytes, whole.raw_bytes + 8);
    let text = r.to_string();
    assert!(text.contains("zstd store"), "{text}");
    assert!(text.contains("o: 2 values"), "{text}");
}
