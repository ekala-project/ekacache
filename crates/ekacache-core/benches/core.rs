//! Micro-benchmarks of what ec and ecd share (`doc/benchmarks.md`): the hasher, value framing,
//! store-path masking, depfiles and manifests, and request-line parsing.
//!
//! `cargo bench -p ekacache-core -- [FILTER…] [--quick] [--save F] [--baseline F]`

// single-letter names for the harness, the store and the value read like the docs' examples
#![allow(
    clippy::unwrap_used,
    clippy::cast_precision_loss,
    clippy::many_single_char_names
)]

use std::hint::black_box;

use ekacache_core::env::Env;
use ekacache_core::hasher::{Hasher, hash_of, hash_reader};
use ekacache_core::keys::{RequestKey, Tool};
use ekacache_core::store_path::{STORE_DIR, Store, mask_hashes, mask_random_names};
use ekacache_core::{frame, manifest, wire};
use ekacache_testkit::bench::{Bench, object_like_bytes, random_bytes};

const SIZES: &[(&str, usize)] = &[
    ("64B", 64),
    ("4K", 4 << 10),
    ("64K", 64 << 10),
    ("1M", 1 << 20),
    ("16M", 16 << 20),
];

fn store_path(i: usize, name: &str) -> Vec<u8> {
    // 32 characters of nix base-32
    let alphabet = b"0123456789abcdfghijklmnpqrsvwxyz";
    let mut p = STORE_DIR.to_vec();
    p.push(b'/');
    let mut x = (i as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    for _ in 0..32 {
        p.push(alphabet[(x % 32) as usize]);
        x = x.rotate_left(5) ^ 0x5555;
    }
    p.push(b'-');
    p.extend_from_slice(name.as_bytes());
    p
}

/// A depfile like GCC's for a TU with `n` headers: half from the store, half from the tree.
fn depfile(n: usize) -> Vec<u8> {
    let mut d = b"obj/foo.o: src/foo.c".to_vec();
    for i in 0..n {
        d.extend_from_slice(b" \\\n  ");
        if i % 2 == 0 {
            d.extend_from_slice(&store_path(i, "glibc-2.40-dev/include/sys/types.h"));
        } else {
            d.extend_from_slice(format!("src/include/module{i}/header.h").as_bytes());
        }
    }
    d.push(b'\n');
    d
}

fn content_store() -> Store {
    let out = store_path(9999, "hello-1.0");
    Store::from_env(&Env::from_pairs(&[
        ("EKACACHE_STORE_IDENTITY".as_bytes(), b"content".as_slice()),
        (b"out".as_slice(), out.as_slice()),
    ]))
}

fn main() {
    let mut b = Bench::from_args();

    // ---- hasher (blake3, 128-bit) -------------------------------------------------------
    for &(label, n) in SIZES {
        if !b.wants_group("hash/") {
            break;
        }
        let data = random_bytes(n, 1);
        b.run(&format!("hash/hash_of/{label}"), n as u64, || {
            hash_of(&data)
        });
    }
    if b.wants_group("hash/") {
        let data = random_bytes(1 << 20, 2);
        b.run("hash/reader/1M", 1 << 20, || {
            hash_reader(&mut std::io::Cursor::new(&data)).unwrap()
        });
        let fields: Vec<Vec<u8>> = (0..300)
            .map(|i| format!("src/include/h{i}.h\tC:0123456789abcdef0123456789abcdef").into_bytes())
            .collect();
        b.run("hash/fields/300-lines", 0, || {
            let mut h = Hasher::new();
            for f in &fields {
                h.field(f);
            }
            h.finish()
        });
    }

    // ---- value framing (zstd level 1) ---------------------------------------------------
    for &(label, n) in SIZES {
        if !b.wants_group("frame/") {
            break;
        }
        let raw = object_like_bytes(n, 3);
        let wire = frame::encode(&raw).unwrap();
        b.run(&format!("frame/encode/{label}"), n as u64, || {
            frame::encode(black_box(&raw)).unwrap()
        });
        b.run(&format!("frame/decode/{label}"), n as u64, || {
            frame::decode(black_box(&wire)).unwrap()
        });
    }
    if b.wants_group("frame/") {
        let raw = random_bytes(1 << 20, 4);
        let wire = frame::encode(&raw).unwrap();
        b.run("frame/encode/1M-incompressible", 1 << 20, || {
            frame::encode(&raw).unwrap()
        });
        b.run("frame/decode/1M-incompressible", 1 << 20, || {
            frame::decode(&wire).unwrap()
        });
    }

    // ---- store paths: masking and keys --------------------------------------------------
    if b.wants_group("mask/") {
        let text = depfile(300);
        b.run("mask/hashes/depfile-300", text.len() as u64, || {
            mask_hashes(black_box(&text))
        });
        b.run("mask/random_names/depfile-300", text.len() as u64, || {
            mask_random_names(black_box(&text))
        });
        let store = content_store();
        // an object file without the out hash: the common case, a full scan with no hit
        let obj = object_like_bytes(4 << 20, 5);
        b.run("mask/mask_out/4M-object", obj.len() as u64, || {
            store.mask_out(&obj)
        });
        b.run("mask/resolve_all/depfile-300", text.len() as u64, || {
            store.resolve_all(&text)
        });
        let arg = store_path(7, "gcc-14/include/stddef.h");
        b.run("mask/key/store-arg", 0, || store.key(black_box(&arg)));
        b.run("mask/key/plain-arg", 0, || store.key(black_box(b"-O2")));
    }

    // ---- depfiles and manifests ---------------------------------------------------------
    if b.wants_group("manifest/") {
        let text = depfile(300);
        b.run("manifest/parse_depfile/300", text.len() as u64, || {
            manifest::parse_depfile(black_box(&text))
        });
        // path mode with store-path inputs: ids are `S:<path>`, no I/O, all string work
        let path_store = Store::from_env(&Env::from_pairs::<&str, &str>(&[]));
        let k1 = RequestKey::new(Tool::Cc, &hash_of(b"k1"));
        let inputs: Vec<Vec<u8>> = (0..300)
            .map(|i| store_path(i, "glibc-2.40-dev/include/x.h"))
            .collect();
        let none: &[&[u8]] = &[];
        b.run("manifest/build/300-store-paths", 0, || {
            manifest::build(&path_store, &k1, &inputs, b"src/foo.c", none, &mut |_| {
                Vec::new()
            })
            .unwrap()
        });
        let m = manifest::build(&path_store, &k1, &inputs, b"src/foo.c", none, &mut |_| {
            Vec::new()
        })
        .unwrap();
        b.run("manifest/validate/300-store-paths", 0, || {
            manifest::validate(&path_store, &k1, &m.text, &mut |_| Vec::new()).unwrap()
        });
        // build-tree inputs are read and hashed on every validate
        let dir = tempfile::tempdir().unwrap();
        let files: Vec<Vec<u8>> = (0..50)
            .map(|i| {
                let p = dir.path().join(format!("h{i}.h"));
                std::fs::write(&p, object_like_bytes(8 << 10, i)).unwrap();
                p.into_os_string().into_encoded_bytes()
            })
            .collect();
        let m = manifest::build(&path_store, &k1, &files, b"src/foo.c", none, &mut |_| {
            Vec::new()
        })
        .unwrap();
        b.run("manifest/validate/50-tree-files-8K", 50 * (8 << 10), || {
            manifest::validate(&path_store, &k1, &m.text, &mut |_| Vec::new()).unwrap()
        });
        b.run("manifest/parse/300", m.text.len() as u64, || {
            manifest::parse(&path_store, black_box(&m.text))
        });
    }

    // ---- request lines ------------------------------------------------------------------
    if b.wants_group("wire/") {
        let get = b"GET r/0123456789abcdef0123456789abcdef/o";
        let put = b"PUT r/0123456789abcdef0123456789abcdef/o 123456";
        b.run("wire/parse_request/GET", 0, || {
            wire::parse_request(black_box(get))
        });
        b.run("wire/parse_request/PUT", 0, || {
            wire::parse_request(black_box(put))
        });
    }

    b.finish();
}
