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
//! below `SPOOL_MIN` plus 32 bytes per block. Step 2 uses one compression context from the
//! store's pool ([`super::zpool`]) for all of the PUT's blocks.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Write;
use std::os::unix::fs::FileExt;

use super::chunk::{self, Params};
use super::pack::{Bloc, Loc};
use super::record::{
    BLOCK_HEADER, FLAG_ZSTD, Hash, MAGIC_SPAN_DEAD, REC_HEADER, SPAN_HEADER, block_head,
    recipe_record, span_head,
};
use super::write::{
    Body, Range, end_reservation, index, kick_if_over, presync_before_rotate, publish_failed,
    reserve_range, seal_if_done,
};
use super::{BLOCK_MAX, Shared, zpool};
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
    /// flag 1: a zstd frame in memory
    Mem(Vec<u8>),
    /// flag 1: a zstd frame in the second spool at `off`
    Spool { off: u64, len: u32 },
}

impl Stored {
    fn len(&self, raw: u32) -> u32 {
        match self {
            Stored::Raw => raw,
            Stored::Mem(z) => z.len() as u32,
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

/// Step 2: compress one block at zstd level 1 with `zc` into `z`; keep the frame only if it is
/// shorter. Without a context (none could be made) the block is stored raw.
#[allow(clippy::too_many_arguments)]
fn compress(
    body: &Body,
    c: &Cut,
    spool: &mut Option<(File, Vec<u8>, u64)>,
    s: &Shared,
    zc: Option<&mut zstd::bulk::Compressor<'static>>,
    buf: &mut Vec<u8>,
    z: &mut Vec<u8>,
) -> Result<Stored, GoErr> {
    buf.resize(c.len as usize, 0);
    read_at(body, c.off, buf)?;
    let Some(zc) = zc else {
        return Ok(Stored::Raw);
    };
    if !zpool::compress_into(zc, buf, z) || z.len() >= buf.len() {
        return Ok(Stored::Raw);
    }
    let z = &z[..];
    match body {
        Body::Mem(_) => Ok(Stored::Mem(z.to_vec())),
        Body::Spool { .. } => {
            if spool.is_none() {
                let (f, name) = super::write::create_spool(s)?;
                *spool = Some((f, name, 0));
            }
            let Some((f, name, end)) = spool.as_mut() else {
                return Ok(Stored::Raw);
            };
            f.write_all(z).map_err(|e| GoErr::path("write", name, &e))?;
            let at = *end;
            *end += z.len() as u64;
            Ok(Stored::Spool {
                off: at,
                len: z.len() as u32,
            })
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
    let prep = prepare(s, size, body)?;
    let mut span = reserve(s, prep, key, size, writer)?;
    let res = loop {
        match span.write_next(body) {
            Ok(true) => break Ok(()),
            Ok(false) => {}
            Err(e) => break Err(e),
        }
    };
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
pub(crate) fn prepare(s: &Shared, size: i64, body: &Body) -> Result<Prep, GoErr> {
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

    // 2. compress, without the lock, with one context for all the blocks
    let mut spool = None;
    let mut buf = Vec::with_capacity(BLOCK_MAX);
    let mut z = Vec::with_capacity(zstd::zstd_safe::compress_bound(BLOCK_MAX));
    let mut compressed: HashMap<Hash, Stored> = HashMap::with_capacity(probed.len());
    let mut zc = if probed.is_empty() {
        None
    } else {
        s.zpool.compressor()
    };
    let res = probed.iter().try_for_each(|c| {
        let st = compress(body, c, &mut spool, s, zc.as_mut(), &mut buf, &mut z)?;
        compressed.insert(c.hash, st);
        Ok::<(), GoErr>(())
    });
    if let Some(zc) = zc {
        s.zpool.give_compressor(zc);
    }
    res?;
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
    let estimate: i64 = probed
        .iter()
        .map(|c| (BLOCK_HEADER as u32 + compressed[&c.hash].len(c.len)) as i64)
        .sum::<i64>()
        + (SPAN_HEADER + rec_head + recipe_len) as i64;
    presync_before_rotate(s, estimate);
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
    let range = reserve_range(s, &mut inner, n, writer, |_| span_head(body_len).to_vec())?;
    drop(inner);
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

    /// Step 4, without the lock: write the next record. `Ok(true)` once the recipe is written.
    pub(crate) fn write_next(&mut self, body: &Body) -> Result<bool, GoErr> {
        if let Some(f) = self.fresh.get(self.done) {
            let r = f.cut.len;
            let stored_len = f.stored.len(r) as usize;
            let mut rec = vec![0u8; BLOCK_HEADER + stored_len];
            match &f.stored {
                Stored::Raw => read_at(body, f.cut.off, &mut rec[BLOCK_HEADER..])?,
                Stored::Mem(z) => rec[BLOCK_HEADER..].copy_from_slice(z),
                Stored::Spool { off, .. } => match &self.spool {
                    Some((file, name, _)) => file
                        .read_exact_at(&mut rec[BLOCK_HEADER..], *off)
                        .map_err(|e| GoErr::path("read", name, &e))?,
                    None => return Err(GoErr::eof()),
                },
            }
            let head = block_head(r, f.stored.flags(), &f.cut.hash, &rec[BLOCK_HEADER..]);
            rec[..BLOCK_HEADER].copy_from_slice(&head);
            gofs::write_all_at(&self.range.file, &self.range.path, &rec, self.at).1?;
            self.placed.push((
                f.cut.hash,
                Bloc {
                    pack: self.range.pack,
                    off: self.at as u32,
                    s: stored_len as u32,
                    r,
                    flags: f.stored.flags(),
                },
            ));
            self.written += u64::from(r);
            self.at += rec.len() as u64;
            self.done += 1;
            return Ok(false);
        }
        if self.done > self.fresh.len() {
            return Ok(true);
        }
        let recipe = recipe_record(
            self.range.time,
            &self.writer,
            &self.key,
            self.size as u64,
            &self.hashes,
        );
        gofs::write_all_at(&self.range.file, &self.range.path, &recipe, self.at).1?;
        self.at += recipe.len() as u64;
        self.done += 1;
        self.spool = None;
        Ok(true)
    }
}

/// Step 5, under the exclusive lock: after a failed write (`res`) give the range back or mark
/// the span dead (`EKSD`); else index the new blocks (unless a tier-0 copy already is), then
/// the key, and seal the pack if this was its last reservation.
pub(crate) fn publish(s: &Shared, span: Span, res: Result<(), GoErr>) -> Result<(), GoErr> {
    let mut inner = s.write();
    let range = &span.range;
    end_reservation(&mut inner, range.pack);
    if let Err(e) = res {
        let r = (range.pack, &*range.file, &range.path[..], range.at, span.n);
        return Err(publish_failed(
            s,
            &mut inner,
            r,
            MAGIC_SPAN_DEAD,
            &span.key,
            span.written,
            span.size,
            Some(e),
        ));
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
    seal_if_done(s, &mut inner, range.pack);
    kick_if_over(s, &inner);
    Ok(())
}
