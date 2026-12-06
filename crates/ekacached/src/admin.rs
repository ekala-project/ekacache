//! The admin endpoint: plain HTTP for metrics and health checks (`behaviors/ecd-remote.md`
//! §Admin endpoint, §Accept errors).
//!
//! Hand-written and minimal: one request per connection, the head read up to the first empty
//! line within [`HEAD_TIMEOUT`] and [`MAX_HEAD`] bytes, no body read, `GET` and `HEAD` only,
//! and every reply carries `Connection: close`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::backoff::{self, Backoff};
use crate::log::Logger;
use crate::metrics::{self, Sources};

/// The longest a request head may take to arrive.
pub const HEAD_TIMEOUT: Duration = Duration::from_secs(5);
/// The longest request head.
pub const MAX_HEAD: usize = 8192;
/// Admin connections open at once; more are closed at accept.
pub const MAX_CONNS: usize = 16;
/// The longest the input is drained after the reply.
pub const LINGER: Duration = Duration::from_secs(1);
/// The most input drained after the reply.
pub const MAX_LINGER: usize = 64 * 1024;

const TEXT: &str = "text/plain; charset=utf-8";
const METRICS: &str = "text/plain; version=0.0.4; charset=utf-8";

/// Serve until the process exits.
pub async fn serve(listener: TcpListener, src: Arc<Sources>, log: Logger) {
    let open = Arc::new(AtomicUsize::new(0));
    let mut backoff = Backoff::new();
    loop {
        match listener.accept().await {
            Ok((tcp, _)) => {
                backoff.reset();
                if open.load(Ordering::SeqCst) >= MAX_CONNS {
                    drop(tcp);
                    continue;
                }
                open.fetch_add(1, Ordering::SeqCst);
                let (src, open) = (Arc::clone(&src), Arc::clone(&open));
                tokio::spawn(async move {
                    handle(tcp, &src).await;
                    open.fetch_sub(1, Ordering::SeqCst);
                });
            }
            Err(e) if matches!(e.raw_os_error(), Some(libc::ECONNABORTED | libc::EINTR)) => {}
            Err(e) => {
                let d = backoff.failed();
                log.log(&backoff::log_line(
                    &crate::net::accept_error(&listener, &e).text(),
                    d,
                ));
                tokio::time::sleep(d).await;
            }
        }
    }
}

/// What a request head asks for.
#[derive(Debug, PartialEq, Eq)]
pub enum Head {
    /// a head over [`MAX_HEAD`] or a bad request line
    Bad,
    Req {
        head_only: bool,
        method_ok: bool,
        path: Vec<u8>,
    },
}

/// The request line of a complete head: `<method> <target> HTTP/1.<digit>`, single spaces.
pub fn parse_head(head: &[u8]) -> Head {
    let end = head.iter().position(|&b| b == b'\n').unwrap_or(head.len());
    let line = head[..end].strip_suffix(b"\r").unwrap_or(&head[..end]);
    let parts: Vec<&[u8]> = line.split(|&b| b == b' ').collect();
    let [method, target, version] = parts[..] else {
        return Head::Bad;
    };
    let good_version =
        version.len() == 8 && version.starts_with(b"HTTP/1.") && version[7].is_ascii_digit();
    if method.is_empty() || target.is_empty() || !good_version {
        return Head::Bad;
    }
    let path = target.split(|&b| b == b'?').next().unwrap_or_default();
    Head::Req {
        head_only: method == b"HEAD",
        method_ok: method == b"GET" || method == b"HEAD",
        path: path.to_vec(),
    }
}

/// The end of the head (after its empty line), if it is complete in `buf`.
fn head_end(buf: &[u8]) -> Option<usize> {
    let find = |pat: &[u8]| buf.windows(pat.len()).position(|w| w == pat);
    let crlf = find(b"\r\n\r\n").map(|i| i + 4);
    let lf = find(b"\n\n").map(|i| i + 2);
    match (crlf, lf) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Read a head: `Some(Ok(head))`, `Some(Err(()))` for one too long, `None` to close silently.
async fn read_head(tcp: &mut TcpStream) -> Option<Result<Vec<u8>, ()>> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(end) = head_end(&buf) {
            if end > MAX_HEAD {
                return Some(Err(()));
            }
            buf.truncate(end);
            return Some(Ok(buf));
        }
        if buf.len() >= MAX_HEAD {
            return Some(Err(()));
        }
        match tcp.read(&mut chunk).await {
            Ok(0) | Err(_) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
}

/// The reply to a head.
pub fn respond(head: &Head, src: &Sources) -> Vec<u8> {
    let (code, ctype, body, extra, head_only): (&str, &str, Vec<u8>, &str, bool) = match head {
        Head::Bad => (
            "400 Bad Request",
            TEXT,
            b"bad request\n".to_vec(),
            "",
            false,
        ),
        Head::Req {
            method_ok: false, ..
        } => (
            "405 Method Not Allowed",
            TEXT,
            b"method not allowed\n".to_vec(),
            "Allow: GET, HEAD\r\n",
            false,
        ),
        Head::Req {
            head_only, path, ..
        } => {
            let (code, ctype, body) = match path.as_slice() {
                b"/metrics" => ("200 OK", METRICS, metrics::render(src)),
                b"/healthz" => ("200 OK", TEXT, b"ok\n".to_vec()),
                b"/readyz" if src.draining.load(Ordering::SeqCst) => {
                    ("503 Service Unavailable", TEXT, b"draining\n".to_vec())
                }
                b"/readyz" => ("200 OK", TEXT, b"ready\n".to_vec()),
                _ => ("404 Not Found", TEXT, b"not found\n".to_vec()),
            };
            (code, ctype, body, "", *head_only)
        }
    };
    let mut out = format!(
        "HTTP/1.1 {code}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n",
        body.len()
    )
    .into_bytes();
    if !head_only {
        out.extend_from_slice(&body);
    }
    out
}

async fn handle(mut tcp: TcpStream, src: &Sources) {
    let head = match tokio::time::timeout(HEAD_TIMEOUT, read_head(&mut tcp)).await {
        Ok(Some(Ok(h))) => parse_head(&h),
        Ok(Some(Err(()))) => Head::Bad,
        Ok(None) | Err(_) => return,
    };
    let reply = respond(&head, src);
    let _ = tokio::time::timeout(HEAD_TIMEOUT, async {
        let _ = tcp.write_all(&reply).await;
        let _ = tcp.shutdown().await;
    })
    .await;
    // a lingering close: unread input at close makes the kernel send a reset, and a peer that
    // gets it before reading (macOS does) loses the reply; so drain until the peer closes,
    // bounded in time and bytes
    let _ = tokio::time::timeout(LINGER, async {
        let mut buf = [0u8; 4096];
        let mut left = MAX_LINGER;
        while left > 0 {
            match tcp.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => left = left.saturating_sub(n),
            }
        }
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heads() {
        let req = |p: &[u8], h, m| Head::Req {
            head_only: h,
            method_ok: m,
            path: p.to_vec(),
        };
        assert_eq!(
            parse_head(b"GET /metrics?x=1 HTTP/1.1\r\nHost: a\r\n\r\n"),
            req(b"/metrics", false, true)
        );
        assert_eq!(
            parse_head(b"HEAD /readyz HTTP/1.0\n\n"),
            req(b"/readyz", true, true)
        );
        assert_eq!(
            parse_head(b"POST / HTTP/1.1\r\n\r\n"),
            req(b"/", false, false)
        );
        assert_eq!(parse_head(b"GET  / HTTP/1.1\r\n\r\n"), Head::Bad);
        assert_eq!(parse_head(b"GET / HTTP/2\r\n\r\n"), Head::Bad);
        assert_eq!(parse_head(b"GET /\r\n\r\n"), Head::Bad);
        assert_eq!(head_end(b"GET / HTTP/1.1\r\n\r\nrest"), Some(18));
        assert_eq!(head_end(b"GET / HTTP/1.1\n\n"), Some(16));
        assert_eq!(head_end(b"GET / HTTP/1.1\r\n"), None);
    }
}
