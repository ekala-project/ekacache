//! A stream whose reads and writes fail with `TimedOut` when they make no progress for a while
//! (`behaviors/ecd-remote.md` §Limits and timeouts; adopted Q-PROTO-9, `ecd-protocol.md`
//! §Limits and timeouts, for the halves of a Unix socket, where the read timeout can also be
//! off: a connection that holds a slot, or waits for one, has none).
//!
//! It sits under TLS, so every byte the TLS layer waits for is covered. The read timeout is
//! shared with the connection, which switches it between the idle timeout (waiting for a
//! request) and the I/O timeout (inside one).
//!
//! The TLS layer polls the socket once more after each record, so a read is usually pending
//! between exchanges, its timer armed long before anyone waits on it. Two things restart that
//! timer: [`ReadTimeout::set`], and a write that makes progress (a new request or reply, whose
//! answer is waited for from then).

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::Sleep;

/// The read timeout in milliseconds, settable while the stream is owned by the TLS layer.
/// Each [`ReadTimeout::set`] starts a new wait: a read already pending is timed from then, with
/// the new value.
#[derive(Debug, Clone)]
pub struct ReadTimeout(Arc<Shared>);

#[derive(Debug)]
struct Shared {
    /// [`OFF`]: no read timeout
    ms: AtomicU64,
    /// bumped by every `set`
    epoch: AtomicU64,
    /// a read or write of the stream timed out
    fired: AtomicBool,
}

/// `Shared::ms` when reads have no timeout.
const OFF: u64 = u64::MAX;

impl ReadTimeout {
    pub fn new(d: Duration) -> ReadTimeout {
        ReadTimeout(Arc::new(Shared {
            ms: AtomicU64::new(ms(d)),
            epoch: AtomicU64::new(0),
            fired: AtomicBool::new(false),
        }))
    }

    pub fn set(&self, d: Duration) {
        self.0.ms.store(ms(d), Ordering::Relaxed);
        self.0.epoch.fetch_add(1, Ordering::Release);
    }

    /// No read timeout until the next [`ReadTimeout::set`]; a read already pending stops
    /// being timed.
    pub fn off(&self) {
        self.0.ms.store(OFF, Ordering::Relaxed);
        self.0.epoch.fetch_add(1, Ordering::Release);
    }

    /// Did a read or write of a stream with this timeout time out?
    pub fn fired(&self) -> bool {
        self.0.fired.load(Ordering::Relaxed)
    }

    fn fire(&self) {
        self.0.fired.store(true, Ordering::Relaxed);
    }

    fn get(&self) -> (Option<Duration>, u64) {
        let epoch = self.0.epoch.load(Ordering::Acquire);
        let ms = self.0.ms.load(Ordering::Relaxed);
        ((ms != OFF).then(|| Duration::from_millis(ms)), epoch)
    }
}

fn ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(OFF).min(OFF - 1)
}

/// `S` with no-progress timeouts.
#[derive(Debug)]
pub struct Timed<S> {
    inner: S,
    read_timeout: ReadTimeout,
    write_timeout: Duration,
    rsleep: Option<Pin<Box<Sleep>>>,
    /// the `ReadTimeout` epoch `rsleep` was armed in
    repoch: u64,
    wsleep: Option<Pin<Box<Sleep>>>,
}

impl<S> Timed<S> {
    pub fn new(inner: S, read_timeout: ReadTimeout, write_timeout: Duration) -> Timed<S> {
        Timed {
            inner,
            read_timeout,
            write_timeout,
            rsleep: None,
            repoch: 0,
            wsleep: None,
        }
    }

    pub fn get_ref(&self) -> &S {
        &self.inner
    }

    /// A pending read is timed from now (reset, not dropped, so its waker stays registered).
    fn restart_read(&mut self) {
        if let Some(s) = &mut self.rsleep {
            match self.read_timeout.get() {
                (Some(d), _) => s.as_mut().reset(tokio::time::Instant::now() + d),
                (None, _) => self.rsleep = None,
            }
        }
    }
}

fn timed_out() -> io::Error {
    // Go's text for a deadline that passed (`os.ErrDeadlineExceeded`), as a PUT body read logs it
    io::Error::new(io::ErrorKind::TimedOut, "i/o timeout")
}

/// `Ready(Err(TimedOut))` once the sleep armed at the first `Pending` has fired.
fn expired(slot: &mut Option<Pin<Box<Sleep>>>, d: Duration, cx: &mut Context<'_>) -> bool {
    let s = slot.get_or_insert_with(|| Box::pin(tokio::time::sleep(d)));
    if s.as_mut().poll(cx).is_ready() {
        *slot = None;
        return true;
    }
    false
}

impl<S: AsyncRead + Unpin> AsyncRead for Timed<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_read(cx, buf) {
            Poll::Ready(r) => {
                this.rsleep = None;
                Poll::Ready(r)
            }
            Poll::Pending => {
                let (d, epoch) = this.read_timeout.get();
                if epoch != this.repoch {
                    this.rsleep = None;
                    this.repoch = epoch;
                }
                let Some(d) = d else {
                    return Poll::Pending;
                };
                if expired(&mut this.rsleep, d, cx) {
                    this.read_timeout.fire();
                    Poll::Ready(Err(timed_out()))
                } else {
                    Poll::Pending
                }
            }
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Timed<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_write(cx, buf) {
            Poll::Ready(r) => {
                this.wsleep = None;
                if matches!(r, Ok(n) if n > 0) {
                    this.restart_read();
                }
                Poll::Ready(r)
            }
            Poll::Pending => {
                if expired(&mut this.wsleep, this.write_timeout, cx) {
                    this.read_timeout.fire();
                    Poll::Ready(Err(timed_out()))
                } else {
                    Poll::Pending
                }
            }
        }
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_write_vectored(cx, bufs) {
            Poll::Ready(r) => {
                this.wsleep = None;
                if matches!(r, Ok(n) if n > 0) {
                    this.restart_read();
                }
                Poll::Ready(r)
            }
            Poll::Pending => {
                if expired(&mut this.wsleep, this.write_timeout, cx) {
                    this.read_timeout.fire();
                    Poll::Ready(Err(timed_out()))
                } else {
                    Poll::Pending
                }
            }
        }
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_flush(cx) {
            Poll::Ready(r) => {
                this.wsleep = None;
                Poll::Ready(r)
            }
            Poll::Pending => {
                if expired(&mut this.wsleep, this.write_timeout, cx) {
                    this.read_timeout.fire();
                    Poll::Ready(Err(timed_out()))
                } else {
                    Poll::Pending
                }
            }
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

    const T: Duration = Duration::from_millis(300);

    fn run(f: impl Future<Output = ()>) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(f);
    }

    /// A stream whose read timer was armed, as the TLS layer leaves it, longer than `T` ago.
    async fn stale() -> (Timed<DuplexStream>, DuplexStream, ReadTimeout) {
        let (a, b) = tokio::io::duplex(64);
        let rto = ReadTimeout::new(T);
        let mut t = Timed::new(a, rto.clone(), T);
        let mut buf = [0u8; 1];
        let early = tokio::time::timeout(Duration::from_millis(10), t.read(&mut buf)).await;
        assert!(early.is_err());
        tokio::time::sleep(T + Duration::from_millis(100)).await;
        (t, b, rto)
    }

    /// The peer's byte, written as soon as `t` waits (this is a current-thread runtime).
    async fn read_one(t: &mut Timed<DuplexStream>, mut b: DuplexStream) -> io::Result<u8> {
        let peer = tokio::spawn(async move {
            b.write_all(b"y").await.unwrap();
            b
        });
        let mut buf = [0u8; 1];
        let r = t.read_exact(&mut buf).await.map(|_| buf[0]);
        drop(peer.await.unwrap());
        r
    }

    #[test]
    fn a_read_with_no_progress_times_out() {
        run(async {
            let (mut t, _b, _) = stale().await;
            let mut buf = [0u8; 1];
            let e = t.read(&mut buf).await.unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        });
    }

    #[test]
    fn setting_the_timeout_restarts_a_pending_read() {
        run(async {
            let (mut t, b, rto) = stale().await;
            rto.set(T);
            assert_eq!(read_one(&mut t, b).await.unwrap(), b'y');
        });
    }

    #[test]
    fn a_write_restarts_a_pending_read() {
        run(async {
            let (mut t, mut b, _) = stale().await;
            t.write_all(b"x").await.unwrap();
            let mut got = [0u8; 1];
            b.read_exact(&mut got).await.unwrap();
            assert_eq!(read_one(&mut t, b).await.unwrap(), b'y');
        });
    }
}
