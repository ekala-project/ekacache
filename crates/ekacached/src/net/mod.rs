//! Network listeners: TCP + TLS, the network protocol, identities and namespaces, limits
//! (`behaviors/ecd-remote.md` §Network protocol, §Connection opening, §Requests, §Error codes,
//! §Limits and timeouts, §STATS, §Reload, §Accept errors; `implementation/14-ecd-remote.md`).
//!
//! One task per connection, as on the Unix socket, with the same buffers ([`LineReader`],
//! [`GoBufWriter`]) over a TLS stream. Under TLS sits [`timed::Timed`], so every read and write
//! has a no-progress timeout: the handshake deadline until the connection is authenticated, then
//! the idle timeout while waiting for a request and the I/O timeout inside one. Errors the
//! stream survives get `ERR <code>` and the connection stays open; the others get `ERR <code>`
//! and a close. Timeouts close silently.

pub mod proto;
pub mod timed;
pub mod tls;

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use rustls::ServerConfig;
use tokio::io::{AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::time::{Instant, timeout_at};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

use crate::backoff::{self, Backoff};
use crate::central::{CentralStore, Purge, Rule, stored_key};
use crate::config::{Identity, Limits};
use crate::goerr::GoErr;
use crate::log::Logger;
use crate::server::bufio::{GoBufWriter, LineError, LineReader};
use crate::server::{CHUNK, blocking, read_chunk};
use crate::store::{Body, MAX_VALUE, SPOOL_MIN, is_crc_error};
use proto::{Num, Req};
use timed::{ReadTimeout, Timed};

const MAX_HELLO: u64 = (1 << 31) - 1;

/// Everything the network connections share.
pub struct NetCtx {
    pub store: CentralStore,
    pub log: Logger,
    pub limits: Limits,
    identities: RwLock<Arc<Vec<Identity>>>,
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
}

impl NetCtx {
    pub fn new(
        store: CentralStore,
        identities: Vec<Identity>,
        limits: Limits,
        log: Logger,
    ) -> NetCtx {
        NetCtx {
            store,
            log,
            limits,
            identities: RwLock::new(Arc::new(identities)),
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

/// Accept until `stop` is notified. Over `max_connections`, a connection is closed at once,
/// before TLS (Q-REMOTE-5). Accept errors are logged and retried (adopted Q-DAEMON-5).
pub async fn accept_loop(
    listener: &TcpListener,
    tls: Arc<ServerConfig>,
    ctx: &Arc<NetCtx>,
    stop: &Notify,
) {
    let acceptor = TlsAcceptor::from(tls);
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
                if ctx.conns.load(Ordering::SeqCst) >= ctx.limits.max_connections as usize {
                    ctx.refused.fetch_add(1, Ordering::Relaxed);
                    drop(tcp);
                    continue;
                }
                ctx.conns.fetch_add(1, Ordering::SeqCst);
                let count = ConnCount(Arc::clone(ctx));
                tokio::spawn(serve_conn(tcp, peer, acceptor.clone(), count));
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
fn accept_error(listener: &TcpListener, e: &io::Error) -> GoErr {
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
    let limits = ctx.limits;
    let _ = tcp.set_nodelay(true);
    let deadline = Instant::now() + limits.handshake_timeout;
    let rto = ReadTimeout::new(limits.handshake_timeout);
    let timed = Timed::new(tcp, rto.clone(), limits.io_timeout);
    let Ok(Ok(stream)) = timeout_at(deadline, acceptor.accept(timed)).await else {
        ctx.tls_errors.fetch_add(1, Ordering::Relaxed);
        return;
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
    };
    let Close = conn.run(cert_ident).await;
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

    /// The reply, then a close.
    async fn fail(&mut self, code: &str) -> Close {
        if self
            .wr
            .write(format!("ERR {code}\n").as_bytes())
            .await
            .is_ok()
        {
            let _ = self.wr.flush().await;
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
        let read = timeout_at(self.deadline, self.rd.read_line())
            .await
            .map_err(|_| Close)?
            .map(<[u8]>::to_vec);
        let line = self.line_or_badreq(read).await?;
        match proto::parse(&line) {
            Some(Req::Hello(Num::Ok(n))) if (proto::VERSION..=MAX_HELLO).contains(&n) => {
                self.wr.write(b"OK 1\n").await?;
                self.wr.flush().await?;
            }
            Some(Req::Hello(Num::Ok(0))) => return Err(self.fail("version").await),
            _ => return Err(self.fail("hello").await),
        }
        if let Some(i) = cert_ident {
            self.authenticate(i).await?;
            self.wr.flush().await?;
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
        self.ident = Some(i);
        Ok(())
    }

    /// One request: read, dispatch, reply, flush.
    async fn request(&mut self, second: bool) -> Result<(), Close> {
        let read = if self.ident.is_none() {
            timeout_at(self.deadline, self.rd.read_line())
                .await
                .map_err(|_| Close)?
                .map(<[u8]>::to_vec)
        } else {
            let limits = self.ctx.limits;
            self.rto.set(if self.rd.buffered() == 0 {
                limits.idle_timeout
            } else {
                limits.io_timeout
            });
            self.rd.read_line().await.map(<[u8]>::to_vec)
        };
        let line = self.line_or_badreq(read).await?;
        self.rto.set(self.ctx.limits.io_timeout);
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
            self.wr.flush().await?;
            return Ok(());
        }
        if self.ident.is_none() {
            return Err(self.fail("auth").await);
        }
        self.refresh().await?;
        self.dispatch(req).await?;
        self.wr.flush().await?;
        Ok(())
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
        let (c, k) = (Arc::clone(&ctx), key.to_vec());
        let found = blocking(move || {
            c.store.get(&read, &k).and_then(|mut v| {
                let mut buf = Vec::new();
                let res = read_chunk(&mut v, &mut buf);
                // ecd-store.md §Integrity: a bad record found before the header is a miss
                if res.as_ref().is_err_and(is_crc_error) {
                    return None;
                }
                Some((v, buf, res))
            })
        })
        .await
        .ok_or(Close)?;
        let Some((mut val, mut buf, mut res)) = found else {
            self.wr.write(b"MISS\n").await?;
            return Ok(());
        };
        ctx.hits.fetch_add(1, Ordering::Relaxed);
        self.wr
            .write(format!("OK {}\n", val.len()).as_bytes())
            .await?;
        self.wr.flush().await?;
        let sock = self.wr.get_mut();
        loop {
            // the chunk that failed the check is not sent
            if res.as_ref().is_err_and(is_crc_error) {
                return Err(Close);
            }
            sock.write_all(&buf).await?;
            if res.is_err() || (buf.is_empty() && val.remaining() > 0) {
                return Err(Close);
            }
            if val.remaining() == 0 {
                return Ok(());
            }
            (val, buf, res) = blocking(move || {
                let res = read_chunk(&mut val, &mut buf);
                (val, buf, res)
            })
            .await
            .ok_or(Close)?;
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
        let max = self.ctx.limits.max_put_memory;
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
            left -= self.rd.read(&mut scratch[..want]).await?;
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
                done += self.rd.read(&mut buf[done..]).await?;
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
                self.wr.flush().await?;
                // the reply is sent; the caller must not reply again
                return Err(Close);
            }
            None => return Err(Close),
        };
        let mut left = len;
        let mut chunk = vec![0u8; CHUNK.min(left)];
        while left > 0 {
            let want = chunk.len().min(left);
            let n = self.rd.read(&mut chunk[..want]).await?;
            let res;
            (file, chunk, res) = blocking(move || {
                let res = std::io::Write::write_all(&mut file, &chunk[..n]);
                (file, chunk, res)
            })
            .await
            .ok_or(Close)?;
            res?;
            left -= n;
        }
        Ok(Body::Spool { file, name })
    }
}
