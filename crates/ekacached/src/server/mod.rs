//! The socket server: the accept loop and one task per connection (`behaviors/ecd-protocol.md`
//! all of it, `ecd-slots.md` §Per-connection bookkeeping, `ecd-daemon.md` §Signals and shutdown
//! (Q-DAEMON-5 adopted: accept errors are retried, `ecd-remote.md` §Accept errors);
//! `implementation/03-ecd-server.md` §Connection task, §Commands, §SLOT with
//! cancellation).
//!
//! A connection reads one line, dispatches it on verb and field count
//! (`ekacache_core::wire::parse_request`) and writes the reply into the Go-sized output buffer.
//! Adopted 2026-12-31 (§Replies and flushing): the buffer is flushed before the connection waits
//! for anything (the socket, a slot, the PUT queue, an upstream), not after every request, so
//! pipelined replies leave together; a hang-up sends the replies answered before it
//! ([`GoBufWriter::mark`]). Every failure is a hang-up: no error replies, and only a failed PUT
//! logs. When the connection ends, its slot tokens are released (in
//! sorted build order; Go's map order is random, Q-SLOT-4).
//!
//! Adopted here: HELLO (only as the first request, H11) and Q-SLOT-1 (a queued SLOT whose peer
//! hangs up is dequeued). Protocol version 2 (B2, §HELLO) carries raw values; on versions 0 and
//! 1 a PUT body is decoded before it is stored and a GET hit is framed before its header
//! (§GET, §PUT; [`crate::framing`]). With an upstream, GET and HAS misses read through and look ahead at
//! the pipelined requests (`ecd-remote.md` §Local GET, §Local HAS, §Read-ahead). Store calls and IDS hashing run off the async workers ([`blocking`]).
//!
//! Adopted Q-PROTO-2 (2026-12-31, §PUT, §STATS): `puts` counts the PUTs answered `OK`.
//!
//! Adopted Q-PROTO-9 (2026-12-31, §Limits and timeouts): the local sockets share a connection
//! cap ([`Ctx::limits`]; over it a connection is closed at accept), and each connection's halves
//! sit in [`Timed`], whose read timeout is the idle one between requests while no slot token is
//! held, off while one is held or a `SLOT` waits, and the I/O one inside a request.
//!
//! Adopted 2026-12-08 (§PUT, §STATS, `ecd-store.md` §Put queue): a PUT is answered once its
//! body is read and queued, and the store's queue workers store it afterwards; STATS first
//! waits for the PUTs queued before it.
//!
//! Adopted 2026-12-23 (`ecd-remote.md` §Local sockets and namespaces): every socket has an
//! [`Access`]. GET and HAS search its `read` namespaces in order, and a PUT goes to its `write`
//! namespace, or is read, dropped and answered `OK` when it has none. The socket on the command
//! line reads and writes `main`, the store it always had.
//!
//! Adopted 2026-12-27 (§Query outcomes): each connection follows its open query
//! ([`crate::queries`]) and STATS ends with the outcome counts. Adopted 2026-12-28 (§Time
//! saved): a found `t/` GET of the open query is read again for its cost, and STATS ends with
//! the time saved.

pub mod bufio;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

use ekacache_core::cost;
use ekacache_core::wire::{self, Request};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::unix::ReadHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Notify;

use crate::backoff::{self, Backoff};
use crate::config::LocalLimits;
use crate::framing::{self, Framed};
use crate::goerr::GoErr;
use crate::identity::Identities;
use crate::log::Logger;
use crate::net::timed::{ReadTimeout, Timed};
use crate::peer::Auth;
use crate::queries::{Queries, Tool, Tracker, query_tool};
use crate::slots::{Acquire, Slots};
use crate::store::{Body, QueuedPut, Store, ValueReader, is_crc_error, validate_put};
use crate::upstream::Upstream;
use bufio::{GoBufWriter, LineError, LineReader};

/// GET bodies and spooled PUT bodies move in chunks of this size.
pub(crate) const CHUNK: usize = 256 << 10;
/// IDS paths already buffered are hashed together, up to this many per blocking call.
const IDS_BATCH: usize = 256;
/// `ecd-remote.md` §Read-ahead step 1: most candidates after the trigger, and most request
/// bytes in a batch.
const AHEAD_KEYS: usize = 63;
const AHEAD_BYTES: usize = 32 << 10;

/// What read-ahead already asked upstream for the requests still to come on a connection
/// (`ecd-remote.md` §Read-ahead).
enum Ahead {
    None,
    /// GET candidates that were sent upstream
    Get(HashSet<Vec<u8>>),
    /// HAS candidates that were sent upstream, with their answers
    Has(HashMap<Vec<u8>, bool>),
}

/// A namespace of the local role (`ecd-remote.md` §Local sockets and namespaces): `main`, the
/// store the role always had, or one of [`Ctx::namespaces`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ns {
    Main,
    Extra(usize),
}

/// What the connections of one Unix socket may read and write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Access {
    /// the namespaces GET and HAS search, in order
    pub read: Vec<Ns>,
    /// where a PUT is stored; `None`: it is read, dropped and answered `OK`
    pub write: Option<Ns>,
}

impl Access {
    /// The socket on the command line: reads and writes `main`.
    #[must_use]
    pub fn main() -> Access {
        Access {
            read: vec![Ns::Main],
            write: Some(Ns::Main),
        }
    }
}

/// Everything a connection needs: the daemon's globals in Go (`store`, `idents`, `slots`, the
/// counters).
pub struct Ctx {
    pub store: Store,
    /// the declared local namespaces, each a store of its own: `(name, store)`
    pub namespaces: Vec<(Vec<u8>, Store)>,
    /// sockets besides the one on the command line (the metric of dropped PUTs is shown only
    /// with some)
    pub extra_sockets: usize,
    pub idents: Identities,
    pub slots: Slots,
    pub auth: Auth,
    pub log: Logger,
    /// §Upstream (R3a): `None` without an `upstream` config section
    pub upstream: Option<Arc<crate::upstream::Upstream>>,
    gets: AtomicI64,
    hits: AtomicI64,
    puts: AtomicI64,
    /// PUTs dropped on a socket with no `write` namespace
    puts_denied: AtomicI64,
    /// N3 (`ecd-remote.md` §Unread answers): per namespace (`main`, then [`Ctx::namespaces`])
    /// and [`Tool`], the query GETs that missed on their socket and that the namespace,
    /// unread by that socket, holds
    unread: Vec<[AtomicI64; 3]>,
    /// §Query outcomes, over every local socket
    pub queries: Queries,
    /// adopted Q-PROTO-9: the cap and timeouts of every local socket
    pub limits: LocalLimits,
    /// connections open on the local sockets, from accept to close
    conns: AtomicUsize,
    /// connections closed at accept by the cap
    refused: AtomicI64,
    /// connections closed by a timeout
    timeouts: AtomicI64,
}

/// The local sockets' connection figures (`ecd-remote.md` §Metrics, adopted Q-PROTO-9).
#[derive(Debug, Clone, Copy, Default)]
pub struct ConnFigures {
    pub open: i64,
    pub refused: i64,
    pub timeouts: i64,
}

/// One open local connection, counted in [`Ctx::conns`] until dropped.
struct LocalConn(Arc<Ctx>);

impl Drop for LocalConn {
    fn drop(&mut self) {
        self.0.conns.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Ctx {
    pub fn new(store: Store, idents: Identities, slots: Slots, auth: Auth, log: Logger) -> Ctx {
        Ctx {
            store,
            namespaces: Vec::new(),
            extra_sockets: 0,
            idents,
            slots,
            auth,
            log,
            upstream: None,
            gets: AtomicI64::new(0),
            hits: AtomicI64::new(0),
            puts: AtomicI64::new(0),
            puts_denied: AtomicI64::new(0),
            unread: Vec::new(),
            queries: Queries::default(),
            limits: LocalLimits::default(),
            conns: AtomicUsize::new(0),
            refused: AtomicI64::new(0),
            timeouts: AtomicI64::new(0),
        }
    }

    /// Open, refused and timed-out connections of the local sockets.
    pub fn conn_figures(&self) -> ConnFigures {
        ConnFigures {
            open: self.conns.load(Ordering::SeqCst) as i64,
            refused: self.refused.load(Ordering::Relaxed),
            timeouts: self.timeouts.load(Ordering::Relaxed),
        }
    }

    /// The store of namespace `ns`.
    #[must_use]
    pub fn store_of(&self, ns: Ns) -> &Store {
        match ns {
            Ns::Main => &self.store,
            Ns::Extra(i) => self.namespaces.get(i).map_or(&self.store, |(_, s)| s),
        }
    }

    /// Size the N3 counters for `main` and the declared namespaces; call once
    /// [`Ctx::namespaces`] is set.
    pub fn init_unread(&mut self) {
        self.unread = (0..=self.namespaces.len())
            .map(|_| Default::default())
            .collect();
    }

    /// N3: the query GETs that missed on their socket and that `ns` holds, for `tool`.
    #[must_use]
    pub fn unread(&self, ns: Ns, tool: Tool) -> i64 {
        let i = match ns {
            Ns::Main => 0,
            Ns::Extra(i) => i + 1,
        };
        self.unread
            .get(i)
            .map_or(0, |c| c[tool as usize].load(Ordering::Relaxed))
    }

    /// PUTs dropped because their socket has no `write` namespace.
    pub fn puts_denied(&self) -> i64 {
        self.puts_denied.load(Ordering::Relaxed)
    }

    /// STATS `gets`, `hits` and `puts` (for `ecd-remote.md` §Metrics).
    pub fn counts(&self) -> (i64, i64, i64) {
        (
            self.gets.load(Ordering::Relaxed),
            self.hits.load(Ordering::Relaxed),
            self.puts.load(Ordering::Relaxed),
        )
    }

    /// The STATS reply: each part read separately, not a snapshot (Q-PROTO-10).
    pub fn stats_line(&self) -> Vec<u8> {
        let gets = self.gets.load(Ordering::Relaxed);
        let hits = self.hits.load(Ordering::Relaxed);
        let puts = self.puts.load(Ordering::Relaxed);
        let ids = self.idents.len();
        let (out, waiting) = self.slots.stats();
        let store = self.store.stats();
        // ecd-remote.md §Upstream §STATS: seven fields more with an upstream
        let up = self
            .upstream
            .as_ref()
            .map(|u| u.stats_suffix())
            .unwrap_or_default();
        // §Query outcomes (2026-12-27): twelve fields at the end
        let queries = self.queries.stats_suffix();
        format!(
            "gets={gets} hits={hits} puts={puts} ids={ids} slots={out} waiting={waiting} {store}{up}{queries}\n"
        )
        .into_bytes()
    }
}

/// Accept until `stop` is notified. Go retries `ECONNABORTED` and `EINTR` inside `Accept`.
/// Adopted Q-DAEMON-5 (2026-11-30): any other error is logged and retried after a backoff
/// (`crate::backoff`) instead of ending the loop.
pub async fn accept_loop(listener: &UnixListener, ctx: &Arc<Ctx>, stop: &Notify) {
    accept_loop_with(listener, ctx, &Arc::new(Access::main()), stop).await;
}

/// [`accept_loop`] for a socket whose connections get `access`.
pub async fn accept_loop_with(
    listener: &UnixListener,
    ctx: &Arc<Ctx>,
    access: &Arc<Access>,
    stop: &Notify,
) {
    let mut backoff = Backoff::new();
    loop {
        let res = tokio::select! {
            biased;
            () = stop.notified() => return,
            r = listener.accept() => r,
        };
        match res {
            Ok((stream, _)) => {
                backoff.reset();
                // ADOPTED Q-PROTO-9: over the cap, closed at once, before the peer check
                if ctx.conns.load(Ordering::SeqCst) >= ctx.limits.max_connections as usize {
                    ctx.refused.fetch_add(1, Ordering::Relaxed);
                    drop(stream);
                    continue;
                }
                ctx.conns.fetch_add(1, Ordering::SeqCst);
                let count = LocalConn(Arc::clone(ctx));
                let (ctx, access) = (Arc::clone(ctx), Arc::clone(access));
                tokio::spawn(async move {
                    serve_conn_with(stream, ctx, access).await;
                    drop(count);
                });
            }
            Err(e) if matches!(e.raw_os_error(), Some(libc::ECONNABORTED | libc::EINTR)) => {}
            Err(e) => {
                let d = backoff.failed();
                ctx.log
                    .log(&backoff::log_line(&accept_error(listener, &e).text(), d));
                tokio::select! {
                    biased;
                    () = stop.notified() => return,
                    () = tokio::time::sleep(d) => {}
                }
            }
        }
    }
}

/// Go's `*net.OpError` for a failed accept: `accept unix <local>: accept4: <errno>` (`accept`
/// on macOS, which has no `accept4`).
fn accept_error(listener: &UnixListener, e: &io::Error) -> GoErr {
    let local = rustix::net::getsockname(listener)
        .ok()
        .map(|a| go_unix_name(&a));
    #[cfg(target_os = "linux")]
    let name = "accept4";
    #[cfg(target_vendor = "apple")]
    let name = "accept";
    GoErr::Op {
        op: "accept",
        net: "unix",
        source: None,
        addr: local,
        err: Box::new(match e.raw_os_error() {
            Some(errno) => GoErr::Syscall { name, errno },
            None => GoErr::from_io(e),
        }),
    }
}

/// `serve(conn)`: the peer check, the request loop, then the release of every token the
/// connection still holds, then the close.
pub async fn serve_conn(stream: UnixStream, ctx: Arc<Ctx>) {
    serve_conn_with(stream, ctx, Arc::new(Access::main())).await;
}

/// [`serve_conn`] for a connection with `access`.
pub async fn serve_conn_with(mut stream: UnixStream, ctx: Arc<Ctx>, access: Arc<Access>) {
    if !ctx.auth.allowed(&stream) {
        return;
    }
    // borrowed halves: dropping them does not `shutdown(SHUT_WR)` first, so the peer sees the
    // same close as from Go
    let (r, w) = stream.split();
    // ADOPTED Q-PROTO-9: no-progress timeouts on both halves; `request` sets the read one
    let rto = ReadTimeout::new(ctx.limits.idle_timeout);
    let r = Timed::new(r, rto.clone(), ctx.limits.io_timeout);
    let w = Timed::new(w, rto.clone(), ctx.limits.io_timeout);
    let mut conn = Conn {
        ctx: &ctx,
        rd: LineReader::new(r),
        wr: GoBufWriter::new(w),
        rto: rto.clone(),
        held: BTreeMap::new(),
        line: Vec::new(),
        ahead: Ahead::None,
        ver: 0,
        access,
        query: Tracker::default(),
        chunk: Vec::new(),
    };
    let Hangup = conn.run().await;
    if rto.fired() {
        ctx.timeouts.fetch_add(1, Ordering::Relaxed);
    }
    conn.query.settle(&ctx.queries);
    for (build, n) in std::mem::take(&mut conn.held) {
        for _ in 0..n {
            ctx.slots.release(&build);
        }
    }
}

/// The end of a connection. Every path out of the request loop is a hang-up.
struct Hangup;

impl From<io::Error> for Hangup {
    fn from(_: io::Error) -> Hangup {
        Hangup
    }
}

impl From<LineError> for Hangup {
    fn from(_: LineError) -> Hangup {
        Hangup
    }
}

/// The socket under a connection's reader, for the text of a failed read (`None` where there is
/// no socket, in unit tests).
pub(crate) trait SockNames {
    fn unix(&self) -> Option<&UnixStream>;
}

impl SockNames for ReadHalf<'_> {
    fn unix(&self) -> Option<&UnixStream> {
        Some(self.as_ref())
    }
}

impl<R: SockNames> SockNames for Timed<R> {
    fn unix(&self) -> Option<&UnixStream> {
        self.get_ref().unix()
    }
}

/// A connection over the read half `R` and write half `W` of its socket.
struct Conn<'a, R, W> {
    ctx: &'a Arc<Ctx>,
    rd: LineReader<R>,
    wr: GoBufWriter<W>,
    /// the read timeout of the stream under `rd` (adopted Q-PROTO-9)
    rto: ReadTimeout,
    /// serve()'s `held`: tokens per build this connection owns (sorted for the release order)
    held: BTreeMap<Vec<u8>, u64>,
    line: Vec<u8>,
    ahead: Ahead,
    /// the protocol version: 0 until HELLO (§HELLO); below 2 values are framed on the wire
    ver: u32,
    /// what this socket's connections may read and write
    access: Arc<Access>,
    /// §Query outcomes: the query this connection has open
    query: Tracker,
    /// GET bodies are read into this, kept for the connection's life so that a GET does not
    /// zero-fill a fresh buffer (`implementation/16-performance.md` §A4)
    chunk: Vec<u8>,
}

/// A GET hit as [`Conn::lookup`] found it.
enum Hit {
    /// version 2: the reader, the length of its first chunk (in [`Conn::chunk`]), and how
    /// reading that chunk went
    Raw(ValueReader, usize, io::Result<()>),
    /// versions 0 and 1: the whole framed value, built before the header
    Framed(Framed),
}

/// Run `f`, which may block, without stalling other connections. `None` only if it panicked
/// (under `panic = "unwind"`), which the caller treats as a hang-up.
///
/// On the multi-thread runtime (the daemon's) this is `block_in_place`. The worker hands its
/// queue to a fresh thread and runs `f` itself, so a slow call (the fsync of a seal, a read
/// from the cold tier) delays no other task. The thread count stays under the same
/// blocking-pool cap. The plan names `spawn_blocking` (`implementation/03-ecd-server.md`
/// §Runtime shape), which costs two thread hand-offs per call. With it, a 4 KiB GET or PUT
/// round trip took about 22 µs, against 15 µs for Go's ecd. `block_in_place` brings that to
/// about 13 µs, and a pipelined GET from 12 µs to 4 µs (Go: 7 µs). Anywhere else (a
/// current-thread runtime, where `block_in_place` panics), it is still `spawn_blocking`.
pub(crate) async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    use tokio::runtime::{Handle, RuntimeFlavor};
    if Handle::current().runtime_flavor() == RuntimeFlavor::MultiThread {
        let f = std::panic::AssertUnwindSafe(|| tokio::task::block_in_place(f));
        std::panic::catch_unwind(f).ok()
    } else {
        tokio::task::spawn_blocking(f).await.ok()
    }
}

impl<R: AsyncRead + Unpin + SockNames, W: AsyncWrite + Unpin> Conn<'_, R, W> {
    async fn run(&mut self) -> Hangup {
        let mut first = true;
        loop {
            if let Err(h) = self.request(first).await {
                // §Every hang-up (adopted 2026-12-31): the replies already answered still go
                let _ = self.wr.flush_committed().await;
                return h;
            }
            first = false;
        }
    }

    /// One request: read, dispatch, reply. ADOPTED (2026-12-31, §Replies and flushing): the
    /// replies so far are flushed only when the next line is not already buffered, that is
    /// before the read would wait for the socket.
    async fn request(&mut self, first: bool) -> Result<(), Hangup> {
        self.flush_before_wait().await?;
        // ADOPTED Q-PROTO-9 (§Limits and timeouts): idle while nothing of the line is here and
        // no slot token is held, no timeout while one is, I/O for the rest of a line
        let limits = &self.ctx.limits;
        if self.rd.buffered() > 0 {
            self.rto.set(limits.io_timeout);
        } else if self.held.is_empty() {
            self.rto.set(limits.idle_timeout);
        } else {
            self.rto.off();
        }
        let line = self.rd.read_line().await?;
        self.rto.set(self.ctx.limits.io_timeout);
        self.line.clear();
        self.line.extend_from_slice(line);
        let line = std::mem::take(&mut self.line);
        let res = self.dispatch(&line, first).await;
        self.line = line;
        res?;
        self.wr.mark();
        Ok(())
    }

    /// Flush the buffered replies unless the next request line is complete in the input buffer.
    async fn flush_before_wait(&mut self) -> io::Result<()> {
        if self.rd.has_line() {
            return Ok(());
        }
        self.wr.flush().await
    }

    /// `rd.read(p)`, flushing the buffered replies first if it would read from the socket
    /// (§Replies and flushing rule 2).
    async fn read_body_bytes(&mut self, p: &mut [u8]) -> Result<usize, LineError> {
        if self.rd.buffered() == 0 {
            self.wr.flush().await.map_err(LineError::Io)?;
        }
        self.rd.read(p).await
    }

    async fn dispatch(&mut self, line: &[u8], first: bool) -> Result<(), Hangup> {
        let ctx = self.ctx;
        let req = wire::parse_request(line).ok_or(Hangup)?;
        // §Read-ahead: the memory lasts until a request of another verb
        match (&req, &self.ahead) {
            (Request::Get(_), Ahead::Get(_))
            | (Request::Has(_), Ahead::Has(_))
            | (_, Ahead::None) => {}
            _ => self.ahead = Ahead::None,
        }
        // §Query outcomes: IDS (the manifest's validation) and GET keep a query open
        if !matches!(req, Request::Get(_) | Request::Ids(_)) {
            self.query.settle(&ctx.queries);
        }
        match req {
            Request::Hello(n) => {
                // adopted HELLO: only as the first request (H11)
                if !first {
                    return Err(Hangup);
                }
                let ver = n.min(wire::PROTOCOL_MAX);
                self.ver = ver;
                self.wr.write(format!("OK {ver}\n").as_bytes()).await?;
            }
            Request::Get(key) => self.get(key).await?,
            Request::Has(key) => {
                // ecd-remote.md §Local sockets and namespaces: the read namespaces in order
                let access = Arc::clone(&self.access);
                let mut found = false;
                for &ns in &access.read {
                    found = match ns {
                        Ns::Main => self.has_main(key).await?,
                        Ns::Extra(_) => {
                            // Q-PROTO-1: the same recency side effect as a GET hit
                            let (c, k) = (Arc::clone(ctx), key.to_vec());
                            blocking(move || c.store_of(ns).get(&k).is_some())
                                .await
                                .ok_or(Hangup)?
                        }
                    };
                    if found {
                        break;
                    }
                }
                self.wr.write(if found { b"1\n" } else { b"0\n" }).await?;
            }
            Request::Put(key, size) => {
                let write = self.access.write;
                let res = match write {
                    Some(ns) => self.put(ns, key, size).await,
                    None => self.discard(key, size).await,
                };
                if let Err(e) = res {
                    // the stream position is unknown after a failed body read: hang up
                    let mut msg = b"put ".to_vec();
                    msg.extend_from_slice(key);
                    msg.extend_from_slice(b": ");
                    msg.extend_from_slice(&e.text());
                    ctx.log.log(&msg);
                    return Err(Hangup);
                }
                match write {
                    // ecd-remote.md §Write-behind: only `main` is uploaded
                    Some(Ns::Main) => {
                        if let Some(up) = &ctx.upstream {
                            up.enqueue(key);
                        }
                    }
                    Some(Ns::Extra(_)) => {}
                    None => {
                        ctx.puts_denied.fetch_add(1, Ordering::Relaxed);
                    }
                }
                // ADOPTED Q-PROTO-2: only a PUT answered `OK` counts
                ctx.puts.fetch_add(1, Ordering::Relaxed);
                self.wr.write(b"OK\n").await?;
            }
            // Q-PROTO-6: `IDS 0` writes nothing
            Request::Ids(n) => self.ids(n).await?,
            Request::Slot(build) => {
                if !self.slot(build).await {
                    return Err(Hangup);
                }
                *self.held.entry(build.to_vec()).or_insert(0) += 1;
                self.wr.write(b"OK\n").await?;
            }
            Request::Done(build) => {
                // Q-SLOT-2: an unheld DONE is answered OK and changes nothing
                if let Some(n) = self.held.get_mut(build) {
                    *n -= 1;
                    if *n == 0 {
                        self.held.remove(build);
                    }
                    ctx.slots.release(build);
                }
                self.wr.write(b"OK\n").await?;
            }
            Request::Stats => {
                // §STATS (2026-12-08): the PUTs answered before it are stored first, in `main`
                // and in this socket's write namespace
                for ns in [Some(Ns::Main), self.access.write].into_iter().flatten() {
                    if ctx.store_of(ns).queued() > 0 {
                        // §Replies and flushing rule 5: nothing waits behind the settle
                        self.wr.flush().await?;
                        let c = Arc::clone(ctx);
                        blocking(move || c.store_of(ns).settle())
                            .await
                            .ok_or(Hangup)?;
                    }
                }
                let line = ctx.stats_line();
                self.wr.write(&line).await?;
            }
        }
        Ok(())
    }

    /// `get`: count, then look up in each read namespace and reply ([`Conn::reply_get`]).
    async fn get(&mut self, key: &[u8]) -> Result<(), Hangup> {
        let ctx = self.ctx;
        ctx.gets.fetch_add(1, Ordering::Relaxed);
        let framed = self.ver < 2;
        // ecd-remote.md §Local sockets and namespaces: the read namespaces in order, the first
        // hit wins
        let access = Arc::clone(&self.access);
        let mut found = None;
        for &ns in &access.read {
            found = match ns {
                Ns::Main => self.get_main(key, framed).await?,
                Ns::Extra(_) => self.lookup(ns, key, framed).await?,
            };
            if found.is_some() {
                // §Time saved (2026-12-28): the cost of the open query's compile
                if self.query.wants_cost(key) {
                    let value = Self::read_small(ctx, ns, key).await?;
                    self.query.cost(&value);
                }
                break;
            }
        }
        if found.is_none() {
            self.count_unread(key).await?;
        }
        self.query.get(&ctx.queries, key, found.is_some());
        self.reply_get(found).await
    }

    /// N3 (`ecd-remote.md` §Unread answers): a query GET (`m/`, `go/a/`) that missed counts
    /// once for each local namespace the socket does not read that holds the key. The lookup
    /// has no recency effect and never asks the upstream.
    async fn count_unread(&mut self, key: &[u8]) -> Result<(), Hangup> {
        let ctx = self.ctx;
        let Some(tool) = query_tool(key) else {
            return Ok(());
        };
        let access = &self.access;
        let unread: Vec<(usize, Ns)> = std::iter::once(Ns::Main)
            .chain((0..ctx.namespaces.len()).map(Ns::Extra))
            .enumerate()
            .filter(|(_, ns)| !access.read.contains(ns))
            .collect();
        if unread.is_empty() {
            return Ok(());
        }
        let (c, k) = (Arc::clone(ctx), key.to_vec());
        blocking(move || {
            for (i, ns) in unread {
                if c.store_of(ns).contains(&k)
                    && let Some(counts) = c.unread.get(i)
                {
                    counts[tool as usize].fetch_add(1, Ordering::Relaxed);
                }
            }
        })
        .await
        .ok_or(Hangup)
    }

    /// The value of `key` in `ns` for §Time saved, read again in full: empty if it is gone,
    /// longer than a cost can be, or fails its check. The reply still sends the value as found.
    async fn read_small(ctx: &Arc<Ctx>, ns: Ns, key: &[u8]) -> Result<Vec<u8>, Hangup> {
        let (c, k) = (Arc::clone(ctx), key.to_vec());
        blocking(move || {
            let mut buf = Vec::new();
            if let Some(mut v) = c.store_of(ns).get(&k)
                && usize::try_from(v.len()).is_ok_and(|n| n <= cost::MAX_LEN)
                && let (n, Ok(())) = read_chunk(&mut v, &mut buf)
            {
                buf.truncate(n);
                return buf;
            }
            Vec::new()
        })
        .await
        .ok_or(Hangup)
    }

    /// `main`'s part of a GET: the local store, then the upstream with read-ahead.
    async fn get_main(&mut self, key: &[u8], framed: bool) -> Result<Option<Hit>, Hangup> {
        let ctx = self.ctx;
        let asked = match &mut self.ahead {
            Ahead::Get(s) => s.remove(key),
            _ => false,
        };
        let mut found = self.lookup(Ns::Main, key, framed).await?;
        // ecd-remote.md §Local GET, §Read-ahead: a miss reads through, with the GETs pipelined
        // behind it, then the local store answers. A key read-ahead asked about is not asked
        // again.
        if found.is_none()
            && !asked
            && let Some(up) = &ctx.upstream
        {
            let cands = self.candidates(true, key.len() + 5);
            // §Replies and flushing rule 6
            self.wr.flush().await?;
            let sent = Upstream::fill(up, ctx, key, cands).await;
            if !sent.is_empty() {
                if !matches!(self.ahead, Ahead::Get(_)) {
                    self.ahead = Ahead::Get(HashSet::new());
                }
                if let Ahead::Get(s) = &mut self.ahead {
                    s.extend(sent);
                }
            }
            found = self.lookup(Ns::Main, key, framed).await?;
        }
        Ok(found)
    }

    /// `main`'s part of a HAS: the local store (Q-PROTO-1: the same recency side effect as a
    /// GET hit, no counters), then the upstream with read-ahead (`ecd-remote.md` §Local HAS,
    /// §Read-ahead).
    async fn has_main(&mut self, key: &[u8]) -> Result<bool, Hangup> {
        let ctx = self.ctx;
        let (c, k) = (Arc::clone(ctx), key.to_vec());
        let mut found = blocking(move || c.store.get(&k).is_some())
            .await
            .ok_or(Hangup)?;
        let asked = match &mut self.ahead {
            Ahead::Has(m) => m.remove(key),
            _ => None,
        };
        if !found && let Some(up) = &ctx.upstream {
            found = if let Some(a) = asked {
                a
            } else {
                let cands = self.candidates(false, key.len() + 5);
                self.wr.flush().await?;
                let (a, more) = Upstream::has(up, ctx, key, cands).await;
                if !more.is_empty() {
                    if !matches!(self.ahead, Ahead::Has(_)) {
                        self.ahead = Ahead::Has(HashMap::new());
                    }
                    if let Ahead::Has(m) = &mut self.ahead {
                        m.extend(more);
                    }
                }
                a
            };
        }
        Ok(found)
    }

    /// The reply to a GET: `MISS`, or count the hit, flush the header and copy the value past
    /// the buffer. A short copy hangs up after a partial body (Q-PROTO-8).
    async fn reply_get(&mut self, found: Option<Hit>) -> Result<(), Hangup> {
        let ctx = self.ctx;
        let (mut val, mut n, mut res) = match found {
            None => {
                self.wr.write(b"MISS\n").await?;
                return Ok(());
            }
            Some(Hit::Framed(f)) => {
                ctx.hits.fetch_add(1, Ordering::Relaxed);
                self.wr.write(&ok_len(f.len())).await?;
                send_framed_after(&mut self.wr, Arc::new(f)).await?;
                return Ok(());
            }
            Some(Hit::Raw(val, n, res)) => (val, n, res),
        };
        ctx.hits.fetch_add(1, Ordering::Relaxed);
        // ADOPTED (2026-12-31, §GET, A3): the header leaves with the first chunk, in one write,
        // after any replies still buffered
        self.wr.write(&ok_len(val.len())).await?;
        let mut first = true;
        loop {
            // ecd-store.md §Integrity: the chunk that failed the check is not sent
            if res.as_ref().is_err_and(is_crc_error) {
                return Err(Hangup);
            }
            if first {
                self.wr.write_through(&self.chunk[..n]).await?;
                first = false;
            } else {
                self.wr.get_mut().write_all(&self.chunk[..n]).await?;
            }
            if res.is_err() {
                return Err(Hangup);
            }
            if val.remaining() == 0 {
                return Ok(());
            }
            if n == 0 {
                // the pack is shorter than the index says: Go's io.Copy comes up short
                return Err(Hangup);
            }
            let mut buf = std::mem::take(&mut self.chunk);
            (val, buf, n, res) = blocking(move || {
                let (n, res) = read_chunk(&mut val, &mut buf);
                (val, buf, n, res)
            })
            .await
            .ok_or(Hangup)?;
            self.chunk = buf;
        }
    }

    /// §Read-ahead step 1: the keys of the `GET` (or `HAS`) lines already buffered after the
    /// current request, up to the first other line, [`AHEAD_KEYS`] keys, or [`AHEAD_BYTES`]
    /// of requests counting the trigger's `used` bytes.
    fn candidates(&self, get: bool, used: usize) -> Vec<Vec<u8>> {
        let mut left = AHEAD_BYTES.saturating_sub(used);
        let mut out = Vec::new();
        for line in self.rd.peek_lines(AHEAD_KEYS) {
            let key = match wire::parse_request(line) {
                Some(Request::Get(k)) if get => k,
                Some(Request::Has(k)) if !get => k,
                _ => break,
            };
            let cost = key.len() + 5;
            if cost > left {
                break;
            }
            left -= cost;
            out.push(key.to_vec());
        }
        out
    }

    /// The lookup and the first chunk in one blocking call. A record that fails its check in
    /// the first chunk is a miss (ecd-store.md §Integrity). With `framed` (versions 0 and 1) the
    /// whole value is read and framed instead (§GET, B2): a bad record anywhere in it is a miss,
    /// and any other failure (a spool error, a pack shorter than its index) a hang-up.
    async fn lookup(&mut self, ns: Ns, key: &[u8], framed: bool) -> Result<Option<Hit>, Hangup> {
        let (c, k) = (Arc::clone(self.ctx), key.to_vec());
        let mut buf = std::mem::take(&mut self.chunk);
        let (found, buf) = blocking(move || {
            let store = c.store_of(ns);
            let Some(mut v) = store.get(&k) else {
                return (Ok(None), buf);
            };
            if framed {
                let hit = match framing::frame_value(v, || store.create_spool()) {
                    Ok(f) => Ok(Some(Hit::Framed(f))),
                    Err(e) if is_crc_error(&e) => Ok(None),
                    Err(_) => Err(Hangup),
                };
                return (hit, buf);
            }
            let (n, res) = read_chunk(&mut v, &mut buf);
            if res.as_ref().is_err_and(is_crc_error) {
                return (Ok(None), buf);
            }
            (Ok(Some(Hit::Raw(v, n, res))), buf)
        })
        .await
        .ok_or(Hangup)?;
        self.chunk = buf;
        found
    }

    /// A PUT from the connection (§PUT, adopted 2026-12-08): validate, read the body (into
    /// memory if the store's queue has room for it, else an unlinked spool in tier 0), decode
    /// it below version 2 (step 5, `bad value`), then queue it. A full queue is waited on in a
    /// blocking call; otherwise nothing here blocks.
    async fn put(&mut self, ns: Ns, key: &[u8], size: i64) -> Result<(), GoErr> {
        validate_put(key, size)?;
        let claim = self.ctx.store_of(ns).claim_memory(size);
        let body = self.read_body(ns, size, claim.is_some()).await?;
        let (size, body) = if self.ver < 2 {
            let c = Arc::clone(self.ctx);
            blocking(move || {
                framing::decode_body(body, size, || c.store_of(ns).create_spool())
                    .map_err(framing::DecodeError::into_goerr)
            })
            .await
            .unwrap_or_else(|| Err(GoErr::msg("put panicked")))?
        } else {
            (size, body)
        };
        self.queue(ns, QueuedPut::new(key, size, body, claim)).await
    }

    /// A PUT on a socket with no `write` namespace (`ecd-remote.md` §Local sockets and
    /// namespaces): the same checks as a stored PUT, then the body is read and dropped. Nothing
    /// is decoded, stored or uploaded; the caller answers `OK`.
    async fn discard(&mut self, key: &[u8], size: i64) -> Result<(), GoErr> {
        validate_put(key, size)?;
        let len = usize::try_from(size).unwrap_or(0);
        let mut chunk = vec![0u8; CHUNK.min(len)];
        let mut done = 0;
        while done < len {
            let want = chunk.len().min(len - done);
            match self.read_body_bytes(&mut chunk[..want]).await {
                Ok(n) => done += n,
                Err(LineError::Io(e)) => return Err(self.read_error(&e)),
                Err(_) if done == 0 => return Err(GoErr::eof()),
                Err(_) => return Err(GoErr::unexpected_eof()),
            }
        }
        Ok(())
    }

    /// Queue `p` in `ns`'s store, waiting in a blocking call only if the queue is full (after
    /// flushing the replies, §Replies and flushing rule 5).
    async fn queue(&mut self, ns: Ns, p: QueuedPut) -> Result<(), GoErr> {
        let Some(p) = self.ctx.store_of(ns).queue_put(p)? else {
            return Ok(());
        };
        self.wr.flush().await.map_err(|e| GoErr::from_io(&e))?;
        let c = Arc::clone(self.ctx);
        blocking(move || c.store_of(ns).queue_put_wait(p))
            .await
            .unwrap_or_else(|| Err(GoErr::msg("put panicked")))
    }

    /// The body as Go's `Put` reads it: `io.ReadFull` into memory when `mem` (`EOF` if
    /// nothing came, `unexpected EOF` if part did), else `io.CopyN` into the spool (`EOF` if it
    /// ends early). Bytes already buffered after the request line come first.
    async fn read_body(&mut self, ns: Ns, size: i64, mem: bool) -> Result<Body, GoErr> {
        let len = usize::try_from(size).unwrap_or(0);
        if mem {
            let mut buf = vec![0u8; len];
            let mut done = 0;
            while done < len {
                match self.read_body_bytes(&mut buf[done..]).await {
                    Ok(n) => done += n,
                    Err(LineError::Io(e)) => return Err(self.read_error(&e)),
                    Err(_) if done == 0 => return Err(GoErr::eof()),
                    Err(_) => return Err(GoErr::unexpected_eof()),
                }
            }
            return Ok(Body::Mem(buf));
        }
        let c = Arc::clone(self.ctx);
        let (mut file, name) = blocking(move || c.store_of(ns).create_spool())
            .await
            .unwrap_or_else(|| Err(GoErr::msg("spool panicked")))?;
        let mut left = len;
        let mut chunk = vec![0u8; CHUNK.min(left)];
        while left > 0 {
            let want = chunk.len().min(left);
            let n = match self.read_body_bytes(&mut chunk[..want]).await {
                Ok(n) => n,
                Err(LineError::Io(e)) => return Err(self.read_error(&e)),
                Err(_) => return Err(GoErr::eof()),
            };
            let res;
            (file, chunk, res) = blocking(move || {
                let res = std::io::Write::write_all(&mut file, &chunk[..n]);
                (file, chunk, res)
            })
            .await
            .ok_or_else(|| GoErr::msg("spool panicked"))?;
            res.map_err(|e| GoErr::path("write", &name, &e))?;
            left -= n;
        }
        Ok(Body::Spool { file, name })
    }

    /// The `*net.OpError` of a failed socket read: `read unix <local>-><peer>: read: <errno>`.
    fn read_error(&self, e: &io::Error) -> GoErr {
        let stream = self.rd.get_ref().unix();
        let local = stream
            .and_then(|s| rustix::net::getsockname(s).ok())
            .map(|a| go_unix_name(&a));
        let peer = stream
            .and_then(|s| rustix::net::getpeername(s).ok().flatten())
            .map(|a| go_unix_name(&a));
        GoErr::Op {
            op: "read",
            net: "unix",
            source: local,
            addr: Some(peer.unwrap_or_else(|| b"@".to_vec())),
            err: Box::new(match e.raw_os_error() {
                Some(errno) => GoErr::Syscall {
                    name: "read",
                    errno,
                },
                None => GoErr::from_io(e),
            }),
        }
    }

    /// `ids`: for each path line in order, its identity and `\n`. Answers go into the output
    /// buffer as they are computed and leave in 4 096-byte chunks; a failed path line hangs up
    /// and drops what is still buffered (Q-PROTO-5). Lines already in the input buffer are
    /// hashed in one blocking call: the socket sees the same reads and writes as in Go, where
    /// each answer is written before the next line is read.
    async fn ids(&mut self, mut left: usize) -> Result<(), Hangup> {
        // §Replies and flushing rule 3: the replies before the IDS leave before it waits for
        // its first path; its own answers collect as in Go
        if left > 0 {
            self.flush_before_wait().await?;
        }
        while left > 0 {
            let mut batch = vec![self.rd.read_line().await?.to_vec()];
            left -= 1;
            let mut failed = false;
            while left > 0 && batch.len() < IDS_BATCH {
                match self.rd.buffered_line() {
                    Some(Ok(l)) => {
                        batch.push(l.to_vec());
                        left -= 1;
                    }
                    Some(Err(_)) => {
                        failed = true;
                        break;
                    }
                    None => break,
                }
            }
            let c = Arc::clone(self.ctx);
            // §D5: a cold batch is hashed on a few threads, the answers in order
            let answers = blocking(move || {
                let mut answers = c.idents.of_many(&batch);
                for a in &mut answers {
                    a.push(b'\n');
                }
                answers
            })
            .await
            .ok_or(Hangup)?;
            for a in answers {
                self.wr.write(&a).await?;
            }
            if failed {
                return Err(Hangup);
            }
        }
        Ok(())
    }

    /// `slots.Acquire(build)`. True once the connection holds the token; false if the peer hung
    /// up while queued and the waiter was removed (adopted Q-SLOT-1).
    async fn slot(&mut self, build: &[u8]) -> bool {
        let mut ticket = match self.ctx.slots.acquire(build) {
            Acquire::Granted => return true,
            Acquire::Queued(t) => t,
        };
        // §Replies and flushing rule 4: the replies before the SLOT leave before it waits
        if self.wr.flush().await.is_err() {
            return !self.ctx.slots.cancel(ticket.id);
        }
        // ADOPTED Q-PROTO-9: a SLOT in the queue waits with no read timeout
        self.rto.off();
        tokio::select! {
            biased;
            r = &mut ticket.ready => r.is_ok(),
            () = self.rd.wait_hangup() => {
                // the grant may have won the race for the lock: then the token is ours, and
                // the Go path follows (the OK write fails, the cleanup releases it)
                !self.ctx.slots.cancel(ticket.id)
            }
        }
    }
}

/// Send what `wr` holds (a GET header at least) and the framed value `f`, the first `CHUNK` of
/// it in the same write (§GET, adopted A3), the rest in `CHUNK` pieces.
pub(crate) async fn send_framed_after<W: AsyncWrite + Unpin>(
    wr: &mut GoBufWriter<W>,
    f: Arc<Framed>,
) -> io::Result<()> {
    if let Framed::Mem(v) = &*f {
        return wr.write_through(v).await;
    }
    let (buf, res) = {
        let f = Arc::clone(&f);
        blocking(move || {
            let mut buf = vec![0u8; CHUNK];
            let res = f.read_at(&mut buf, 0);
            (buf, res)
        })
        .await
        .ok_or_else(|| io::Error::other("spool read panicked"))?
    };
    let n = res?;
    if n == 0 && !f.is_empty() {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    wr.write_through(&buf[..n]).await?;
    send_framed_from(wr.get_mut(), f, n as u64, buf).await
}

/// Send a framed value in `CHUNK` pieces; spool reads run off the async workers.
pub(crate) async fn send_framed<W: tokio::io::AsyncWrite + Unpin>(
    sock: &mut W,
    f: Arc<Framed>,
) -> io::Result<()> {
    if let Framed::Mem(v) = &*f {
        return sock.write_all(v).await;
    }
    send_framed_from(sock, f, 0, vec![0u8; CHUNK]).await
}

/// The spooled framed value `f` from `off`, in `CHUNK` pieces read into `buf`.
async fn send_framed_from<W: AsyncWrite + Unpin>(
    sock: &mut W,
    f: Arc<Framed>,
    mut off: u64,
    mut buf: Vec<u8>,
) -> io::Result<()> {
    while off < f.len() {
        let res;
        (buf, res) = {
            let f = Arc::clone(&f);
            blocking(move || {
                let res = f.read_at(&mut buf, off);
                (buf, res)
            })
            .await
            .ok_or_else(|| io::Error::other("spool read panicked"))?
        };
        let n = res?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        sock.write_all(&buf[..n]).await?;
        off += n as u64;
    }
    Ok(())
}

/// Read the next bytes of the value, up to `CHUNK`, into the front of `buf`: how many (0 at
/// the end of the value or of the pack file), and how reading went. `buf` only grows, so a
/// buffer kept across GETs is zero-filled once.
pub(crate) fn read_chunk(v: &mut ValueReader, buf: &mut Vec<u8>) -> (usize, io::Result<()>) {
    let want = usize::try_from(v.remaining())
        .unwrap_or(usize::MAX)
        .min(CHUNK);
    if want == 0 {
        // an empty value (or the end of one): the reader still checks the record
        return (0, v.read(&mut []).map(|_| ()));
    }
    if buf.len() < want {
        buf.resize(want, 0);
    }
    let mut done = 0;
    while done < want {
        match v.read(&mut buf[done..want]) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return (done, Err(e)),
        }
    }
    (done, Ok(()))
}

/// `OK <n>\n`, formatted on the stack (`implementation/16-performance.md` §A4).
pub(crate) struct OkLen {
    buf: [u8; 24],
    start: usize,
}

impl std::ops::Deref for OkLen {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.buf[self.start..]
    }
}

/// The header of a GET hit of `n` bytes: decimal, no sign, no leading zeros (§GET).
pub(crate) fn ok_len(mut n: u64) -> OkLen {
    let mut buf = [0u8; 24];
    let mut i = buf.len() - 1;
    buf[i] = b'\n';
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    i -= 3;
    buf[i..i + 3].copy_from_slice(b"OK ");
    OkLen { buf, start: i }
}

/// A Unix socket address as Go's `syscall.anyToSockaddr` names it: the path up to its first NUL,
/// or `@` and the abstract name up to its first NUL, or `@` for an unnamed socket.
#[cfg(target_os = "linux")]
fn go_unix_name(addr: &rustix::net::SocketAddrAny) -> Vec<u8> {
    let Ok(unix) = rustix::net::SocketAddrUnix::try_from(addr.clone()) else {
        return b"@".to_vec();
    };
    let upto_nul = |b: &[u8]| b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())].to_vec();
    if let Some(p) = unix.path_bytes() {
        return upto_nul(p);
    }
    let mut out = b"@".to_vec();
    if let Some(a) = unix.abstract_name() {
        out.extend_from_slice(&upto_nul(a));
    }
    out
}

/// `syscall_bsd.go` `anyToSockaddr`: the path up to its first NUL; empty for an unnamed socket
/// (no abstract namespace).
#[cfg(target_vendor = "apple")]
fn go_unix_name(addr: &rustix::net::SocketAddrAny) -> Vec<u8> {
    let Ok(unix) = rustix::net::SocketAddrUnix::try_from(addr.clone()) else {
        return Vec::new();
    };
    let p = unix.path_bytes().unwrap_or_default();
    p[..p.iter().position(|&c| c == 0).unwrap_or(p.len())].to_vec()
}

#[cfg(test)]
mod tests {
    // a panic is the failure report
    #![allow(clippy::unwrap_used)]

    use std::collections::VecDeque;
    use std::pin::Pin;
    use std::sync::Mutex;
    use std::task::{Context, Poll};
    use std::time::Duration;

    use tokio::io::ReadBuf;

    use super::*;
    use crate::store::{StoreConfig, Tier};

    #[test]
    fn ok_len_is_the_go_format() {
        for n in [0u64, 7, 10, 4096, 1 << 31, u64::MAX] {
            assert_eq!(&*ok_len(n), format!("OK {n}\n").as_bytes());
        }
    }

    /// What the client sends: one chunk per read, then EOF.
    struct Script(VecDeque<Vec<u8>>);

    impl AsyncRead for Script {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if let Some(mut c) = self.0.pop_front() {
                let n = c.len().min(buf.remaining());
                buf.put_slice(&c[..n]);
                if n < c.len() {
                    c.drain(..n);
                    self.0.push_front(c);
                }
            }
            Poll::Ready(Ok(()))
        }
    }

    impl SockNames for Script {
        fn unix(&self) -> Option<&UnixStream> {
            None
        }
    }

    /// Every write the connection makes, one entry per call (a vectored write is one).
    #[derive(Clone, Default)]
    struct Writes(Arc<Mutex<Vec<Vec<u8>>>>);

    impl Writes {
        fn take(&self) -> Vec<Vec<u8>> {
            std::mem::take(&mut *self.0.lock().unwrap())
        }
    }

    impl AsyncWrite for Writes {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.0.lock().unwrap().push(buf.to_vec());
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_write_vectored(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            bufs: &[io::IoSlice<'_>],
        ) -> Poll<io::Result<usize>> {
            let all: Vec<u8> = bufs.iter().flat_map(|b| b.iter().copied()).collect();
            let n = all.len();
            self.0.lock().unwrap().push(all);
            Poll::Ready(Ok(n))
        }

        fn is_write_vectored(&self) -> bool {
            true
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// A daemon context over a store in a temporary directory.
    fn ctx(dir: &tempfile::TempDir) -> Arc<Ctx> {
        let root = dir.path().as_os_str().as_encoded_bytes().to_vec();
        let (log, _logs) = Logger::capture();
        let mut cfg = StoreConfig::new(vec![Tier {
            dir: [root.as_slice(), b"/packs"].concat(),
            budget: 1 << 30,
        }]);
        cfg.logger = log.clone();
        let store = Store::open(cfg).unwrap();
        Arc::new(Ctx::new(
            store,
            Identities::new(&root),
            Slots::new(1),
            Auth::from_system(),
            log,
        ))
    }

    /// Serve `reads` (one chunk per socket read, then EOF) on one connection at version 2:
    /// every write the connection made.
    fn serve(ctx: &Arc<Ctx>, reads: &[&[u8]]) -> Vec<Vec<u8>> {
        serve_at(ctx, 2, reads)
    }

    /// [`serve`] at version 0 (framed values).
    fn serve_v0(ctx: &Arc<Ctx>, reads: &[&[u8]]) -> Vec<Vec<u8>> {
        serve_at(ctx, 0, reads)
    }

    fn serve_at(ctx: &Arc<Ctx>, ver: u32, reads: &[&[u8]]) -> Vec<Vec<u8>> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let writes = Writes::default();
        let w = writes.clone();
        rt.block_on(async {
            let mut conn = Conn {
                ctx,
                rd: LineReader::new(Script(reads.iter().map(|r| r.to_vec()).collect())),
                wr: GoBufWriter::new(w),
                rto: ReadTimeout::new(Duration::from_secs(1)),
                held: BTreeMap::new(),
                line: Vec::new(),
                ahead: Ahead::None,
                ver,
                access: Arc::new(Access::main()),
                query: Tracker::default(),
                chunk: Vec::new(),
            };
            let Hangup = conn.run().await;
        });
        writes.take()
    }

    /// Adopted 2026-12-31 (`ecd-protocol.md` §Replies and flushing): the replies to requests
    /// that arrived together leave in one write; a request that has not arrived yet is waited
    /// for only after the replies before it were sent.
    #[test]
    fn pipelined_replies_are_coalesced() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(&dir);
        let all = b"DONE b\n".repeat(100);
        assert_eq!(serve(&ctx, &[&all]), vec![b"OK\n".repeat(100)]);
        // two reads: the first reply leaves before the second request is read
        assert_eq!(
            serve(&ctx, &[b"DONE b\nDONE b\n", b"HAS k\n"]),
            vec![b"OK\nOK\n".to_vec(), b"0\n".to_vec()]
        );
        // rule 2: the GET's reply leaves before the PUT body is waited for
        assert_eq!(
            serve(&ctx, &[b"GET k\nPUT k 3\n", b"abc"]),
            vec![b"MISS\n".to_vec(), b"OK\n".to_vec()]
        );
    }

    /// Adopted 2026-12-31 (`ecd-protocol.md` §GET, A3): a GET hit's header leaves in one write
    /// with the first chunk of the value (and the replies before it); the rest follows in
    /// chunks. Framed values (version 0) too.
    #[test]
    fn a_get_header_leaves_with_the_first_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(&dir);
        let small: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        let big: Vec<u8> = (0..CHUNK as u32 + 5000).map(|i| (i % 249) as u8).collect();
        let mut req = Vec::new();
        for (k, v) in [(&b"s"[..], &small), (b"b", &big)] {
            req.extend_from_slice(format!("PUT {} {}\n", k[0] as char, v.len()).as_bytes());
            req.extend_from_slice(v);
        }
        serve(&ctx, &[&req]);
        let writes = serve(&ctx, &[b"PUT x 3\nabcGET s\n"]);
        let mut want = b"OK\nOK 1000\n".to_vec();
        want.extend_from_slice(&small);
        assert_eq!(writes, vec![want]);

        let writes = serve(&ctx, &[b"GET b\n"]);
        let mut first = format!("OK {}\n", big.len()).into_bytes();
        first.extend_from_slice(&big[..CHUNK]);
        assert_eq!(writes.len(), 2);
        assert!(
            writes[0] == first,
            "header and the first chunk in one write"
        );
        assert_eq!(writes[1], big[CHUNK..]);

        // version 0: the framed value, built before the header, leaves with it
        let writes = serve_v0(&ctx, &[b"GET s\n"]);
        let framed = ekacache_core::frame::encode(&small).unwrap();
        let mut want = format!("OK {}\n", framed.len()).into_bytes();
        want.extend_from_slice(&framed);
        assert_eq!(writes, vec![want]);
    }

    /// Adopted 2026-12-31 (`ecd-protocol.md` §Every hang-up): a hang-up sends the replies of the
    /// requests answered before it, and not the failing request's partial IDS answers
    /// (Q-PROTO-5).
    #[test]
    fn a_hang_up_sends_the_replies_answered_before_it() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(&dir);
        assert_eq!(
            serve(&ctx, &[b"DONE b\nDONE b\nGET\nDONE b\n"]),
            vec![b"OK\nOK\n".to_vec()]
        );
        // the answer for /x is buffered when the second path line fails: it is not sent
        assert_eq!(
            serve(&ctx, &[b"DONE b\nIDS 2\n/x\n"]),
            vec![b"OK\n".to_vec()]
        );
    }
}
