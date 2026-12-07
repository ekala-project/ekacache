//! Reading: `Get`, the value reader and its integrity checks (`ecd-store.md` §Reading, §Get,
//! §Recency, §Integrity; adopted Q-STORE-6; recipes and blocks B2, adopted 2026-12-05;
//! `spec/blocks.qnt` actions `doGet`, `doDangle`).

use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::FileExt;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};

use super::pack::{Bloc, Loc};
use super::record::{
    BLOCK_HEADER, FLAG_ZSTD, Hash, MAGIC, MAGIC_BLOCK, MAGIC_RECIPE, REC_HEADER,
    parse_block_header, parse_record_header,
};
use super::write::rec_offset;
use super::{INLINE_MAX, MAX_VALUE, Shared};
use crate::crc32c::Crc;

/// The error a [`ValueReader`] returns when the record is bad.
const CRC_MSG: &str = "crc mismatch";

/// Is `e` a [`ValueReader`]'s integrity failure (as opposed to an I/O error)?
pub fn is_crc_error(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::InvalidData && e.to_string() == CRC_MSG
}

fn crc_error() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, CRC_MSG)
}

/// A value or recipe record is bad: drop the entry if it still points at it, count, log
/// `crc <key>: mismatch in pack %06d`.
fn record_failed(s: &Shared, key: &[u8], loc: &Loc) {
    {
        let mut inner = s.write();
        if inner.index.get(key) == Some(loc) {
            inner.unindex(key);
        }
    }
    s.crc_errors.fetch_add(1, Ordering::Relaxed);
    let mut msg = b"crc ".to_vec();
    msg.extend_from_slice(key);
    msg.extend_from_slice(format!(": mismatch in pack {:06}", loc.pack).as_bytes());
    s.log.log(&msg);
}

/// A block record is bad: drop the block entry if it still points at it, count, log
/// `crc <key>: block <hex> mismatch in pack %06d`. The key's entry stays.
fn block_failed(s: &Shared, key: &[u8], h: &Hash, b: &Bloc) {
    {
        let mut inner = s.write();
        if inner.blocks.get(h) == Some(b) {
            inner.unindex_block(h);
        }
    }
    s.crc_errors.fetch_add(1, Ordering::Relaxed);
    let mut msg = b"crc ".to_vec();
    msg.extend_from_slice(key);
    msg.extend_from_slice(b": block ");
    for x in h {
        msg.extend_from_slice(format!("{x:02x}").as_bytes());
    }
    msg.extend_from_slice(format!(" mismatch in pack {:06}", b.pack).as_bytes());
    s.log.log(&msg);
}

/// What the reader of a value record checks it against, and how far it got.
#[derive(Debug, Clone)]
struct Check {
    store: Weak<Shared>,
    key: Box<[u8]>,
    writer: Box<[u8]>,
    loc: Loc,
    rec_off: u64,
    /// the CRC so far and the record's, once the head was read
    crc: Option<(Crc, u32)>,
}

/// One block of a recipe, as it was under the lock.
#[derive(Debug, Clone)]
struct Blk {
    file: Arc<File>,
    hash: Hash,
    b: Bloc,
}

/// Where a [`ValueReader`]'s bytes come from.
#[derive(Debug, Clone)]
enum Src {
    /// a value record: the value at `off` in `file`
    Record {
        file: Arc<File>,
        off: u64,
        check: Check,
    },
    /// a recipe: its blocks in value order; `cur` holds the raw bytes of `blocks[next - 1]`
    Blocks {
        store: Weak<Shared>,
        key: Box<[u8]>,
        blocks: Arc<[Blk]>,
        next: usize,
        cur: Vec<u8>,
        at: usize,
    },
}

/// A positional reader over one value (Go's `io.SectionReader` over the pack fd). It holds the
/// packs' descriptors, so it keeps working after a pack is demoted or evicted.
///
/// For a value record, the first read checks the record's head against the index; every byte
/// read goes into the CRC, and the read that would return the last bytes of the value fails
/// instead if the CRC does not match. For a recipe, each block record is read and checked whole
/// before any of its bytes are returned. A failure drops the entry and is logged, once.
#[derive(Debug, Clone)]
pub struct ValueReader {
    len: u64,
    pos: u64,
    bad: bool,
    src: Src,
}

impl ValueReader {
    /// The promised length (`val.Size()`).
    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Bytes not read yet.
    pub fn remaining(&self) -> u64 {
        self.len - self.pos
    }

    /// The record is bad: report it once.
    fn fail(&mut self, block: Option<usize>) -> io::Error {
        if !self.bad {
            self.bad = true;
            match &self.src {
                Src::Record { check, .. } => {
                    if let Some(s) = check.store.upgrade() {
                        record_failed(&s, &check.key, &check.loc);
                    }
                }
                Src::Blocks {
                    store, key, blocks, ..
                } => {
                    if let (Some(s), Some(b)) = (store.upgrade(), block.and_then(|i| blocks.get(i)))
                    {
                        block_failed(&s, key, &b.hash, &b.b);
                    }
                }
            }
        }
        crc_error()
    }

    fn read_record(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Src::Record { file, check, .. } = &mut self.src else {
            return Err(crc_error());
        };
        if check.crc.is_none() {
            match start(file, check, self.len) {
                Ok(true) => {}
                Ok(false) => return Err(self.fail(None)),
                Err(e) => return Err(e),
            }
        }
        let Src::Record { file, off, check } = &mut self.src else {
            return Err(crc_error());
        };
        let left = self.len - self.pos;
        let want = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        let n = if want == 0 {
            0
        } else {
            match file.read_at(&mut buf[..want], *off + self.pos)? {
                0 => return Err(self.fail(None)),
                n => n,
            }
        };
        let Some((crc, want_crc)) = check.crc else {
            return Err(self.fail(None));
        };
        let crc = crc.update(&buf[..n]);
        check.crc = Some((crc, want_crc));
        if self.pos + n as u64 == self.len && crc.finish() != want_crc {
            return Err(self.fail(None));
        }
        self.pos += n as u64;
        Ok(n)
    }

    fn read_blocks(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Src::Blocks {
            blocks,
            next,
            cur,
            at,
            ..
        } = &mut self.src
        else {
            return Err(crc_error());
        };
        if buf.is_empty() {
            return Ok(0);
        }
        if *at == cur.len() {
            let Some(b) = blocks.get(*next) else {
                return Ok(0);
            };
            let i = *next;
            match load_block(b) {
                Ok(Some(raw)) => {
                    *cur = raw;
                    *at = 0;
                    *next += 1;
                }
                Ok(None) => return Err(self.fail(Some(i))),
                Err(e) => return Err(e),
            }
        }
        let Src::Blocks { cur, at, .. } = &mut self.src else {
            return Err(crc_error());
        };
        let n = buf.len().min(cur.len() - *at);
        buf[..n].copy_from_slice(&cur[*at..*at + n]);
        *at += n;
        self.pos += n as u64;
        Ok(n)
    }
}

/// Read the value record's head and compare it with the index entry; start the CRC.
/// `Ok(false)` if the head does not match or the pack is too short.
fn start(file: &File, c: &mut Check, len: u64) -> io::Result<bool> {
    let head_len = REC_HEADER + c.writer.len() + c.key.len();
    let mut head = vec![0u8; head_len];
    if let Err(e) = file.read_exact_at(&mut head, c.rec_off) {
        // a pack shorter than the index says: a short value, as before
        return if e.kind() == io::ErrorKind::UnexpectedEof {
            Ok(false)
        } else {
            Err(e)
        };
    }
    let mut fixed = [0u8; REC_HEADER];
    fixed.copy_from_slice(&head[..REC_HEADER]);
    let h = parse_record_header(&fixed);
    let ok = h.magic == MAGIC
        && h.klen as usize == c.key.len()
        && u64::from(h.vlen) == len
        && usize::from(h.wlen) == c.writer.len()
        && head[REC_HEADER..REC_HEADER + c.writer.len()] == c.writer[..]
        && head[REC_HEADER + c.writer.len()..] == c.key[..];
    if !ok {
        return Ok(false);
    }
    c.crc = Some((Crc::new().update(&head[8..]), h.crc));
    Ok(true)
}

/// Read one block record whole and check it against its entry; its raw bytes, or `None` if it
/// is bad (or the pack is too short).
fn load_block(blk: &Blk) -> io::Result<Option<Vec<u8>>> {
    let b = &blk.b;
    let mut rec = vec![0u8; BLOCK_HEADER + b.s as usize];
    if let Err(e) = blk.file.read_exact_at(&mut rec, u64::from(b.off)) {
        return if e.kind() == io::ErrorKind::UnexpectedEof {
            Ok(None)
        } else {
            Err(e)
        };
    }
    let mut hdr = [0u8; BLOCK_HEADER];
    hdr.copy_from_slice(&rec[..BLOCK_HEADER]);
    let h = parse_block_header(&hdr);
    if h.magic != MAGIC_BLOCK
        || h.s != b.s
        || h.r != b.r
        || h.flags != b.flags
        || h.hash != blk.hash
        || Crc::new().update(&rec[8..]).finish() != h.crc
    {
        return Ok(None);
    }
    let stored = &rec[BLOCK_HEADER..];
    if h.flags & FLAG_ZSTD == 0 {
        if h.s != h.r {
            return Ok(None);
        }
        rec.drain(..BLOCK_HEADER);
        return Ok(Some(rec));
    }
    match zstd::bulk::decompress(stored, h.r as usize) {
        Ok(raw) if raw.len() == h.r as usize => Ok(Some(raw)),
        _ => Ok(None),
    }
}

impl Read for ValueReader {
    /// `pread` at the current position. `Ok(0)` at the end of the value; a pack shorter than the
    /// index says, or a record that fails its check, is an [`is_crc_error`] error.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.bad {
            return Err(crc_error());
        }
        match self.src {
            Src::Record { .. } => self.read_record(buf),
            Src::Blocks { .. } => self.read_blocks(buf),
        }
    }
}

/// A recipe's checked contents: `T` and the hashes.
fn read_recipe(
    s: &Shared,
    file: &File,
    key: &[u8],
    writer: &[u8],
    l: &Loc,
    rec_off: u64,
) -> Option<(u64, Vec<Hash>)> {
    let head_len = REC_HEADER + writer.len() + key.len();
    let mut rec = vec![0u8; head_len + l.len as usize];
    if let Err(e) = file.read_exact_at(&mut rec, rec_off) {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            record_failed(s, key, l);
        }
        return None;
    }
    let mut fixed = [0u8; REC_HEADER];
    fixed.copy_from_slice(&rec[..REC_HEADER]);
    let h = parse_record_header(&fixed);
    let val = &rec[head_len..];
    let ok = h.magic == MAGIC_RECIPE
        && h.klen as usize == key.len()
        && h.vlen == l.len
        && usize::from(h.wlen) == writer.len()
        && rec[REC_HEADER..REC_HEADER + writer.len()] == writer[..]
        && rec[REC_HEADER + writer.len()..head_len] == key[..]
        && Crc::new().update(&rec[8..]).finish() == h.crc
        && val.len() >= 40
        && (val.len() - 8).is_multiple_of(32);
    let total = val
        .get(..8)
        .and_then(|t| t.try_into().ok())
        .map_or(0, u64::from_le_bytes);
    if !ok || total <= INLINE_MAX as u64 || total > MAX_VALUE as u64 {
        record_failed(s, key, l);
        return None;
    }
    let hashes = val[8..]
        .chunks_exact(32)
        .map(|c| {
            let mut h = [0u8; 32];
            h.copy_from_slice(c);
            h
        })
        .collect();
    Some((total, hashes))
}

/// The second half of a recipe lookup: read and check the recipe without the lock, then look
/// its blocks up under the shared lock. A missing block counts as dangling and unindexes the
/// key if its entry is unchanged; blocks whose `r` do not sum to `T` are a recipe failure.
/// `touch` moves the recency of every block pack (GET and HAS, not read-ahead).
fn resolve_recipe(
    s: &Shared,
    file: &File,
    key: &[u8],
    writer: &[u8],
    l: &Loc,
    rec_off: u64,
    touch: bool,
) -> Option<(u64, Vec<Blk>)> {
    let (total, hashes) = read_recipe(s, file, key, writer, l, rec_off)?;
    let inner = s.read();
    let mut out = Vec::with_capacity(hashes.len());
    let mut sum = 0u64;
    for h in &hashes {
        let found = inner
            .blocks
            .get(h)
            .and_then(|b| inner.packs.get(&b.pack).map(|p| (*b, p)));
        let Some((b, p)) = found else {
            drop(inner);
            s.dangling.fetch_add(1, Ordering::Relaxed);
            let mut inner = s.write();
            if inner.index.get(key) == Some(l) {
                inner.unindex(key);
            }
            return None;
        };
        sum += u64::from(b.r);
        out.push(Blk {
            file: Arc::clone(&p.file),
            hash: *h,
            b,
        });
    }
    if sum != total {
        drop(inner);
        record_failed(s, key, l);
        return None;
    }
    if touch {
        let mut seen: Vec<u32> = Vec::new();
        for b in &out {
            if !seen.contains(&b.b.pack) {
                seen.push(b.b.pack);
                if let Some(p) = inner.packs.get(&b.b.pack) {
                    s.touch(p);
                }
            }
        }
    }
    Some((total, out))
}

/// Is `key` indexed in a pack that exists and, for a recipe, are all its blocks? Reads and
/// checks the recipe, as HAS does; no recency effect (`ecd-remote.md` §Read-ahead, B2).
pub(crate) fn contains(s: &Shared, key: &[u8]) -> bool {
    let (l, file, writer, rec_off) = {
        let inner = s.read();
        let Some(l) = inner.index.get(key).copied() else {
            return false;
        };
        let Some(p) = inner.packs.get(&l.pack) else {
            return false;
        };
        if !l.recipe {
            return true;
        }
        (
            l,
            Arc::clone(&p.file),
            inner.writer(l.writer).to_vec(),
            rec_offset(&inner, key, &l),
        )
    };
    resolve_recipe(s, &file, key, &writer, &l, rec_off, false).is_some()
}

/// `Get(key)`: under the read lock, touch the pack. A value record's reader is returned at
/// once; a recipe is read and checked without the lock and its blocks looked up (§Get). Does
/// not check `closed`.
pub(crate) fn get(s: &Arc<Shared>, key: &[u8]) -> Option<ValueReader> {
    let (l, file, writer, rec_off) = {
        let inner = s.read();
        let l = *inner.index.get(key)?;
        let p = inner.packs.get(&l.pack)?;
        s.touch(p);
        (
            l,
            Arc::clone(&p.file),
            Box::<[u8]>::from(inner.writer(l.writer)),
            rec_offset(&inner, key, &l),
        )
    };
    if !l.recipe {
        return Some(ValueReader {
            len: u64::from(l.len),
            pos: 0,
            bad: false,
            src: Src::Record {
                file,
                off: u64::from(l.off),
                check: Check {
                    store: Arc::downgrade(s),
                    key: key.into(),
                    writer,
                    loc: l,
                    rec_off,
                    crc: None,
                },
            },
        });
    }
    let (total, blocks) = resolve_recipe(s, &file, key, &writer, &l, rec_off, true)?;
    Some(ValueReader {
        len: total,
        pos: 0,
        bad: false,
        src: Src::Blocks {
            store: Arc::downgrade(s),
            key: key.into(),
            blocks: blocks.into(),
            next: 0,
            cur: Vec::new(),
            at: 0,
        },
    })
}
