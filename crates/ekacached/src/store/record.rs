//! Record, span and hint-entry layouts (`ecd-store.md` §Pack file format, §Hint file format; B2).
//!
//! A value or recipe record is `magic, u32 crc32c, u32 klen, u32 vlen, i64 time, u8 w, writer,
//! key, value`; a block record is `magic, u32 crc32c, u32 s, u32 r, u8 flags, hash[32], bytes`;
//! a span is `magic, u32 crc32c(L), u64 L, body`. A hint is `EKH2` and entries, each a kind byte
//! and then, for kinds 1 and 2, `u64 record offset, u32 klen, u32 vlen, i64 time, u8 w, writer,
//! key`, for kind 3 `u64 record offset, u32 s, u32 r, u8 flags, hash[32]`. All integers
//! little-endian; a record's CRC covers bytes 8 to its end, a span's its 8 length bytes.

use crate::crc32c::{Crc, crc32c};

/// Bytes of record header (before the writer).
pub const REC_HEADER: usize = 25;
/// Bytes of a value or recipe hint entry after the kind byte, before the writer.
pub const HINT_HEADER: usize = 25;
/// Bytes of a block hint entry after the kind byte.
pub const HINT_BLOCK: usize = 49;
/// Bytes of span header.
pub const SPAN_HEADER: usize = 16;
/// Bytes of block record header.
pub const BLOCK_HEADER: usize = 49;
/// The magic of a value record.
pub const MAGIC: [u8; 4] = *b"EKV1";
/// The magic of a value record whose PUT failed after its range was reserved.
pub const MAGIC_DEAD: [u8; 4] = *b"EKVD";
/// The magic of a span.
pub const MAGIC_SPAN: [u8; 4] = *b"EKS1";
/// The magic of a span whose PUT failed after its range was reserved.
pub const MAGIC_SPAN_DEAD: [u8; 4] = *b"EKSD";
/// The magic of a block record (inside a span).
pub const MAGIC_BLOCK: [u8; 4] = *b"EKB1";
/// The magic of a recipe record (inside a span).
pub const MAGIC_RECIPE: [u8; 4] = *b"EKC1";
/// The magics of the 2026-12-01 record format (`ecd-store.md` §Old packs).
pub const MAGIC_OLD: [[u8; 4]; 2] = [*b"EKR1", *b"EKRD"];
/// The first bytes of a hint file.
pub const HINT_MAGIC: [u8; 4] = *b"EKH2";
/// Hint entry kinds.
pub const KIND_VALUE: u8 = 1;
pub const KIND_RECIPE: u8 = 2;
pub const KIND_BLOCK: u8 = 3;
/// Block flags bit 0: the bytes are one zstd frame.
pub const FLAG_ZSTD: u8 = 1;
/// A block hash: BLAKE3-256 of its raw bytes.
pub type Hash = [u8; 32];

/// The fixed fields of a value or recipe record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Head {
    pub magic: [u8; 4],
    pub crc: u32,
    pub klen: u32,
    pub vlen: u32,
    pub time: i64,
    pub wlen: u8,
}

impl Head {
    /// Bytes from the record's start to its value.
    pub fn head_len(&self) -> u64 {
        REC_HEADER as u64 + u64::from(self.wlen) + u64::from(self.klen)
    }

    /// The whole record's length.
    pub fn rec_len(&self) -> u64 {
        self.head_len() + u64::from(self.vlen)
    }
}

/// A record's bytes up to its value, with a CRC field of zero (filled in after the value).
pub(crate) fn record_head(
    magic: [u8; 4],
    time: i64,
    writer: &[u8],
    key: &[u8],
    vlen: u32,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(REC_HEADER + writer.len() + key.len());
    out.extend_from_slice(&magic);
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(key.len() as u32).to_le_bytes());
    out.extend_from_slice(&vlen.to_le_bytes());
    out.extend_from_slice(&time.to_le_bytes());
    out.push(writer.len() as u8);
    out.extend_from_slice(writer);
    out.extend_from_slice(key);
    out
}

/// A whole recipe record with its CRC: the head, then `u64 total` and the hashes.
pub(crate) fn recipe_record(
    time: i64,
    writer: &[u8],
    key: &[u8],
    total: u64,
    hashes: &[Hash],
) -> Vec<u8> {
    let vlen = 8 + 32 * hashes.len();
    let mut out = record_head(MAGIC_RECIPE, time, writer, key, vlen as u32);
    out.reserve(vlen);
    out.extend_from_slice(&total.to_le_bytes());
    for h in hashes {
        out.extend_from_slice(h);
    }
    let crc = crc32c(&out[8..]);
    out[4..8].copy_from_slice(&crc.to_le_bytes());
    out
}

/// The fixed fields of a block record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BlockHead {
    pub magic: [u8; 4],
    pub crc: u32,
    pub s: u32,
    pub r: u32,
    pub flags: u8,
    pub hash: Hash,
}

impl BlockHead {
    /// `1 <= s <= r <= blockMax`, flags 0 or 1, and `s == r` without compression.
    pub fn plausible(&self, block_max: u32) -> bool {
        (1..=self.r).contains(&self.s)
            && self.r <= block_max
            && self.flags <= FLAG_ZSTD
            && (self.flags == FLAG_ZSTD || self.s == self.r)
    }
}

/// A block record's 49 header bytes, with its CRC computed over the header's bytes 8.. and
/// `stored`.
pub(crate) fn block_head(r: u32, flags: u8, hash: &Hash, stored: &[u8]) -> [u8; BLOCK_HEADER] {
    let mut h = [0u8; BLOCK_HEADER];
    h[..4].copy_from_slice(&MAGIC_BLOCK);
    h[8..12].copy_from_slice(&(stored.len() as u32).to_le_bytes());
    h[12..16].copy_from_slice(&r.to_le_bytes());
    h[16] = flags;
    h[17..49].copy_from_slice(hash);
    let crc = Crc::new().update(&h[8..]).update(stored).finish();
    h[4..8].copy_from_slice(&crc.to_le_bytes());
    h
}

pub(crate) fn parse_block_header(h: &[u8; BLOCK_HEADER]) -> BlockHead {
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&h[17..49]);
    BlockHead {
        magic: [h[0], h[1], h[2], h[3]],
        crc: u32_at(h, 4),
        s: u32_at(h, 8),
        r: u32_at(h, 12),
        flags: h[16],
        hash,
    }
}

/// A span header for a body of `len` bytes.
pub(crate) fn span_head(len: u64) -> [u8; SPAN_HEADER] {
    let mut h = [0u8; SPAN_HEADER];
    h[..4].copy_from_slice(&MAGIC_SPAN);
    h[8..16].copy_from_slice(&len.to_le_bytes());
    let crc = crc32c(&h[8..16]);
    h[4..8].copy_from_slice(&crc.to_le_bytes());
    h
}

/// A span header's magic and body length, or `None` if its CRC does not match.
pub(crate) fn parse_span_header(h: &[u8; SPAN_HEADER]) -> Option<([u8; 4], u64)> {
    let len = u64::from_le_bytes(h[8..16].try_into().ok()?);
    (crc32c(&h[8..16]) == u32_at(h, 4)).then_some(([h[0], h[1], h[2], h[3]], len))
}

fn u32_at(h: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([h[i], h[i + 1], h[i + 2], h[i + 3]])
}

fn i64_at(h: &[u8], i: usize) -> i64 {
    let mut t = [0u8; 8];
    t.copy_from_slice(&h[i..i + 8]);
    i64::from_le_bytes(t)
}

pub(crate) fn parse_record_header(h: &[u8; REC_HEADER]) -> Head {
    Head {
        magic: [h[0], h[1], h[2], h[3]],
        crc: u32_at(h, 4),
        klen: u32_at(h, 8),
        vlen: u32_at(h, 12),
        time: i64_at(h, 16),
        wlen: h[24],
    }
}

/// Append one value (kind 1) or recipe (kind 2) hint entry.
pub(crate) fn push_hint_entry(
    out: &mut Vec<u8>,
    kind: u8,
    rec_off: u64,
    key: &[u8],
    vlen: u32,
    time: i64,
    writer: &[u8],
) {
    out.push(kind);
    out.extend_from_slice(&rec_off.to_le_bytes());
    out.extend_from_slice(&(key.len() as u32).to_le_bytes());
    out.extend_from_slice(&vlen.to_le_bytes());
    out.extend_from_slice(&time.to_le_bytes());
    out.push(writer.len() as u8);
    out.extend_from_slice(writer);
    out.extend_from_slice(key);
}

/// Append one block hint entry (kind 3).
pub(crate) fn push_hint_block(
    out: &mut Vec<u8>,
    rec_off: u64,
    s: u32,
    r: u32,
    flags: u8,
    h: &Hash,
) {
    out.push(KIND_BLOCK);
    out.extend_from_slice(&rec_off.to_le_bytes());
    out.extend_from_slice(&s.to_le_bytes());
    out.extend_from_slice(&r.to_le_bytes());
    out.push(flags);
    out.extend_from_slice(h);
}

/// One value or recipe hint entry header (after the kind byte).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HintHead {
    pub off: u64,
    pub klen: u32,
    pub vlen: u32,
    pub time: i64,
    pub wlen: u8,
}

pub(crate) fn parse_hint_header(h: &[u8; HINT_HEADER]) -> HintHead {
    let mut o = [0u8; 8];
    o.copy_from_slice(&h[0..8]);
    HintHead {
        off: u64::from_le_bytes(o),
        klen: u32_at(h, 8),
        vlen: u32_at(h, 12),
        time: i64_at(h, 16),
        wlen: h[24],
    }
}

/// One block hint entry (after the kind byte): record offset, s, r, flags, hash.
pub(crate) fn parse_hint_block(h: &[u8; HINT_BLOCK]) -> (u64, u32, u32, u8, Hash) {
    let mut o = [0u8; 8];
    o.copy_from_slice(&h[0..8]);
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&h[17..49]);
    (
        u64::from_le_bytes(o),
        u32_at(h, 8),
        u32_at(h, 12),
        h[16],
        hash,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // the worked examples in ecd-store.md §Pack file format, §Hint file format
    #[test]
    fn examples_from_the_spec() {
        let mut rec = record_head(MAGIC, 1, b"ci", b"ci/o", 3);
        rec.extend_from_slice(b"xyz");
        let crc = crc32c(&rec[8..]);
        rec[4..8].copy_from_slice(&crc.to_le_bytes());
        let want: Vec<u8> = [
            &b"EKV1"[..],
            &crc.to_le_bytes(),
            &[4, 0, 0, 0, 3, 0, 0, 0],
            &[1, 0, 0, 0, 0, 0, 0, 0],
            &[2],
            b"ci",
            b"ci/o",
            b"xyz",
        ]
        .concat();
        assert_eq!(rec, want);
        assert_eq!(crc, SPEC_CRC, "{crc:#010x}");
        let h: [u8; REC_HEADER] = rec[..REC_HEADER].try_into().unwrap();
        let h = parse_record_header(&h);
        assert_eq!(
            (h.magic, h.klen, h.vlen, h.time, h.wlen),
            (MAGIC, 4, 3, 1, 2)
        );
        assert_eq!((h.head_len(), h.rec_len()), (31, 34));

        let mut hint = Vec::new();
        push_hint_entry(&mut hint, KIND_VALUE, 7, b"ci/o", 3, 1, b"ci");
        assert_eq!(hint[0], KIND_VALUE);
        let hh: [u8; HINT_HEADER] = hint[1..=HINT_HEADER].try_into().unwrap();
        let hh = parse_hint_header(&hh);
        assert_eq!(
            (hh.off, hh.klen, hh.vlen, hh.time, hh.wlen),
            (7, 4, 3, 1, 2)
        );
        assert_eq!(&hint[1 + HINT_HEADER..], b"cici/o");

        // the local hint example: EKH2, then the entry of `PUT k 3` at offset 0, time 0
        let mut hint = HINT_MAGIC.to_vec();
        push_hint_entry(&mut hint, KIND_VALUE, 0, b"k", 3, 0, b"");
        let want: Vec<u8> = [
            &b"EKH2"[..],
            &[1],
            &[0; 8],
            &[1, 0, 0, 0, 3, 0, 0, 0],
            &[0; 8],
            &[0],
            b"k",
        ]
        .concat();
        assert_eq!(hint, want);
        assert_eq!(hint.len(), 31);
    }

    #[test]
    fn blocks_spans_and_recipes() {
        let hash = *blake3::hash(b"abc").as_bytes();
        let head = block_head(3, 0, &hash, b"abc");
        let bh = parse_block_header(&head);
        assert_eq!(
            (bh.magic, bh.s, bh.r, bh.flags, bh.hash),
            (MAGIC_BLOCK, 3, 3, 0, hash)
        );
        assert_eq!(
            bh.crc,
            Crc::new().update(&head[8..]).update(b"abc").finish()
        );
        assert!(bh.plausible(16_384));
        assert!(
            !BlockHead { s: 2, ..bh }.plausible(16_384),
            "raw needs s == r"
        );
        assert!(
            BlockHead {
                s: 2,
                flags: 1,
                ..bh
            }
            .plausible(16_384)
        );
        assert!(!BlockHead { s: 0, ..bh }.plausible(16_384));
        assert!(!BlockHead { flags: 2, ..bh }.plausible(16_384));
        assert!(
            !BlockHead {
                r: 3,
                s: 4,
                flags: 1,
                ..bh
            }
            .plausible(16_384)
        );

        let span = span_head(100);
        assert_eq!(parse_span_header(&span), Some((MAGIC_SPAN, 100)));
        let mut bad = span;
        bad[8] ^= 1;
        assert_eq!(parse_span_header(&bad), None);

        let rec = recipe_record(5, b"", b"k", 4000, &[hash, hash]);
        assert_eq!(rec.len(), REC_HEADER + 1 + 8 + 64);
        let hh = parse_record_header(rec[..REC_HEADER].try_into().unwrap());
        assert_eq!((hh.magic, hh.vlen, hh.time), (MAGIC_RECIPE, 72, 5));
        assert_eq!(hh.crc, crc32c(&rec[8..]));

        let mut entry = Vec::new();
        push_hint_block(&mut entry, 9, 2, 3, 1, &hash);
        assert_eq!(entry.len(), 50);
        assert_eq!(entry[0], KIND_BLOCK);
        let parsed = parse_hint_block(entry[1..].try_into().unwrap());
        assert_eq!(parsed, (9, 2, 3, 1, hash));
    }

    /// `tests/vectors/ecd-store.toml`: the B2 records, spans and hint entries.
    #[test]
    fn spec_vectors() {
        let file = ekacache_testkit::vectors::VectorFile::load("ecd-store");
        let hash = |s: &str| -> Hash {
            let b = ekacache_testkit::vectors::decode_hex(s).unwrap();
            b.try_into().unwrap()
        };
        for v in file.of_kind("value", 1) {
            let (key, val, writer) = (v.bytes("key"), v.bytes("value"), v.bytes("writer"));
            let mut rec = record_head(MAGIC, v.int("time"), writer, key, val.len() as u32);
            rec.extend_from_slice(val);
            let crc = crc32c(&rec[8..]);
            rec[4..8].copy_from_slice(&crc.to_le_bytes());
            assert_eq!(rec, v.hex("record"), "{}", v.label());
        }
        for v in file.of_kind("recipe", 2) {
            let hs: Vec<Hash> = v.strs("hashes").into_iter().map(hash).collect();
            let rec = recipe_record(
                v.int("time"),
                v.bytes("writer"),
                v.bytes("key"),
                v.int("total") as u64,
                &hs,
            );
            assert_eq!(rec, v.hex("record"), "{}", v.label());
        }
        for v in file.of_kind("block", 2) {
            let raw = match v.opt_bytes("raw") {
                Some(_) => v.hex("raw"),
                None => v.bytes("raw_repeat").repeat(v.usize("raw_count")),
            };
            let h = hash(v.str("hash"));
            assert_eq!(*blake3::hash(&raw).as_bytes(), h, "{}", v.label());
            let rec = v.hex("record");
            let head = parse_block_header(rec[..BLOCK_HEADER].try_into().unwrap());
            let stored = &rec[BLOCK_HEADER..];
            assert_eq!(
                (head.magic, head.s as usize, head.r as usize, head.hash),
                (MAGIC_BLOCK, stored.len(), raw.len(), h),
                "{}",
                v.label()
            );
            assert!(head.plausible(16_384), "{}", v.label());
            assert_eq!(i64::from(head.flags), v.int("flags"));
            if head.flags == 0 {
                let mut want = block_head(raw.len() as u32, 0, &h, &raw).to_vec();
                want.extend_from_slice(&raw);
                assert_eq!(rec, want, "{}", v.label());
            } else {
                assert_eq!(
                    rec[..BLOCK_HEADER],
                    block_head(raw.len() as u32, 1, &h, stored),
                    "{}",
                    v.label()
                );
                let got = zstd::bulk::decompress(stored, raw.len()).unwrap();
                assert_eq!(got, raw, "{}", v.label());
            }
        }
        for v in file.of_kind("span", 2) {
            let len = v.int("len") as u64;
            let head = span_head(len);
            assert_eq!(head.to_vec(), v.hex("header"), "{}", v.label());
            assert_eq!(parse_span_header(&head), Some((MAGIC_SPAN, len)));
        }
        for v in file.of_kind("hint", 2) {
            let mut entry = Vec::new();
            let off = v.int("off") as u64;
            match v.int("entry_kind") {
                2 => push_hint_entry(
                    &mut entry,
                    KIND_RECIPE,
                    off,
                    v.bytes("key"),
                    v.int("vlen") as u32,
                    v.int("time"),
                    v.bytes("writer"),
                ),
                3 => {
                    let h = hash(v.str("hash"));
                    let (s, r) = (v.int("s") as u32, v.int("r") as u32);
                    push_hint_block(&mut entry, off, s, r, v.int("flags") as u8, &h);
                    let parsed = parse_hint_block(entry[1..].try_into().unwrap());
                    assert_eq!(parsed, (off, s, r, v.int("flags") as u8, h));
                }
                k => panic!("entry kind {k}"),
            }
            assert_eq!(entry, v.hex("entry"), "{}", v.label());
        }
    }

    const SPEC_CRC: u32 = 0x7b50_9868;
}
