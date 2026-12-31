//! Reading: `Get`, the value reader and its integrity checks (`ecd-store.md` §Reading, §Get,
//! §Recency, §Integrity; adopted Q-STORE-6; recipes and blocks B2, adopted 2026-12-05;
//! `spec/blocks.qnt` actions `doGet`, `doDangle`).
//!
//! A recipe's blocks that lie back to back in one pack (a fresh PUT writes them so) are read with
//! one `pread` of up to [`RUN_MAX`] bytes, and each block's record is still checked on its own
//! slice before any of its bytes are delivered. Compressed blocks are decoded with one zstd
//! context per thread, straight into the caller's buffer when it has room
//! (`implementation/16-performance.md` A1). The bytes delivered, the errors, and the reads they
//! come on are those of reading one block at a time.
//!
//! [`ValueReader::next_frame`] hands a recipe's blocks out as zstd frames instead, for a framed
//! value (`ecd-protocol.md` §GET, `ecd-remote.md` §Bodies): the stored frame of a compressed
//! block, a raw-block frame ([`zpool::push_raw_frame`]) around a block stored raw. Adopted
//! 2026-12-08: a compressed block's frame is sent without being decoded, as it was checked when
//! it was written (§Integrity, §Put step 2).

use std::cell::RefCell;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::FileExt;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};

use zstd::bulk::Decompressor;

use super::pack::{Bloc, Loc};
use super::record::{
    BLOCK_HEADER, BlockHead, FLAG_ZSTD, Hash, MAGIC, MAGIC_BLOCK, MAGIC_RECIPE, REC_HEADER,
    parse_block_header, parse_record_header,
};
use super::write::rec_offset;
use super::{INLINE_MAX, MAX_VALUE, Shared, zpool};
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
    key: Arc<[u8]>,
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
    /// a recipe: its blocks in value order
    Blocks(Recipe),
}

/// The most a coalesced read of back-to-back block records takes in one `pread`. 128 KiB, not
/// 256: with 256 KiB `store/get/1M-random` (raw blocks, checked after the read) was slower than
/// one read per block, and smaller runs gained nothing on compressed values.
const RUN_MAX: usize = 128 << 10;

/// A recipe's blocks and how far they were read.
#[derive(Debug, Clone)]
struct Recipe {
    store: Weak<Shared>,
    key: Arc<[u8]>,
    blocks: Arc<[Blk]>,
    /// the first block none of whose bytes were delivered
    next: usize,
    /// the raw bytes of `blocks[next - 1]` when the caller's buffer could not take them whole;
    /// `cur[..at]` were delivered
    cur: Vec<u8>,
    at: usize,
    /// block records read with one `pread`: `run[..held.len]` are the bytes at `held.off` in
    /// the pack file of `blocks[held.from]`
    run: Vec<u8>,
    held: Option<Held>,
    /// cleared once a coalesced read fails: from then on each block is read alone
    coalesce: bool,
}

/// What [`Recipe::run`] holds.
#[derive(Debug, Clone, Copy)]
struct Held {
    from: usize,
    off: u64,
    len: usize,
}

/// Why [`Recipe::read`] stopped without delivering a byte.
#[derive(Debug)]
enum Stop {
    /// block `i` is bad, or its record runs past the end of the pack
    Bad(usize),
    Io(io::Error),
}

/// Bytes of `b`'s record.
fn rec_len(b: &Blk) -> usize {
    BLOCK_HEADER + b.b.s as usize
}

/// Does `b`'s record start where `a`'s ends, in the same pack?
fn follows(a: &Blk, b: &Blk) -> bool {
    a.b.pack == b.b.pack
        && Arc::ptr_eq(&a.file, &b.file)
        && u64::from(a.b.off) + rec_len(a) as u64 == u64::from(b.b.off)
}

impl Recipe {
    fn new(store: Weak<Shared>, key: Arc<[u8]>, blocks: Arc<[Blk]>) -> Recipe {
        Recipe {
            store,
            key,
            blocks,
            next: 0,
            cur: Vec::new(),
            at: 0,
            run: Vec::new(),
            held: None,
            coalesce: true,
        }
    }

    /// Fill `buf` with the next bytes of the value: what is left of `cur`, then whole blocks,
    /// then the start of the block that does not fit. A block that fails after some bytes went
    /// into `buf` ends the read before it, and the next read fails at it.
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, Stop> {
        let mut n = 0;
        if self.at < self.cur.len() {
            n = buf.len().min(self.cur.len() - self.at);
            buf[..n].copy_from_slice(&self.cur[self.at..self.at + n]);
            self.at += n;
        }
        while n < buf.len() && self.next < self.blocks.len() {
            match self.deliver(self.next, &mut buf[n..]) {
                Ok(k) => {
                    n += k;
                    self.next += 1;
                }
                Err(_) if n > 0 => break,
                Err(e) => return Err(e),
            }
        }
        Ok(n)
    }

    /// Block `i` into `out`: its raw bytes if they fit, else the first `out.len()` of them
    /// with the rest kept in `cur`. How many bytes went into `out`.
    fn deliver(&mut self, i: usize, out: &mut [u8]) -> Result<usize, Stop> {
        let (h, at) = self.record(i)?;
        let Some(stored) = self.run.get(at..at + h.s as usize) else {
            return Err(Stop::Bad(i));
        };
        let r = h.r as usize;
        if r <= out.len() {
            return if decode(&h, stored, &mut out[..r]) {
                Ok(r)
            } else {
                Err(Stop::Bad(i))
            };
        }
        self.cur.resize(r, 0);
        if !decode(&h, stored, &mut self.cur) {
            self.cur.clear();
            self.at = 0;
            return Err(Stop::Bad(i));
        }
        let k = out.len();
        out.copy_from_slice(&self.cur[..k]);
        self.at = k;
        Ok(k)
    }

    /// Block `next` appended to `out` as one zstd frame, its record checked as
    /// [`Recipe::deliver`] checks it; its raw length. A compressed block is not decoded
    /// (§Integrity, adopted 2026-12-08).
    fn frame(&mut self, out: &mut Vec<u8>) -> Result<u32, Stop> {
        let i = self.next;
        let (h, at) = self.record(i)?;
        let Some(stored) = self.run.get(at..at + h.s as usize) else {
            return Err(Stop::Bad(i));
        };
        if h.flags & FLAG_ZSTD == 0 {
            zpool::push_raw_frame(out, stored);
        } else {
            out.extend_from_slice(stored);
        }
        self.next += 1;
        Ok(h.r)
    }

    /// Block `i`'s record, read if `run` does not hold it, and checked (§Integrity): its header
    /// and where its stored bytes start in `run`.
    fn record(&mut self, i: usize) -> Result<(BlockHead, usize), Stop> {
        let start = if let Some(start) = self.blocks.get(i).and_then(|b| self.held_at(b)) {
            start
        } else {
            self.fill(i)?;
            0
        };
        let blk = self.blocks.get(i).ok_or(Stop::Bad(i))?;
        self.run
            .get(start..start + rec_len(blk))
            .and_then(|rec| check_block(rec, blk))
            .map(|h| (h, start + BLOCK_HEADER))
            .ok_or(Stop::Bad(i))
    }

    /// Where `blk`'s record starts in `run`, if `run` holds all of it.
    fn held_at(&self, blk: &Blk) -> Option<usize> {
        let h = self.held?;
        let from = self.blocks.get(h.from)?;
        let start = u64::from(blk.b.off).checked_sub(h.off)?;
        let end = start + rec_len(blk) as u64;
        (Arc::ptr_eq(&from.file, &blk.file) && end <= h.len as u64).then_some(start as usize)
    }

    /// Read block `i`'s record into `run` with one `pread`, together with those of the blocks
    /// after it that follow it in the same pack, up to [`RUN_MAX`] bytes. When a coalesced read
    /// fails, block `i` is read again alone and every later block is read alone too, so that a
    /// pack cut short, or an I/O error, is met at the block it hits, as block by block.
    fn fill(&mut self, i: usize) -> Result<(), Stop> {
        self.held = None;
        let Some(blk) = self.blocks.get(i) else {
            return Err(Stop::Bad(i));
        };
        loop {
            let mut len = rec_len(blk);
            let mut end = i + 1;
            if self.coalesce {
                while let (Some(a), Some(b)) = (self.blocks.get(end - 1), self.blocks.get(end)) {
                    if !follows(a, b) || len + rec_len(b) > RUN_MAX {
                        break;
                    }
                    len += rec_len(b);
                    end += 1;
                }
            }
            if self.run.len() < len {
                self.run.resize(len, 0);
            }
            let off = u64::from(blk.b.off);
            match blk.file.read_exact_at(&mut self.run[..len], off) {
                Ok(()) => {
                    self.held = Some(Held { from: i, off, len });
                    return Ok(());
                }
                Err(_) if end > i + 1 => self.coalesce = false,
                // a pack shorter than the block entry says: a bad block
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Err(Stop::Bad(i)),
                Err(e) => return Err(Stop::Io(e)),
            }
        }
    }
}

/// Check one block record (`49 + s` bytes) against its entry: the magic, that `s`, `r`, flags
/// and hash are the entry's, the CRC, and `s == r` when it is not compressed. Its header if it
/// is good.
fn check_block(rec: &[u8], blk: &Blk) -> Option<BlockHead> {
    let hdr: &[u8; BLOCK_HEADER] = rec.get(..BLOCK_HEADER)?.try_into().ok()?;
    let h = parse_block_header(hdr);
    let b = &blk.b;
    let ok = h.magic == MAGIC_BLOCK
        && h.s == b.s
        && h.r == b.r
        && h.flags == b.flags
        && h.hash == blk.hash
        && Crc::new().update(&rec[8..]).finish() == h.crc
        && (h.flags & FLAG_ZSTD != 0 || h.s == h.r);
    ok.then_some(h)
}

/// The raw bytes of a checked block into `out`, which is `r` bytes long. False if a compressed
/// block does not decode to exactly `r` bytes.
fn decode(h: &BlockHead, stored: &[u8], out: &mut [u8]) -> bool {
    if h.flags & FLAG_ZSTD == 0 {
        if stored.len() != out.len() {
            return false;
        }
        out.copy_from_slice(stored);
        return true;
    }
    unzstd(stored, out)
}

thread_local! {
    /// The zstd context blocks read on this thread are decoded with: made on first use and
    /// kept, where `bulk::decompress` made and freed one per block.
    static DCTX: RefCell<Option<Decompressor<'static>>> = const { RefCell::new(None) };
}

/// Decode `stored` into `out`; true if it decodes to exactly `out.len()` bytes. As with
/// `bulk::decompress(stored, out.len())`, any valid frame is accepted.
pub(super) fn unzstd(stored: &[u8], out: &mut [u8]) -> bool {
    let want = out.len();
    let mut run = |d: &mut Decompressor<'static>| matches!(d.decompress_to_buffer(stored, &mut *out), Ok(n) if n == want);
    let reused = DCTX.try_with(|cell| {
        let mut slot = cell.try_borrow_mut().ok()?;
        if slot.is_none() {
            *slot = Decompressor::new().ok();
        }
        slot.as_mut().map(&mut run)
    });
    match reused {
        Ok(Some(ok)) => ok,
        // no context kept on this thread: a fresh one, as before; failing to make one is a bad
        // block, as it was
        _ => Decompressor::new().is_ok_and(|mut d| run(&mut d)),
    }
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

    /// Is the value a recipe (B2), so that [`ValueReader::next_frame`] applies?
    pub fn is_recipe(&self) -> bool {
        matches!(self.src, Src::Blocks(_))
    }

    /// For a recipe, before any byte of it was read: check the next block's record (§Integrity:
    /// the record whole, its entry and its CRC; adopted 2026-12-08, a compressed block is not
    /// decoded, as its frame was checked when it was written) and append it to `out` as one
    /// zstd frame: the stored frame of a compressed block, a raw-block frame around a block stored raw (`ecd-protocol.md` §GET,
    /// `ecd-remote.md` §Bodies: "the stored compressed blocks as frames"). `Ok(false)` once
    /// every block is appended. A bad block fails as a read does; nothing of it is appended.
    pub fn next_frame(&mut self, out: &mut Vec<u8>) -> io::Result<bool> {
        if self.bad {
            return Err(crc_error());
        }
        let Src::Blocks(bs) = &mut self.src else {
            return Err(crc_error());
        };
        if bs.at != bs.cur.len() {
            // part of a block was read: the frames would not start at a block boundary
            return Err(io::Error::other("next_frame after a partial read"));
        }
        if bs.next >= bs.blocks.len() {
            return Ok(false);
        }
        match bs.frame(out) {
            Ok(r) => {
                self.pos += u64::from(r);
                Ok(true)
            }
            Err(Stop::Bad(i)) => Err(self.fail(Some(i))),
            Err(Stop::Io(e)) => Err(e),
        }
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
                Src::Blocks(bs) => {
                    if let (Some(s), Some(b)) =
                        (bs.store.upgrade(), block.and_then(|i| bs.blocks.get(i)))
                    {
                        block_failed(&s, &bs.key, &b.hash, &b.b);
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
        if check.crc.is_none() && self.pos == 0 && buf.len() as u64 >= self.len {
            match read_whole(file, check, self.len, buf) {
                Ok(Some(true)) => {
                    self.pos = self.len;
                    return Ok(buf.len().min(self.len as usize));
                }
                Ok(Some(false)) => return Err(self.fail(None)),
                Ok(None) => {}
                Err(e) => return Err(e),
            }
        }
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
        let Src::Blocks(bs) = &mut self.src else {
            return Err(crc_error());
        };
        match bs.read(buf) {
            Ok(n) => {
                self.pos += n as u64;
                Ok(n)
            }
            Err(Stop::Bad(i)) => Err(self.fail(Some(i))),
            Err(Stop::Io(e)) => Err(e),
        }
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
    let Some(want) = head_matches(&head, c, len) else {
        return Ok(false);
    };
    c.crc = Some((Crc::new().update(&head[8..]), want));
    Ok(true)
}

/// Does a value record's head (bytes 0 .. `25 + w + k`) match the index entry? Its CRC if so.
fn head_matches(head: &[u8], c: &Check, len: u64) -> Option<u32> {
    let fixed: &[u8; REC_HEADER] = head.get(..REC_HEADER)?.try_into().ok()?;
    let h = parse_record_header(fixed);
    let ok = h.magic == MAGIC
        && h.klen as usize == c.key.len()
        && u64::from(h.vlen) == len
        && usize::from(h.wlen) == c.writer.len()
        && head.len() == REC_HEADER + c.writer.len() + c.key.len()
        && head[REC_HEADER..REC_HEADER + c.writer.len()] == c.writer[..]
        && head[REC_HEADER + c.writer.len()..] == c.key[..];
    ok.then_some(h.crc)
}

/// The first read of a value record that asks for all of it (16-performance A6): head and
/// value in one `pread`, then the checks `start` and the reads after it would make, in the
/// same order. `Ok(None)` if the pack is shorter than the record: the caller reads as before,
/// so a short pack fails exactly where it did.
fn read_whole(file: &File, c: &mut Check, len: u64, buf: &mut [u8]) -> io::Result<Option<bool>> {
    let head_len = REC_HEADER + c.writer.len() + c.key.len();
    let n = usize::try_from(len).unwrap_or(usize::MAX);
    let mut rec = vec![0u8; head_len + n];
    match file.read_exact_at(&mut rec, c.rec_off) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let (head, value) = rec.split_at(head_len);
    let Some(want) = head_matches(head, c, len) else {
        return Ok(Some(false));
    };
    let crc = Crc::new().update(&head[8..]).update(value);
    c.crc = Some((crc, want));
    if crc.finish() != want {
        return Ok(Some(false));
    }
    buf[..n].copy_from_slice(value);
    Ok(Some(true))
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
            Src::Blocks(_) => self.read_blocks(buf),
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
    let (ikey, l, file, writer, rec_off) = {
        let inner = s.read();
        // the index's own key, shared rather than copied (16-performance A4)
        let (ikey, l) = inner.index.get_key_value(key)?;
        let l = *l;
        let p = inner.packs.get(&l.pack)?;
        s.touch(p);
        (
            Arc::clone(ikey),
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
                    key: Arc::clone(&ikey),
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
        src: Src::Blocks(Recipe::new(Arc::downgrade(s), ikey, blocks.into())),
    })
}

#[cfg(test)]
mod tests {
    // a panic is the failure report
    #![allow(clippy::unwrap_used)]

    use std::os::unix::fs::FileExt as _;

    use super::super::record::block_head;
    use super::*;

    /// A pack file being built: its descriptor, as the store's readers hold it, and its bytes.
    struct Pack {
        id: u32,
        file: Arc<File>,
        bytes: Vec<u8>,
    }

    impl Pack {
        fn new(id: u32) -> Pack {
            Pack {
                id,
                file: Arc::new(tempfile::tempfile().unwrap()),
                bytes: Vec::new(),
            }
        }

        /// Append `raw` as a block record (zstd if that is shorter, as a writer stores it).
        fn add(&mut self, raw: &[u8]) -> Blk {
            let z = zstd::bulk::compress(raw, 1).unwrap();
            if z.len() < raw.len() {
                self.add_stored(raw.len() as u32, FLAG_ZSTD, blake3::hash(raw).into(), &z)
            } else {
                self.add_stored(raw.len() as u32, 0, blake3::hash(raw).into(), raw)
            }
        }

        /// Append a block record of these fields, with a good CRC.
        fn add_stored(&mut self, r: u32, flags: u8, hash: Hash, stored: &[u8]) -> Blk {
            let off = self.bytes.len() as u32;
            self.bytes
                .extend_from_slice(&block_head(r, flags, &hash, stored));
            self.bytes.extend_from_slice(stored);
            Blk {
                file: Arc::clone(&self.file),
                hash,
                b: Bloc {
                    pack: self.id,
                    off,
                    s: stored.len() as u32,
                    r,
                    flags,
                },
            }
        }

        fn gap(&mut self, n: usize) {
            self.bytes.resize(self.bytes.len() + n, 0xAA);
        }

        fn write(&self) {
            self.file.set_len(0).unwrap();
            self.file.write_all_at(&self.bytes, 0).unwrap();
        }
    }

    /// `n` bytes: compressible text when `text`, else noise.
    fn bytes(seed: u64, n: usize, text: bool) -> Vec<u8> {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut v = Vec::with_capacity(n + 64);
        while v.len() < n {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            if text {
                v.extend_from_slice(format!("{} /nix/store/abc-gcc/lib\n", x % 97).as_bytes());
            } else {
                v.push((x >> 24) as u8);
            }
        }
        v.truncate(n);
        v
    }

    fn reader(blks: &[Blk]) -> Recipe {
        Recipe::new(Weak::new(), Arc::from(&b"k"[..]), blks.into())
    }

    /// Read `bs` to the end, or to its first failure, `step` bytes at a time: the bytes and the
    /// failure.
    fn drain(bs: &mut Recipe, step: usize) -> (Vec<u8>, Option<Stop>) {
        let mut out = Vec::new();
        let mut buf = vec![0u8; step];
        loop {
            match bs.read(&mut buf) {
                Ok(0) => return (out, None),
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(e) => return (out, Some(e)),
            }
        }
    }

    /// The runs a reader over `blks` reads, as `(first block, offset, bytes)`: one byte at a
    /// time, so that each read touches one block and every run is seen.
    fn runs(blks: &[Blk]) -> Vec<(usize, u64, usize)> {
        let mut bs = reader(blks);
        let mut seen = Vec::new();
        while let Ok(1) = bs.read(&mut [0]) {
            if let Some(h) = bs.held
                && seen.last() != Some(&(h.from, h.off, h.len))
            {
                seen.push((h.from, h.off, h.len));
            }
        }
        seen
    }

    fn bad(stop: Option<&Stop>) -> Option<usize> {
        match stop {
            Some(Stop::Bad(i)) => Some(*i),
            _ => None,
        }
    }

    /// Mixed blocks of 2 KiB to 16 KiB: text (stored as zstd) and noise (raw).
    fn mixed(p: &mut Pack, n: usize) -> (Vec<Blk>, Vec<Vec<u8>>) {
        let raws: Vec<Vec<u8>> = (0..n)
            .map(|i| bytes(i as u64, 2048 + (i * 3001) % 14_337, i % 3 != 0))
            .collect();
        let blks = raws.iter().map(|r| p.add(r)).collect();
        (blks, raws)
    }

    // the records of a fresh PUT lie back to back: one pread for all of them, at any read size
    #[test]
    fn back_to_back_blocks_are_read_with_one_pread() {
        let mut p = Pack::new(1);
        let (blks, raws) = mixed(&mut p, 30);
        p.write();
        assert!(blks.iter().any(|b| b.b.flags == FLAG_ZSTD));
        assert!(blks.iter().any(|b| b.b.flags == 0));
        assert!(p.bytes.len() < RUN_MAX);
        assert_eq!(runs(&blks), [(0, 0, p.bytes.len())]);
        let want = raws.concat();
        for step in [1, 7, 1000, 4096, 16_384, 16_385, 65_536, 1 << 20] {
            let (out, stop) = drain(&mut reader(&blks), step);
            assert!(stop.is_none(), "step {step}");
            assert_eq!(out, want, "step {step}");
        }
    }

    // a run ends at RUN_MAX bytes, at a gap between records and at another pack
    #[test]
    fn runs_end_at_run_max_a_gap_and_another_pack() {
        let mut p = Pack::new(1);
        let mut q = Pack::new(2);
        // raw blocks of 4096 bytes: 4145-byte records, RUN_MAX / 4145 to a run
        let raws: Vec<Vec<u8>> = (0..120).map(|i| bytes(i, 4096, false)).collect();
        let mut blks = Vec::new();
        for (i, r) in raws.iter().enumerate() {
            if i == 100 {
                p.gap(10);
            }
            blks.push(if i < 110 { p.add(r) } else { q.add(r) });
        }
        p.write();
        q.write();
        assert!(blks.iter().all(|b| b.b.flags == 0 && b.b.s == 4096));
        let rec = 4145;
        for step in [4096, 256 << 10, 1 << 20] {
            let (out, stop) = drain(&mut reader(&blks), step);
            assert!(stop.is_none(), "step {step}");
            assert_eq!(out, raws.concat(), "step {step}");
        }
        let per = RUN_MAX / rec;
        assert!(per < 50);
        let mut want: Vec<_> = (0..100)
            .step_by(per)
            .map(|i| (i, (i * rec) as u64, per.min(100 - i) * rec))
            .collect();
        want.push((100, 100 * rec as u64 + 10, 10 * rec));
        want.push((110, 0, 10 * rec));
        assert_eq!(runs(&blks), want);
    }

    // a block named again is served from the run that holds it; a run follows the recipe, so
    // it ends where the next block named is not the next record
    #[test]
    fn a_repeated_block_is_served_from_the_run() {
        let mut p = Pack::new(1);
        let (blks, raws) = mixed(&mut p, 3);
        p.write();
        let order = [0, 1, 0, 1, 1, 2, 2, 0];
        let value: Vec<Blk> = order.iter().map(|&i| blks[i].clone()).collect();
        let want: Vec<u8> = order.iter().flat_map(|&i| raws[i].clone()).collect();
        for step in [1, 5000, 1 << 20] {
            let (out, stop) = drain(&mut reader(&value), step);
            assert!(stop.is_none(), "step {step}");
            assert_eq!(out, want, "step {step}");
        }
        assert_eq!(
            runs(&value),
            [
                (0, 0, rec_len(&blks[0]) + rec_len(&blks[1])),
                (5, u64::from(blks[2].b.off), rec_len(&blks[2])),
                (7, 0, rec_len(&blks[0])),
            ]
        );
    }

    // a pack that ends inside a run: the coalesced read comes up short, and the blocks are read
    // one by one from there, so the bytes before the missing block are delivered and the
    // failure is that block's
    #[test]
    fn a_coalesced_read_cut_short_falls_back_to_single_blocks() {
        // 4145-byte records, RUN_MAX / 4145 to a run: a cut in the first run and one in a later
        // run; `whole` blocks are read in whole runs before the cut's run comes up short
        let per = RUN_MAX / 4145;
        assert!(per < 80);
        for cut_block in [12, 80] {
            let whole = cut_block / per * per;
            let mut p = Pack::new(1);
            let raws: Vec<Vec<u8>> = (0..100).map(|i| bytes(i, 4096, false)).collect();
            let blks: Vec<Blk> = raws.iter().map(|r| p.add(r)).collect();
            p.bytes.truncate(blks[cut_block].b.off as usize + 49 + 1000);
            p.write();
            for step in [1000, 4096, 256 << 10, 1 << 20] {
                let mut bs = reader(&blks);
                let (out, stop) = drain(&mut bs, step);
                assert_eq!(out, raws[..cut_block].concat(), "step {step}");
                assert_eq!(bad(stop.as_ref()), Some(cut_block), "step {step}");
                assert!(!bs.coalesce, "step {step}");
                // the next read fails at the same block
                assert_eq!(bad(bs.read(&mut [0; 10]).err().as_ref()), Some(cut_block));
            }
            // the runs before the cut are read whole, then one block at a time up to it
            let mut want: Vec<_> = (0..whole)
                .step_by(per)
                .map(|i| (i, (i * 4145) as u64, per * 4145))
                .collect();
            want.extend((whole..cut_block).map(|i| (i, i as u64 * 4145, 4145)));
            assert_eq!(runs(&blks), want, "cut in block {cut_block}");
        }
    }

    // a bad block in the middle of a run fails at that block, after the bytes of the blocks
    // before it, whatever the read size: a bad CRC, and frames that decode to fewer or more
    // bytes than the record says
    #[test]
    fn a_bad_block_in_the_middle_of_a_run_fails_at_it() {
        for mangle in ["crc", "short-frame", "long-frame"] {
            let mut p = Pack::new(1);
            let raws: Vec<Vec<u8>> = (0..20).map(|i| bytes(i, 6000, i % 2 == 0)).collect();
            let mut blks = Vec::new();
            for (i, r) in raws.iter().enumerate() {
                if i == 9 && mangle != "crc" {
                    // a record with a good CRC whose frame does not decode to its r bytes
                    let frame = zstd::bulk::compress(&r[..3000], 1).unwrap();
                    let claim = if mangle == "short-frame" { 6000 } else { 2000 };
                    let h = blake3::hash(r).into();
                    blks.push(p.add_stored(claim, FLAG_ZSTD, h, &frame));
                } else {
                    blks.push(p.add(r));
                }
            }
            if mangle == "crc" {
                p.bytes[blks[9].b.off as usize + 49 + 7] ^= 1;
            }
            p.write();
            assert!(follows(&blks[8], &blks[9]) && follows(&blks[9], &blks[10]));
            for step in [1, 1000, 2000, 6000, 7000, 256 << 10] {
                let mut bs = reader(&blks);
                let (out, stop) = drain(&mut bs, step);
                assert_eq!(out, raws[..9].concat(), "{mangle} step {step}");
                assert_eq!(bad(stop.as_ref()), Some(9), "{mangle} step {step}");
                assert_eq!(bad(bs.read(&mut [0; 10]).err().as_ref()), Some(9));
            }
            // one pread for the whole run, the bad block in it
            assert_eq!(runs(&blks), [(0, 0, p.bytes.len())], "{mangle}");
        }
    }

    // through the ValueReader: the bytes before the bad block, then the failure, which sticks
    #[test]
    fn a_failed_block_fails_every_later_read() {
        let mut p = Pack::new(1);
        let (blks, raws) = mixed(&mut p, 5);
        p.bytes[blks[3].b.off as usize + 20] ^= 1;
        p.write();
        let mut v = ValueReader {
            len: raws.iter().map(|r| r.len() as u64).sum(),
            pos: 0,
            bad: false,
            src: Src::Blocks(reader(&blks)),
        };
        let mut out = Vec::new();
        let e = v.read_to_end(&mut out).unwrap_err();
        assert!(is_crc_error(&e));
        assert_eq!(out, raws[..3].concat());
        assert_eq!(v.remaining(), v.len() - out.len() as u64);
        assert!(is_crc_error(&v.read(&mut [0; 10]).unwrap_err()));
    }
}
