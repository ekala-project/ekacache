//! Framed values at ecd's edges (B2): the store holds raw values, and the connections that
//! still carry framed ones convert.
//!
//! - `behaviors/ecd-protocol.md` §HELLO (version 2 is raw), §GET and §PUT: on a Unix-socket
//!   connection at version 0 or 1 a PUT body is decoded before it is stored ([`decode_body`],
//!   the error `bad value`) and a GET hit is framed before the header is written
//!   ([`frame_value`]).
//! - `behaviors/ecd-remote.md` §Bodies: the network protocol carries framed values on every
//!   version; the central server decodes PUTs and frames GETs the same way, and the upstream
//!   link frames uploads and decodes fills.
//! - `behaviors/ec-cache-client.md` §Value encoding: what a framed value is. Fewer than 4 bytes,
//!   a raw length over `2<<30`, or zstd frames that do not decode to exactly the raw length are
//!   not a framed value.
//!
//! Values below `SPOOL_MIN` (by the length of the result) are built in memory, larger ones in an
//! unlinked spool file from the caller (`Store::create_spool`, tier 0).

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::fs::FileExt;

use ekacache_core::frame;

use crate::goerr::GoErr;
use crate::store::{Body, MAX_VALUE, SPOOL_MIN, ValueReader};

/// The zstd level of framed values ecd builds (`ZSTD_compress` level 1, as ec).
const LEVEL: i32 = 1;
/// Decoder and encoder reads move this much at a time.
const STEP: usize = 256 << 10;

/// Why a body did not decode.
#[derive(Debug)]
pub enum DecodeError {
    /// not a framed value: `bad value` on the Unix socket, `ERR badvalue` on the network
    BadValue,
    /// the spool could not be created, read or written
    Io(GoErr),
}

impl DecodeError {
    /// The error as the Unix socket logs it.
    #[must_use]
    pub fn into_goerr(self) -> GoErr {
        match self {
            DecodeError::BadValue => GoErr::msg("bad value"),
            DecodeError::Io(e) => e,
        }
    }
}

/// A framed value ready to send: `len` bytes from offset 0.
pub enum Framed {
    Mem(Vec<u8>),
    Spool { file: File, len: u64 },
}

impl Framed {
    #[must_use]
    pub fn len(&self) -> u64 {
        match self {
            Framed::Mem(v) => v.len() as u64,
            Framed::Spool { len, .. } => *len,
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The bytes from `off`, up to `buf.len()`, into `buf`; the count read (0 at the end). For
    /// [`Framed::Spool`] this blocks.
    pub fn read_at(&self, buf: &mut [u8], off: u64) -> io::Result<usize> {
        match self {
            Framed::Mem(v) => {
                let start = usize::try_from(off).unwrap_or(usize::MAX).min(v.len());
                let n = buf.len().min(v.len() - start);
                buf[..n].copy_from_slice(&v[start..start + n]);
                Ok(n)
            }
            Framed::Spool { file, len } => {
                let want = buf
                    .len()
                    .min(usize::try_from(len.saturating_sub(off)).unwrap_or(usize::MAX));
                loop {
                    match file.read_at(&mut buf[..want], off) {
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        r => return r,
                    }
                }
            }
        }
    }
}

/// The raw length in a framed value's header, if it is at most `2<<30`.
fn raw_len(header: [u8; frame::HEADER]) -> Option<u64> {
    let raw = u64::from(u32::from_le_bytes(header));
    (raw <= MAX_VALUE as u64).then_some(raw)
}

/// Decode a framed PUT body of `size` bytes into the raw value to store, and its length. A
/// result of `SPOOL_MIN` bytes or more goes to a spool from `spool`.
pub fn decode_body(
    body: Body,
    size: i64,
    spool: impl FnOnce() -> Result<(File, Vec<u8>), GoErr>,
) -> Result<(i64, Body), DecodeError> {
    match body {
        Body::Mem(wire) => {
            let header: [u8; frame::HEADER] = wire
                .get(..frame::HEADER)
                .and_then(|h| h.try_into().ok())
                .ok_or(DecodeError::BadValue)?;
            let raw = raw_len(header).ok_or(DecodeError::BadValue)?;
            if raw < SPOOL_MIN as u64 {
                let v = frame::decode(&wire).ok_or(DecodeError::BadValue)?;
                return Ok((v.len() as i64, Body::Mem(v)));
            }
            let mut src = Source::new(&wire[frame::HEADER..]);
            into_spool(&mut src, raw, spool, |_| {
                unreachable!("memory reads do not fail")
            })
        }
        Body::Spool { file, name } => {
            let size = u64::try_from(size).unwrap_or(0);
            let mut header = [0u8; frame::HEADER];
            if size < frame::HEADER as u64 {
                return Err(DecodeError::BadValue);
            }
            file.read_exact_at(&mut header, 0)
                .map_err(|e| DecodeError::Io(GoErr::path("read", &name, &e)))?;
            let raw = raw_len(header).ok_or(DecodeError::BadValue)?;
            if size == frame::HEADER as u64 {
                // no frames at all: the empty value, as `frame::decode` has it
                return if raw == 0 {
                    Ok((0, Body::Mem(Vec::new())))
                } else {
                    Err(DecodeError::BadValue)
                };
            }
            let at = At {
                file: &file,
                pos: frame::HEADER as u64,
                end: size,
            };
            let mut src = Source::new(at);
            let read_err = |e: &io::Error| DecodeError::Io(GoErr::path("read", &name, e));
            if raw < SPOOL_MIN as u64 {
                let mut out = Vec::with_capacity(raw as usize);
                decode_into(&mut src, raw, &mut out, read_err, |_| {
                    unreachable!("a Vec takes every write")
                })?;
                return Ok((raw as i64, Body::Mem(out)));
            }
            into_spool(&mut src, raw, spool, read_err)
        }
    }
}

/// Decode into a new spool file.
fn into_spool<R: Read>(
    src: &mut Source<R>,
    raw: u64,
    spool: impl FnOnce() -> Result<(File, Vec<u8>), GoErr>,
    read_err: impl Fn(&io::Error) -> DecodeError,
) -> Result<(i64, Body), DecodeError> {
    let (mut file, name) = spool().map_err(DecodeError::Io)?;
    decode_into(src, raw, &mut file, read_err, |e| {
        DecodeError::Io(GoErr::path("write", &name, e))
    })?;
    Ok((raw as i64, Body::Spool { file, name }))
}

/// The zstd frames in `src` into `out`; they must decode to exactly `raw` bytes. A read error of
/// `src` itself (as opposed to bad data) is `read_err`.
fn decode_into<R: Read>(
    src: &mut Source<R>,
    raw: u64,
    out: &mut impl Write,
    read_err: impl Fn(&io::Error) -> DecodeError,
    write_err: impl Fn(&io::Error) -> DecodeError,
) -> Result<(), DecodeError> {
    // every frame of the stream, concatenated; one byte past `raw` is enough to know it is long
    let dec = zstd::stream::read::Decoder::new(&mut *src).map_err(|_| DecodeError::BadValue)?;
    let mut dec = dec.take(raw + 1);
    let mut buf = vec![0u8; STEP];
    let mut total = 0u64;
    loop {
        let n = match dec.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                drop(dec);
                return Err(match src.err.take() {
                    Some(e) => read_err(&e),
                    None => DecodeError::BadValue,
                });
            }
        };
        total += n as u64;
        if total > raw {
            return Err(DecodeError::BadValue);
        }
        out.write_all(&buf[..n]).map_err(|e| write_err(&e))?;
    }
    drop(dec);
    if let Some(e) = src.err.take() {
        return Err(read_err(&e));
    }
    if total == raw {
        Ok(())
    } else {
        Err(DecodeError::BadValue)
    }
}

/// A reader that keeps its first error, so a failing spool read is told apart from frames that
/// do not decode.
struct Source<R> {
    inner: R,
    err: Option<io::Error>,
}

impl<R> Source<R> {
    fn new(inner: R) -> Self {
        Self { inner, err: None }
    }
}

impl<R: Read> Read for Source<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.inner.read(buf) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    let copy = io::Error::new(e.kind(), e.to_string());
                    self.err.get_or_insert(e);
                    return Err(copy);
                }
                ok => return ok,
            }
        }
    }
}

/// `file[pos..end]` as a reader.
struct At<'a> {
    file: &'a File,
    pos: u64,
    end: u64,
}

impl Read for At<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = usize::try_from(self.end.saturating_sub(self.pos)).unwrap_or(usize::MAX);
        let want = buf.len().min(left);
        if want == 0 {
            return Ok(0);
        }
        let n = self.file.read_at(&mut buf[..want], self.pos)?;
        if n == 0 {
            // the spool is shorter than the body that was written to it
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.pos += n as u64;
        Ok(n)
    }
}

/// Read the whole value as it is, checked, without framing it (`ecd-remote.md` §Write-behind,
/// network version 2, adopted 2026-12-31): in memory below `SPOOL_MIN` bytes, else in a spool
/// from `spool`. A bad record anywhere fails it (`is_crc_error`), so nothing unchecked is sent;
/// a value shorter than its length is `UnexpectedEof`. The result is a [`Framed`] only in that
/// it is bytes ready to send.
pub fn read_value(
    mut v: ValueReader,
    spool: impl FnOnce() -> Result<(File, Vec<u8>), GoErr>,
) -> io::Result<Framed> {
    let len = v.len();
    if len < SPOOL_MIN as u64 {
        let mut buf = Vec::with_capacity(len as usize);
        v.read_to_end(&mut buf)?;
        if buf.len() as u64 != len {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        return Ok(Framed::Mem(buf));
    }
    let (mut file, _name) =
        spool().map_err(|e| io::Error::other(String::from_utf8_lossy(&e.text()).into_owned()))?;
    let mut buf = vec![0u8; STEP];
    let mut total = 0u64;
    loop {
        let n = match v.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        total += n as u64;
        file.write_all(&buf[..n])?;
    }
    if total != len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(Framed::Spool { file, len })
}

/// Read the whole value and frame it: in memory below `SPOOL_MIN` raw bytes, else in a spool
/// from `spool`. A recipe is sent as its stored blocks, one frame each ([`frame_blocks`]); a
/// value record is compressed at level 1. Errors of the reader (a CRC mismatch:
/// `is_crc_error`) come back as they are; a value shorter than its length is `UnexpectedEof`.
pub fn frame_value(
    mut v: ValueReader,
    spool: impl FnOnce() -> Result<(File, Vec<u8>), GoErr>,
) -> io::Result<Framed> {
    if v.is_recipe() {
        return frame_blocks(v, spool);
    }
    let raw = v.len();
    if raw < SPOOL_MIN as u64 {
        // straight into the value's buffer, until the reader says the value ended (its last
        // read checks the record)
        let mut buf = Vec::with_capacity(raw as usize);
        v.read_to_end(&mut buf)?;
        if buf.len() as u64 != raw {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        return frame::encode(&buf)
            .map(Framed::Mem)
            .map_err(io::Error::other);
    }
    let (mut file, _name) =
        spool().map_err(|e| io::Error::other(String::from_utf8_lossy(&e.text()).into_owned()))?;
    let header = u32::try_from(raw).map_err(io::Error::other)?;
    file.write_all(&header.to_le_bytes())?;
    let mut enc =
        zstd::stream::write::Encoder::new(io::BufWriter::with_capacity(STEP, &mut file), LEVEL)?;
    enc.include_contentsize(true)?;
    enc.set_pledged_src_size(Some(raw))?;
    let mut buf = vec![0u8; STEP];
    let mut total = 0u64;
    loop {
        let n = match v.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        total += n as u64;
        enc.write_all(&buf[..n])?;
    }
    if total != raw {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    enc.finish()?.flush()?;
    let len = file.metadata()?.len();
    Ok(Framed::Spool { file, len })
}

/// `frame_value` for a recipe (`ecd-protocol.md` §GET, `ecd-remote.md` §Bodies: "the stored
/// compressed blocks as frames"): the raw length, then each block in order as a zstd frame, the
/// stored frame of a compressed block and a raw-block frame around one stored raw. Nothing is
/// recompressed or decoded: each block record's entry and CRC are checked (`ecd-store.md`
/// §Integrity, adopted 2026-12-08: a frame was decoded and compared with its block when it was
/// written), so a bad record fails the whole value before the reply header.
fn frame_blocks(
    mut v: ValueReader,
    spool: impl FnOnce() -> Result<(File, Vec<u8>), GoErr>,
) -> io::Result<Framed> {
    let raw = v.len();
    let header = u32::try_from(raw).map_err(io::Error::other)?.to_le_bytes();
    if raw < SPOOL_MIN as u64 {
        // a recipe's frames are no longer than its raw bytes plus a few per block
        let mut out = Vec::with_capacity(frame::HEADER + raw as usize / 2);
        out.extend_from_slice(&header);
        while v.next_frame(&mut out)? {}
        if v.remaining() != 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        return Ok(Framed::Mem(out));
    }
    let (mut file, _name) =
        spool().map_err(|e| io::Error::other(String::from_utf8_lossy(&e.text()).into_owned()))?;
    let mut buf = Vec::with_capacity(STEP + 2 * crate::store::BLOCK_MAX);
    buf.extend_from_slice(&header);
    while v.next_frame(&mut buf)? {
        if buf.len() >= STEP {
            file.write_all(&buf)?;
            buf.clear();
        }
    }
    if v.remaining() != 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    file.write_all(&buf)?;
    let len = file.metadata()?.len();
    Ok(Framed::Spool { file, len })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::unnecessary_wraps)]
    fn no_spool() -> Result<(File, Vec<u8>), GoErr> {
        panic!("no spool expected")
    }

    #[allow(clippy::unnecessary_wraps)] // the shape of `Store::create_spool`
    fn tmp_spool() -> Result<(File, Vec<u8>), GoErr> {
        Ok((tempfile::tempfile().unwrap(), b"put-test.tmp".to_vec()))
    }

    fn body_bytes(b: Body) -> Vec<u8> {
        match b {
            Body::Mem(v) => v,
            Body::Spool { file, .. } => {
                let mut out = Vec::new();
                let mut at = At {
                    file: &file,
                    pos: 0,
                    end: u64::MAX,
                };
                let _ = at.read_to_end(&mut out);
                out
            }
        }
    }

    fn mem(wire: &[u8]) -> Result<Vec<u8>, DecodeError> {
        decode_body(Body::Mem(wire.to_vec()), wire.len() as i64, tmp_spool).map(|(n, b)| {
            let v = body_bytes(b);
            assert_eq!(n as usize, v.len());
            v
        })
    }

    fn spooled(wire: &[u8]) -> Result<Vec<u8>, DecodeError> {
        let (mut f, name) = tmp_spool().unwrap();
        f.write_all(wire).unwrap();
        decode_body(Body::Spool { file: f, name }, wire.len() as i64, tmp_spool).map(|(n, b)| {
            let v = body_bytes(b);
            assert_eq!(n as usize, v.len());
            v
        })
    }

    fn both(wire: &[u8]) -> Option<Vec<u8>> {
        let a = mem(wire).ok();
        let b = spooled(wire).ok();
        assert_eq!(a, b);
        a
    }

    fn zstd_frame(raw: &[u8]) -> Vec<u8> {
        zstd::bulk::compress(raw, 3).unwrap()
    }

    #[test]
    fn decodes_what_frame_encodes() {
        for raw in [&b""[..], b"x", b"hello world"] {
            assert_eq!(both(&frame::encode(raw).unwrap()).as_deref(), Some(raw));
        }
        assert_eq!(both(&[0, 0, 0, 0]).as_deref(), Some(&b""[..]));
    }

    #[test]
    fn concatenated_and_sizeless_frames() {
        let mut wire = 10u32.to_le_bytes().to_vec();
        wire.extend(zstd_frame(b"hello"));
        wire.extend(zstd_frame(b"world"));
        assert_eq!(both(&wire).as_deref(), Some(&b"helloworld"[..]));
        // a streamed frame with no content size
        let mut enc = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
        enc.include_contentsize(false).unwrap();
        enc.write_all(b"streamed").unwrap();
        let mut wire = 8u32.to_le_bytes().to_vec();
        wire.extend(enc.finish().unwrap());
        assert_eq!(both(&wire).as_deref(), Some(&b"streamed"[..]));
    }

    #[test]
    fn bad_values() {
        assert!(both(b"").is_none());
        assert!(both(&[0, 0, 0]).is_none());
        assert!(both(&[1, 0, 0, 0]).is_none());
        let good = frame::encode(b"hello world hello world").unwrap();
        // truncated
        assert!(both(&good[..good.len() - 1]).is_none());
        // trailing garbage
        let mut wire = good.clone();
        wire.extend_from_slice(b"xyzzy!");
        assert!(both(&wire).is_none());
        // wrong raw length, both ways
        let mut wire = good.clone();
        wire[0] += 1;
        assert!(both(&wire).is_none());
        let mut wire = good;
        wire[0] -= 1;
        assert!(both(&wire).is_none());
        // a raw length over 2<<30
        let mut wire = ((2u32 << 30) + 1).to_le_bytes().to_vec();
        wire.extend(zstd_frame(b"x"));
        assert!(both(&wire).is_none());
        // not zstd at all
        assert!(both(b"\x05\0\0\0hello").is_none());
    }

    #[test]
    fn large_values_spool() {
        let raw: Vec<u8> = (0..(SPOOL_MIN as usize + 12345))
            .map(|i| (i % 251) as u8)
            .collect();
        let wire = frame::encode(&raw).unwrap();
        assert!((wire.len() as i64) < SPOOL_MIN);
        let (n, body) = decode_body(Body::Mem(wire.clone()), wire.len() as i64, tmp_spool)
            .ok()
            .unwrap();
        assert_eq!(n as usize, raw.len());
        assert!(matches!(body, Body::Spool { .. }));
        assert_eq!(body_bytes(body), raw);
        assert_eq!(spooled(&wire).ok().unwrap(), raw);
        // one byte short of the claimed length
        let mut short = wire;
        short[..4].copy_from_slice(&(raw.len() as u32 + 1).to_le_bytes());
        assert!(both(&short).is_none());
    }

    #[test]
    fn small_mem_bodies_need_no_spool() {
        let wire = frame::encode(b"abc").unwrap();
        let (n, b) = decode_body(Body::Mem(wire.clone()), wire.len() as i64, no_spool)
            .ok()
            .unwrap();
        assert_eq!((n, body_bytes(b)), (3, b"abc".to_vec()));
    }

    #[test]
    fn framed_read_at() {
        let f = Framed::Mem(b"abcdef".to_vec());
        let mut buf = [0u8; 4];
        assert_eq!(f.read_at(&mut buf, 4).unwrap(), 2);
        assert_eq!(&buf[..2], b"ef");
        assert_eq!(f.read_at(&mut buf, 9).unwrap(), 0);
        let (mut file, _) = tmp_spool().unwrap();
        file.write_all(b"abcdefXX").unwrap();
        let f = Framed::Spool { file, len: 6 };
        assert_eq!(f.read_at(&mut buf, 4).unwrap(), 2);
        assert_eq!(&buf[..2], b"ef");
    }
}
