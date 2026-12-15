//! Writing: `Put` as reserve, write and publish; `rotate`, `seal` (deferred while a pack has
//! reservations), and the active pack at `Close` (`ecd-store.md` §Put, §Seal, §Rotate,
//! §Close; adopted Q-STORE-1, Q-STORE-2, Q-STORE-7, Q-STORE-16; Q-STORE-11, Q-STORE-12 kept;
//! `spec/store.qnt` actions `doReserve`, `doWrite`, `doPublish`, `doFail`). This module writes
//! value records (`putValue`) and holds the steps a span shares with them (`reserveRange`,
//! `publish`'s failure path, `indexKey`); `spans` writes values longer than `INLINE_MAX` (B2).
//! It also drops a PUT of a result that is already stored (§Write-once results, adopted
//! 2026-12-14).
//!
//! The pack's size moves at reserve time, so later reservations go after this one while its
//! value is still being written. The record's head (magic, lengths, time, writer, key) is
//! written under the lock, so the bytes before any later record always have valid lengths and a
//! scan can step over a record that was never finished. The CRC is written last.

use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::os::unix::fs::FileExt;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};

use super::pack::{Loc, Pack};
use super::record::{
    HINT_MAGIC, KIND_RECIPE, KIND_VALUE, MAGIC, MAGIC_DEAD, REC_HEADER, push_hint_block,
    push_hint_entry, record_head,
};
use super::{INLINE_MAX, Inner, MAX_KEY, MAX_VALUE, SPOOL_MIN, Shared, spans};
use crate::crc32c::Crc;
use crate::goerr::GoErr;
use crate::gofs;

/// A PUT body, read before the store lock is taken.
#[derive(Debug)]
pub enum Body {
    /// below `SPOOL_MIN`
    Mem(Vec<u8>),
    /// an unlinked `put-*.tmp` in tier 0 holding the body from offset 0, and its name
    Spool { file: File, name: Vec<u8> },
}

/// The `bad put` check, done before any body byte is read: key empty, longer than 4096, or
/// containing `\n` or a space; size negative or above `2<<30`.
pub fn validate_put(key: &[u8], size: i64) -> Result<(), GoErr> {
    if key.is_empty()
        || key.len() > MAX_KEY
        || key.iter().any(|&b| b == b'\n' || b == b' ')
        || !(0..=MAX_VALUE).contains(&size)
    {
        return Err(GoErr::msg("bad put"));
    }
    Ok(())
}

pub(crate) fn create_spool(s: &Shared) -> Result<(File, Vec<u8>), GoErr> {
    let (file, name) = gofs::create_temp(&s.tiers[0].dir, b"put-", b".tmp")?;
    // unlinked straight away: nothing is left behind whatever happens next (error ignored)
    let _ = gofs::remove(&name);
    Ok((file, name))
}

pub(crate) fn read_body(s: &Shared, size: i64, r: &mut impl Read) -> Result<Body, GoErr> {
    if size < SPOOL_MIN {
        let mut buf = vec![0u8; usize::try_from(size).unwrap_or(0)];
        gofs::read_full(r, &mut buf)?;
        return Ok(Body::Mem(buf));
    }
    let (mut file, name) = create_spool(s)?;
    // io.CopyN: a body that ends early is `EOF`, whatever was copied
    let mut buf = vec![0u8; 32 * 1024];
    let mut left = size as u64;
    while left > 0 {
        let want = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        let n = match r.read(&mut buf[..want]) {
            Ok(0) => return Err(GoErr::eof()),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(GoErr::from_io(&e)),
        };
        file.write_all(&buf[..n])
            .map_err(|e| GoErr::path("write", &name, &e))?;
        left -= n as u64;
    }
    Ok(Body::Spool { file, name })
}

/// When this PUT is about to rotate, flush the active pack's data to disk before the write lock
/// is taken, so that the fsync in `seal` (adopted Q-STORE-7), which runs under the write lock,
/// finds little left to write and GETs are not stalled behind up to a whole pack of writeback.
///
/// This changes no bytes and no ordering: `seal` still fsyncs the pack before the hint is
/// written, and that fsync is what the durability guarantee rests on. The sync here goes
/// through a fresh descriptor and its result is ignored: Linux reports a writeback error to
/// every open file description, so the pack's own descriptor still sees it in `seal`, which
/// then fails as before. Nothing here is visible on success or failure.
pub(crate) fn presync_before_rotate(s: &Shared, rec_len: i64) {
    let path = {
        let inner = s.read();
        if inner.closed {
            return;
        }
        let Some(p) = inner.active.and_then(|id| inner.packs.get(&id)) else {
            return;
        };
        // the same test as `put`, which repeats it under the write lock
        if !(p.size + rec_len > s.pack_limit && p.size > 0) {
            return;
        }
        p.path.clone()
    };
    if let Ok(f) = gofs::open(&path) {
        let _ = f.sync_data();
    }
}

/// `rotate(id)`: seal the active pack unless it has reservations (an error changes nothing),
/// try again any older pack whose deferred seal failed, then create the new one in tier 0 with
/// `O_EXCL` (Q-STORE-3, Q-STORE-4, Q-STORE-11: an existing file fails this).
pub(crate) fn rotate(s: &Shared, inner: &mut Inner, id: u32) -> Result<(), GoErr> {
    if let Some(active) = inner.active
        && inner.packs.get(&active).is_some_and(|p| p.outstanding == 0)
    {
        seal(s, inner, active)?;
    }
    let retry: Vec<u32> = inner
        .packs
        .iter()
        .filter(|(pid, p)| Some(**pid) != inner.active && p.outstanding == 0 && !p.sealed)
        .map(|(pid, _)| *pid)
        .collect();
    for pid in retry {
        if let Err(e) = seal(s, inner, pid) {
            log_seal_error(s, pid, &e);
        }
    }
    let path = s.name(0, id, "pack");
    let file = gofs::create_excl(&path, 0o644)?;
    // being written counts as recent
    let now = s.now();
    inner.packs.insert(id, Pack::new(0, path, file, 0, now));
    inner.active = Some(id);
    Ok(())
}

/// `seal(p)`: write the hint for a pack that will not grow any more: `EKH2`, then an entry for
/// each index entry and each block entry in the pack. Adopted Q-STORE-1: the entries are
/// sorted by record offset. Adopted Q-STORE-7: fsync the pack, write
/// `%06d.hint.tmp`, flush, fsync it, close, rename it to `%06d.hint`, fsync the directory.
/// Q-STORE-12 kept: the entries come from a walk of the whole index under the write lock.
pub(crate) fn seal(s: &Shared, inner: &mut Inner, id: u32) -> Result<(), GoErr> {
    write_hint(s, inner, id)?;
    if let Some(p) = inner.packs.get_mut(&id) {
        p.sealed = true;
    }
    Ok(())
}

/// One entry of a hint, before it is encoded.
enum Entry<'a> {
    Key(&'a [u8], &'a Loc),
    Block(&'a super::Hash, &'a super::Bloc),
}

fn write_hint(s: &Shared, inner: &Inner, id: u32) -> Result<(), GoErr> {
    let Some(pack) = inner.packs.get(&id) else {
        return Ok(());
    };
    let tier = pack.tier;
    gofs::fsync(&pack.file, &pack.path)?;
    // Q-STORE-12: walks of the whole index and block index under the write lock
    let mut entries: Vec<(u64, Entry<'_>)> = inner
        .index
        .iter()
        .filter(|(_, l)| l.pack == id)
        .map(|(k, l)| (rec_offset(inner, k, l), Entry::Key(&k[..], l)))
        .chain(
            inner
                .blocks
                .iter()
                .filter(|(_, b)| b.pack == id)
                .map(|(h, b)| (u64::from(b.off), Entry::Block(h, b))),
        )
        .collect();
    entries.sort_unstable_by_key(|e| e.0);
    let tmp = s.name(tier, id, "hint.tmp");
    let file = gofs::create(&tmp)?;
    let mut w = BufWriter::with_capacity(1 << 20, &file);
    w.write_all(&HINT_MAGIC)
        .map_err(|e| GoErr::path("write", &tmp, &e))?;
    let mut entry = Vec::with_capacity(64);
    for (rec_off, e) in entries {
        entry.clear();
        match e {
            Entry::Key(key, l) => push_hint_entry(
                &mut entry,
                if l.recipe { KIND_RECIPE } else { KIND_VALUE },
                rec_off,
                key,
                l.len,
                l.time,
                inner.writer(l.writer),
            ),
            Entry::Block(h, b) => push_hint_block(&mut entry, rec_off, b.s, b.r, b.flags, h),
        }
        // a write error is reported once, as Go's sticky bufio error would be at Flush; the
        // temp file is left behind
        w.write_all(&entry)
            .map_err(|e| GoErr::path("write", &tmp, &e))?;
    }
    w.flush().map_err(|e| GoErr::path("write", &tmp, &e))?;
    drop(w);
    gofs::fsync(&file, &tmp)?;
    drop(file);
    let hint = s.name(tier, id, "hint");
    gofs::rename(&tmp, &hint)?;
    gofs::fsync_dir(&s.tiers[tier].dir)
}

/// The offset of the record an index entry points into.
pub(crate) fn rec_offset(inner: &Inner, key: &[u8], l: &Loc) -> u64 {
    let head = REC_HEADER + inner.writer(l.writer).len() + key.len();
    u64::from(l.off).wrapping_sub(head as u64)
}

fn log_seal_error(s: &Shared, id: u32, e: &GoErr) {
    let mut msg = format!("pack {id:06}: ").into_bytes();
    msg.extend_from_slice(&e.text());
    s.log.log(&msg);
}

/// The end of `Close`: wait for the reservations still being written, then seal the active
/// pack, or (adopted Q-STORE-2) delete it if it is empty.
pub(crate) fn close_active(s: &Shared) -> Result<(), GoErr> {
    let mut inner = loop {
        let inner = s.write();
        if inner.packs.values().all(|p| p.outstanding == 0) {
            break inner;
        }
        drop(inner);
        std::thread::sleep(std::time::Duration::from_millis(1));
    };
    let Some(active) = inner.active else {
        return Ok(());
    };
    match inner.packs.get(&active) {
        Some(p) if p.size == 0 => {
            let _ = gofs::remove(&p.path);
            inner.packs.remove(&active);
            inner.active = None;
            Ok(())
        }
        Some(_) => seal(s, &mut inner, active),
        None => Ok(()),
    }
}

/// A reserved record range whose head is written (step 1).
#[derive(Debug)]
pub struct Reservation {
    pack: u32,
    file: Arc<File>,
    path: Vec<u8>,
    /// the record's offset
    at: u64,
    head: Vec<u8>,
    key: Box<[u8]>,
    size: i64,
    time: i64,
    writer: u32,
}

/// A reservation after step 2, ready to publish.
#[derive(Debug)]
pub struct Written {
    r: Reservation,
    /// value bytes written
    n: u64,
    res: Result<(), GoErr>,
}

impl Reservation {
    /// The pack the record is in.
    pub fn pack(&self) -> u32 {
        self.pack
    }

    /// The record's offset in its pack.
    pub fn offset(&self) -> u64 {
        self.at
    }

    /// The write time in the record.
    pub fn time(&self) -> i64 {
        self.time
    }

    /// Step 2, without the lock: write the value after the head, computing the CRC as it goes,
    /// then the CRC field.
    pub fn write(self, body: Body) -> Written {
        let value_at = self.at + self.head.len() as u64;
        let crc = Crc::new().update(&self.head[8..]);
        let (n, crc, res) = match body {
            Body::Mem(buf) => {
                let (n, res) = gofs::write_all_at(&self.file, &self.path, &buf, value_at);
                (n, crc.update(&buf), res)
            }
            Body::Spool { file, name } => {
                copy_spool(&self.file, &self.path, value_at, &file, &name, crc)
            }
        };
        let res = res.and_then(|()| {
            if n == self.size as u64 {
                let crc = crc.finish().to_le_bytes();
                gofs::write_all_at(&self.file, &self.path, &crc, self.at + 4).1
            } else {
                Ok(())
            }
        });
        Written { r: self, n, res }
    }
}

/// Copy a spool file into the pack at `at`, reading it in 1 MiB pieces so the CRC sees every
/// byte (`copy_file_range` would not). A spool that ends early stops the copy with `Ok`; the
/// caller sees the short count.
fn copy_spool(
    dst: &File,
    dst_path: &[u8],
    at: u64,
    src: &File,
    src_path: &[u8],
    mut crc: Crc,
) -> (u64, Crc, Result<(), GoErr>) {
    let mut buf = vec![0u8; 1 << 20];
    let mut done = 0u64;
    loop {
        let n = match src.read_at(&mut buf, done) {
            Ok(0) => return (done, crc, Ok(())),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return (done, crc, Err(GoErr::path("read", src_path, &e))),
        };
        let (w, res) = gofs::write_all_at(dst, dst_path, &buf[..n], at + done);
        crc = crc.update(&buf[..usize::try_from(w).unwrap_or(n)]);
        done += w;
        if let Err(e) = res {
            return (done, crc, Err(e));
        }
    }
}

/// `Put`: a value of at most `INLINE_MAX` bytes is one value record (`putValue`: the three
/// steps in a row); a longer one is a span of blocks and a recipe (`putBlocks`, B2).
pub(crate) fn put(
    s: &Shared,
    key: &[u8],
    size: i64,
    body: Body,
    writer: &[u8],
) -> Result<(), GoErr> {
    validate_put(key, size)?;
    if writer.len() > usize::from(u8::MAX) {
        return Err(GoErr::msg("bad put"));
    }
    let Some(_claim) = Claim::take(s, key) else {
        return Ok(());
    };
    if size > INLINE_MAX {
        return spans::put_blocks(s, key, size, &body, writer);
    }
    let r = reserve(s, key, size, writer)?;
    publish(s, r.write(body))
}

/// The keys that are write-once in a store that has them (`ecd-store.md` §Write-once results):
/// results, whose key names one exact set of inputs, and content-addressed values. Manifests
/// (`m/`), Go action entries (`go/a/`) and other keys may be replaced.
#[must_use]
pub fn is_write_once(key: &[u8]) -> bool {
    [&b"o/"[..], b"e/", b"d/", b"r/", b"b/", b"go/o/"]
        .iter()
        .any(|p| key.starts_with(p))
}

/// A write-once key being stored by one PUT. Dropping it lets the next PUT of the key look
/// again; by then a stored value is indexed, so that PUT is dropped.
pub(crate) struct Claim<'a> {
    s: &'a Shared,
    key: Option<Box<[u8]>>,
}

impl<'a> Claim<'a> {
    /// `None` when the PUT is to be dropped: the key is write-once and indexed, or another PUT
    /// of it is being stored. Otherwise a claim on the key, if it is write-once.
    pub(crate) fn take(s: &'a Shared, key: &[u8]) -> Option<Claim<'a>> {
        if !s.write_once || !is_write_once(key) {
            return Some(Claim { s, key: None });
        }
        let mut claims = s.claims.lock().unwrap_or_else(PoisonError::into_inner);
        if claims.contains(key) || s.read().index.contains_key(key) {
            drop(claims);
            s.puts_dropped.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        claims.insert(key.into());
        Some(Claim {
            s,
            key: Some(key.into()),
        })
    }
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            self.s
                .claims
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&key);
        }
    }
}

/// A range reserved in the active pack by [`reserve_range`], its head written.
pub(crate) struct Range {
    pub pack: u32,
    pub file: Arc<File>,
    pub path: Vec<u8>,
    pub at: u64,
    pub time: i64,
    pub writer: u32,
}

/// `reserveRange(n)` under the write lock, then the head: rotate if `n` bytes do not fit in a
/// non-empty active pack, take the range at the end, and write `head(time)` at its start. A
/// failed head write gives the range back (the lock is held, so nothing was reserved after it).
pub(crate) fn reserve_range(
    s: &Shared,
    inner: &mut Inner,
    n: i64,
    writer: &[u8],
    head: impl FnOnce(i64) -> Vec<u8>,
) -> Result<Range, GoErr> {
    if inner.closed {
        return Err(GoErr::msg("store closed"));
    }
    let Some(active) = inner.active else {
        return Err(GoErr::msg("store closed"));
    };
    let active_size = inner.packs.get(&active).map_or(0, |p| p.size);
    if active_size + n > s.pack_limit && active_size > 0 {
        rotate(s, inner, active.wrapping_add(1))?;
    }
    let Some(id) = inner.active else {
        return Err(GoErr::msg("store closed"));
    };
    let wid = inner.intern(writer);
    let time = s.now();
    let Some(p) = inner.packs.get_mut(&id) else {
        return Err(GoErr::msg("store closed"));
    };
    let (file, path, at) = (Arc::clone(&p.file), p.path.clone(), p.size as u64);
    if let (_, Err(e)) = gofs::write_all_at(&file, &path, &head(time), at) {
        let _ = file.set_len(at);
        return Err(e);
    }
    p.size += n;
    p.outstanding += 1;
    inner.totals[0] += n;
    kick_if_over(s, inner);
    Ok(Range {
        pack: id,
        file,
        path,
        at,
        time,
        writer: wid,
    })
}

/// Step 1 of `putValue`, under the lock (a value of at most `INLINE_MAX` bytes).
pub(crate) fn reserve(
    s: &Shared,
    key: &[u8],
    size: i64,
    writer: &[u8],
) -> Result<Reservation, GoErr> {
    validate_put(key, size)?;
    if writer.len() > usize::from(u8::MAX) || size > INLINE_MAX {
        return Err(GoErr::msg("bad put"));
    }
    let head_len = REC_HEADER + writer.len() + key.len();
    let rec_len = head_len as i64 + size;
    presync_before_rotate(s, rec_len);
    let mut inner = s.write();
    let mut head = Vec::new();
    let r = reserve_range(s, &mut inner, rec_len, writer, |time| {
        head = record_head(MAGIC, time, writer, key, size as u32);
        head.clone()
    })?;
    Ok(Reservation {
        pack: r.pack,
        file: r.file,
        path: r.path,
        at: r.at,
        head,
        key: key.into(),
        size,
        time: r.time,
        writer: r.writer,
    })
}

/// Step 3, under the lock: index the record (later records win, then the purge rules), seal
/// the pack if this was its last reservation and it is no longer active.
pub(crate) fn publish(s: &Shared, w: Written) -> Result<(), GoErr> {
    let Written { r, n, res } = w;
    let mut inner = s.write();
    end_reservation(&mut inner, r.pack);
    let failed = match res {
        Err(e) => Some(Some(e)),
        Ok(()) if n != r.size as u64 => Some(None),
        Ok(()) => None,
    };
    if let Some(err) = failed {
        let rec_len = r.head.len() as i64 + r.size;
        let range = (r.pack, &*r.file, &r.path[..], r.at, rec_len);
        return Err(publish_failed(
            s, &mut inner, range, MAGIC_DEAD, &r.key, n, r.size, err,
        ));
    }
    let loc = Loc {
        pack: r.pack,
        off: (r.at + r.head.len() as u64) as u32,
        len: r.size as u32,
        writer: r.writer,
        time: r.time,
        recipe: false,
    };
    index(s, &mut inner, &r.key, loc);
    seal_if_done(s, &mut inner, r.pack);
    kick_if_over(s, &inner);
    Ok(())
}

/// `p.outstanding -= 1` at the start of every publish.
pub(crate) fn end_reservation(inner: &mut Inner, pack: u32) {
    if let Some(p) = inner.packs.get_mut(&pack) {
        p.outstanding = p.outstanding.saturating_sub(1);
    }
}

/// `publish(range, failed, dead)` for a failed write, under the lock: give the range
/// `(pack, file, path, at, n)` back if nothing was reserved after it, else mark it `dead`; seal
/// the pack if this was its last reservation; the error `put <key>: wrote <m> of <size>: <err>`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn publish_failed(
    s: &Shared,
    inner: &mut Inner,
    (pack, file, path, at, n): (u32, &File, &[u8], u64, i64),
    dead: [u8; 4],
    key: &[u8],
    m: u64,
    size: i64,
    err: Option<GoErr>,
) -> GoErr {
    let last = inner
        .packs
        .get(&pack)
        .is_some_and(|p| p.tier == 0 && p.size == at as i64 + n);
    if last && file.set_len(at).is_ok() {
        // nothing was reserved after it: give the range back, as an unreserved write would
        if let Some(p) = inner.packs.get_mut(&pack) {
            p.size -= n;
        }
        inner.totals[0] -= n;
    } else {
        let _ = gofs::write_all_at(file, path, &dead, at);
    }
    seal_if_done(s, inner, pack);
    // the pack may have just become a victim
    kick_if_over(s, inner);
    let mut msg = b"put ".to_vec();
    msg.extend_from_slice(key);
    msg.extend_from_slice(format!(": wrote {m} of {size}: ").as_bytes());
    // Q-DAEMON-12: a short copy without an error prints Go's nil error
    msg.extend_from_slice(&err.map_or_else(|| b"<nil>".to_vec(), |e| e.text()));
    GoErr::Msg(msg)
}

/// Kick the demoter when tier 0 is over budget: after a reservation grows it, and after every
/// publish, since a pack whose last reservation is published can become a victim.
pub(crate) fn kick_if_over(s: &Shared, inner: &Inner) {
    let budget = s.tiers[0].budget;
    if budget > 0 && inner.totals[0] > budget {
        s.kick();
    }
}

/// The record takes the key's entry unless the entry is a later record (pack id, then offset);
/// then a purge rule that matches it leaves the key with no entry.
pub(crate) fn index(s: &Shared, inner: &mut Inner, key: &[u8], loc: Loc) {
    if let Some(old) = inner.index.get(key)
        && (old.pack, old.off) > (loc.pack, loc.off)
    {
        return;
    }
    inner.unindex(key);
    if s.purged(key, inner.writer(loc.writer), loc.time) {
        return;
    }
    inner.index_insert(key, loc);
}

/// Seal `id` if it is not the active pack, has no reservations left and has no hint yet (or
/// delete it if it is empty). A failure is logged; the next rotation tries again.
pub(crate) fn seal_if_done(s: &Shared, inner: &mut Inner, id: u32) {
    let ready = inner.active != Some(id)
        && inner
            .packs
            .get(&id)
            .is_some_and(|p| p.outstanding == 0 && !p.sealed);
    if !ready {
        return;
    }
    // its only records were failed writes given back: as an empty pack at Close (adopted
    // Q-STORE-2), delete it instead of sealing it
    if let Some(p) = inner.packs.get(&id)
        && p.size == 0
    {
        let _ = gofs::remove(&p.path);
        inner.packs.remove(&id);
        return;
    }
    if let Err(e) = seal(s, inner, id) {
        log_seal_error(s, id, &e);
    }
}
