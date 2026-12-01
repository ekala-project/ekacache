//! A stream whose reads and writes fail with `TimedOut` when they make no progress for a while
//! (`behaviors/ecd-remote.md` §Limits and timeouts).
//!
//! It sits under TLS, so every byte the TLS layer waits for is covered. The read timeout is
//! shared with the connection, which switches it between the idle timeout (waiting for a
//! request) and the I/O timeout (inside one).

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::Sleep;

/// The read timeout in milliseconds, settable while the stream is owned by the TLS layer.
#[derive(Debug, Clone)]
pub struct ReadTimeout(Arc<AtomicU64>);

impl ReadTimeout {
    pub fn new(d: Duration) -> ReadTimeout {
        ReadTimeout(Arc::new(AtomicU64::new(ms(d))))
    }

    pub fn set(&self, d: Duration) {
        self.0.store(ms(d), Ordering::Relaxed);
    }

    fn get(&self) -> Duration {
        Duration::from_millis(self.0.load(Ordering::Relaxed))
    }
}

fn ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// `S` with no-progress timeouts.
#[derive(Debug)]
pub struct Timed<S> {
    inner: S,
    read_timeout: ReadTimeout,
    write_timeout: Duration,
    rsleep: Option<Pin<Box<Sleep>>>,
    wsleep: Option<Pin<Box<Sleep>>>,
}

impl<S> Timed<S> {
    pub fn new(inner: S, read_timeout: ReadTimeout, write_timeout: Duration) -> Timed<S> {
        Timed {
            inner,
            read_timeout,
            write_timeout,
            rsleep: None,
            wsleep: None,
        }
    }

    pub fn get_ref(&self) -> &S {
        &self.inner
    }
}

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "no progress")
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
                if expired(&mut this.rsleep, this.read_timeout.get(), cx) {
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
                Poll::Ready(r)
            }
            Poll::Pending => {
                if expired(&mut this.wsleep, this.write_timeout, cx) {
                    Poll::Ready(Err(timed_out()))
                } else {
                    Poll::Pending
                }
            }
        }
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
