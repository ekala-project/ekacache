//! Reading: `Get`, the value reader and its integrity check (`ecd-store.md` §Reading, §Recency,
//! §Integrity; adopted Q-STORE-6).

use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::FileExt;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};

use super::Shared;
use super::pack::Loc;
use super::record::{MAGIC, REC_HEADER, parse_record_header};
use super::write::rec_offset;
use crate::crc32c::Crc;
use crate::gofs;

/// The error a [`ValueReader`] returns when the record is bad.
const CRC_MSG: &str = "crc mismatch";

/// Is `e` a [`ValueReader`]'s integrity failure (as opposed to an I/O error)?
pub fn is_crc_error(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::InvalidData && e.to_string() == CRC_MSG
}

/// What the reader checks the record against, and how far it got.
#[derive(Debug, Clone)]
struct Check {
    store: Weak<Shared>,
    key: Box<[u8]>,
    writer: Box<[u8]>,
    loc: Loc,
    rec_off: u64,
    /// the CRC so far and the record's, once the head was read
    crc: Option<(Crc, u32)>,
    /// a mismatch was found (and reported)
    bad: bool,
}

/// A positional reader over one value (Go's `io.SectionReader` over the pack fd). It holds the
/// pack's descriptor, so it keeps working after the pack is demoted or evicted.
///
/// The first read checks the record's head against the index; every byte read goes into the
/// CRC, and the read that would return the last bytes of the value fails instead if the CRC
/// does not match. A failure drops the index entry and is logged, once.
#[derive(Debug, Clone)]
pub struct ValueReader {
    file: Arc<File>,
    off: u64,
    len: u64,
    pos: u64,
    check: Check,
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

    /// The record is bad: drop the entry if it still points at this record, log, count.
    fn fail(&mut self) -> io::Error {
        if !self.check.bad {
            self.check.bad = true;
            if let Some(s) = self.check.store.upgrade() {
                {
                    let mut inner = s.write();
                    if inner.index.get(&self.check.key[..]) == Some(&self.check.loc) {
                        inner.unindex(&self.check.key);
                    }
                }
                s.crc_errors.fetch_add(1, Ordering::Relaxed);
                let mut msg = b"crc ".to_vec();
                msg.extend_from_slice(&self.check.key);
                msg.extend_from_slice(
                    format!(": mismatch in pack {:06}", self.check.loc.pack).as_bytes(),
                );
                s.log.log(&msg);
            }
        }
        io::Error::new(io::ErrorKind::InvalidData, CRC_MSG)
    }

    /// Read the record's head and compare it with the index entry; start the CRC.
    fn start(&mut self) -> io::Result<()> {
        let c = &self.check;
        let head_len = REC_HEADER + c.writer.len() + c.key.len();
        let mut head = vec![0u8; head_len];
        if let Err(e) = self.file.read_exact_at(&mut head, c.rec_off) {
            // a pack shorter than the index says: a short value, as before
            return if e.kind() == io::ErrorKind::UnexpectedEof {
                Err(self.fail())
            } else {
                Err(e)
            };
        }
        let mut fixed = [0u8; REC_HEADER];
        fixed.copy_from_slice(&head[..REC_HEADER]);
        let h = parse_record_header(&fixed);
        let ok = h.magic == MAGIC
            && h.klen as usize == c.key.len()
            && u64::from(h.vlen) == self.len
            && usize::from(h.wlen) == c.writer.len()
            && head[REC_HEADER..REC_HEADER + c.writer.len()] == c.writer[..]
            && head[REC_HEADER + c.writer.len()..] == c.key[..];
        if !ok {
            return Err(self.fail());
        }
        self.check.crc = Some((Crc::new().update(&head[8..]), h.crc));
        Ok(())
    }
}

impl Read for ValueReader {
    /// `pread` at the current position. `Ok(0)` at the end of the value; a pack shorter than the
    /// index says, or a record that fails its check, is an [`is_crc_error`] error.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.check.bad {
            return Err(io::Error::new(io::ErrorKind::InvalidData, CRC_MSG));
        }
        if self.check.crc.is_none() {
            self.start()?;
        }
        let left = self.len - self.pos;
        let want = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        let n = if want == 0 {
            0
        } else {
            match self.file.read_at(&mut buf[..want], self.off + self.pos)? {
                0 => return Err(self.fail()),
                n => n,
            }
        };
        let Some((crc, want_crc)) = self.check.crc else {
            return Err(self.fail());
        };
        let crc = crc.update(&buf[..n]);
        self.check.crc = Some((crc, want_crc));
        if self.pos + n as u64 == self.len && crc.finish() != want_crc {
            return Err(self.fail());
        }
        self.pos += n as u64;
        Ok(n)
    }
}

/// Is `key` indexed in a pack that exists? No recency effect (`ecd-remote.md` §Read-ahead).
pub(crate) fn contains(s: &Shared, key: &[u8]) -> bool {
    let inner = s.read();
    inner
        .index
        .get(key)
        .is_some_and(|l| inner.packs.contains_key(&l.pack))
}

/// `Get(key)`: under the read lock, mark the pack used and, at most every touchEvery (CAS so
/// that one of several concurrent readers does it), set its mtime; errors ignored. Does not
/// check `closed`.
pub(crate) fn get(s: &Arc<Shared>, key: &[u8]) -> Option<ValueReader> {
    let inner = s.read();
    let l = *inner.index.get(key)?;
    let p = inner.packs.get(&l.pack)?;
    let now = s.now();
    p.used.store(now, Ordering::SeqCst);
    let last = p.touched.load(Ordering::SeqCst);
    if now.wrapping_sub(last) > s.touch_every_ns
        && p.touched
            .compare_exchange(last, now, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    {
        // the path of the pack in its current tier; atime unchanged
        let _ = gofs::set_mtime(&p.path, now);
    }
    Some(ValueReader {
        file: Arc::clone(&p.file),
        off: u64::from(l.off),
        len: u64::from(l.len),
        pos: 0,
        check: Check {
            store: Arc::downgrade(s),
            key: key.into(),
            writer: inner.writer(l.writer).into(),
            loc: l,
            rec_off: rec_offset(&inner, key, &l),
            crc: None,
            bad: false,
        },
    })
}
