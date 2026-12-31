//! `putBlocks`: a value longer than `INLINE_MAX` is cut into content-defined blocks and written
//! as one span holding its new block records and its recipe record (`ecd-store.md` §Cutting
//! blocks, §Pack file format, §Put; B2, adopted 2026-12-05; `spec/blocks.qnt` actions
//! `doReserve`, `doWrite`, `doPublish`, `doFail`).
//!
//! The steps: cut and hash without the lock (0); probe the block index under the shared lock
//! (1); compress the blocks the probe did not find, without the lock (2); under the exclusive
//! lock decide again which blocks are fresh, reserve the span and write its header (3); write
//! the block records and the recipe without the lock (4); publish under the lock (5). A spooled
//! body keeps its compressed blocks in a second unlinked spool, so the RAM a PUT holds stays
//! below `SPOOL_MIN` plus 32 bytes per block. Step 2 uses one compression context
//! from the store's pool ([`super::zpool`]) for all of the PUT's blocks, and checks its frames
//! with the thread's decompression context (`read::unzstd`).
//!
//! Adopted 2026-12-08: step 2 decodes each frame and compares it with its block before keeping
//! it (a frame that does not decode back is logged, counted in `verify_errors`, and the block
//! is stored raw), then takes the frame's CRC32C; step 4 fails if the bytes it writes no longer
//! have that CRC. So a stored frame is known to decode to its block, and reads that send frames
//! need not decode them (`ecd-store.md` §Put step 2, §Integrity).

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::sync::atomic::Ordering;

use super::chunk::{self, Params};
use super::pack::{Bloc, Loc};
use super::record::{
    BLOCK_HEADER, FLAG_ZSTD, Hash, MAGIC_SPAN_DEAD, REC_HEADER, SPAN_HEADER, block_head,
    recipe_record, span_head,
};
use super::write::{
    Body, Range, end_reservation, index, kick_if_over, publish_failed, release, reserve_range,
    seal_if_done,
};
use super::{BLOCK_MAX, Shared, zpool};
use crate::crc32c::crc32c;
use crate::goerr::GoErr;
use crate::gofs;

/// The chunker's parameters: min 2 KiB, a cut when the top 11 bits are zero, max 16 KiB.
pub(crate) fn params() -> Params {
    Params::with_average(4096)
}

/// One block of the value: where it is in the body, how long, its hash.
#[derive(Debug, Clone, Copy)]
struct Cut {
    off: u64,
    len: u32,
    hash: Hash,
}

/// How a fresh block will be stored.
#[derive(Debug)]
enum Stored {
    /// flag 0: its raw bytes, read again from the body
    Raw,
    /// flag 1: a zstd frame in memory, checked in step 2, and its CRC32C
    Mem { z: Vec<u8>, crc: u32 },
    /// flag 1: a zstd frame in the second spool at `off`, checked in step 2, and its CRC32C
    Spool { off: u64, len: u32, crc: u32 },
}

impl Stored {
    fn len(&self, raw: u32) -> u32 {
        match self {
            Stored::Raw => raw,
            Stored::Mem { z, .. } => z.len() as u32,
            Stored::Spool { len, .. } => *len,
        }
    }

    fn flags(&self) -> u8 {
        if matches!(self, Stored::Raw) {
            0
        } else {
            FLAG_ZSTD
        }
    }
}

/// A block record the span will hold.
struct Fresh {
    cut: Cut,
    stored: Stored,
}

/// The body's bytes, in memory or in the spool.
fn read_at(body: &Body, off: u64, buf: &mut [u8]) -> Result<(), GoErr> {
    match body {
        Body::Mem(b) => {
            let lo = usize::try_from(off).unwrap_or(usize::MAX);
            match b.get(lo..lo.saturating_add(buf.len())) {
                Some(src) => {
                    buf.copy_from_slice(src);
                    Ok(())
                }
                None => Err(GoErr::eof()),
            }
        }
        Body::Spool { file, name } => file
            .read_exact_at(buf, off)
            .map_err(|e| GoErr::path("read", name, &e)),
    }
}

/// Step 0: the blocks of the body, in order, with their hashes.
fn cut_body(body: &Body, size: u64) -> Result<Vec<Cut>, GoErr> {
    let p = params();
    let mut out = Vec::with_capacity(usize::try_from(size / 4096 + 1).unwrap_or(0));
    let mut push = |off: u64, b: &[u8]| {
        out.push(Cut {
            off,
            len: b.len() as u32,
            hash: *blake3::hash(b).as_bytes(),
        });
    };
    match body {
        Body::Mem(b) => {
            let mut off = 0u64;
            for blk in chunk::blocks(
                &b[..usize::try_from(size).unwrap_or(b.len()).min(b.len())],
                p,
            ) {
                push(off, blk);
                off += blk.len() as u64;
            }
        }
        Body::Spool { .. } => {
            // a window over the spool, refilled whenever less than a whole block is left
            const WINDOW: usize = 1 << 20;
            let mut buf: Vec<u8> = Vec::with_capacity(WINDOW + BLOCK_MAX);
            let mut base = 0u64; // the body offset of buf[0]
            let mut start = 0usize;
            loop {
                if buf.len() - start < BLOCK_MAX && base + (buf.len() as u64) < size {
                    buf.drain(..start);
                    base += start as u64;
                    start = 0;
                    let have = buf.len();
                    let want = (WINDOW + BLOCK_MAX - have)
                        .min(usize::try_from(size - base - have as u64).unwrap_or(usize::MAX));
                    buf.resize(have + want, 0);
                    read_at(body, base + have as u64, &mut buf[have..])?;
                }
                if start == buf.len() {
                    break;
                }
                let n = chunk::cut(&buf[start..], p);
                push(base + start as u64, &buf[start..start + n]);
                start += n;
            }
        }
    }
    Ok(out)
}

/// The distinct hashes of `cuts`, each with its first cut, in order of first appearance.
fn distinct(cuts: &[Cut]) -> Vec<Cut> {
    let mut seen = HashSet::with_capacity(cuts.len());
    cuts.iter()
        .filter(|c| seen.insert(c.hash))
        .copied()
        .collect()
}

/// 64 lowercase hex digits.
fn hex(h: &Hash) -> Vec<u8> {
    h.iter()
        .flat_map(|x| format!("{x:02x}").into_bytes())
        .collect()
}

/// Step 2's state for one PUT: the contexts it took from the pool and its buffers.
struct Compress<'a> {
    s: &'a Shared,
    key: &'a [u8],
    zc: Option<zstd::bulk::Compressor<'static>>,
    /// the block's raw bytes, its frame, and the frame decoded again
    buf: Vec<u8>,
    z: Vec<u8>,
    back: Vec<u8>,
    spool: Option<(File, Vec<u8>, u64)>,
}

impl<'a> Compress<'a> {
    fn new(s: &'a Shared, key: &'a [u8]) -> Compress<'a> {
        Compress {
            s,
            key,
            zc: s.zpool.compressor(),
            buf: Vec::with_capacity(BLOCK_MAX),
            z: Vec::with_capacity(zstd::zstd_safe::compress_bound(BLOCK_MAX)),
            back: vec![0; BLOCK_MAX],
            spool: None,
        }
    }

    /// Compress one block at zstd level 1; keep the frame only if it is shorter and decodes
    /// back to exactly the block (adopted 2026-12-08). Without a context (none could be made)
    /// the block is stored raw.
    fn block(&mut self, body: &Body, c: &Cut) -> Result<Stored, GoErr> {
        self.buf.resize(c.len as usize, 0);
        read_at(body, c.off, &mut self.buf)?;
        let Some(zc) = self.zc.as_mut() else {
            return Ok(Stored::Raw);
        };
        if !zpool::compress_into(zc, &self.buf, &mut self.z) || self.z.len() >= self.buf.len() {
            return Ok(Stored::Raw);
        }
        #[cfg(test)]
        tests::maybe_break(&mut self.z, self.buf.len());
        self.back.resize(self.buf.len(), 0);
        if !super::read::unzstd(&self.z, &mut self.back) || self.back != self.buf {
            self.s.verify_errors.fetch_add(1, Ordering::Relaxed);
            let mut msg = b"put ".to_vec();
            msg.extend_from_slice(self.key);
            msg.extend_from_slice(b": block ");
            msg.extend_from_slice(&hex(&c.hash));
            msg.extend_from_slice(b" does not decode, stored raw");
            self.s.log.log(&msg);
            return Ok(Stored::Raw);
        }
        let crc = crc32c(&self.z);
        let z = &self.z[..];
        match body {
            Body::Mem(_) => Ok(Stored::Mem { z: z.to_vec(), crc }),
            Body::Spool { .. } => {
                if self.spool.is_none() {
                    let (f, name) = super::write::create_spool(self.s)?;
                    self.spool = Some((f, name, 0));
                }
                let Some((f, name, end)) = self.spool.as_mut() else {
                    return Ok(Stored::Raw);
                };
                f.write_all(z).map_err(|e| GoErr::path("write", name, &e))?;
                let at = *end;
                *end += z.len() as u64;
                Ok(Stored::Spool {
                    off: at,
                    len: z.len() as u32,
                    crc,
                })
            }
        }
    }
}

impl Drop for Compress<'_> {
    fn drop(&mut self) {
        if let Some(c) = self.zc.take() {
            self.s.zpool.give_compressor(c);
        }
    }
}

/// `putBlocks`, all five steps.
pub(crate) fn put_blocks(
    s: &Shared,
    key: &[u8],
    size: i64,
    body: &Body,
    writer: &[u8],
) -> Result<(), GoErr> {
    let prep = prepare(s, key, size, body)?;
    let mut span = reserve(s, prep, key, size, writer)?;
    let res = span.write_all(body);
    publish(s, span, res)
}

/// What steps 0-2 leave for step 3.
pub(crate) struct Prep {
    cuts: Vec<Cut>,
    uniq: Vec<Cut>,
    probed: Vec<Cut>,
    compressed: HashMap<Hash, Stored>,
    spool: Option<(File, Vec<u8>, u64)>,
}

/// Steps 0-2: cut and hash, probe, compress.
pub(crate) fn prepare(s: &Shared, key: &[u8], size: i64, body: &Body) -> Result<Prep, GoErr> {
    // 0. cut and hash, without the lock
    let cuts = cut_body(body, size as u64)?;
    let uniq = distinct(&cuts);

    // 1. probe, under the shared lock
    let probed: Vec<Cut> = {
        let inner = s.read();
        uniq.iter()
            .filter(|c| {
                inner
                    .blocks
                    .get(&c.hash)
                    .is_none_or(|b| inner.packs.get(&b.pack).is_none_or(|p| p.tier > 0))
            })
            .copied()
            .collect()
    };

    // 2. compress and check, without the lock, with one pair of contexts for all the blocks
    let mut compressed: HashMap<Hash, Stored> = HashMap::with_capacity(probed.len());
    let mut spool = None;
    if !probed.is_empty() {
        let mut step = Compress::new(s, key);
        for c in &probed {
            compressed.insert(c.hash, step.block(body, c)?);
        }
        spool = step.spool.take();
    }
    Ok(Prep {
        cuts,
        uniq,
        probed,
        compressed,
        spool,
    })
}

/// A reserved span: its header is written, its records are written by [`Span::write_next`].
pub(crate) struct Span {
    range: Range,
    /// the span's length, header included
    n: i64,
    fresh: Vec<Fresh>,
    hashes: Vec<Hash>,
    spool: Option<(File, Vec<u8>, u64)>,
    key: Vec<u8>,
    writer: Vec<u8>,
    size: i64,
    rec_head: usize,
    recipe_len: usize,
    /// records written so far (blocks, then the recipe)
    done: usize,
    /// where the next record goes
    at: u64,
    placed: Vec<(Hash, Bloc)>,
    /// raw bytes of the blocks written, for the error message
    written: u64,
}

/// Step 3, under the exclusive lock: decide again which blocks are fresh, reserve the span and
/// write its header.
pub(crate) fn reserve(
    s: &Shared,
    prep: Prep,
    key: &[u8],
    size: i64,
    writer: &[u8],
) -> Result<Span, GoErr> {
    let Prep {
        cuts,
        uniq,
        probed,
        mut compressed,
        spool,
    } = prep;
    let rec_head = REC_HEADER + writer.len() + key.len();
    let recipe_len = 8 + 32 * cuts.len();
    let mut inner = s.write();
    if inner.closed {
        return Err(GoErr::msg("store closed"));
    }
    let mut fresh: Vec<Fresh> = Vec::with_capacity(probed.len());
    for c in &uniq {
        if let Some(b) = inner.blocks.get(&c.hash)
            && let Some(p) = inner.packs.get(&b.pack)
            && p.tier == 0
        {
            // another PUT wrote it since the probe, or the probe found it: a reference counts
            // as a read (§Recency)
            s.touch(p);
            continue;
        }
        // evicted or demoted since the probe: stored raw
        let stored = compressed.remove(&c.hash).unwrap_or(Stored::Raw);
        fresh.push(Fresh { cut: *c, stored });
    }
    let blocks_len: u64 = fresh
        .iter()
        .map(|f| (BLOCK_HEADER as u32 + f.stored.len(f.cut.len)) as u64)
        .sum();
    let body_len = blocks_len + (rec_head + recipe_len) as u64;
    let n = (SPAN_HEADER as u64 + body_len) as i64;
    let range = reserve_range(s, &mut inner, n, writer, |_| span_head(body_len).to_vec());
    // a rotation queued the old pack's seal: it runs once the lock is released
    release(s, inner);
    let range = range?;
    let at = range.at + SPAN_HEADER as u64;
    let placed = Vec::with_capacity(fresh.len());
    Ok(Span {
        range,
        n,
        fresh,
        hashes: cuts.iter().map(|c| c.hash).collect(),
        spool,
        key: key.to_vec(),
        writer: writer.to_vec(),
        size,
        rec_head,
        recipe_len,
        done: 0,
        at,
        placed,
        written: 0,
    })
}

impl Span {
    /// The pack and offset of the span header.
    pub(crate) fn place(&self) -> (u32, u64) {
        (self.range.pack, self.range.at)
    }

    /// The span's length, header included.
    pub(crate) fn len(&self) -> i64 {
        self.n
    }

    /// The hashes of the block records the span holds, in order.
    pub(crate) fn fresh(&self) -> Vec<Hash> {
        self.fresh.iter().map(|f| f.cut.hash).collect()
    }

    /// The records of the span (its blocks, then the recipe) and how many are written.
    pub(crate) fn progress(&self) -> (usize, usize) {
        (self.fresh.len() + 1, self.done)
    }

    /// Append fresh block `i`'s record to `out`: its stored bytes (re-read from the body or the
    /// second spool, or the frame in memory), with its header and CRC. Adopted 2026-12-08: the
    /// frame must still be the one step 2 checked. Tested after the record's CRC is taken, so a
    /// change before that is caught here and one after it by the record's CRC when it is read.
    fn push_block(&self, i: usize, body: &Body, out: &mut Vec<u8>) -> Result<(), GoErr> {
        let Some(f) = self.fresh.get(i) else {
            return Err(GoErr::eof());
        };
        let start = out.len();
        let stored_len = f.stored.len(f.cut.len) as usize;
        out.resize(start + BLOCK_HEADER + stored_len, 0);
        let res = (|| {
            let stored = &mut out[start + BLOCK_HEADER..];
            match &f.stored {
                Stored::Raw => read_at(body, f.cut.off, stored)?,
                Stored::Mem { z, .. } => stored.copy_from_slice(z),
                Stored::Spool { off, .. } => match &self.spool {
                    Some((file, name, _)) => file
                        .read_exact_at(stored, *off)
                        .map_err(|e| GoErr::path("read", name, &e))?,
                    None => return Err(GoErr::eof()),
                },
            }
            let head = block_head(f.cut.len, f.stored.flags(), &f.cut.hash, stored);
            if let Stored::Mem { crc, .. } | Stored::Spool { crc, .. } = &f.stored
                && crc32c(stored) != *crc
            {
                let mut msg = b"block ".to_vec();
                msg.extend_from_slice(&hex(&f.cut.hash));
                msg.extend_from_slice(b" changed after its check");
                return Err(GoErr::Msg(msg));
            }
            out[start..start + BLOCK_HEADER].copy_from_slice(&head);
            Ok(())
        })();
        if res.is_err() {
            out.truncate(start);
        }
        res
    }

    /// Block `i`'s record was written at `self.at`: note where, and move on.
    fn placed_block(&mut self, i: usize) {
        let Some(f) = self.fresh.get(i) else {
            return;
        };
        let s = f.stored.len(f.cut.len);
        self.placed.push((
            f.cut.hash,
            Bloc {
                pack: self.range.pack,
                off: self.at as u32,
                s,
                r: f.cut.len,
                flags: f.stored.flags(),
            },
        ));
        self.written += u64::from(f.cut.len);
        self.at += (BLOCK_HEADER as u32 + s) as u64;
        self.done += 1;
    }

    /// The recipe record, the span's last.
    fn recipe(&self) -> Vec<u8> {
        recipe_record(
            self.range.time,
            &self.writer,
            &self.key,
            self.size as u64,
            &self.hashes,
        )
    }

    /// Step 4, without the lock: write the next record. `Ok(true)` once the recipe is written.
    pub(crate) fn write_next(&mut self, body: &Body) -> Result<bool, GoErr> {
        if self.done < self.fresh.len() {
            let mut rec = Vec::new();
            self.push_block(self.done, body, &mut rec)?;
            gofs::write_all_at(&self.range.file, &self.range.path, &rec, self.at).1?;
            self.placed_block(self.done);
            return Ok(false);
        }
        if self.done > self.fresh.len() {
            return Ok(true);
        }
        let recipe = self.recipe();
        gofs::write_all_at(&self.range.file, &self.range.path, &recipe, self.at).1?;
        self.at += recipe.len() as u64;
        self.done += 1;
        self.spool = None;
        Ok(true)
    }

    /// Step 4 all at once: the records that lie back to back go out in `pwrite`s of up to
    /// [`BATCH`] bytes, the recipe with the last of them (16-performance D2). The bytes are
    /// those of [`Span::write_next`] in a loop, and so are the errors and `<m>`: a record counts
    /// as written only once all its bytes are, and a record that cannot be built is met after
    /// the records before it were written.
    pub(crate) fn write_all(&mut self, body: &Body) -> Result<(), GoErr> {
        let mut batch: Vec<u8> = Vec::with_capacity(BATCH + BLOCK_HEADER + BLOCK_MAX);
        // records in the batch: block indexes, then the recipe (`None`)
        let mut held: Vec<(Option<usize>, usize)> = Vec::new();
        let mut i = self.done;
        loop {
            let built = match i.cmp(&self.fresh.len()) {
                std::cmp::Ordering::Less => {
                    let r = self.push_block(i, body, &mut batch);
                    held.push((Some(i), batch.len()));
                    i += 1;
                    r
                }
                std::cmp::Ordering::Equal => {
                    batch.extend_from_slice(&self.recipe());
                    held.push((None, batch.len()));
                    i += 1;
                    Ok(())
                }
                std::cmp::Ordering::Greater => Ok(()),
            };
            if let Err(e) = built {
                held.pop();
                self.flush(&batch, &held)?;
                return Err(e);
            }
            if batch.len() >= BATCH || i > self.fresh.len() {
                self.flush(&batch, &held)?;
                batch.clear();
                held.clear();
                if i > self.fresh.len() {
                    return Ok(());
                }
            }
        }
    }

    /// Write `batch` at `self.at`, then account for each record in it (ending at the offsets in
    /// `held`) whose bytes were all written.
    fn flush(&mut self, batch: &[u8], held: &[(Option<usize>, usize)]) -> Result<(), GoErr> {
        if batch.is_empty() {
            return Ok(());
        }
        let base = self.at;
        let (n, res) = gofs::write_all_at(&self.range.file, &self.range.path, batch, base);
        for &(rec, end) in held {
            if end as u64 > n {
                break;
            }
            if let Some(i) = rec {
                self.placed_block(i);
            } else {
                self.at = base + end as u64;
                self.done += 1;
                self.spool = None;
            }
        }
        res
    }
}

/// The most bytes of block records one `pwrite` of [`Span::write_all`] gathers (a record that
/// starts below it is finished in the same write).
const BATCH: usize = 256 << 10;

/// Step 5, under the exclusive lock: after a failed write (`res`) give the range back or mark
/// the span dead (`EKSD`); else index the new blocks (unless a tier-0 copy already is), then
/// the key, and seal the pack if this was its last reservation.
pub(crate) fn publish(s: &Shared, span: Span, res: Result<(), GoErr>) -> Result<(), GoErr> {
    let mut inner = s.write();
    let range = &span.range;
    end_reservation(&mut inner, range.pack);
    if let Err(e) = res {
        let r = (range.pack, &*range.file, &range.path[..], range.at, span.n);
        let e = publish_failed(
            s,
            &mut inner,
            r,
            MAGIC_SPAN_DEAD,
            &span.key,
            span.written,
            span.size,
            Some(e),
        );
        release(s, inner);
        return Err(e);
    }
    for (h, b) in span.placed {
        let index_it = inner
            .blocks
            .get(&h)
            .is_none_or(|old| inner.packs.get(&old.pack).is_none_or(|p| p.tier > 0));
        // else another PUT published the same block first: this copy is never indexed
        if index_it {
            inner.block_insert(&h, b);
        }
    }
    // the recipe is the last record: it starts where the blocks end
    let recipe_at = span.at - (span.rec_head + span.recipe_len) as u64;
    let loc = Loc {
        pack: range.pack,
        off: (recipe_at + span.rec_head as u64) as u32,
        len: span.recipe_len as u32,
        writer: range.writer,
        time: range.time,
        recipe: true,
    };
    index(s, &mut inner, &span.key, loc);
    seal_if_done(&mut inner, range.pack);
    kick_if_over(s, &inner);
    release(s, inner);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::io::Read;

    use super::*;
    use crate::log::Logger;
    use crate::store::{Store, StoreConfig, Tier};

    /// How the next frames step 2 makes are broken before they are checked.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Break {
        None,
        /// not a zstd frame at all
        Magic,
        /// a valid frame of the same length that decodes to other bytes
        OtherBytes,
    }

    thread_local! {
        static BREAK: Cell<(Break, u32)> = const { Cell::new((Break::None, 0)) };
    }

    pub(super) fn maybe_break(z: &mut Vec<u8>, raw_len: usize) {
        let (how, n) = BREAK.get();
        if n == 0 {
            return;
        }
        BREAK.set((how, n - 1));
        match how {
            Break::None => {}
            Break::Magic => z[0] ^= 0xff,
            Break::OtherBytes => *z = zstd::bulk::compress(&vec![b'q'; raw_len], 1).unwrap(),
        }
    }

    fn open(dir: &std::path::Path) -> (Store, crate::log::LogCapture) {
        let (logger, cap) = Logger::capture();
        let mut cfg = StoreConfig::new(vec![Tier {
            dir: dir.as_os_str().as_encoded_bytes().to_vec(),
            budget: 0,
        }]);
        cfg.logger = logger;
        (Store::open(cfg).unwrap(), cap)
    }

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

    fn read(s: &Store, key: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        s.get(key).unwrap().read_to_end(&mut out).unwrap();
        out
    }

    // ecd-store.md §Put step 2 (adopted 2026-12-08): a frame that does not decode back to its
    // block, or decodes to other bytes of the same length, is not stored; the block is
    // stored raw, counted and logged, and the value still reads back
    #[test]
    fn a_frame_that_does_not_decode_back_is_stored_raw() {
        for how in [Break::Magic, Break::OtherBytes] {
            let dir = tempfile::tempdir().unwrap();
            let (s, cap) = open(dir.path());
            let v = text(40_000);
            BREAK.set((how, 1));
            let body = s.read_body(v.len() as i64, &mut &v[..]).unwrap();
            s.put(b"o/t", v.len() as i64, body).unwrap();
            assert_eq!(BREAK.get().1, 0);
            assert_eq!(read(&s, b"o/t"), v);
            let snap = s.snapshot();
            let raw: Vec<_> = snap.blocks.iter().filter(|(_, b)| b.flags == 0).collect();
            assert_eq!(raw.len(), 1);
            assert!(snap.blocks.values().filter(|b| b.flags == 1).count() > 1);
            assert_eq!(s.verify_errors(), 1);
            let hex = String::from_utf8(hex(raw[0].0)).unwrap();
            assert_eq!(
                cap.strings(),
                [format!("put o/t: block {hex} does not decode, stored raw")]
            );
            assert_eq!(s.figures().verify_errors, 1);
        }
    }

    // §Put step 4: bytes that changed after step 2 checked them fail the PUT, and the span is
    // given back
    #[test]
    fn a_frame_changed_after_its_check_fails_the_put() {
        let dir = tempfile::tempdir().unwrap();
        let (s, _cap) = open(dir.path());
        let v = text(40_000);
        let body = Body::Mem(v.clone());
        let mut prep = prepare(&s.shared, b"o/t", v.len() as i64, &body).unwrap();
        let (hash, stored) = prep
            .compressed
            .iter_mut()
            .find(|(_, st)| matches!(st, Stored::Mem { .. }))
            .unwrap();
        let hash = *hash;
        if let Stored::Mem { z, .. } = stored {
            let i = z.len() / 2;
            z[i] ^= 1;
        }
        let mut span = reserve(&s.shared, prep, b"o/t", v.len() as i64, b"").unwrap();
        let res = loop {
            match span.write_next(&body) {
                Ok(true) => break Ok(()),
                Ok(false) => {}
                Err(e) => break Err(e),
            }
        };
        let e = publish(&s.shared, span, res).unwrap_err();
        let hex = String::from_utf8(hex(&hash)).unwrap();
        let text = String::from_utf8(e.text()).unwrap();
        assert!(text.starts_with("put o/t: wrote "), "{text}");
        assert!(
            text.ends_with(&format!(": block {hex} changed after its check")),
            "{text}"
        );
        assert!(s.get(b"o/t").is_none());
        assert_eq!(s.stats().keys, 0);
    }

    /// Step 4 of a PUT of `v` as `write_all` or as `write_next` in a loop: the error, if any,
    /// and the pack's bytes. `change` flips a byte of the `change`th compressed frame first.
    fn step4(v: &[u8], batched: bool, change: Option<usize>) -> (Option<String>, Vec<u8>) {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = StoreConfig::new(vec![Tier {
            dir: dir.path().as_os_str().as_encoded_bytes().to_vec(),
            budget: 0,
        }]);
        cfg.logger = Logger::capture().0;
        // the same write time in both runs
        cfg.clock = std::sync::Arc::new(crate::store::TestClock::fixed(1));
        let s = Store::open(cfg).unwrap();
        let body = Body::Mem(v.to_vec());
        let mut prep = prepare(&s.shared, b"o/t", v.len() as i64, &body).unwrap();
        if let Some(k) = change {
            // the kth fresh block in value order that is held as a frame
            let mut frames: Vec<_> = prep
                .probed
                .iter()
                .filter(|c| matches!(prep.compressed[&c.hash], Stored::Mem { .. }))
                .map(|c| c.hash)
                .collect();
            let h = frames.remove(k);
            if let Some(Stored::Mem { z, .. }) = prep.compressed.get_mut(&h) {
                z[3] ^= 1;
            }
        }
        let mut span = reserve(&s.shared, prep, b"o/t", v.len() as i64, b"").unwrap();
        let res = if batched {
            span.write_all(&body)
        } else {
            loop {
                match span.write_next(&body) {
                    Ok(true) => break Ok(()),
                    Ok(false) => {}
                    Err(e) => break Err(e),
                }
            }
        };
        let err = publish(&s.shared, span, res)
            .err()
            .map(|e| String::from_utf8(e.text()).unwrap());
        s.close().unwrap();
        (
            err,
            std::fs::read(dir.path().join("000001.pack")).unwrap_or_default(),
        )
    }

    // 16-performance D2: batched pwrites write the bytes one pwrite per record wrote, over
    // several batches, and fail with the same error and the same count of value bytes written
    #[test]
    fn batched_block_writes_match_one_write_per_record() {
        // low-entropy noise: every block compresses, and none repeats
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let v: Vec<u8> = (0..1 << 20)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                b'a' + (x >> 60) as u8
            })
            .collect();
        let (e1, p1) = step4(&v, true, None);
        let (e2, p2) = step4(&v, false, None);
        assert_eq!((e1, e2), (None, None));
        assert!(p1.len() > 2 * BATCH, "{}", p1.len());
        assert_eq!(p1, p2);
        for k in [0, 40, 70] {
            let (e1, _) = step4(&v, true, Some(k));
            let (e2, _) = step4(&v, false, Some(k));
            assert!(
                e1.as_deref()
                    .is_some_and(|e| e.contains("changed after its check"))
            );
            assert_eq!(e1, e2, "frame {k}");
        }
    }
}
