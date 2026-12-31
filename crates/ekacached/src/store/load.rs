//! Startup: `OpenStore` and `load` (`ecd-store.md` §Startup: OpenStore and load, §Old packs,
//! §Each start makes a new pack, §Hint file format; B2; quirks Q-STORE-2, Q-STORE-3, Q-STORE-6,
//! Q-STORE-9, Q-STORE-4 (adopted), Q-STORE-14, Q-STORE-15; purge rules: `ecd-remote.md` §Purges).

use std::fs::File;
use std::io::Read;
use std::os::unix::fs::FileExt;
use std::sync::Arc;

use super::naming;
use super::pack::{Bloc, Loc, Pack};
use super::record::{
    BLOCK_HEADER, HINT_BLOCK, HINT_HEADER, HINT_MAGIC, Hash, Head, HintHead, KIND_BLOCK,
    KIND_RECIPE, KIND_VALUE, MAGIC, MAGIC_BLOCK, MAGIC_DEAD, MAGIC_OLD, MAGIC_RECIPE, MAGIC_SPAN,
    MAGIC_SPAN_DEAD, REC_HEADER, SPAN_HEADER, parse_block_header, parse_hint_block,
    parse_hint_header, parse_record_header, parse_span_header,
};
use super::{BLOCK_MAX, INLINE_MAX, Inner, MAX_KEY, Shared, write};
use crate::crc32c::Crc;
use crate::goerr::GoErr;
use crate::gofs;

/// Load every tier (fast tier first, names in bytewise order), drop empty packs, rotate to a
/// new active pack. The caller starts the demoter and kicks it.
pub(crate) fn open_store(s: &Shared) -> Result<(), GoErr> {
    let mut inner = s.write();
    let mut last: u32 = 0;
    for t in 0..s.tiers.len() {
        gofs::mkdir_all(&s.tiers[t].dir, 0o755)?;
        for (path, name) in naming::glob_packs(&s.tiers[t].dir) {
            // ADOPTED Q-STORE-3, Q-STORE-9: exactly `%06d.pack` of an id, any number of digits;
            // any other name is a foreign file, ignored silently
            let Some(id) = naming::parse_pack_name(&name) else {
                continue;
            };
            // ADOPTED Q-STORE-4: every pack name counts, whether its pack loads or not, so the
            // new active pack never names a file that exists
            last = last.max(id);
            if inner.packs.contains_key(&id) {
                // a leftover of an interrupted demotion (an id has one name, so this is a
                // slower tier's copy): delete this copy and its hint; errors ignored
                let _ = gofs::remove(&path);
                let _ = gofs::remove(&s.name(t, id, "hint"));
                continue;
            }
            if let Err(e) = load(s, &mut inner, t, id) {
                // ADOPTED Q-STORE-4: nothing of the pack stays registered
                let mut msg = format!("pack {id:06}: ").into_bytes();
                msg.extend_from_slice(&e.text());
                msg.extend_from_slice(b" (skipped)");
                s.log.log(&msg);
            }
        }
    }
    // adopted Q-STORE-2: every loaded pack with no bytes goes, with its hint, in any tier;
    // `last` still counts it, so ids stay monotonic
    let empty: Vec<u32> = inner
        .packs
        .iter()
        .filter(|(_, p)| p.size == 0)
        .map(|(id, _)| *id)
        .collect();
    for id in empty {
        if let Some(p) = inner.packs.remove(&id) {
            let _ = gofs::remove(&p.path);
            let _ = gofs::remove(&s.name(p.tier, id, "hint"));
            s.log.logf(format_args!("removed empty pack {id:06}"));
        }
    }
    // the purge rules, once every pack is loaded, so a purged record still hides older ones
    if s.filter.is_some() {
        let hit: Vec<Arc<[u8]>> = inner
            .index
            .iter()
            .filter(|(k, l)| s.purged(k, inner.writer(l.writer), l.time))
            .map(|(k, _)| k.clone())
            .collect();
        for k in &hit {
            inner.unindex(k);
        }
    }
    let res = write::rotate(s, &mut inner, last.wrapping_add(1));
    write::release(s, inner);
    res
}

/// `load(tier, id)`: remove a pack of the old format; else register the pack, then index it
/// from its hint if it has an `EKH2` one, else by scanning its records and spans (truncating a
/// torn tail and sealing it).
fn load(s: &Shared, inner: &mut Inner, tier: usize, id: u32) -> Result<(), GoErr> {
    let path = s.name(tier, id, "pack");
    // Q-STORE-14: sealed packs are opened read-write too
    let file = gofs::open_rdwr(&path)?;
    let (size, mtime) = gofs::stat(&file, &path)?;
    // §Old packs (B2): a pack written before B2 goes, with its hint
    let mut magic = [0u8; 4];
    if size >= 4 && file.read_exact_at(&mut magic, 0).is_ok() && MAGIC_OLD.contains(&magic) {
        s.log
            .logf(format_args!("pack {id:06}: old format, removed"));
        drop(file);
        let _ = gofs::remove(&path);
        let _ = gofs::remove(&s.name(tier, id, "hint"));
        return Ok(());
    }
    // recency survives restarts through the mtime
    inner
        .packs
        .insert(id, Pack::new(tier, path.clone(), file, size, mtime));
    if let Some(hint) = hint_file(&s.name(tier, id, "hint")) {
        // sealed before its entries are indexed, so that none is kept as a seal candidate
        if let Some(p) = inner.packs.get_mut(&id) {
            p.sealed = true;
        }
        load_hint(inner, id, size, &hint[4..]);
        inner.totals[tier] += size;
        // a hinted pack is never truncated or rewritten
        return Ok(());
    }
    // unsealed (it was being written when the daemon stopped): scan, truncate a torn tail
    let Some(file) = inner.packs.get(&id).map(|p| Arc::clone(&p.file)) else {
        return Ok(());
    };
    let mut undo = Undo::default();
    let res = scan_and_seal(s, inner, (tier, id), size, (&path, &file), &mut undo);
    if res.is_err() {
        // ADOPTED Q-STORE-4: a pack whose load fails leaves nothing registered
        unregister(inner, tier, id, undo);
    }
    res
}

/// What a failed load must undo: the keys and blocks it indexed, the entries of other packs
/// they replaced, and the bytes it counted in its tier's total.
#[derive(Default)]
struct Undo {
    added: Vec<Arc<[u8]>>,
    added_blocks: Vec<Hash>,
    replaced: Vec<(Arc<[u8]>, Loc)>,
    replaced_blocks: Vec<(Hash, Bloc)>,
    counted: i64,
}

/// Scan an unsealed pack, truncate its torn tail, count it in its tier and seal it.
fn scan_and_seal(
    s: &Shared,
    inner: &mut Inner,
    (tier, id): (usize, u32),
    size: i64,
    (path, file): (&[u8], &File),
    undo: &mut Undo,
) -> Result<(), GoErr> {
    let (off, skipped) = scan(inner, id, size, file, undo);
    if skipped > 0 {
        s.log
            .logf(format_args!("pack {id:06}: skipped {skipped} torn records"));
    }
    let mut size = size;
    if off != size {
        s.log.logf(format_args!(
            "pack {id:06}: truncating torn tail at {off} (was {size})"
        ));
        gofs::truncate(file, path, off)?;
        size = off;
        if let Some(p) = inner.packs.get_mut(&id) {
            p.size = off;
        }
    }
    inner.totals[tier] += size;
    undo.counted = size;
    write::seal(s, inner, id)
}

/// Take a pack whose load failed out of the store again: its entries go, the entries of other
/// packs they replaced come back, its bytes leave its tier's total, and it leaves `packs`.
fn unregister(inner: &mut Inner, tier: usize, id: u32, undo: Undo) {
    for k in &undo.added {
        if inner.index.get(&k[..]).is_some_and(|l| l.pack == id) {
            inner.unindex(k);
        }
    }
    for h in &undo.added_blocks {
        if inner.blocks.get(h).is_some_and(|b| b.pack == id) {
            inner.unindex_block(h);
        }
    }
    for (k, l) in undo.replaced {
        if !inner.index.contains_key(&k[..]) && inner.packs.contains_key(&l.pack) {
            inner.index_insert(&k, l);
        }
    }
    for (h, b) in undo.replaced_blocks {
        if !inner.blocks.contains_key(&h) && inner.packs.contains_key(&b.pack) {
            inner.block_insert(&h, b);
        }
    }
    inner.totals[tier] -= undo.counted;
    inner.packs.remove(&id);
}

/// The hint loop over the bytes after the `EKH2` magic. An entry cut short, an I/O error part way
/// or an unknown kind ends it silently (Q-STORE-15); an entry whose record would end past the
/// pack's size at open is skipped.
fn load_hint(inner: &mut Inner, id: u32, size: i64, hint: &[u8]) {
    // room for every entry the hint lists, so the maps grow at most once per pack
    let (keys, blocks) = hint_entries(hint).fold((0, 0), |(k, b), e| match e {
        HintItem::Key { .. } => (k + 1, b),
        HintItem::Block(..) => (k, b + 1),
    });
    inner.index.reserve(keys);
    inner.blocks.reserve(blocks);
    // the writer of the entry before, interned once for a run of entries by one writer
    let mut last_writer: Option<(&[u8], u32)> = None;
    for e in hint_entries(hint) {
        match e {
            HintItem::Key {
                recipe,
                h,
                writer,
                key,
            } => {
                let head = REC_HEADER as u64 + u64::from(h.wlen) + u64::from(h.klen);
                let end = h.off.saturating_add(head).saturating_add(u64::from(h.vlen));
                if end > size as u64 {
                    continue;
                }
                let wid = match last_writer {
                    Some((w, wid)) if w == writer => wid,
                    _ => {
                        let wid = inner.intern(writer);
                        last_writer = Some((writer, wid));
                        wid
                    }
                };
                let loc = Loc {
                    pack: id,
                    off: (h.off + head) as u32,
                    len: h.vlen,
                    writer: wid,
                    time: h.time,
                    recipe,
                };
                // the key is built once, straight from the hint's bytes
                add(inner, id, key.into(), loc, None);
            }
            HintItem::Block(off, bs, br, flags, hash) => {
                let end = off
                    .saturating_add(BLOCK_HEADER as u64)
                    .saturating_add(u64::from(bs));
                if end > size as u64 {
                    continue;
                }
                let b = Bloc {
                    pack: id,
                    off: off as u32,
                    s: bs,
                    r: br,
                    flags,
                };
                add_block(inner, &hash, b, None);
            }
        }
    }
}

/// The scan of an unsealed pack (`ecd-store.md` §load): index the records whose CRC matches,
/// step over dead records and spans and torn records by their lengths, and stop at the first
/// bytes that are not a plausible record or span. Returns where it stopped and how many
/// records it skipped.
fn scan(inner: &mut Inner, id: u32, size: i64, file: &File, undo: &mut Undo) -> (i64, u64) {
    let size = size as u64;
    let mut off: u64 = 0;
    let mut skipped = 0;
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let mut magic = [0u8; 4];
        if size - off < SPAN_HEADER as u64 || file.read_exact_at(&mut magic, off).is_err() {
            break;
        }
        let end = if magic == MAGIC || magic == MAGIC_DEAD {
            let mut hdr = [0u8; REC_HEADER];
            if size - off < REC_HEADER as u64 || file.read_exact_at(&mut hdr, off).is_err() {
                break;
            }
            let h = parse_record_header(&hdr);
            let end = off + h.rec_len();
            if h.klen == 0
                || h.klen as usize > MAX_KEY
                || i64::from(h.vlen) > INLINE_MAX
                || end > size
            {
                break;
            }
            if h.magic == MAGIC {
                match read_record(file, off, &hdr, &h, &mut buf) {
                    Scanned::Io => break,
                    Scanned::Bad => skipped += 1,
                    Scanned::Good(writer, key) => {
                        let loc = Loc {
                            pack: id,
                            off: (off + h.head_len()) as u32,
                            len: h.vlen,
                            writer: inner.intern(&writer),
                            time: h.time,
                            recipe: false,
                        };
                        add(inner, id, key.into(), loc, Some(&mut *undo));
                    }
                }
            }
            end
        } else if magic == MAGIC_SPAN || magic == MAGIC_SPAN_DEAD {
            let mut hdr = [0u8; SPAN_HEADER];
            if file.read_exact_at(&mut hdr, off).is_err() {
                break;
            }
            let Some((_, len)) = parse_span_header(&hdr) else {
                break;
            };
            if len > 1 << 32 {
                break;
            }
            let end = off + SPAN_HEADER as u64 + len;
            if end > size {
                break;
            }
            if magic == MAGIC_SPAN {
                skipped += scan_span(
                    inner,
                    id,
                    file,
                    (off + SPAN_HEADER as u64, end),
                    &mut buf,
                    undo,
                );
            }
            end
        } else {
            break;
        };
        off = end;
    }
    (off as i64, skipped)
}

/// `scanSpan(o, end)`: index the block records and the recipe one PUT wrote, stopping at the
/// first item that cannot be parsed. Returns how many it skipped.
fn scan_span(
    inner: &mut Inner,
    id: u32,
    file: &File,
    (mut o, end): (u64, u64),
    buf: &mut [u8],
    undo: &mut Undo,
) -> u64 {
    let mut skipped = 0;
    while o < end {
        let mut magic = [0u8; 4];
        if file.read_exact_at(&mut magic, o).is_err() {
            return skipped + 1;
        }
        if magic == MAGIC_BLOCK && o + BLOCK_HEADER as u64 <= end {
            let mut hdr = [0u8; BLOCK_HEADER];
            if file.read_exact_at(&mut hdr, o).is_err() {
                return skipped + 1;
            }
            let h = parse_block_header(&hdr);
            let rec_end = o + BLOCK_HEADER as u64 + u64::from(h.s);
            if !h.plausible(BLOCK_MAX as u32) || rec_end > end {
                return skipped + 1;
            }
            let stored = &mut buf[..h.s as usize];
            if file.read_exact_at(stored, o + BLOCK_HEADER as u64).is_err() {
                return skipped + 1;
            }
            if Crc::new().update(&hdr[8..]).update(stored).finish() == h.crc {
                let b = Bloc {
                    pack: id,
                    off: o as u32,
                    s: h.s,
                    r: h.r,
                    flags: h.flags,
                };
                add_block(inner, &h.hash, b, Some(&mut *undo));
            } else {
                skipped += 1;
            }
            o = rec_end;
        } else if magic == MAGIC_RECIPE && o + REC_HEADER as u64 <= end {
            let mut hdr = [0u8; REC_HEADER];
            if file.read_exact_at(&mut hdr, o).is_err() {
                return skipped + 1;
            }
            let h = parse_record_header(&hdr);
            if h.klen == 0
                || h.klen as usize > MAX_KEY
                || h.vlen < 40
                || !(h.vlen - 8).is_multiple_of(32)
                || o + h.rec_len() > end
            {
                return skipped + 1;
            }
            match read_record(file, o, &hdr, &h, buf) {
                Scanned::Io => return skipped + 1,
                Scanned::Bad => skipped += 1,
                Scanned::Good(writer, key) => {
                    let loc = Loc {
                        pack: id,
                        off: (o + h.head_len()) as u32,
                        len: h.vlen,
                        writer: inner.intern(&writer),
                        time: h.time,
                        recipe: true,
                    };
                    add(inner, id, key.into(), loc, Some(&mut *undo));
                }
            }
            o += h.rec_len();
        } else {
            return skipped + 1;
        }
    }
    skipped
}

/// What reading one record during the scan found.
enum Scanned {
    /// an I/O error: stop
    Io,
    /// its CRC does not match
    Bad,
    /// its writer and key
    Good(Vec<u8>, Vec<u8>),
}

/// Read the value or recipe record at `off` whose header is `hdr`.
fn read_record(file: &File, off: u64, hdr: &[u8; REC_HEADER], h: &Head, buf: &mut [u8]) -> Scanned {
    let mut head = vec![0u8; usize::from(h.wlen) + h.klen as usize];
    if file
        .read_exact_at(&mut head, off + REC_HEADER as u64)
        .is_err()
    {
        return Scanned::Io;
    }
    let mut crc = Crc::new().update(&hdr[8..]).update(&head);
    let end = off + h.rec_len();
    let mut at = off + h.head_len();
    while at < end {
        let want = buf
            .len()
            .min(usize::try_from(end - at).unwrap_or(usize::MAX));
        if file.read_exact_at(&mut buf[..want], at).is_err() {
            return Scanned::Io;
        }
        crc = crc.update(&buf[..want]);
        at += want as u64;
    }
    if crc.finish() != h.crc {
        return Scanned::Bad;
    }
    let key = head.split_off(usize::from(h.wlen));
    Scanned::Good(head, key)
}

/// One hint entry, borrowed from the hint's bytes.
pub(crate) enum HintItem<'a> {
    /// kind 1 (a value record) or 2 (a recipe record)
    Key {
        recipe: bool,
        h: HintHead,
        writer: &'a [u8],
        key: &'a [u8],
    },
    /// kind 3: record offset, `s`, `r`, flags, hash
    Block(u64, u32, u32, u8, Hash),
}

/// The entries of a hint's bytes after its `EKH2` magic, in file order, up to the first entry
/// that is cut short or of an unknown kind (Q-STORE-15: the rest is ignored silently).
pub(crate) fn hint_entries(mut b: &[u8]) -> impl Iterator<Item = HintItem<'_>> {
    std::iter::from_fn(move || {
        let (&kind, rest) = b.split_first()?;
        match kind {
            KIND_VALUE | KIND_RECIPE => {
                let (hdr, rest) = rest.split_first_chunk::<HINT_HEADER>()?;
                let h = parse_hint_header(hdr);
                let (writer, rest) = rest.split_at_checked(usize::from(h.wlen))?;
                let (key, rest) = rest.split_at_checked(h.klen as usize)?;
                b = rest;
                Some(HintItem::Key {
                    recipe: kind == KIND_RECIPE,
                    h,
                    writer,
                    key,
                })
            }
            KIND_BLOCK => {
                let (hdr, rest) = rest.split_first_chunk::<HINT_BLOCK>()?;
                let (off, s, r, flags, hash) = parse_hint_block(hdr);
                b = rest;
                Some(HintItem::Block(off, s, r, flags, hash))
            }
            _ => None,
        }
    })
}

/// The bytes of the hint at `path`, its `EKH2` magic first, or `None` if it cannot be opened or
/// does not start with it. An I/O error part way leaves the bytes read before it.
pub(crate) fn hint_file(path: &[u8]) -> Option<Vec<u8>> {
    let f = File::open(ekacache_core::bytes::os_path(path)).ok()?;
    read_hint(f)
}

/// [`hint_file`] for a hint already open.
fn read_hint(mut f: File) -> Option<Vec<u8>> {
    let len = f.metadata().map_or(0, |m| m.len());
    let mut b = Vec::with_capacity(usize::try_from(len).unwrap_or(0).min(1 << 30));
    let _ = f.read_to_end(&mut b);
    (b.get(..4) == Some(&HINT_MAGIC[..])).then_some(b)
}

/// load()'s addBlock: likewise by (pack, offset); a replaced copy's `s` leaves its pack's `live`.
/// `undo` notes what a failed load must take back.
fn add_block(inner: &mut Inner, h: &Hash, b: Bloc, undo: Option<&mut Undo>) {
    let old = inner.blocks.get(h).copied();
    if let Some(old) = old
        && (old.pack, old.off) > (b.pack, b.off)
    {
        return;
    }
    if let Some(u) = undo
        && old.is_none_or(|o| o.pack != b.pack)
    {
        u.added_blocks.push(*h);
        if let Some(old) = old {
            u.replaced_blocks.push((*h, old));
        }
    }
    inner.block_insert(h, b);
}

/// load()'s add: the later record wins (pack id, then offset) whatever the load order;
/// replaced bytes leave the old pack's `live`. `undo` notes what a failed load must take back.
fn add(inner: &mut Inner, id: u32, key: Arc<[u8]>, l: Loc, undo: Option<&mut Undo>) {
    debug_assert_eq!(l.pack, id);
    if let Some(u) = undo {
        let old = inner.index.get(&key[..]).copied();
        if let Some(old) = old
            && (old.pack, old.off) > (l.pack, l.off)
        {
            return;
        }
        if old.is_none_or(|o| o.pack != id) {
            u.added.push(Arc::clone(&key));
            if let Some(old) = old {
                u.replaced.push((Arc::clone(&key), old));
            }
        }
    }
    inner.index_later(key, l, |_, _| false, true);
}
