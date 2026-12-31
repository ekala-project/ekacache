//! The ecd client (`behaviors/ec-cache-client.md`), synchronous, one connection per object.
//!
//! A port of `cache_client.cc` with the adopted changes:
//!
//! - **HELLO** (`§Version negotiation`): `HELLO 2` first; `OK <v>` with `v >= 1` → version
//!   `min(v, 2)`; EOF or a read error → reconnect once and speak version 0 without HELLO (a Go
//!   jigd hung up on the unknown verb); anything else → the connect failed. The process does not
//!   remember a version-0 result (`MAY`, item 5): every ec mode connects at most once.
//! - **§Value encoding** (B2): version 2 sends values raw; a value over `kMaxObjectSize` is not
//!   sent. Versions 0 and 1 frame them with `ekacache_core::frame` (LE header, Q-CLIENT-1), and
//!   the ecd decodes.
//! - **Q-CLIENT-2**: every PUT reply is read and must be exactly `OK`. Anything else, and any
//!   failed send of a PUT, closes the connection; `put` and `put_many` report what was stored.
//!
//! Every failure is silent and returns the empty result (miss, `false`, empty vector), as legacy
//! does. Kept as-is: no timeouts (Q-CLIENT-4), no `EINTR` retry (Q-CLIENT-6), the stream desync
//! after a short body on versions 0 and 1 (Q-CLIENT-5; version 2 closes instead), and no
//! `RecvLine` length limit.

use std::mem::size_of;
use std::os::fd::{AsRawFd, OwnedFd};

use ekacache_core::bytes::{find_byte_from, itoa, parse_uint};
use ekacache_core::frame;
use rustix::net::{AddressFamily, SendFlags, SocketType};

/// Values longer than this on the wire close the connection (`kMaxObjectSize`, 2 GiB).
pub const MAX_OBJECT_SIZE: u64 = 1 << 31;

/// One `read` fills at most this much (`Fill`).
const BUF_SIZE: usize = 64 * 1024;

/// `sizeof(sun_path)`: 108 on Linux, 104 on macOS. A path this long or longer is refused.
#[must_use]
pub fn sun_path_len() -> usize {
    // SAFETY: sockaddr_un is plain old data; all-zero is a valid value.
    #[allow(unsafe_code)]
    let addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_path.len()
}

/// `Connect` steps 1-4 (`cache_client.cc:27-44`), without HELLO: refuse a path of
/// `sizeof(sun_path)` bytes or more without a syscall, `socket(AF_UNIX, SOCK_STREAM |
/// SOCK_CLOEXEC)` (see `stream_socket` for macOS), and `connect` with the path copied into a zeroed `sockaddr_un` and
/// `addrlen = sizeof(sockaddr_un)`. Shared with nix-store (`ec-nix-store.md §Socket`).
#[must_use]
pub fn connect_unix(path: &[u8]) -> Option<OwnedFd> {
    if path.len() >= sun_path_len() {
        return None;
    }
    let fd = stream_socket().ok()?;
    // SAFETY: as above.
    #[allow(unsafe_code)]
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (dst, &src) in addr.sun_path.iter_mut().zip(path) {
        *dst = src as libc::c_char;
    }
    // legacy passes the whole struct length, not the path length (`§Connect` step 3)
    let len = size_of::<libc::sockaddr_un>() as libc::socklen_t;
    // SAFETY: `addr` is a valid sockaddr_un of `len` bytes; `fd` is an open socket.
    #[allow(unsafe_code)]
    let rc = unsafe {
        libc::connect(
            fd.as_raw_fd(),
            (&raw const addr).cast::<libc::sockaddr>(),
            len,
        )
    };
    (rc == 0).then_some(fd)
}

/// `socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC)`.
#[cfg(not(target_vendor = "apple"))]
fn stream_socket() -> rustix::io::Result<OwnedFd> {
    rustix::net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        rustix::net::SocketFlags::CLOEXEC,
        None,
    )
}

/// macOS has no `SOCK_CLOEXEC` (`11-macos.md` §Inventory): `socket`, then
/// `fcntl(F_SETFD, FD_CLOEXEC)`. Nothing runs between the two in ec's single thread.
#[cfg(target_vendor = "apple")]
fn stream_socket() -> rustix::io::Result<OwnedFd> {
    let fd = rustix::net::socket(AddressFamily::UNIX, SocketType::STREAM, None)?;
    rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
    Ok(fd)
}

/// The flags of every `send` to ecd: `MSG_NOSIGNAL`, so a daemon that hung up is a failed send,
/// not a `SIGPIPE`.
#[cfg(not(target_vendor = "apple"))]
const SEND_FLAGS: SendFlags = SendFlags::NOSIGNAL;

/// macOS has no `MSG_NOSIGNAL`; the socket carries `SO_NOSIGPIPE` instead (set in `attach`).
#[cfg(target_vendor = "apple")]
const SEND_FLAGS: SendFlags = SendFlags::empty();

/// A connection to ecd, or none (`CacheClient`).
pub struct Client {
    fd: Option<OwnedFd>,
    buf: Box<[u8]>,
    /// `pending_`: unread bytes of the last `read`, `buf[start..end]`.
    start: usize,
    end: usize,
    version: u32,
    /// The path of a connect whose `HELLO 2` is sent and whose reply is not read yet (B5).
    hello_pending: Option<Vec<u8>>,
}

impl Default for Client {
    fn default() -> Self {
        Self::new()
    }
}

impl Client {
    /// Not connected.
    #[must_use]
    pub fn new() -> Self {
        Self {
            fd: None,
            buf: vec![0u8; BUF_SIZE].into_boxed_slice(),
            start: 0,
            end: 0,
            version: 0,
            hello_pending: None,
        }
    }

    /// A client already connected to `path`, or `None`.
    #[must_use]
    pub fn connected_to(path: &[u8]) -> Option<Self> {
        let mut c = Self::new();
        c.connect(path).then_some(c)
    }

    #[must_use]
    pub fn connected(&self) -> bool {
        self.fd.is_some()
    }

    /// The negotiated protocol version: `min(v, 2)` after HELLO, 0 for a daemon without it.
    /// Only meaningful once the HELLO reply is read (`finish_hello`, or any request).
    #[must_use]
    pub fn version(&self) -> u32 {
        self.version
    }

    /// `Connect(path)` plus the HELLO exchange.
    pub fn connect(&mut self, path: &[u8]) -> bool {
        self.connect_deferred(path) && self.finish_hello()
    }

    /// `Connect(path)` and the `HELLO 2` request, without waiting for its reply (B5), so the
    /// caller can compute its keys during the round trip. `false` when the socket cannot be
    /// reached (or a failed send falls back to version 0 and that reconnect fails). The reply
    /// is read by `finish_hello`, or by the first request at the latest: nothing is sent
    /// behind HELLO until then (`§Version negotiation` item 1).
    pub fn connect_deferred(&mut self, path: &[u8]) -> bool {
        self.close();
        let Some(fd) = connect_unix(path) else {
            return false;
        };
        self.attach(fd);
        if !self.send_all(b"HELLO 2\n") {
            return self.reconnect_v0(path);
        }
        self.hello_pending = Some(path.to_vec());
        true
    }

    /// Read the reply to a deferred HELLO, with `connect`'s outcomes: `OK <v>` with `v >= 1`,
    /// a fallback to version 0 on EOF, or a failed connect. Whether the client is connected;
    /// with no HELLO pending, just that.
    pub fn finish_hello(&mut self) -> bool {
        let Some(path) = self.hello_pending.take() else {
            return self.connected();
        };
        match self.recv_line() {
            Some(line) => match line.strip_prefix(b"OK ").and_then(parse_uint) {
                Some(v) if v >= 1 => {
                    self.version = u32::try_from(v.min(2)).unwrap_or(2);
                    true
                }
                _ => {
                    self.close();
                    false
                }
            },
            None => self.reconnect_v0(&path),
        }
    }

    /// Connected, once a pending HELLO reply has been read: the check every request starts
    /// with.
    fn ready(&mut self) -> bool {
        self.finish_hello()
    }

    fn reconnect_v0(&mut self, path: &[u8]) -> bool {
        self.close();
        match connect_unix(path) {
            Some(fd) => {
                self.attach(fd);
                self.version = 0;
                true
            }
            None => false,
        }
    }

    fn attach(&mut self, fd: OwnedFd) {
        // macOS: `SO_NOSIGPIPE` in place of `MSG_NOSIGNAL` (`11-macos.md`). Only the cache client
        // sets it; nix-store shares `connect_unix` and keeps `SIGPIPE` (Q-NIX-7). It does not
        // fail on a connected AF_UNIX socket; if it did, a send to a closed daemon would raise
        // `SIGPIPE`, as legacy built without `MSG_NOSIGNAL` would.
        #[cfg(target_vendor = "apple")]
        let _ = rustix::net::sockopt::set_socket_nosigpipe(&fd, true);
        self.fd = Some(fd);
        self.start = 0;
        self.end = 0;
    }

    /// Drop the connection. Unread bytes stay in the buffer, as `fd_ = UniqueFd()` leaves
    /// `pending_` alone.
    fn close(&mut self) {
        self.fd = None;
        self.hello_pending = None;
    }

    /// `SendAll`: `send(MSG_NOSIGNAL)` until done; any error or a 0 return fails.
    fn send_all(&mut self, mut data: &[u8]) -> bool {
        let Some(fd) = &self.fd else {
            return false;
        };
        while !data.is_empty() {
            match rustix::net::send(fd, data, SEND_FLAGS) {
                Ok(n) if n > 0 => data = &data[n..],
                _ => return false,
            }
        }
        true
    }

    /// `Fill`: one `read` of up to 64 KiB into the buffer.
    fn fill(&mut self) -> bool {
        let Some(fd) = &self.fd else {
            return false;
        };
        match rustix::io::read(fd, &mut self.buf[..]) {
            Ok(n) if n > 0 => {
                self.start = 0;
                self.end = n;
                true
            }
            _ => false,
        }
    }

    /// `RecvLine`: up to the next `\n`, which is removed. No length limit.
    fn recv_line(&mut self) -> Option<Vec<u8>> {
        let mut line = Vec::new();
        loop {
            let pending = &self.buf[self.start..self.end];
            if let Some(i) = find_byte_from(pending, b'\n', 0) {
                line.extend_from_slice(&pending[..i]);
                self.start += i + 1;
                return Some(line);
            }
            line.extend_from_slice(pending);
            // `pending_` is not cleared before `Fill`: on failure the same bytes are still
            // there for the next call, which only matters for a closed connection anyway
            if !self.fill() {
                return None;
            }
        }
    }

    /// `RecvExactly(n)`. The value's buffer is allocated once at the length the reply gave
    /// (at most `MAX_OBJECT_SIZE`), not grown as the bytes arrive: growing a 64 MiB value
    /// cost 17% of its GET. If that much cannot be reserved, it grows as before.
    ///
    /// The buffered bytes are taken first. While at least a buffer's worth is still due, the
    /// rest is read straight into the value (B1), never past its end, so nothing of the next
    /// reply is read early; the bytes, and a short read failing, are those of reading through
    /// `Fill`. A shorter tail goes through `Fill`, which may pick up pipelined replies with it.
    fn recv_exactly(&mut self, n: usize) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        if out.try_reserve_exact(n).is_err() {
            out.reserve_exact(n.min(BUF_SIZE * 16));
        }
        while out.len() < n {
            let due = n - out.len();
            if self.start == self.end && due >= BUF_SIZE {
                if out.len() == out.capacity() {
                    out.reserve_exact(out.len().min(due));
                }
                // reading into all of the spare capacity must not run past the value
                if out.capacity() <= n {
                    if !self.read_into(&mut out) {
                        return None;
                    }
                    continue;
                }
            }
            if self.start == self.end && !self.fill() {
                return None;
            }
            let take = (self.end - self.start).min(due);
            out.extend_from_slice(&self.buf[self.start..self.start + take]);
            self.start += take;
        }
        Some(out)
    }

    /// One `read` into `out`'s spare capacity, which is not empty. As in `Fill`, a return of
    /// 0 or an error fails.
    fn read_into(&mut self, out: &mut Vec<u8>) -> bool {
        let Some(fd) = &self.fd else {
            return false;
        };
        debug_assert!(out.capacity() > out.len());
        matches!(
            rustix::io::read(fd, rustix::buffer::spare_capacity(out)),
            Ok(n) if n > 0
        )
    }

    /// `RecvValue` (`cache_client.cc:143-155`). On version 2 the value is raw, and a reply
    /// that is neither `OK <len>` nor `MISS`, or a short body, closes the connection (B2 to
    /// Q-CLIENT-5).
    fn recv_value(&mut self) -> Option<Vec<u8>> {
        let raw = self.version >= 2;
        let Some(line) = self.recv_line() else {
            if raw {
                self.close();
            }
            return None;
        };
        let Some(rest) = line.strip_prefix(b"OK ") else {
            // Q-CLIENT-5: below version 2 a stray line is left as it is
            if raw && line != b"MISS" {
                self.close();
            }
            return None;
        };
        let len = match parse_uint(rest) {
            Some(len) if len <= MAX_OBJECT_SIZE => len,
            _ => {
                self.close();
                return None;
            }
        };
        let Some(wire) = usize::try_from(len).ok().and_then(|n| self.recv_exactly(n)) else {
            // Q-CLIENT-5: below version 2 the stream stays where the short read left it
            if raw {
                self.close();
            }
            return None;
        };
        if raw {
            Some(wire)
        } else {
            frame::decode(&wire)
        }
    }

    /// `Get(k)`: `GET k`.
    pub fn get(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        if !self.ready() || !self.send_all(&line(&[b"GET ", key])) {
            return None;
        }
        self.recv_value()
    }

    /// `GetMany(ks)`: every `GET` in one send, then the replies in order.
    pub fn get_many<K: AsRef<[u8]>>(&mut self, keys: &[K]) -> Vec<Option<Vec<u8>>> {
        let mut values = vec![None; keys.len()];
        let request: Vec<u8> = keys
            .iter()
            .flat_map(|k| line(&[b"GET ", k.as_ref()]))
            .collect();
        if !self.ready() || keys.is_empty() || !self.send_all(&request) {
            return values;
        }
        for v in &mut values {
            *v = self.recv_value();
        }
        values
    }

    /// `HasMany(ks)`: `true` only for a reply line that is exactly `1`.
    pub fn has_many<K: AsRef<[u8]>>(&mut self, keys: &[K]) -> Vec<bool> {
        let mut have = vec![false; keys.len()];
        let request: Vec<u8> = keys
            .iter()
            .flat_map(|k| line(&[b"HAS ", k.as_ref()]))
            .collect();
        if !self.ready() || keys.is_empty() || !self.send_all(&request) {
            return have;
        }
        for h in &mut have {
            *h = self.recv_line().as_deref() == Some(b"1");
        }
        have
    }

    /// Send one `PUT`. `None`: nothing was sent, because the value could not be framed
    /// (versions 0 and 1) or is over `kMaxObjectSize` (version 2, §Value encoding).
    fn send_put(&mut self, key: &[u8], value: &[u8]) -> Option<bool> {
        let framed;
        let wire = if self.version >= 2 {
            if value.len() as u64 > MAX_OBJECT_SIZE {
                return None;
            }
            value
        } else {
            framed = frame::encode(value).ok()?;
            &framed[..]
        };
        let header = line(&[b"PUT ", key, b" ", &itoa(wire.len() as u64)]);
        Some(self.send_all(&header) && self.send_all(wire))
    }

    /// `Put(k, v)`, ADOPTED Q-CLIENT-2: `true` iff the reply is exactly `OK`. A failed send or
    /// any other reply closes the connection.
    pub fn put(&mut self, key: &[u8], value: &[u8]) -> bool {
        if !self.ready() {
            return false;
        }
        match self.send_put(key, value) {
            None => false,
            Some(false) => {
                self.close();
                false
            }
            Some(true) => {
                if self.recv_line().as_deref() == Some(b"OK") {
                    true
                } else {
                    self.close();
                    false
                }
            }
        }
    }

    /// `PutMany(items)`, ADOPTED Q-CLIENT-2: every `PUT` is sent before any reply is read; the
    /// result is the number of leading items whose reply was exactly `OK` (`items[n]` is the
    /// first one not stored). A value that cannot be framed stops the sending, as in legacy; a
    /// failed send or a reply other than `OK` closes the connection.
    pub fn put_many<K: AsRef<[u8]>, V: AsRef<[u8]>>(&mut self, items: &[(K, V)]) -> usize {
        if !self.ready() || items.is_empty() {
            return 0;
        }
        let mut sent = 0;
        let mut dead = false;
        for (k, v) in items {
            match self.send_put(k.as_ref(), v.as_ref()) {
                None => break,
                Some(false) => {
                    dead = true;
                    break;
                }
                Some(true) => sent += 1,
            }
        }
        let mut stored = 0;
        while stored < sent {
            if self.recv_line().as_deref() != Some(b"OK") {
                dead = true;
                break;
            }
            stored += 1;
        }
        if dead {
            self.close();
        }
        stored
    }

    /// `Identities(ps)`: one `IDS <n>` with every path; `n` reply lines, `""` meaning "no
    /// answer". Any failure gives the empty vector. No chunking (open question 2).
    pub fn identities<P: AsRef<[u8]>>(&mut self, paths: &[P]) -> Vec<Vec<u8>> {
        if !self.ready() || paths.is_empty() {
            return Vec::new();
        }
        let mut request = line(&[b"IDS ", &itoa(paths.len() as u64)]);
        for p in paths {
            request.extend_from_slice(p.as_ref());
            request.push(b'\n');
        }
        if !self.send_all(&request) {
            return Vec::new();
        }
        let mut ids = Vec::with_capacity(paths.len());
        for _ in paths {
            match self.recv_line() {
                Some(l) => ids.push(l),
                None => return Vec::new(),
            }
        }
        ids
    }

    /// `STATS` (`ecd-protocol.md §STATS`): the reply line without its `\n`, or `None` when ecd
    /// hangs up first. Only `ec stats` asks (ADOPTED 2026-12-23, `ec-cache-commands.md §ec
    /// stats`).
    pub fn stats(&mut self) -> Option<Vec<u8>> {
        if !self.ready() || !self.send_all(b"STATS\n") {
            return None;
        }
        self.recv_line()
    }

    /// `AcquireSlot(b)`: `SLOT b`, blocking until the reply; `true` iff it is exactly `OK`.
    pub fn acquire_slot(&mut self, build: &[u8]) -> bool {
        if !self.ready() || !self.send_all(&line(&[b"SLOT ", build])) {
            return false;
        }
        self.recv_line().as_deref() == Some(b"OK")
    }

    /// `ReleaseSlot(b)`: `DONE b`, one reply line read and ignored.
    pub fn release_slot(&mut self, build: &[u8]) {
        if self.ready() && self.send_all(&line(&[b"DONE ", build])) {
            let _ = self.recv_line();
        }
    }

    /// A connected client over an existing socket (tests).
    #[doc(hidden)]
    #[must_use]
    pub fn from_fd(fd: OwnedFd, version: u32) -> Self {
        let mut c = Self::new();
        c.attach(fd);
        c.version = version;
        c
    }
}

/// `parts` concatenated, plus `\n`.
fn line(parts: &[&[u8]]) -> Vec<u8> {
    let mut l = Vec::with_capacity(parts.iter().map(|p| p.len()).sum::<usize>() + 1);
    for p in parts {
        l.extend_from_slice(p);
    }
    l.push(b'\n');
    l
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::thread;

    /// A scripted server: `script` gets each accepted connection in turn.
    fn serve<F>(
        conns: usize,
        script: F,
    ) -> (tempfile::TempDir, Vec<u8>, thread::JoinHandle<Vec<Vec<u8>>>)
    where
        F: Fn(usize, &mut BufReader<UnixStream>, &mut UnixStream) + Send + 'static,
    {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s");
        let l = UnixListener::bind(&path).unwrap();
        let h = thread::spawn(move || {
            let mut seen = Vec::new();
            for i in 0..conns {
                let (s, _) = l.accept().unwrap();
                let mut w = s.try_clone().unwrap();
                let mut r = BufReader::new(s);
                script(i, &mut r, &mut w);
                let _ = w.shutdown(std::net::Shutdown::Write);
                let mut rest = Vec::new();
                let _ = r.read_to_end(&mut rest);
                seen.push(rest);
            }
            seen
        });
        let p = path.as_os_str().as_encoded_bytes().to_vec();
        (dir, p, h)
    }

    fn read_line(r: &mut BufReader<UnixStream>) -> Vec<u8> {
        let mut l = Vec::new();
        r.read_until(b'\n', &mut l).unwrap();
        l
    }

    fn value(raw: &[u8]) -> Vec<u8> {
        frame::encode(raw).unwrap()
    }

    #[test]
    fn hello_v2() {
        for (reply, ver) in [(&b"OK 2\n"[..], 2), (b"OK 9\n", 2)] {
            let (_d, p, h) = serve(1, move |_, r, w| {
                assert_eq!(read_line(r), b"HELLO 2\n");
                w.write_all(reply).unwrap();
                // raw both ways
                assert_eq!(read_line(r), b"PUT k 5\n");
                let mut body = [0u8; 5];
                r.read_exact(&mut body).unwrap();
                assert_eq!(&body, b"hello");
                w.write_all(b"OK\n").unwrap();
                assert_eq!(read_line(r), b"GET k\n");
                w.write_all(b"OK 5\nhello").unwrap();
                assert_eq!(read_line(r), b"GET m\n");
                w.write_all(b"MISS\n").unwrap();
            });
            let mut c = Client::connected_to(&p).unwrap();
            assert_eq!(c.version(), ver);
            assert!(c.put(b"k", b"hello"));
            assert_eq!(c.get(b"k").as_deref(), Some(&b"hello"[..]));
            assert_eq!(c.get(b"m"), None);
            assert!(c.connected());
            drop(c);
            h.join().unwrap();
        }
    }

    /// An ecd from before B2 answers `OK 1`: ec frames its values itself.
    #[test]
    fn hello_v1_frames_values() {
        let (_d, p, h) = serve(1, |_, r, w| {
            assert_eq!(read_line(r), b"HELLO 2\n");
            w.write_all(b"OK 1\n").unwrap();
            let wire = value(b"hello");
            assert_eq!(read_line(r), format!("PUT k {}\n", wire.len()).as_bytes());
            let mut body = vec![0u8; wire.len()];
            r.read_exact(&mut body).unwrap();
            assert_eq!(frame::decode(&body).as_deref(), Some(&b"hello"[..]));
            w.write_all(b"OK\n").unwrap();
            assert_eq!(read_line(r), b"GET k\n");
            w.write_all(format!("OK {}\n", wire.len()).as_bytes())
                .unwrap();
            w.write_all(&wire).unwrap();
            assert_eq!(read_line(r), b"GET m\n");
            w.write_all(b"MISS\n").unwrap();
        });
        let mut c = Client::connected_to(&p).unwrap();
        assert_eq!(c.version(), 1);
        assert!(c.put(b"k", b"hello"));
        assert_eq!(c.get(b"k").as_deref(), Some(&b"hello"[..]));
        assert_eq!(c.get(b"m"), None);
        assert!(c.connected());
        drop(c);
        h.join().unwrap();
    }

    #[test]
    fn hello_fallback_to_v0() {
        let (_d, p, h) = serve(2, |i, r, w| {
            if i == 0 {
                // a Go jigd: unknown verb, hang up
                assert_eq!(read_line(r), b"HELLO 2\n");
                return;
            }
            let v = value(b"hello");
            assert_eq!(read_line(r), b"GET k\n");
            w.write_all(format!("OK {}\n", v.len()).as_bytes()).unwrap();
            w.write_all(&v).unwrap();
        });
        let mut c = Client::connected_to(&p).unwrap();
        assert_eq!(c.version(), 0);
        assert_eq!(c.get(b"k").as_deref(), Some(&b"hello"[..]));
        drop(c);
        h.join().unwrap();
    }

    #[test]
    fn hello_garbage_is_a_failed_connect() {
        for reply in [&b"OK 0\n"[..], b"OK\n", b"ERR\n", b"OK x\n"] {
            let reply = reply.to_vec();
            let (_d, p, h) = serve(1, move |_, r, w| {
                read_line(r);
                w.write_all(&reply).unwrap();
            });
            assert!(Client::connected_to(&p).is_none());
            h.join().unwrap();
        }
    }

    /// B5: `connect_deferred` sends HELLO and returns; the reply is read by `finish_hello` or
    /// the first request, and nothing is sent behind HELLO before it is read.
    #[test]
    fn deferred_hello() {
        let (_d, p, h) = serve(4, |i, r, w| {
            match i {
                // nothing arrives behind HELLO until it is answered
                0 | 1 => {
                    assert_eq!(read_line(r), b"HELLO 2\n");
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    assert_eq!(r.buffer(), b"");
                    r.get_ref().set_nonblocking(true).unwrap();
                    let mut b = [0u8; 1];
                    let e = r.get_ref().read(&mut b).unwrap_err();
                    assert_eq!(e.kind(), std::io::ErrorKind::WouldBlock);
                    r.get_ref().set_nonblocking(false).unwrap();
                    w.write_all(b"OK 2\n").unwrap();
                    assert_eq!(read_line(r), b"GET k\n");
                    w.write_all(b"MISS\n").unwrap();
                }
                // a hang-up: the reconnect speaks version 0 without HELLO (connection 3)
                2 => assert_eq!(read_line(r), b"HELLO 2\n"),
                _ => {}
            }
        });
        // read by the first request
        let mut c = Client::new();
        assert!(c.connect_deferred(&p));
        assert_eq!(c.get(b"k"), None);
        assert_eq!(c.version(), 2);
        assert!(c.connected());
        drop(c);
        // read by finish_hello
        let mut c = Client::new();
        assert!(c.connect_deferred(&p));
        assert!(c.finish_hello());
        assert_eq!(c.version(), 2);
        assert!(c.finish_hello());
        assert_eq!(c.get(b"k"), None);
        drop(c);
        // EOF: the version-0 reconnect happens when the reply is read
        let mut c = Client::new();
        assert!(c.connect_deferred(&p));
        assert!(c.finish_hello());
        assert_eq!(c.version(), 0);
        drop(c);
        let seen = h.join().unwrap();
        assert!(seen[3].is_empty(), "{:?}", seen[3]);
    }

    /// B5: a deferred HELLO answered with anything else is a failed connect when it is read,
    /// and later requests behave as unconnected.
    #[test]
    fn deferred_hello_garbage() {
        let (_d, p, h) = serve(2, |_, r, w| {
            read_line(r);
            w.write_all(b"OK 0\n").unwrap();
        });
        let mut c = Client::new();
        assert!(c.connect_deferred(&p));
        assert!(!c.finish_hello());
        assert!(!c.connected());
        assert_eq!(c.get(b"k"), None);
        drop(c);
        let mut c = Client::new();
        assert!(c.connect_deferred(&p));
        assert_eq!(c.identities(&[b"/a"]), Vec::<Vec<u8>>::new());
        assert!(!c.connected());
        assert!(!c.finish_hello());
        drop(c);
        let seen = h.join().unwrap();
        assert_eq!(seen, [Vec::<u8>::new(), Vec::new()]);
        assert!(!Client::new().connect_deferred(b"/nonexistent/ekacache/socket"));
    }

    #[test]
    fn no_socket_and_long_paths() {
        assert!(Client::connected_to(b"/nonexistent/ekacache/socket").is_none());
        assert!(Client::connected_to(b"").is_none());
        assert!(Client::connected_to(&[b'a'; 108]).is_none());
        let mut c = Client::new();
        assert_eq!(c.get(b"k"), None);
        assert!(!c.put(b"k", b"v"));
        assert_eq!(c.put_many(&[(b"k", b"v")]), 0);
        assert!(c.identities(&[b"/p"]).is_empty());
        assert_eq!(c.has_many(&[b"k"]), vec![false]);
        assert!(!c.acquire_slot(b"-"));
        c.release_slot(b"-");
    }

    fn pair() -> (Client, UnixStream) {
        pair_v(1)
    }

    fn pair_v(version: u32) -> (Client, UnixStream) {
        let (a, b) = UnixStream::pair().unwrap();
        (Client::from_fd(OwnedFd::from(a), version), b)
    }

    #[test]
    fn put_reply_checked() {
        let (mut c, mut s) = pair();
        s.write_all(b"OK\n").unwrap();
        assert!(c.put(b"k", b"value"));
        let mut r = BufReader::new(s.try_clone().unwrap());
        let hdr = read_line(&mut r);
        let wire = value(b"value");
        assert_eq!(hdr, format!("PUT k {}\n", wire.len()).as_bytes());
        let mut body = vec![0; wire.len()];
        r.read_exact(&mut body).unwrap();
        assert_eq!(frame::decode(&body).as_deref(), Some(&b"value"[..]));
        // a refusal closes the connection
        s.write_all(b"NO\n").unwrap();
        assert!(!c.put(b"k", b"v"));
        assert!(!c.connected());
    }

    #[test]
    fn put_many_counts_leading_oks() {
        let (mut c, mut s) = pair();
        s.write_all(b"OK\nOK\nOK\n").unwrap();
        assert_eq!(c.put_many(&[(b"a", b"1"), (b"b", b"2"), (b"c", b"3")]), 3);
        assert!(c.connected());
        s.write_all(b"OK\n").unwrap();
        s.shutdown(std::net::Shutdown::Write).unwrap();
        assert_eq!(c.put_many(&[(b"a", b"1"), (b"b", b"2")]), 1);
        assert!(!c.connected());
    }

    /// `PutMany` pipelines: the daemon gets every PUT before it answers any (a client that waited
    /// for each reply would hang here).
    #[test]
    fn put_many_sends_every_put_before_reading() {
        let (mut c, s) = pair_v(2);
        let h = std::thread::spawn(move || {
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut got = Vec::new();
            for _ in 0..3 {
                let hdr = read_line(&mut r);
                let n: usize = std::str::from_utf8(&hdr[..hdr.len() - 1])
                    .unwrap()
                    .rsplit(' ')
                    .next()
                    .unwrap()
                    .parse()
                    .unwrap();
                let mut body = vec![0; n];
                r.read_exact(&mut body).unwrap();
                got.push(body);
            }
            (&s).write_all(b"OK\nOK\nOK\n").unwrap();
            got
        });
        let items: [(&[u8], &[u8]); 3] =
            [(b"m/k", b"manifest"), (b"o/k", b"object"), (b"e/k", b"")];
        assert_eq!(c.put_many(&items), 3);
        assert!(c.connected());
        assert_eq!(h.join().unwrap(), [&b"manifest"[..], b"object", b""]);
    }

    /// §Value encoding (B2): on version 2 a value over `kMaxObjectSize` is not sent; `Put`
    /// returns false and keeps the connection, `PutMany` stops before it. The zeroed buffer is
    /// mapped lazily and never read, so no 2 GiB is touched. On a 32-bit target no slice is
    /// that long (`isize::MAX` is 2 GiB - 1), so there is nothing to test.
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn v2_put_over_max_object_size_is_not_sent() {
        let big = vec![0u8; usize::try_from(MAX_OBJECT_SIZE).unwrap() + 1];
        let (mut c, mut s) = pair_v(2);
        assert!(!c.put(b"big", &big));
        assert!(c.connected());
        s.write_all(b"OK\n").unwrap();
        let items: [(&[u8], &[u8]); 2] = [(b"a", b"1"), (b"big", &big)];
        assert_eq!(c.put_many(&items), 1);
        assert!(c.connected());
        drop(c);
        // only the first item of the PutMany reached the socket, raw
        let mut got = Vec::new();
        s.read_to_end(&mut got).unwrap();
        assert_eq!(got, b"PUT a 1\n1");
    }

    #[test]
    fn recv_value_rules() {
        let (mut c, mut s) = pair();
        let v = value(b"x");
        // pipelined GETs: a value, a miss, a stray `OK` line (no value, connection kept)
        s.write_all(format!("OK {}\n", v.len()).as_bytes()).unwrap();
        s.write_all(&v).unwrap();
        s.write_all(b"MISS\nOK\n").unwrap();
        let got = c.get_many(&[b"a", b"b", b"c"]);
        assert_eq!(got, vec![Some(b"x".to_vec()), None, None]);
        assert!(c.connected());
        // an unparsable length closes the connection
        s.write_all(b"OK 12x\n").unwrap();
        assert_eq!(c.get(b"d"), None);
        assert!(!c.connected());
        let (mut c, mut s) = pair();
        s.write_all(format!("OK {}\n", MAX_OBJECT_SIZE + 1).as_bytes())
            .unwrap();
        assert_eq!(c.get(b"d"), None);
        assert!(!c.connected());
        let (mut c, mut s) = pair();
        let v = value(b"hello");
        s.write_all(format!("OK  \t{} \n", v.len()).as_bytes())
            .unwrap();
        s.write_all(&v).unwrap();
        assert_eq!(c.get(b"e").as_deref(), Some(&b"hello"[..]));
    }

    /// B2 to Q-CLIENT-5: on version 2 a GET reply that is neither `OK <len>` nor `MISS`, or a
    /// short body, closes the connection.
    #[test]
    fn recv_value_rules_v2() {
        let (mut c, mut s) = pair_v(2);
        s.write_all(b"OK 1\nxMISS\nOK 0\n").unwrap();
        let got = c.get_many(&[b"a", b"b", b"c"]);
        assert_eq!(got, vec![Some(b"x".to_vec()), None, Some(Vec::new())]);
        assert!(c.connected());
        for bad in [&b"OK\n"[..], b"ERR\n", b"\n", b"OK 12x\n"] {
            let (mut c, mut s) = pair_v(2);
            s.write_all(bad).unwrap();
            assert_eq!(c.get(b"d"), None, "{bad:?}");
            assert!(!c.connected(), "{bad:?}");
        }
        // a short body
        let (mut c, mut s) = pair_v(2);
        s.write_all(b"OK 5\nabc").unwrap();
        s.shutdown(std::net::Shutdown::Write).unwrap();
        assert_eq!(c.get(b"d"), None);
        assert!(!c.connected());
        // a longer value than kMaxObjectSize
        let (mut c, mut s) = pair_v(2);
        s.write_all(format!("OK {}\n", MAX_OBJECT_SIZE + 1).as_bytes())
            .unwrap();
        assert_eq!(c.get(b"d"), None);
        assert!(!c.connected());
    }

    /// B1: a value larger than the buffer is read straight into its `Vec` once the buffer is
    /// drained. The bytes are the same, a pipelined reply after it is still read, and a value
    /// cut short still fails.
    #[test]
    fn large_values_read_directly() {
        let big: Vec<u8> = (0..3 * BUF_SIZE + 12_345)
            .map(|i| u8::try_from(i % 251).unwrap())
            .collect();
        let (mut c, s) = pair_v(2);
        let sent = big.clone();
        let h = std::thread::spawn(move || {
            let mut s = s;
            // the header and the first bytes in one write, the rest in odd pieces
            let mut first = format!("OK {}\n", sent.len()).into_bytes();
            first.extend_from_slice(&sent[..100]);
            s.write_all(&first).unwrap();
            for chunk in sent[100..].chunks(BUF_SIZE / 3 + 7) {
                s.write_all(chunk).unwrap();
            }
            s.write_all(b"OK 3\nabcMISS\n").unwrap();
            s
        });
        let got = c.get_many(&[b"a", b"b", b"c"]);
        assert_eq!(got, vec![Some(big.clone()), Some(b"abc".to_vec()), None]);
        assert!(c.connected());
        let mut s = h.join().unwrap();
        // cut short after more than a buffer's worth
        s.write_all(format!("OK {}\n", big.len()).as_bytes())
            .unwrap();
        s.write_all(&big[..=2 * BUF_SIZE]).unwrap();
        s.shutdown(std::net::Shutdown::Write).unwrap();
        assert_eq!(c.get(b"d"), None);
        assert!(!c.connected());
    }

    /// Below version 2 a short body leaves the connection open (Q-CLIENT-5 kept).
    #[test]
    fn short_body_v1_keeps_the_connection() {
        let (mut c, mut s) = pair();
        s.write_all(b"OK 5\nabc").unwrap();
        s.shutdown(std::net::Shutdown::Write).unwrap();
        assert_eq!(c.get(b"d"), None);
        assert!(c.connected());
    }

    #[test]
    fn identities_and_slots() {
        let (mut c, mut s) = pair();
        s.write_all(b"C:1\n\nC:3\n").unwrap();
        assert_eq!(
            c.identities(&[b"/a", b"/b", b"/c"]),
            vec![b"C:1".to_vec(), Vec::new(), b"C:3".to_vec()]
        );
        s.write_all(b"OK\nOK\n1\n0\n").unwrap();
        assert!(c.acquire_slot(b"/build"));
        c.release_slot(b"/build");
        assert_eq!(c.has_many(&[b"x", b"y"]), vec![true, false]);
        s.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(c.identities(&[b"/a"]).is_empty());
        drop(c);
        let mut sent = Vec::new();
        s.read_to_end(&mut sent).unwrap();
        assert_eq!(
            sent,
            b"IDS 3\n/a\n/b\n/c\nSLOT /build\nDONE /build\nHAS x\nHAS y\nIDS 1\n/a\n"
        );
    }
}
