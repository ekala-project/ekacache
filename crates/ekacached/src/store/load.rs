//! Startup: `OpenStore` and `load` (`ecd-store.md` §Startup: OpenStore and load, §Each start
//! makes a new pack; quirks Q-STORE-2 (adopted), Q-STORE-4, Q-STORE-6 (adopted), Q-STORE-9,
//! Q-STORE-14, Q-STORE-15; purge rules: `ecd-remote.md` §Purges).

use std::fs::File;
use std::io::{BufReader, Read};
use std::os::unix::fs::FileExt;

use super::naming;
use super::pack::{Loc, Pack};
use super::record::{
    HINT_HEADER, MAGIC, MAGIC_DEAD, REC_HEADER, parse_hint_header, parse_record_header,
};
use super::{Inner, MAX_KEY, MAX_VALUE, Shared, write};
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
            // Q-STORE-9: Sscanf is loose (`42.pack`, ` 00042.pack`, `000042.pack.pack`), and
            // Q-STORE-3: 7-digit ids do not parse and are skipped silently
            let Some(id) = naming::scanf_pack_id(&name) else {
                continue;
            };
            if inner.packs.contains_key(&id) {
                // a leftover of an interrupted demotion (or a stray name, Q-STORE-9): delete
                // this copy and the hint named after the id; errors ignored
                let _ = gofs::remove(&path);
                let _ = gofs::remove(&s.name(t, id, "hint"));
                continue;
            }
            if let Err(e) = load(s, &mut inner, t, id) {
                // Q-STORE-4: whatever load registered before failing stays, `last` is not
                // updated
                let mut msg = format!("pack {id:06}: ").into_bytes();
                msg.extend_from_slice(&e.text());
                msg.extend_from_slice(b" (skipped)");
                s.log.log(&msg);
                continue;
            }
            last = last.max(id);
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
        let hit: Vec<Box<[u8]>> = inner
            .index
            .iter()
            .filter(|(k, l)| s.purged(k, inner.writer(l.writer), l.time))
            .map(|(k, _)| k.clone())
            .collect();
        for k in &hit {
            inner.unindex(k);
        }
    }
    write::rotate(s, &mut inner, last.wrapping_add(1))
}

/// `load(tier, id)`: register the pack, then index it from its hint if it has one, else by
/// scanning its records (truncating a torn tail and sealing it).
fn load(s: &Shared, inner: &mut Inner, tier: usize, id: u32) -> Result<(), GoErr> {
    let path = s.name(tier, id, "pack");
    // Q-STORE-14: sealed packs are opened read-write too
    let file = gofs::open_rdwr(&path)?;
    let (size, mtime) = gofs::stat(&file, &path)?;
    // recency survives restarts through the mtime
    inner
        .packs
        .insert(id, Pack::new(tier, path.clone(), file, size, mtime));
    if let Ok(hint) = File::open(ekacache_core::bytes::os_path(&s.name(tier, id, "hint"))) {
        load_hint(inner, id, size, hint);
        inner.totals[tier] += size;
        if let Some(p) = inner.packs.get_mut(&id) {
            p.sealed = true;
        }
        // a hinted pack is never truncated or rewritten
        return Ok(());
    }
    // unsealed (it was being written when the daemon stopped): scan, truncate a torn tail
    let Some(file) = inner.packs.get(&id).map(|p| std::sync::Arc::clone(&p.file)) else {
        return Ok(());
    };
    let (off, skipped) = scan(inner, id, size, &file);
    if skipped > 0 {
        s.log
            .logf(format_args!("pack {id:06}: skipped {skipped} torn records"));
    }
    let mut size = size;
    if off != size {
        s.log.logf(format_args!(
            "pack {id:06}: truncating torn tail at {off} (was {size})"
        ));
        // on error the pack stays registered with its records but uncounted (Q-STORE-4)
        gofs::truncate(&file, &path, off)?;
        size = off;
        if let Some(p) = inner.packs.get_mut(&id) {
            p.size = off;
        }
    }
    inner.totals[tier] += size;
    write::seal(s, inner, id)
}

/// The hint loop. A short read or an I/O error ends it silently (Q-STORE-15); an entry whose
/// record would end past the pack's size at open is skipped.
fn load_hint(inner: &mut Inner, id: u32, size: i64, hint: File) {
    let mut r = BufReader::with_capacity(1 << 20, hint);
    loop {
        let mut hdr = [0u8; HINT_HEADER];
        if r.read_exact(&mut hdr).is_err() {
            break;
        }
        let h = parse_hint_header(&hdr);
        let Some(writer) = read_bytes(&mut r, u32::from(h.wlen)) else {
            break;
        };
        let Some(key) = read_bytes(&mut r, h.klen) else {
            break;
        };
        let head = REC_HEADER as u64 + u64::from(h.wlen) + u64::from(h.klen);
        let end = h.off.saturating_add(head).saturating_add(u64::from(h.vlen));
        if end > size as u64 {
            continue;
        }
        let loc = Loc {
            pack: id,
            off: (h.off + head) as u32,
            len: h.vlen,
            writer: inner.intern(&writer),
            time: h.time,
        };
        add(inner, id, key, loc);
    }
}

/// The scan of an unsealed pack (`ecd-store.md` §load): index the records whose CRC matches,
/// step over dead and torn ones by their lengths, and stop at the first bytes that are not a
/// plausible record. Returns where it stopped and how many records it skipped for their CRC.
fn scan(inner: &mut Inner, id: u32, size: i64, file: &File) -> (i64, u64) {
    let size = size as u64;
    let mut off: u64 = 0;
    let mut skipped = 0;
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let mut hdr = [0u8; REC_HEADER];
        if size - off < REC_HEADER as u64 || file.read_exact_at(&mut hdr, off).is_err() {
            break;
        }
        let h = parse_record_header(&hdr);
        let end = off + h.rec_len();
        if (h.magic != MAGIC && h.magic != MAGIC_DEAD)
            || h.klen == 0
            || h.klen as usize > MAX_KEY
            || i64::from(h.vlen) > MAX_VALUE
            || end > size
        {
            break;
        }
        if h.magic == MAGIC_DEAD {
            off = end;
            continue;
        }
        let mut head = vec![0u8; usize::from(h.wlen) + h.klen as usize];
        if file
            .read_exact_at(&mut head, off + REC_HEADER as u64)
            .is_err()
        {
            break;
        }
        let mut crc = Crc::new().update(&hdr[8..]).update(&head);
        let mut at = off + h.head_len();
        let mut io_ok = true;
        while at < end {
            let want = buf
                .len()
                .min(usize::try_from(end - at).unwrap_or(usize::MAX));
            if file.read_exact_at(&mut buf[..want], at).is_err() {
                io_ok = false;
                break;
            }
            crc = crc.update(&buf[..want]);
            at += want as u64;
        }
        if !io_ok {
            break;
        }
        if crc.finish() == h.crc {
            let (writer, key) = head.split_at(usize::from(h.wlen));
            let loc = Loc {
                pack: id,
                off: (off + h.head_len()) as u32,
                len: h.vlen,
                writer: inner.intern(writer),
                time: h.time,
            };
            add(inner, id, key.to_vec(), loc);
        } else {
            skipped += 1;
        }
        off = end;
    }
    (off as i64, skipped)
}

/// Read `n` bytes, or `None` on a short read. The buffer only grows with the bytes actually
/// there, so a corrupt length is a short read without a huge allocation.
fn read_bytes(r: &mut impl Read, n: u32) -> Option<Vec<u8>> {
    let mut b = Vec::with_capacity((n as usize).min(64 * 1024));
    match r.take(u64::from(n)).read_to_end(&mut b) {
        Ok(got) if got == n as usize => Some(b),
        _ => None,
    }
}

/// load()'s add: the later record wins (pack id, then offset) whatever the load order;
/// replaced bytes leave the old pack's `live`.
fn add(inner: &mut Inner, id: u32, key: Vec<u8>, l: Loc) {
    if let Some(old) = inner.index.get(key.as_slice()).copied() {
        if (old.pack, old.off) > (l.pack, l.off) {
            return;
        }
        if let Some(p) = inner.packs.get_mut(&old.pack) {
            p.live -= i64::from(old.len);
        }
    }
    inner.index.insert(key.into_boxed_slice(), l);
    if let Some(p) = inner.packs.get_mut(&id) {
        p.live += i64::from(l.len);
    }
}
