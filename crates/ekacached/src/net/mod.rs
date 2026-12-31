//! Network listeners: TCP + TLS, the network protocol, identities and namespaces, limits
//! (`behaviors/ecd-remote.md` §Network protocol, §Connection opening, §Requests, §Error codes,
//! §Limits and timeouts, §STATS, §Reload, §Accept errors, §Rate limits, §Drain, and the
//! central families of §Metrics; `implementation/14-ecd-remote.md`).
//!
//! One task per connection, as on the Unix socket, with the same buffers ([`LineReader`],
//! [`GoBufWriter`]) over a TLS stream, and replies coalesced the same way (§Framing, adopted
//! 2026-12-31). Under TLS sits [`timed::Timed`], so every read and write
//! has a no-progress timeout: the handshake deadline until the connection is authenticated, then
//! the idle timeout while waiting for a request and the I/O timeout inside one. Errors the
//! stream survives get `ERR <code>` and the connection stays open; the others get `ERR <code>`
//! and a close. Timeouts close silently.
//!
//! Limits and TLS configurations sit behind locks so a reload can swap them; each connection
//! reads them when it uses them. Per-identity counters and token buckets live in
//! [`IdentState`], kept for the life of the process. The drain is a watch flag that every wait
//! for a request line also waits on.
//!
//! At version 1 bodies are framed values (§Bodies, B2): a PUT body is decoded before it is
//! stored (`ERR badvalue` if it is not one) and a GET hit is framed before its header
//! ([`crate::framing`]). Adopted 2026-12-31 (§Bodies, version 2): HELLO answers
//! `OK min(maxver, 2)`, and at version 2 bodies are raw: a PUT is stored as it came and a GET is
//! streamed from the store in checked chunks, as on the Unix socket at version 2.

pub mod proto;
pub mod timed;
pub mod tls;

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use rustls::ServerConfig;
use tokio::io::{AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, watch};
use tokio::time::{Duration, Instant, timeout_at};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

use crate::backoff::{self, Backoff};
use crate::central::{CentralStore, Purge, Rule, stored_key};
use crate::config::{Identity, Limits};
use crate::framing::{self, DecodeError};
use crate::goerr::GoErr;
use crate::log::Logger;
use crate::server::bufio::{GoBufWriter, LineError, LineReader};
use crate::server::{CHUNK, blocking, ok_len, read_chunk, send_framed_after};
use crate::store::{Body, MAX_VALUE, SPOOL_MIN, is_crc_error};
use proto::{Num, Req};
use timed::{ReadTimeout, Timed};

const MAX_HELLO: u64 = (1 << 31) - 1;
/// The highest network protocol version (§Bodies: version 2 has raw bodies, adopted 2026-12-31).
pub const MAX_VERSION: u64 = 2;

/// GET, HAS and PUT, the verbs that are rate limited and counted per identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verb {
    Get = 0,
    Has = 1,
    Put = 2,
}

/// The `verb` label values, by [`Verb`].
pub const VERB_NAMES: [&str; 3] = ["get", "has", "put"];

/// An identity's token buckets (§Rate limits), at the rates they were filled for.
#[derive(Debug)]
struct Buckets {
    rps: u32,
    bps: i64,
    req: f64,
    bytes: f64,
    at: Instant,
}

// rates and byte counts far below 2^52: the float conversions are exact enough
#[allow(clippy::cast_precision_loss)]
impl Buckets {
    fn full(rps: u32, bps: i64, now: Instant) -> Buckets {
        Buckets {
            rps,
            bps,
            req: f64::from(rps),
            bytes: bps as f64,
            at: now,
        }
    }

    /// Refill up to one second's worth; new rates start full.
    fn refill(&mut self, rps: u32, bps: i64, now: Instant) {
        if rps != self.rps || bps != self.bps {
            *self = Buckets::full(rps, bps, now);
            return;
        }
        let dt = now.saturating_duration_since(self.at).as_secs_f64();
        self.at = now;
        self.req = (self.req + dt * f64::from(rps)).min(f64::from(rps));
        self.bytes = (self.bytes + dt * bps as f64).min(bps as f64);
    }

    /// The wait until a request may run: a request token and no byte debt.
    fn wait(&self) -> Duration {
        let req = if self.rps == 0 || self.req >= 1.0 {
            0.0
        } else {
            (1.0 - self.req) / f64::from(self.rps)
        };
        let bytes = if self.bps == 0 || self.bytes >= 0.0 {
            0.0
        } else {
            -self.bytes / self.bps as f64
        };
        Duration::from_secs_f64(req.max(bytes))
    }
}

/// An identity's counters for §Metrics and its rate limit state; kept from its first
/// authentication until the process exits, through reloads.
#[derive(Debug)]
pub struct IdentState {
    requests: [AtomicI64; 3],
    hits: AtomicI64,
    received: AtomicI64,
    sent: AtomicI64,
    rate_busy: AtomicI64,
    throttled_ns: AtomicI64,
    buckets: Mutex<Option<Buckets>>,
}

/// A copy of an identity's counters.
#[derive(Debug, Clone, Default)]
pub struct IdentFigures {
    pub name: String,
    /// GET, HAS, PUT
    pub requests: [i64; 3],
    pub hits: i64,
    pub received: i64,
    pub sent: i64,
    pub rate_busy: i64,
    pub throttled_ns: i64,
}

impl IdentState {
    fn new() -> IdentState {
        IdentState {
            requests: Default::default(),
            hits: AtomicI64::new(0),
            received: AtomicI64::new(0),
            sent: AtomicI64::new(0),
            rate_busy: AtomicI64::new(0),
            throttled_ns: AtomicI64::new(0),
            buckets: Mutex::new(None),
        }
    }

    /// §Rate limits: `Some(wait)` with the request token taken, or `None` (busy, nothing
    /// taken) if the wait is over `max`.
    fn admit(&self, rps: u32, bps: i64, max: Duration) -> Option<Duration> {
        if rps == 0 && bps == 0 {
            return Some(Duration::ZERO);
        }
        let now = Instant::now();
        let mut g = self.buckets.lock().unwrap_or_else(PoisonError::into_inner);
        let b = g.get_or_insert_with(|| Buckets::full(rps, bps, now));
        b.refill(rps, bps, now);
        let wait = b.wait();
        if wait > max {
            return None;
        }
        if rps > 0 {
            b.req -= 1.0;
        }
        Some(wait)
    }

    /// Take `n` value bytes from the byte bucket, into debt if need be.
    #[allow(clippy::cast_precision_loss)]
    fn charge(&self, rps: u32, bps: i64, n: i64) {
        if bps == 0 || n == 0 {
            return;
        }
        let now = Instant::now();
        let mut g = self.buckets.lock().unwrap_or_else(PoisonError::into_inner);
        let b = g.get_or_insert_with(|| Buckets::full(rps, bps, now));
        b.refill(rps, bps, now);
        b.bytes -= n as f64;
    }
}

/// The figures of §Metrics' central role, each read separately.
#[derive(Debug, Clone, Default)]
pub struct NetFigures {
    pub conns: i64,
    pub refused: i64,
    pub tls_errors: i64,
    pub denied: i64,
    pub busy: i64,
    pub put_mem: i64,
    /// sorted by name
    pub identities: Vec<IdentFigures>,
}

/// Until the drain starts (§Drain).
pub async fn drained(rx: &mut watch::Receiver<bool>) {
    // the guard `wait_for` returns is not `Send`; drop it here
    let _ = rx.wait_for(|d| *d).await.map(|_| ());
}

/// Everything the network connections share.
pub struct NetCtx {
    pub store: CentralStore,
    pub log: Logger,
    limits: RwLock<Limits>,
    /// per listener, in `listen` order
    tls: RwLock<Vec<Arc<ServerConfig>>>,
    identities: RwLock<Arc<Vec<Identity>>>,
    /// per identity name, from its first authentication (§Metrics, §Rate limits)
    states: Mutex<BTreeMap<String, Arc<IdentState>>>,
    drain: watch::Sender<bool>,
    /// bumped by every reload, so connections know to look their identity up again
    generation: AtomicU64,
    /// authenticated connections per identity name
    per_identity: Mutex<HashMap<String, u32>>,
    /// bytes of PUT bodies held in memory now
    put_mem: AtomicI64,
    conns: AtomicUsize,
    gets: AtomicI64,
    hits: AtomicI64,
    puts: AtomicI64,
    refused: AtomicI64,
    tls_errors: AtomicI64,
    busy: AtomicI64,
    denied: AtomicI64,
    /// the highest version HELLO answers: [`MAX_VERSION`], or lower to stand in for an older
    /// server in interoperability tests
    max_version: AtomicU64,
}

impl NetCtx {
    /// Answer HELLO with at most version `v` (1 or 2), as a server from before version 2 does
    /// with 1. For tests of mixed fleets; the daemon always speaks [`MAX_VERSION`].
    #[doc(hidden)]
    pub fn limit_version(&self, v: u64) {
        self.max_version
            .store(v.clamp(proto::VERSION, MAX_VERSION), Ordering::SeqCst);
    }

    pub fn new(
        store: CentralStore,
        identities: Vec<Identity>,
        limits: Limits,
        tls: Vec<Arc<ServerConfig>>,
        log: Logger,
    ) -> NetCtx {
        NetCtx {
            store,
            log,
            limits: RwLock::new(limits),
            tls: RwLock::new(tls),
            identities: RwLock::new(Arc::new(identities)),
            states: Mutex::new(BTreeMap::new()),
            drain: watch::Sender::new(false),
            generation: AtomicU64::new(0),
            per_identity: Mutex::new(HashMap::new()),
            put_mem: AtomicI64::new(0),
            conns: AtomicUsize::new(0),
            gets: AtomicI64::new(0),
            hits: AtomicI64::new(0),
            puts: AtomicI64::new(0),
            refused: AtomicI64::new(0),
            tls_errors: AtomicI64::new(0),
            busy: AtomicI64::new(0),
            denied: AtomicI64::new(0),
            max_version: AtomicU64::new(MAX_VERSION),
        }
    }

    /// §Reload: replace the identities. Authenticated connections pick the change up before
    /// their next request.
    pub fn set_identities(&self, ids: Vec<Identity>) {
        *self
            .identities
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Arc::new(ids);
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    /// The limits now (§Reload: swapped by [`NetCtx::set_limits`]).
    pub fn limits(&self) -> Limits {
        *self.limits.read().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set_limits(&self, l: Limits) {
        *self.limits.write().unwrap_or_else(PoisonError::into_inner) = l;
    }

    /// The TLS configuration of listener `i` for the next handshake.
    fn tls(&self, i: usize) -> Option<Arc<ServerConfig>> {
        self.tls
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(i)
            .cloned()
    }

    /// §Reload step 3: one configuration per listener, in `listen` order.
    pub fn set_tls(&self, tls: Vec<Arc<ServerConfig>>) {
        *self.tls.write().unwrap_or_else(PoisonError::into_inner) = tls;
    }

    /// §Drain step 3: close unauthenticated connections now, the others at their next wait.
    pub fn start_drain(&self) {
        self.drain.send_replace(true);
    }

    pub fn draining(&self) -> bool {
        *self.drain.borrow()
    }

    fn state(&self, name: &str) -> Arc<IdentState> {
        let mut m = self.states.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(
            m.entry(name.to_owned())
                .or_insert_with(|| Arc::new(IdentState::new())),
        )
    }

    /// §Metrics, the central role.
    pub fn figures(&self) -> NetFigures {
        let l = |a: &AtomicI64| a.load(Ordering::Relaxed);
        let identities = self
            .states
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(name, s)| IdentFigures {
                name: name.clone(),
                requests: [l(&s.requests[0]), l(&s.requests[1]), l(&s.requests[2])],
                hits: l(&s.hits),
                received: l(&s.received),
                sent: l(&s.sent),
                rate_busy: l(&s.rate_busy),
                throttled_ns: l(&s.throttled_ns),
            })
            .collect();
        NetFigures {
            conns: self.conns() as i64,
            refused: l(&self.refused),
            tls_errors: l(&self.tls_errors),
            denied: l(&self.denied),
            busy: l(&self.busy),
            put_mem: self.put_mem.load(Ordering::SeqCst),
            identities,
        }
    }

    pub fn identities(&self) -> Arc<Vec<Identity>> {
        Arc::clone(
            &self
                .identities
                .read()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    /// Network connections open now.
    pub fn conns(&self) -> usize {
        self.conns.load(Ordering::SeqCst)
    }

    /// The STATS reply (§STATS); each part read separately.
    pub fn stats_line(&self) -> Vec<u8> {
        let l = |a: &AtomicI64| a.load(Ordering::Relaxed);
        format!(
            "gets={} hits={} puts={} conns={} refused={} tls_errors={} busy={} denied={} crc_errors={} {}\n",
            l(&self.gets),
            l(&self.hits),
            l(&self.puts),
            self.conns(),
            l(&self.refused),
            l(&self.tls_errors),
            l(&self.busy),
            l(&self.denied),
            self.store.crc_errors(),
            self.store.stats()
        )
        .into_bytes()
    }
}

/// One open connection, counted in `conns` until dropped.
struct ConnCount(Arc<NetCtx>);

impl Drop for ConnCount {
    fn drop(&mut self) {
        self.0.conns.fetch_sub(1, Ordering::SeqCst);
    }
}

/// One authenticated connection of an identity, counted until dropped.
struct IdentSlot {
    ctx: Arc<NetCtx>,
    name: String,
}

impl Drop for IdentSlot {
    fn drop(&mut self) {
        let mut m = self
            .ctx
            .per_identity
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(n) = m.get_mut(&self.name) {
            *n -= 1;
            if *n == 0 {
                m.remove(&self.name);
            }
        }
    }
}

/// Bytes of a PUT body reserved against `max_put_memory`, given back when dropped.
struct MemReservation(Arc<NetCtx>, i64);

impl Drop for MemReservation {
    fn drop(&mut self) {
        self.0.put_mem.fetch_sub(self.1, Ordering::SeqCst);
    }
}

/// Accept for listener `index` (its place in `listen`) until `stop` is notified. Over
/// `max_connections`, a connection is closed at once, before TLS (Q-REMOTE-5). Accept errors
/// are logged and retried (adopted Q-DAEMON-5). Each handshake uses the listener's TLS
/// configuration as it is at the accept (§Reload).
pub async fn accept_loop(listener: &TcpListener, index: usize, ctx: &Arc<NetCtx>, stop: &Notify) {
    let mut backoff = Backoff::new();
    loop {
        let res = tokio::select! {
            biased;
            () = stop.notified() => return,
            r = listener.accept() => r,
        };
        match res {
            Ok((tcp, peer)) => {
                backoff.reset();
                if ctx.conns.load(Ordering::SeqCst) >= ctx.limits().max_connections as usize {
                    ctx.refused.fetch_add(1, Ordering::Relaxed);
                    drop(tcp);
                    continue;
                }
                let Some(tls) = ctx.tls(index) else {
                    drop(tcp);
                    continue;
                };
                ctx.conns.fetch_add(1, Ordering::SeqCst);
                let count = ConnCount(Arc::clone(ctx));
                tokio::spawn(serve_conn(tcp, peer, TlsAcceptor::from(tls), count));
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

/// `accept tcp <addr>: accept4: <errno>`, as Go prints a failed TCP accept.
pub(crate) fn accept_error(listener: &TcpListener, e: &io::Error) -> GoErr {
    #[cfg(target_os = "linux")]
    let name = "accept4";
    #[cfg(target_vendor = "apple")]
    let name = "accept";
    GoErr::Op {
        op: "accept",
        net: "tcp",
        source: None,
        addr: listener
            .local_addr()
            .ok()
            .map(|a| a.to_string().into_bytes()),
        err: Box::new(match e.raw_os_error() {
            Some(errno) => GoErr::Syscall { name, errno },
            None => GoErr::from_io(e),
        }),
    }
}

type Stream = TlsStream<Timed<TcpStream>>;

/// The end of a connection.
struct Close;

impl From<io::Error> for Close {
    fn from(_: io::Error) -> Close {
        Close
    }
}

impl From<LineError> for Close {
    fn from(_: LineError) -> Close {
        Close
    }
}

async fn serve_conn(tcp: TcpStream, peer: SocketAddr, acceptor: TlsAcceptor, count: ConnCount) {
    let ctx = Arc::clone(&count.0);
    let limits = ctx.limits();
    let _ = tcp.set_nodelay(true);
    let deadline = Instant::now() + limits.handshake_timeout;
    let rto = ReadTimeout::new(limits.handshake_timeout);
    let timed = Timed::new(tcp, rto.clone(), limits.io_timeout);
    let mut drain = ctx.drain.subscribe();
    // §Drain step 3: a connection still in its handshake is not authenticated
    let res = tokio::select! {
        r = timeout_at(deadline, acceptor.accept(timed)) => Some(r),
        () = drained(&mut drain) => None,
    };
    let stream = match res {
        Some(Ok(Ok(s))) => s,
        Some(_) => {
            ctx.tls_errors.fetch_add(1, Ordering::Relaxed);
            return;
        }
        None => return,
    };
    let cert_ident = stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|c| c.first())
        .and_then(|c| tls::cert_identity(&ctx.identities(), c).cloned());
    let (r, w) = tokio::io::split(stream);
    let mut conn = Conn {
        ctx: Arc::clone(&ctx),
        peer,
        rd: LineReader::new(r),
        wr: GoBufWriter::new(w),
        rto,
        deadline,
        ident: None,
        generation: 0,
        slot: None,
        state: None,
        drain,
        io_bytes: 0,
        ver: proto::VERSION,
        chunk: Vec::new(),
    };
    let Close = conn.run(cert_ident).await;
    // §Framing (adopted 2026-12-31): a close with no reply still sends the replies of the
    // requests answered before it
    if conn.wr.flush_committed().await.is_ok() {
        let _ = conn.wr.get_mut().flush().await;
    }
    // a clean TLS close (close_notify), so the client reads an `ERR` line and then EOF
    let Conn { rd, wr, slot, .. } = conn;
    drop(slot);
    let mut s = rd.into_inner().unsplit(wr.into_inner());
    let _ = tokio::time::timeout(std::time::Duration::from_secs(1), s.shutdown()).await;
    drop(count);
}

struct Conn {
    ctx: Arc<NetCtx>,
    peer: SocketAddr,
    rd: LineReader<ReadHalf<Stream>>,
    wr: GoBufWriter<WriteHalf<Stream>>,
    rto: ReadTimeout,
    /// the handshake deadline, which holds until the connection is authenticated
    deadline: Instant,
    ident: Option<Identity>,
    /// the reload generation `ident` was looked up in
    generation: u64,
    slot: Option<IdentSlot>,
    /// the identity's counters and buckets
    state: Option<Arc<IdentState>>,
    drain: watch::Receiver<bool>,
    /// value bytes the current request sent (GET) or read (PUT), for the byte bucket
    io_bytes: i64,
    /// the version HELLO settled: 2 sends raw bodies (§Bodies, adopted 2026-12-31)
    ver: u64,
    /// version-2 GET bodies are read into this, kept for the connection's life
    chunk: Vec<u8>,
}

impl Conn {
    async fn run(&mut self, cert_ident: Option<Identity>) -> Close {
        match self.open(cert_ident).await {
            Ok(()) => {}
            Err(c) => return c,
        }
        let mut second = true;
        loop {
            if let Err(c) = self.request(second).await {
                return c;
            }
            second = false;
        }
    }

    /// Flush the reply buffer, then the TLS stream: tokio-rustls may take plaintext while the
    /// socket would block and keep the records until the next write or flush, which for the
    /// end of a GET body never comes.
    async fn flush(&mut self) -> io::Result<()> {
        self.wr.flush().await?;
        self.wr.get_mut().flush().await
    }

    /// The reply, then a close.
    async fn fail(&mut self, code: &str) -> Close {
        if self
            .wr
            .write(format!("ERR {code}\n").as_bytes())
            .await
            .is_ok()
        {
            let _ = self.flush().await;
        }
        Close
    }

    /// A reply after which the connection stays open.
    async fn reply_err(&mut self, code: &str) -> Result<(), Close> {
        match code {
            "busy" => self.ctx.busy.fetch_add(1, Ordering::Relaxed),
            "denied" => self.ctx.denied.fetch_add(1, Ordering::Relaxed),
            _ => 0,
        };
        self.wr.write(format!("ERR {code}\n").as_bytes()).await?;
        Ok(())
    }

    /// §Framing: a line over 65 535 bytes is `ERR badreq` and a close; EOF and I/O errors
    /// close silently.
    async fn line_or_badreq(&mut self, read: Result<Vec<u8>, LineError>) -> Result<Vec<u8>, Close> {
        match read {
            Ok(line) => Ok(line),
            Err(LineError::TooLong) => Err(self.fail("badreq").await),
            Err(_) => Err(Close),
        }
    }

    /// §Connection opening, steps 1 and 2: HELLO, then the certificate identity, if any.
    async fn open(&mut self, cert_ident: Option<Identity>) -> Result<(), Close> {
        let read = self.read_unauthenticated().await?;
        let line = self.line_or_badreq(read).await?;
        match proto::parse(&line) {
            Some(Req::Hello(Num::Ok(n))) if (proto::VERSION..=MAX_HELLO).contains(&n) => {
                // ADOPTED (2026-12-31, §Connection opening): min(maxver, 2)
                self.ver = n.min(self.ctx.max_version.load(Ordering::SeqCst));
                self.wr
                    .write(format!("OK {}\n", self.ver).as_bytes())
                    .await?;
                self.flush().await?;
            }
            Some(Req::Hello(Num::Ok(0))) => return Err(self.fail("version").await),
            _ => return Err(self.fail("hello").await),
        }
        if let Some(i) = cert_ident {
            self.authenticate(i).await?;
            self.flush().await?;
        }
        Ok(())
    }

    /// Make `i` the connection's identity, unless it is at its connection cap (step 6).
    async fn authenticate(&mut self, i: Identity) -> Result<(), Close> {
        self.slot = None;
        let admitted = {
            let mut m = self
                .ctx
                .per_identity
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let n = m.entry(i.name.clone()).or_insert(0);
            if i.max_connections > 0 && *n >= i.max_connections {
                false
            } else {
                *n += 1;
                true
            }
        };
        if !admitted {
            self.ctx.busy.fetch_add(1, Ordering::Relaxed);
            return Err(self.fail("busy").await);
        }
        self.slot = Some(IdentSlot {
            ctx: Arc::clone(&self.ctx),
            name: i.name.clone(),
        });
        self.generation = self.ctx.generation.load(Ordering::SeqCst);
        self.state = Some(self.ctx.state(&i.name));
        self.ident = Some(i);
        Ok(())
    }

    /// A request line before authentication: within the handshake deadline, and cut by the
    /// drain (§Drain step 3).
    async fn read_unauthenticated(&mut self) -> Result<Result<Vec<u8>, LineError>, Close> {
        if *self.drain.borrow() {
            return Err(Close);
        }
        let Conn {
            rd,
            drain,
            deadline,
            ..
        } = self;
        tokio::select! {
            r = timeout_at(*deadline, rd.read_line()) => {
                Ok(r.map_err(|_| Close)?.map(<[u8]>::to_vec))
            }
            () = drained(drain) => Err(Close),
        }
    }

    /// The next request line of an authenticated connection. During the drain, a line already
    /// complete in the buffer is still served; where the connection would wait, it closes
    /// (§Drain step 3).
    async fn read_authenticated(&mut self) -> Result<Result<Vec<u8>, LineError>, Close> {
        let limits = self.ctx.limits();
        self.rto.set(if self.rd.buffered() == 0 {
            limits.idle_timeout
        } else {
            limits.io_timeout
        });
        if *self.drain.borrow() {
            if self.rd.peek_lines(1).next().is_none() {
                return Err(Close);
            }
            return Ok(self.rd.read_line().await.map(<[u8]>::to_vec));
        }
        let Conn { rd, drain, .. } = self;
        tokio::select! {
            r = rd.read_line() => Ok(r.map(<[u8]>::to_vec)),
            () = drained(drain) => {
                if rd.peek_lines(1).next().is_none() {
                    return Err(Close);
                }
                Ok(rd.read_line().await.map(<[u8]>::to_vec))
            }
        }
    }

    /// One request: read, dispatch, reply. ADOPTED (2026-12-31, §Framing): replies are flushed
    /// only before the connection would wait for the next line, as on the Unix socket.
    async fn request(&mut self, second: bool) -> Result<(), Close> {
        if !self.rd.has_line() {
            self.flush().await?;
        }
        let read = if self.ident.is_none() {
            self.read_unauthenticated().await?
        } else {
            self.read_authenticated().await?
        };
        let line = self.line_or_badreq(read).await?;
        self.rto.set(self.ctx.limits().io_timeout);
        let Some(req) = proto::parse(&line) else {
            return Err(self.fail("badreq").await);
        };
        if let Req::Auth(token) = req {
            if !second {
                return Err(self.fail("badreq").await);
            }
            let found = tls::token_identity(&self.ctx.identities(), token).cloned();
            let Some(i) = found else {
                self.ctx.denied.fetch_add(1, Ordering::Relaxed);
                self.ctx
                    .log
                    .log(format!("auth {}: denied", self.peer).as_bytes());
                return Err(self.fail("denied").await);
            };
            let name = i.name.clone();
            self.authenticate(i).await?;
            self.wr.write(format!("OK {name}\n").as_bytes()).await?;
            self.wr.mark();
            return Ok(());
        }
        if self.ident.is_none() {
            return Err(self.fail("auth").await);
        }
        self.refresh().await?;
        let verb = match req {
            Req::Get(_) => Some(Verb::Get),
            Req::Has(_) => Some(Verb::Has),
            Req::Put(..) => Some(Verb::Put),
            _ => None,
        };
        if let Some(v) = verb {
            if let Some(st) = &self.state {
                st.requests[v as usize].fetch_add(1, Ordering::Relaxed);
            }
            if !self.throttle(&req).await? {
                self.wr.mark();
                return Ok(());
            }
        }
        self.io_bytes = 0;
        let res = self.dispatch(req).await;
        // §Rate limits: value bytes are charged once the request is done
        if let (Some(v), Some(st), Some(i)) = (verb, &self.state, &self.ident) {
            let n = std::mem::take(&mut self.io_bytes);
            match v {
                Verb::Get => st.sent.fetch_add(n, Ordering::Relaxed),
                Verb::Put => st.received.fetch_add(n, Ordering::Relaxed),
                Verb::Has => 0,
            };
            st.charge(i.requests_per_second, i.bytes_per_second, n);
        }
        res?;
        self.wr.mark();
        Ok(())
    }

    /// `rd.read(p)` for a body, flushing the replies first if it would read from the socket.
    async fn read_body_bytes(&mut self, p: &mut [u8]) -> Result<usize, Close> {
        if self.rd.buffered() == 0 {
            self.flush().await?;
        }
        Ok(self.rd.read(p).await?)
    }

    /// §Rate limits: wait for the identity's buckets, or reply `ERR busy` (after reading and
    /// discarding a PUT body) and return `false`. A PUT whose size is not acceptable is left to
    /// [`Conn::put`], which closes the connection, since its body cannot be skipped.
    async fn throttle(&mut self, req: &Req<'_>) -> Result<bool, Close> {
        let (Some(st), Some(i)) = (self.state.clone(), self.ident.as_ref()) else {
            return Ok(true);
        };
        let (rps, bps) = (i.requests_per_second, i.bytes_per_second);
        let max = self.ctx.limits().throttle_max;
        match st.admit(rps, bps, max) {
            Some(wait) if wait.is_zero() => Ok(true),
            Some(wait) => {
                // §Framing (adopted 2026-12-31): nothing waits in the buffer behind the sleep
                self.flush().await?;
                tokio::time::sleep(wait).await;
                let ns = i64::try_from(wait.as_nanos()).unwrap_or(i64::MAX);
                st.throttled_ns.fetch_add(ns, Ordering::Relaxed);
                Ok(true)
            }
            None => {
                if let Req::Put(_, size) = req {
                    match size {
                        Num::Ok(n) if *n <= MAX_VALUE as u64 => {
                            let n = *n as i64;
                            self.discard(n).await?;
                            st.received.fetch_add(n, Ordering::Relaxed);
                            self.io_bytes = 0;
                        }
                        _ => return Ok(true),
                    }
                }
                st.rate_busy.fetch_add(1, Ordering::Relaxed);
                self.reply_err("busy").await?;
                Ok(false)
            }
        }
    }

    /// §Reload: after a reload, look the identity up again by name (Q-REMOTE-3).
    async fn refresh(&mut self) -> Result<(), Close> {
        let g = self.ctx.generation.load(Ordering::SeqCst);
        if g == self.generation {
            return Ok(());
        }
        let name = self
            .ident
            .as_ref()
            .map(|i| i.name.clone())
            .unwrap_or_default();
        let fresh = self
            .ctx
            .identities()
            .iter()
            .find(|i| i.name == name)
            .cloned();
        match fresh {
            Some(i) => {
                self.ident = Some(i);
                self.generation = g;
                Ok(())
            }
            None => Err(self.fail("auth").await),
        }
    }

    fn read_list(&self) -> Vec<String> {
        self.ident
            .as_ref()
            .map(|i| i.read.clone())
            .unwrap_or_default()
    }

    async fn dispatch(&mut self, req: Req<'_>) -> Result<(), Close> {
        match req {
            Req::Hello(_) | Req::Auth(_) => return Err(self.fail("badreq").await),
            Req::Ping => self.wr.write(b"OK\n").await?,
            Req::Stats => {
                let line = self.ctx.stats_line();
                self.wr.write(&line).await?;
            }
            Req::Get(key) => {
                let read = self.read_list();
                if read.is_empty() {
                    return self.reply_err("denied").await;
                }
                self.get(read, key).await?;
            }
            Req::Has(key) => {
                let read = self.read_list();
                if read.is_empty() {
                    return self.reply_err("denied").await;
                }
                // Q-REMOTE-1: the same recency side effect as a GET hit
                let (c, k) = (Arc::clone(&self.ctx), key.to_vec());
                let found = blocking(move || c.store.get(&read, &k).is_some())
                    .await
                    .ok_or(Close)?;
                self.wr.write(if found { b"1\n" } else { b"0\n" }).await?;
            }
            Req::Put(key, size) => self.put(key, size).await?,
            Req::Purge(..) | Req::Cutoff(_) => self.purge(req).await?,
        }
        Ok(())
    }

    /// §Purges: admin only; the rule is checked, written, applied, then `OK <n>`.
    async fn purge(&mut self, req: Req<'_>) -> Result<(), Close> {
        if !self.ident.as_ref().is_some_and(|i| i.admin) {
            return self.reply_err("denied").await;
        }
        let now = self.ctx.store.now();
        let text = |b: &[u8]| std::str::from_utf8(b).ok().map(str::to_owned);
        let what = match req {
            Req::Purge(b"NS", ns) => text(ns)
                .filter(|n| crate::config::good_namespace(n))
                .map(|n| (Purge::Ns(n), now)),
            Req::Purge(b"WRITER", w) => text(w)
                .filter(|n| crate::config::good_name(n))
                .map(|n| (Purge::Writer(n), now)),
            Req::Cutoff(Num::Ok(t)) => i64::try_from(t)
                .ok()
                .filter(|t| *t <= now)
                .map(|t| (Purge::Cutoff, t)),
            _ => None,
        };
        let Some((what, time)) = what else {
            return Err(self.fail("badreq").await);
        };
        let rule = Rule { time, what };
        let c = Arc::clone(&self.ctx);
        let res = blocking(move || c.store.purge(&rule))
            .await
            .unwrap_or_else(|| Err(GoErr::msg("purge panicked")));
        match res {
            Ok(n) => self.wr.write(format!("OK {n}\n").as_bytes()).await?,
            Err(e) => {
                let mut msg = b"purge: ".to_vec();
                msg.extend_from_slice(&e.text());
                self.ctx.log.log(&msg);
                self.reply_err("internal").await?;
            }
        }
        Ok(())
    }

    /// GET: the first namespace in `read` that has the key; the body is copied past the buffer,
    /// and a short copy closes after a partial body (as Q-PROTO-8).
    async fn get(&mut self, read: Vec<String>, key: &[u8]) -> Result<(), Close> {
        let ctx = Arc::clone(&self.ctx);
        ctx.gets.fetch_add(1, Ordering::Relaxed);
        if self.ver >= 2 {
            return self.get_raw(read, key).await;
        }
        let (c, k) = (Arc::clone(&ctx), key.to_vec());
        // §Bodies: the whole framed value is built before the header, so a bad record found
        // while reading is a miss (ecd-store.md §Integrity); any other failure closes
        let found = blocking(move || {
            let Some((shard, v)) = c.store.find(&read, &k) else {
                return Ok(None);
            };
            match framing::frame_value(v, || shard.create_spool()) {
                Ok(f) => Ok(Some(f)),
                Err(e) if is_crc_error(&e) => Ok(None),
                Err(_) => Err(Close),
            }
        })
        .await
        .ok_or(Close)??;
        let Some(framed) = found else {
            self.wr.write(b"MISS\n").await?;
            return Ok(());
        };
        ctx.hits.fetch_add(1, Ordering::Relaxed);
        if let Some(st) = &self.state {
            st.hits.fetch_add(1, Ordering::Relaxed);
        }
        let len = framed.len();
        // ADOPTED (2026-12-31, ecd-protocol.md §GET, A3): the header leaves with the first chunk
        self.wr.write(&crate::server::ok_len(len)).await?;
        send_framed_after(&mut self.wr, Arc::new(framed)).await?;
        self.io_bytes += len as i64;
        Ok(())
    }

    /// GET at version 2 (§Bodies, adopted 2026-12-31): the lookup and the first chunk, checked,
    /// before the header (a bad record there is a miss); the header leaves with that chunk, the
    /// rest follows chunk by chunk, and a bad record after the header closes before the failing
    /// chunk (as Q-PROTO-8).
    async fn get_raw(&mut self, read: Vec<String>, key: &[u8]) -> Result<(), Close> {
        let (c, k) = (Arc::clone(&self.ctx), key.to_vec());
        let buf = std::mem::take(&mut self.chunk);
        let (found, buf) = blocking(move || {
            let mut buf = buf;
            let Some((_, mut v)) = c.store.find(&read, &k) else {
                return (None, buf);
            };
            let (n, res) = read_chunk(&mut v, &mut buf);
            if res.as_ref().is_err_and(is_crc_error) {
                return (None, buf);
            }
            (Some((v, n, res)), buf)
        })
        .await
        .ok_or(Close)?;
        self.chunk = buf;
        let Some((mut val, mut n, mut res)) = found else {
            self.wr.write(b"MISS\n").await?;
            return Ok(());
        };
        self.ctx.hits.fetch_add(1, Ordering::Relaxed);
        if let Some(st) = &self.state {
            st.hits.fetch_add(1, Ordering::Relaxed);
        }
        self.wr.write(&ok_len(val.len())).await?;
        let mut first = true;
        loop {
            // ecd-store.md §Integrity: the chunk that failed the check is not sent
            if res.as_ref().is_err_and(is_crc_error) {
                return Err(Close);
            }
            if first {
                self.wr.write_through(&self.chunk[..n]).await?;
                first = false;
            } else {
                self.wr.get_mut().write_all(&self.chunk[..n]).await?;
            }
            self.io_bytes += n as i64;
            if res.is_err() || (n == 0 && val.remaining() > 0) {
                // a read error, or a pack shorter than its index: the client sees a short body
                return Err(Close);
            }
            if val.remaining() == 0 {
                return Ok(());
            }
            let mut buf = std::mem::take(&mut self.chunk);
            (val, buf, n, res) = blocking(move || {
                let (n, res) = read_chunk(&mut val, &mut buf);
                (val, buf, n, res)
            })
            .await
            .ok_or(Close)?;
            self.chunk = buf;
        }
    }

    /// PUT, checked in the order of the table in §Requests.
    async fn put(&mut self, key: &[u8], size: Num) -> Result<(), Close> {
        let size = match size {
            Num::Ok(n) if n <= MAX_VALUE as u64 => n as i64,
            Num::Ok(_) | Num::TooBig => return Err(self.fail("toolarge").await),
            Num::Bad => return Err(self.fail("badreq").await),
        };
        let Some(ns) = self.ident.as_ref().and_then(|i| i.write.clone()) else {
            self.discard(size).await?;
            return self.reply_err("denied").await;
        };
        let Some(stored) = stored_key(&ns, key) else {
            self.discard(size).await?;
            return self.reply_err("badkey").await;
        };
        let max = self.ctx.limits().max_put_memory;
        let mut reservation = None;
        if size < SPOOL_MIN {
            let held = self.ctx.put_mem.fetch_add(size, Ordering::SeqCst) + size;
            let r = MemReservation(Arc::clone(&self.ctx), size);
            if max > 0 && held > max {
                drop(r);
                self.discard(size).await?;
                return self.reply_err("busy").await;
            }
            reservation = Some(r);
        }
        let body = self.read_body(&stored, size).await?;
        // §Bodies: decode at version 1; a body that is not a framed value is `badvalue`, nothing
        // stored. ADOPTED (2026-12-31): at version 2 the body is the value
        let decoded = if self.ver >= 2 {
            Ok((size, body))
        } else {
            let (c, k) = (Arc::clone(&self.ctx), stored.clone());
            blocking(move || framing::decode_body(body, size, || c.store.shard(&k).create_spool()))
                .await
                .ok_or(Close)?
        };
        let (size, body) = match decoded {
            Ok(d) => d,
            Err(e) => {
                drop(reservation);
                let code = match e {
                    DecodeError::BadValue => "badvalue",
                    DecodeError::Io(_) => "internal",
                };
                let mut msg = b"put ".to_vec();
                msg.extend_from_slice(&stored);
                msg.extend_from_slice(b": ");
                msg.extend_from_slice(&e.into_goerr().text());
                self.ctx.log.log(&msg);
                return self.reply_err(code).await;
            }
        };
        let (c, k) = (Arc::clone(&self.ctx), stored.clone());
        // Q-REMOTE-2: a second PUT of the key in this namespace replaces the first
        let writer = self
            .ident
            .as_ref()
            .map(|i| i.name.clone())
            .unwrap_or_default();
        let res = blocking(move || c.store.put(&k, size, body, &writer))
            .await
            .unwrap_or_else(|| Err(GoErr::msg("put panicked")));
        drop(reservation);
        match res {
            Ok(()) => {
                self.ctx.puts.fetch_add(1, Ordering::Relaxed);
                self.wr.write(b"OK\n").await?;
            }
            Err(e) => {
                let mut msg = b"put ".to_vec();
                msg.extend_from_slice(&stored);
                msg.extend_from_slice(b": ");
                msg.extend_from_slice(&e.text());
                self.ctx.log.log(&msg);
                self.reply_err("internal").await?;
            }
        }
        Ok(())
    }

    /// Read and drop a body the server will not store.
    async fn discard(&mut self, size: i64) -> Result<(), Close> {
        let mut left = usize::try_from(size).unwrap_or(0);
        let mut scratch = vec![0u8; CHUNK.min(left)];
        while left > 0 {
            let want = scratch.len().min(left);
            let n = self.read_body_bytes(&mut scratch[..want]).await?;
            left -= n;
            self.io_bytes += n as i64;
        }
        Ok(())
    }

    /// The body: in memory below `SPOOL_MIN`, else in an unlinked spool file in the shard's
    /// hot tier. A body that ends early closes the connection.
    async fn read_body(&mut self, stored: &[u8], size: i64) -> Result<Body, Close> {
        let len = usize::try_from(size).unwrap_or(0);
        if size < SPOOL_MIN {
            let mut buf = vec![0u8; len];
            let mut done = 0;
            while done < len {
                let n = self.read_body_bytes(&mut buf[done..]).await?;
                done += n;
                self.io_bytes += n as i64;
            }
            return Ok(Body::Mem(buf));
        }
        let (c, k) = (Arc::clone(&self.ctx), stored.to_vec());
        let (mut file, name) = match blocking(move || c.store.shard(&k).create_spool()).await {
            Some(Ok(f)) => f,
            Some(Err(e)) => {
                let mut msg = b"put ".to_vec();
                msg.extend_from_slice(stored);
                msg.extend_from_slice(b": ");
                msg.extend_from_slice(&e.text());
                self.ctx.log.log(&msg);
                self.discard(size).await?;
                self.reply_err("internal").await?;
                self.flush().await?;
                // the reply is sent; the caller must not reply again
                return Err(Close);
            }
            None => return Err(Close),
        };
        let mut left = len;
        let mut chunk = vec![0u8; CHUNK.min(left)];
        while left > 0 {
            let want = chunk.len().min(left);
            let n = self.read_body_bytes(&mut chunk[..want]).await?;
            let res;
            (file, chunk, res) = blocking(move || {
                let res = std::io::Write::write_all(&mut file, &chunk[..n]);
                (file, chunk, res)
            })
            .await
            .ok_or(Close)?;
            res?;
            left -= n;
            self.io_bytes += n as i64;
        }
        Ok(Body::Spool { file, name })
    }
}
