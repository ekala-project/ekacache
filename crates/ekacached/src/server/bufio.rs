//! The connection's buffers, with Go `bufio` semantics where they show through
//! (`behaviors/ecd-protocol.md` §Request lines, §Replies and flushing, §IDS, Q-PROTO-5,
//! Q-PROTO-11; `implementation/03-ecd-server.md` §Exact-buffer emulation).
//!
//! - [`LineReader`] is `bufio.NewReaderSize(conn, 1<<16)` with `ReadSlice('\n')`: a line must fit
//!   the 65 536-byte buffer with its `\n`; the 65 536th byte without one is a hang-up, and a
//!   partial line before EOF is never returned. PUT bodies are read from the same buffer first.
//! - [`GoBufWriter`] is `bufio.NewWriter(conn)` (4 096 bytes): `Write` fills the buffer to the
//!   brim and flushes it, and writes a large chunk straight through when the buffer is empty.
//!   That is why `IDS 5000` cut short by EOF delivers exactly 4 096 bytes.
//!
//! Neither buffer is zero-filled (`implementation/16-performance.md` §D7): the reader reads into
//! the spare capacity of a `Vec` of exactly `1<<16` bytes, and the writer appends to one of
//! 4 096. A connection that only ever sends a few short lines touches a page or two.

use std::io;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// `1<<16`, the request buffer.
pub const READ_BUF: usize = 1 << 16;
/// Go's `bufio` default, the reply buffer.
pub const WRITE_BUF: usize = 4096;

/// Why a line could not be read: every case is a hang-up.
#[derive(Debug)]
pub enum LineError {
    /// EOF, with or without a partial line before it (Q-PROTO-11)
    Eof,
    /// `ErrBufferFull`: 65 536 bytes without a newline (H2)
    TooLong,
    Io(io::Error),
}

/// `bufio.Reader` over the connection, as far as `ReadSlice`, `Read` and `fill` go.
///
/// `buf.len()` is Go's `b.w` (the bytes filled) and `cap` the buffer size; `buf` never holds
/// more than `cap` bytes.
#[derive(Debug)]
pub struct LineReader<R> {
    inner: R,
    buf: Vec<u8>,
    cap: usize,
    r: usize,
    /// Go's `b.err`: returned once, after the buffered bytes
    err: Option<LineError>,
}

impl<R: AsyncRead + Unpin> LineReader<R> {
    pub fn new(inner: R) -> LineReader<R> {
        LineReader::with_capacity(inner, READ_BUF)
    }

    pub fn with_capacity(inner: R, cap: usize) -> LineReader<R> {
        LineReader {
            inner,
            buf: Vec::with_capacity(cap),
            cap,
            r: 0,
            err: None,
        }
    }

    /// Bytes buffered and not consumed.
    pub fn buffered(&self) -> usize {
        self.buf.len() - self.r
    }

    pub fn get_ref(&self) -> &R {
        &self.inner
    }

    pub fn get_mut(&mut self) -> &mut R {
        &mut self.inner
    }

    /// The stream, dropping whatever is buffered.
    pub fn into_inner(self) -> R {
        self.inner
    }

    /// `ReadSlice('\n')` minus the `\n`.
    pub async fn read_line(&mut self) -> Result<&[u8], LineError> {
        let mut s = 0;
        loop {
            match self.scan(s) {
                Scan::Line(start, end) => return Ok(&self.buf[start..end]),
                Scan::Failed(e) => return Err(e),
                Scan::NeedMore => {}
            }
            s = self.buffered();
            self.fill().await;
        }
    }

    /// A line that is complete in the buffer, without any I/O: `Some(Ok)`, or `Some(Err)` where
    /// `ReadSlice` would fail without reading, or `None` if it would have to read.
    pub fn buffered_line(&mut self) -> Option<Result<&[u8], LineError>> {
        match self.scan(0) {
            Scan::Line(start, end) => Some(Ok(&self.buf[start..end])),
            Scan::Failed(e) => Some(Err(e)),
            Scan::NeedMore => None,
        }
    }

    /// Is a whole line (with its `\n`) in the buffer, so that [`LineReader::read_line`] would
    /// not read? (`ecd-protocol.md` §Replies and flushing, adopted 2026-12-31.)
    pub fn has_line(&self) -> bool {
        memchr(b'\n', &self.buf[self.r..]).is_some()
    }

    /// Up to `max` lines that are complete in the buffer after the read position, without
    /// consuming them or reading (`ecd-remote.md` §Read-ahead step 1).
    pub fn peek_lines(&self, max: usize) -> impl Iterator<Item = &[u8]> {
        let mut rest = &self.buf[self.r..];
        std::iter::from_fn(move || {
            let i = memchr(b'\n', rest)?;
            let line = &rest[..i];
            rest = &rest[i + 1..];
            Some(line)
        })
        .take(max)
    }

    /// One pass of `ReadSlice`'s loop body over the buffer, from offset `s` of the unread bytes.
    fn scan(&mut self, s: usize) -> Scan {
        if let Some(i) = memchr(b'\n', &self.buf[self.r + s..]) {
            let start = self.r;
            let end = self.r + s + i;
            self.r = end + 1;
            return Scan::Line(start, end);
        }
        if let Some(e) = self.err.take() {
            self.r = self.buf.len();
            return Scan::Failed(e);
        }
        if self.buffered() >= self.cap {
            self.r = self.buf.len();
            return Scan::Failed(LineError::TooLong);
        }
        Scan::NeedMore
    }

    /// Slide the unread bytes to the front.
    fn slide(&mut self) {
        if self.r > 0 {
            self.buf.drain(..self.r);
            self.r = 0;
        }
    }

    /// One read into the spare capacity, up to `cap` bytes in all. The caller makes sure there
    /// is room: `Vec::with_capacity` gave exactly `cap`, so `read_buf` never grows `buf`.
    async fn read_more(&mut self) -> io::Result<usize> {
        debug_assert!(self.buf.len() < self.cap && self.buf.capacity() == self.cap);
        self.inner.read_buf(&mut self.buf).await
    }

    /// `fill()`: slide the unread bytes to the front, then one successful read.
    async fn fill(&mut self) {
        self.slide();
        loop {
            match self.read_more().await {
                Ok(0) => {
                    self.err = Some(LineError::Eof);
                    return;
                }
                Ok(_) => return,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    self.err = Some(LineError::Io(e));
                    return;
                }
            }
        }
    }

    /// `Read(p)`: buffered bytes first; with an empty buffer, one read (straight into `p` when
    /// it is at least as large as the buffer). Never `Ok(0)` for a non-empty `p`.
    pub async fn read(&mut self, p: &mut [u8]) -> Result<usize, LineError> {
        if p.is_empty() {
            return Ok(0);
        }
        if self.r == self.buf.len() {
            if let Some(e) = self.err.take() {
                return Err(e);
            }
            if p.len() >= self.cap {
                return read_some(&mut self.inner, p).await;
            }
            self.r = 0;
            self.buf.clear();
            loop {
                match self.read_more().await {
                    Ok(0) => return Err(LineError::Eof),
                    Ok(_) => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(LineError::Io(e)),
                }
            }
        }
        let n = p.len().min(self.buffered());
        p[..n].copy_from_slice(&self.buf[self.r..self.r + n]);
        self.r += n;
        Ok(n)
    }

    /// Adopted Q-SLOT-1: wait until the peer hangs up (EOF or a read error), without consuming
    /// anything: bytes that arrive meanwhile are kept in the buffer for the requests after the
    /// SLOT. With a full buffer it stops reading and never returns, which is Go's behaviour
    /// (the daemon reads nothing while a SLOT waits). Cancel-safe: dropping the future loses no
    /// byte.
    pub async fn wait_hangup(&mut self) {
        loop {
            if self.err.is_some() {
                return;
            }
            if self.buf.len() == self.cap {
                self.slide();
            }
            if self.buf.len() == self.cap {
                std::future::pending::<()>().await;
            }
            match self.read_more().await {
                Ok(0) => self.err = Some(LineError::Eof),
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => self.err = Some(LineError::Io(e)),
            }
        }
    }
}

/// One read that returns data: EOF and errors become [`LineError`]s.
async fn read_some<R: AsyncRead + Unpin>(inner: &mut R, p: &mut [u8]) -> Result<usize, LineError> {
    loop {
        match inner.read(p).await {
            Ok(0) => return Err(LineError::Eof),
            Ok(n) => return Ok(n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(LineError::Io(e)),
        }
    }
}

enum Scan {
    Line(usize, usize),
    Failed(LineError),
    NeedMore,
}

use memchr::memchr;

/// `bufio.Writer` over the connection. After a write error the writer is dead (Go keeps
/// `b.err`); the server hangs up on the first one anyway.
#[derive(Debug)]
pub struct GoBufWriter<W> {
    inner: W,
    /// the bytes waiting for a flush; its capacity is the buffer size
    buf: Vec<u8>,
    cap: usize,
    /// how much of `buf` is whole replies ([`GoBufWriter::mark`])
    committed: usize,
    failed: bool,
}

fn dead() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "write failed earlier")
}

impl<W: AsyncWrite + Unpin> GoBufWriter<W> {
    pub fn new(inner: W) -> GoBufWriter<W> {
        GoBufWriter::with_capacity(inner, WRITE_BUF)
    }

    pub fn with_capacity(inner: W, cap: usize) -> GoBufWriter<W> {
        GoBufWriter {
            inner,
            buf: Vec::with_capacity(cap),
            cap,
            committed: 0,
            failed: false,
        }
    }

    /// Everything buffered now is whole replies: [`GoBufWriter::flush_committed`] sends it.
    pub fn mark(&mut self) {
        self.committed = self.buf.len();
    }

    /// Send the replies marked whole, not what was written after the mark (`ecd-protocol.md`
    /// §Every hang-up, adopted 2026-12-31: a hang-up sends the replies of the requests answered
    /// before it, not the failing request's partial reply).
    pub async fn flush_committed(&mut self) -> io::Result<()> {
        if self.failed {
            return Err(dead());
        }
        let n = std::mem::take(&mut self.committed);
        if n == 0 {
            return Ok(());
        }
        let res = self.inner.write_all(&self.buf[..n]).await;
        self.buf.drain(..n);
        if res.is_err() {
            self.failed = true;
        }
        res
    }

    fn available(&self) -> usize {
        self.cap - self.buf.len()
    }

    /// Bytes waiting for a flush.
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    /// `Write(p)`.
    pub async fn write(&mut self, mut p: &[u8]) -> io::Result<()> {
        while p.len() > self.available() {
            if self.failed {
                return Err(dead());
            }
            let n = if self.buf.is_empty() {
                // a large write into an empty buffer goes straight through
                if let Err(e) = self.inner.write_all(p).await {
                    self.failed = true;
                    return Err(e);
                }
                p.len()
            } else {
                let n = self.available();
                self.buf.extend_from_slice(&p[..n]);
                self.flush().await?;
                n
            };
            p = &p[n..];
        }
        if self.failed {
            return Err(dead());
        }
        self.buf.extend_from_slice(p);
        Ok(())
    }

    /// `Flush()`: nothing to do when nothing is buffered.
    pub async fn flush(&mut self) -> io::Result<()> {
        if self.failed {
            return Err(dead());
        }
        if self.buf.is_empty() {
            return Ok(());
        }
        if let Err(e) = self.inner.write_all(&self.buf).await {
            self.failed = true;
            return Err(e);
        }
        self.buf.clear();
        self.committed = 0;
        Ok(())
    }

    /// Flush the buffer and `body` together, in one vectored write where the stream takes it
    /// (`ecd-protocol.md` §GET, adopted 2026-12-31: a GET header leaves with the first chunk of
    /// the value). The bytes and their order are those of `flush` then `write_all(body)`.
    pub async fn write_through(&mut self, body: &[u8]) -> io::Result<()> {
        if self.failed {
            return Err(dead());
        }
        let (mut head, mut off) = (0, 0);
        while head < self.buf.len() || off < body.len() {
            let bufs = [
                io::IoSlice::new(&self.buf[head..]),
                io::IoSlice::new(&body[off..]),
            ];
            let n = match self.inner.write_vectored(&bufs).await {
                Ok(0) => {
                    self.failed = true;
                    return Err(io::ErrorKind::WriteZero.into());
                }
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    self.failed = true;
                    return Err(e);
                }
            };
            let from_head = n.min(self.buf.len() - head);
            head += from_head;
            off += n - from_head;
        }
        self.buf.clear();
        self.committed = 0;
        Ok(())
    }

    /// The connection itself, for the GET body that bypasses the buffer (Go `io.Copy(conn, ..)`
    /// after a flush).
    pub fn get_mut(&mut self) -> &mut W {
        &mut self.inner
    }

    /// The stream, dropping whatever is buffered.
    pub fn into_inner(self) -> W {
        self.inner
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reader that hands out the given chunks, one per read, then EOF.
    struct Chunks(std::collections::VecDeque<Vec<u8>>);

    impl AsyncRead for Chunks {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            if let Some(mut c) = self.0.pop_front() {
                let n = c.len().min(buf.remaining());
                buf.put_slice(&c[..n]);
                if n < c.len() {
                    c.drain(..n);
                    self.0.push_front(c);
                }
            }
            std::task::Poll::Ready(Ok(()))
        }
    }

    fn chunks(parts: &[&[u8]]) -> Chunks {
        Chunks(parts.iter().map(|p| p.to_vec()).collect())
    }

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
    }

    #[test]
    fn lines_split_across_reads_and_a_partial_last_line() {
        rt().block_on(async {
            let mut r = LineReader::new(chunks(&[b"GET a\nGE", b"T b\r\n", b"STATS"]));
            assert_eq!(r.read_line().await.unwrap(), b"GET a");
            assert_eq!(r.read_line().await.unwrap(), b"GET b\r");
            assert!(matches!(r.read_line().await, Err(LineError::Eof)));
        });
    }

    #[test]
    fn line_limit_is_the_buffer() {
        rt().block_on(async {
            // 65 535 content bytes and the newline fit exactly
            let mut line = vec![b'a'; READ_BUF - 1];
            line.push(b'\n');
            let mut r = LineReader::new(chunks(&[&line[..1000], &line[1000..], b"x\n"]));
            assert_eq!(r.read_line().await.unwrap().len(), READ_BUF - 1);
            assert_eq!(r.read_line().await.unwrap(), b"x");
            // one more byte without the newline is ErrBufferFull
            let long = vec![b'a'; READ_BUF];
            let mut r = LineReader::new(chunks(&[&long, b"\n"]));
            assert!(matches!(r.read_line().await, Err(LineError::TooLong)));
        });
    }

    #[test]
    fn bodies_come_from_the_buffer_first() {
        rt().block_on(async {
            let mut r = LineReader::new(chunks(&[b"PUT k 5\nab", b"cde", b"STATS\n"]));
            assert_eq!(r.read_line().await.unwrap(), b"PUT k 5");
            let mut body = [0u8; 5];
            assert_eq!(r.read(&mut body).await.unwrap(), 2);
            assert_eq!(r.read(&mut body[2..]).await.unwrap(), 3);
            assert_eq!(&body, b"abcde");
            assert_eq!(r.read_line().await.unwrap(), b"STATS");
            assert!(matches!(r.read(&mut body).await, Err(LineError::Eof)));
        });
    }

    #[test]
    fn wait_hangup_keeps_pipelined_bytes() {
        rt().block_on(async {
            let mut r = LineReader::new(chunks(&[b"SLOT b\n", b"DONE b\n", b"STATS\n"]));
            assert_eq!(r.read_line().await.unwrap(), b"SLOT b");
            r.wait_hangup().await;
            assert_eq!(r.read_line().await.unwrap(), b"DONE b");
            assert_eq!(r.read_line().await.unwrap(), b"STATS");
            assert!(matches!(r.read_line().await, Err(LineError::Eof)));
        });
    }

    #[test]
    fn peek_lines_leaves_the_buffer_alone() {
        rt().block_on(async {
            let mut r = LineReader::new(chunks(&[b"GET a\nGET b\nGET c\nGET d"]));
            assert_eq!(r.read_line().await.unwrap(), b"GET a");
            let seen: Vec<&[u8]> = r.peek_lines(63).collect();
            assert_eq!(
                seen,
                [&b"GET b"[..], b"GET c"],
                "the partial last line is not complete"
            );
            assert_eq!(r.peek_lines(1).count(), 1);
            assert_eq!(r.read_line().await.unwrap(), b"GET b");
            assert_eq!(r.peek_lines(63).collect::<Vec<_>>(), [&b"GET c"[..]]);
        });
    }

    /// Q-PROTO-5: 4 500 one-byte answers into the 4 096-byte writer, then a hang-up, put exactly
    /// 4 096 bytes on the wire. Tokio's `BufWriter` would have sent 4 095.
    #[test]
    fn go_writer_fills_to_the_brim() {
        rt().block_on(async {
            let mut out = Vec::new();
            let mut w = GoBufWriter::new(&mut out);
            for _ in 0..4500 {
                w.write(b"\n").await.unwrap();
            }
            assert_eq!(w.buffered(), 4500 - 4096);
            drop(w);
            assert_eq!(out.len(), 4096);

            // 35-byte answers: the buffer splits one of them at the 4 096 boundary
            let mut out = Vec::new();
            let mut w = GoBufWriter::new(&mut out);
            for _ in 0..200 {
                w.write(&[b'x'; 35]).await.unwrap();
            }
            drop(w);
            assert_eq!(out.len(), 4096);

            // a write larger than the buffer, into an empty buffer, goes straight through;
            // into a non-empty one it tops the buffer up first
            let mut out = Vec::new();
            let mut w = GoBufWriter::new(&mut out);
            w.write(&[1u8; 5000]).await.unwrap();
            assert_eq!(w.buffered(), 0);
            w.write(&[2u8; 10]).await.unwrap();
            w.write(&[3u8; 5000]).await.unwrap();
            assert_eq!(w.buffered(), 5010 - 4096);
            w.flush().await.unwrap();
            drop(w);
            assert_eq!(out.len(), 10_010);
        });
    }
}
