//! The local role's link to central servers (`behaviors/ecd-remote.md` §Upstream, R3a, adopted
//! 2026-11-30, and §Read-ahead, R3b, adopted 2026-12-01): rendezvous hashing over the servers,
//! a TLS client pool per server, read-through with backfill and coalescing, HAS forwarding,
//! read-ahead batches pipelined per server, the write-behind queue and its uploader, and a
//! breaker per server.
//!
//! Network bodies are framed values (§Bodies, B2): fills are decoded before the local PUT
//! (§Local GET step 3) and uploads are framed at level 1 before their header (§Write-behind),
//! with [`crate::framing`]. Adopted 2026-12-31 (§Bodies, version 2): connections send
//! `HELLO 2` and keep the version the server answers; at version 2 fills are stored as they
//! come and uploads are the value read and checked before a connection is taken.
//!
//! Every upstream problem becomes a local miss or a dropped upload. Nothing here can fail a
//! request on the Unix socket.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use rustls::ClientConfig;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, IpAddr as PkiIp, PrivateKeyDer, ServerName};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::{Notify, Semaphore, watch};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use crate::backoff::go_duration;
use crate::config::UpstreamCfg;
use crate::framing::Framed;
use crate::log::Logger;
use crate::net::timed::{ReadTimeout, Timed};
use crate::net::tls::ALPN;
use crate::server::{CHUNK, Ctx, blocking};
use crate::store::{Body, MAX_VALUE, SPOOL_MIN, validate_put};

/// The first breaker period, doubled at each reopening up to [`BREAKER_MAX`].
const BREAKER_FIRST: Duration = Duration::from_secs(1);
const BREAKER_MAX: Duration = Duration::from_secs(60);
/// Longest reply line accepted from a server (`OK <name>` with a 64-byte name fits easily).
const MAX_REPLY: usize = 256;

type Stream = BufReader<TlsStream<Timed<TcpStream>>>;

/// One open, authenticated connection to a server.
struct Conn {
    s: Stream,
    /// the version the server answered HELLO with: 2 has raw bodies
    ver: u32,
}

/// Why an upstream step failed: the text goes into the breaker's log line.
#[derive(Debug)]
struct Fail(String);

impl From<io::Error> for Fail {
    fn from(e: io::Error) -> Fail {
        Fail(e.to_string())
    }
}

impl Conn {
    async fn send(&mut self, b: &[u8]) -> Result<(), Fail> {
        self.s.get_mut().write_all(b).await?;
        self.s.get_mut().flush().await?;
        Ok(())
    }

    /// One reply line, without its `\n`.
    async fn line(&mut self) -> Result<Vec<u8>, Fail> {
        let mut out = Vec::new();
        loop {
            let buf = self.s.fill_buf().await?;
            if buf.is_empty() {
                return Err(Fail("connection closed".into()));
            }
            if let Some(i) = buf.iter().position(|&b| b == b'\n') {
                out.extend_from_slice(&buf[..i]);
                self.s.consume(i + 1);
                break;
            }
            let n = buf.len();
            out.extend_from_slice(buf);
            self.s.consume(n);
            if out.len() > MAX_REPLY {
                return Err(Fail("reply line too long".into()));
            }
        }
        if out.len() > MAX_REPLY {
            return Err(Fail("reply line too long".into()));
        }
        Ok(out)
    }
}

/// `"OK <n>"` with n a protocol number.
/// §Breaker: an `ERR` that leaves the connection usable and is not a failure. `denied` is
/// one too, but write-behind handles it first. `badvalue` (B2, §Write-behind) is treated like
/// `internal`.
fn is_soft_err(line: &[u8]) -> bool {
    matches!(
        line,
        b"ERR busy" | b"ERR denied" | b"ERR badkey" | b"ERR internal" | b"ERR badvalue"
    )
}

/// One server's index and its keys, in request order, each with what it carries.
type Group<T> = (usize, Vec<(Vec<u8>, T)>);

/// `<verb><key>\n` for every key: one pipelined batch (§Read-ahead step 4).
fn requests<T>(verb: &[u8], keys: &[(Vec<u8>, T)]) -> Vec<u8> {
    let mut req = Vec::new();
    for (k, _) in keys {
        req.extend_from_slice(verb);
        req.extend_from_slice(k);
        req.push(b'\n');
    }
    req
}

/// The in-flight entry of a key being fetched (§Local GET step 2). Dropping it removes the
/// entry and wakes the waiters, also when the fetch is abandoned half-way, so a key is never
/// stuck behind a sender that no longer exists.
struct Leader {
    up: Arc<Upstream>,
    key: Vec<u8>,
    _tx: watch::Sender<()>,
}

impl Drop for Leader {
    fn drop(&mut self) {
        lock(&self.up.inflight).remove(&self.key);
    }
}

fn ok_len(line: &[u8]) -> Option<u64> {
    let digits = line.strip_prefix(b"OK ")?;
    if digits.is_empty() || (digits.len() > 1 && digits[0] == b'0') || digits.len() > 19 {
        return None;
    }
    if !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(digits).ok()?.parse().ok()
}

fn reply_text(line: &[u8]) -> String {
    let shown = &line[..line.len().min(64)];
    format!("unexpected reply {:?}", String::from_utf8_lossy(shown))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Closed,
    Open { until: Instant },
    Probing,
}

/// §Breaker.
#[derive(Debug)]
struct Breaker {
    state: State,
    fails: u32,
    next: Duration,
}

impl Breaker {
    fn new() -> Breaker {
        Breaker {
            state: State::Closed,
            fails: 0,
            next: BREAKER_FIRST,
        }
    }

    /// May a request go to the server now? An expired open breaker lets one probe through.
    fn admit(&mut self, now: Instant) -> bool {
        match self.state {
            State::Closed => true,
            State::Open { until } if now >= until => {
                self.state = State::Probing;
                true
            }
            State::Open { .. } | State::Probing => false,
        }
    }

    /// A request got an answer. `true`: a probe closed the breaker (log `back`).
    fn success(&mut self) -> bool {
        self.fails = 0;
        if self.state == State::Probing {
            self.state = State::Closed;
            self.next = BREAKER_FIRST;
            return true;
        }
        false
    }

    /// A request failed. `Some(d)`: the breaker opened for `d` (log it).
    fn failure(&mut self, threshold: u32, now: Instant) -> Option<Duration> {
        let open = match self.state {
            State::Probing => true,
            State::Closed => {
                self.fails = self.fails.saturating_add(1);
                self.fails >= threshold
            }
            State::Open { .. } => false,
        };
        if !open {
            return None;
        }
        let d = self.next;
        self.state = State::Open { until: now + d };
        self.next = (d * 2).min(BREAKER_MAX);
        self.fails = 0;
        Some(d)
    }

    fn is_open(&self) -> bool {
        self.state != State::Closed
    }
}

struct Server {
    /// the configured spelling: hashed for rendezvous, printed in logs
    label: String,
    addr: SocketAddr,
    name: ServerName<'static>,
    idle: Mutex<Vec<Conn>>,
    permits: Arc<Semaphore>,
    upload: tokio::sync::Mutex<Option<Conn>>,
    breaker: Mutex<Breaker>,
    uploads_denied: AtomicBool,
}

/// The upstream counters and gauges of §Upstream §STATS.
#[derive(Debug, Clone, Copy, Default)]
pub struct UpFigures {
    pub gets: i64,
    pub hits: i64,
    pub fails: i64,
    pub queued: i64,
    pub puts: i64,
    pub dropped: i64,
    pub open: i64,
}

/// The write-behind queue: keys in order, each at most once.
#[derive(Default)]
struct Queue {
    keys: VecDeque<Vec<u8>>,
    set: HashSet<Vec<u8>>,
}

/// The upstream link. Shared by every Unix connection; see the module doc.
pub struct Upstream {
    servers: Vec<Server>,
    tls: TlsConnector,
    token: Option<Vec<u8>>,
    upload: bool,
    queue_entries: usize,
    deadline: Duration,
    breaker_failures: u32,
    log: Logger,
    inflight: Mutex<HashMap<Vec<u8>, watch::Receiver<()>>>,
    queue: Mutex<Queue>,
    queued: Notify,
    /// keys popped from the queue and not yet done (§Drain)
    uploading: AtomicI64,
    gets: AtomicI64,
    hits: AtomicI64,
    fails: AtomicI64,
    puts: AtomicI64,
    dropped: AtomicI64,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `upstream tls <field> <file>: <error>` for a PEM file of certificates.
fn pem_certs(field: &str, file: &str) -> Result<Vec<CertificateDer<'static>>, String> {
    let fail = |e: &dyn std::fmt::Display| format!("upstream tls {field} {file}: {e}");
    let certs = CertificateDer::pem_file_iter(Path::new(file))
        .map_err(|e| fail(&e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| fail(&e))?;
    if certs.is_empty() {
        return Err(fail(&"no certificates"));
    }
    Ok(certs)
}

/// The token in `token_file`: one trailing `\n` or `\r\n` removed; not empty, no space or `\n`.
fn read_token(file: &str) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    let fail = |e: &crate::goerr::GoErr| {
        format!(
            "upstream token_file {file}: {}",
            String::from_utf8_lossy(&e.text())
        )
    };
    let mut t = Vec::new();
    crate::gofs::open(file.as_bytes())
        .and_then(|mut f| {
            f.read_to_end(&mut t)
                .map_err(|e| crate::goerr::GoErr::path("read", file.as_bytes(), &e))
        })
        .map_err(|e| fail(&e))?;
    if t.last() == Some(&b'\n') {
        t.pop();
        if t.last() == Some(&b'\r') {
            t.pop();
        }
    }
    if t.is_empty() || t.iter().any(|&b| b == b' ' || b == b'\n') {
        return Err(format!("upstream token_file {file}: bad token"));
    }
    Ok(t)
}

impl Upstream {
    /// Read the TLS files and the token. The error is a config message (exit 2 at startup).
    pub fn new(cfg: &UpstreamCfg, log: Logger) -> Result<Upstream, String> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut roots = rustls::RootCertStore::empty();
        for c in pem_certs("ca", &cfg.ca)? {
            roots
                .add(c)
                .map_err(|e| format!("upstream tls ca {}: {e}", cfg.ca))?;
        }
        let builder = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| format!("upstream tls: {e}"))?
            .with_root_certificates(roots);
        let mut tls = match &cfg.cert {
            None => builder.with_no_client_auth(),
            Some((cert, key)) => {
                let chain = pem_certs("cert", cert)?;
                let key_der = PrivateKeyDer::from_pem_file(Path::new(key))
                    .map_err(|e| format!("upstream tls key {key}: {e}"))?;
                builder
                    .with_client_auth_cert(chain, key_der)
                    .map_err(|e| format!("upstream tls key {key}: {e}"))?
            }
        };
        tls.alpn_protocols = vec![ALPN.to_vec()];
        let token = cfg.token_file.as_deref().map(read_token).transpose()?;
        let servers = cfg
            .servers
            .iter()
            .map(|(label, addr)| {
                let name = match &cfg.server_name {
                    Some(n) => ServerName::try_from(n.clone())
                        .map_err(|_| format!("upstream tls server_name \"{n}\": not a DNS name"))?,
                    None => ServerName::IpAddress(PkiIp::from(addr.ip())),
                };
                Ok(Server {
                    label: label.clone(),
                    addr: *addr,
                    name,
                    idle: Mutex::new(Vec::new()),
                    permits: Arc::new(Semaphore::new(cfg.connections as usize)),
                    upload: tokio::sync::Mutex::new(None),
                    breaker: Mutex::new(Breaker::new()),
                    uploads_denied: AtomicBool::new(false),
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(Upstream {
            servers,
            tls: TlsConnector::from(Arc::new(tls)),
            token,
            upload: cfg.upload,
            queue_entries: cfg.queue_entries as usize,
            deadline: cfg.deadline,
            breaker_failures: cfg.breaker_failures,
            log,
            inflight: Mutex::new(HashMap::new()),
            queue: Mutex::new(Queue::default()),
            queued: Notify::new(),
            uploading: AtomicI64::new(0),
            gets: AtomicI64::new(0),
            hits: AtomicI64::new(0),
            fails: AtomicI64::new(0),
            puts: AtomicI64::new(0),
            dropped: AtomicI64::new(0),
        })
    }

    /// §Choosing a server: the highest `BLAKE3(address || 0x00 || key)`, first 8 bytes LE.
    pub fn server_for(&self, key: &[u8]) -> usize {
        let mut best = (0u64, 0usize);
        for (i, s) in self.servers.iter().enumerate() {
            let mut h = blake3::Hasher::new();
            h.update(s.label.as_bytes());
            h.update(&[0]);
            h.update(key);
            let d = h.finalize();
            let mut b = [0u8; 8];
            b.copy_from_slice(&d.as_bytes()[..8]);
            let score = u64::from_le_bytes(b);
            if i == 0 || score > best.0 {
                best = (score, i);
            }
        }
        best.1
    }

    /// The figures of §Upstream §STATS, each read separately.
    pub fn figures(&self) -> UpFigures {
        let queued = lock(&self.queue).keys.len() as i64;
        let open = self
            .servers
            .iter()
            .filter(|s| lock(&s.breaker).is_open())
            .count() as i64;
        UpFigures {
            gets: self.gets.load(Ordering::Relaxed),
            hits: self.hits.load(Ordering::Relaxed),
            fails: self.fails.load(Ordering::Relaxed),
            queued,
            puts: self.puts.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
            open,
        }
    }

    /// The STATS suffix of §Upstream §STATS, with its leading space and without the `\n`.
    pub fn stats_suffix(&self) -> String {
        let f = self.figures();
        format!(
            " up_gets={} up_hits={} up_fails={} up_queued={} up_puts={} up_dropped={} up_open={}",
            f.gets, f.hits, f.fails, f.queued, f.puts, f.dropped, f.open,
        )
    }

    /// Keys queued or being uploaded now (`ecd-remote.md` §Drain).
    pub fn pending(&self) -> i64 {
        let q = lock(&self.queue);
        q.keys.len() as i64 + self.uploading.load(Ordering::SeqCst)
    }

    fn admit(srv: &Server) -> bool {
        lock(&srv.breaker).admit(Instant::now())
    }

    fn succeeded(&self, srv: &Server) {
        if lock(&srv.breaker).success() {
            self.log
                .log(format!("upstream {}: back", srv.label).as_bytes());
        }
    }

    fn failed(&self, srv: &Server, why: &Fail) {
        self.fails.fetch_add(1, Ordering::Relaxed);
        let opened = lock(&srv.breaker).failure(self.breaker_failures, Instant::now());
        if let Some(d) = opened {
            self.log.log(
                format!(
                    "upstream {}: unreachable ({}); local only for {}",
                    srv.label,
                    why.0,
                    go_duration(d)
                )
                .as_bytes(),
            );
        }
    }

    /// TCP, TLS, `HELLO 1`, and `AUTH` with the token if there is one.
    async fn dial(&self, srv: &Server) -> Result<Conn, Fail> {
        let tcp = TcpStream::connect(srv.addr).await?;
        let _ = tcp.set_nodelay(true);
        let timed = Timed::new(tcp, ReadTimeout::new(self.deadline), self.deadline);
        let tls = self.tls.connect(srv.name.clone(), timed).await?;
        let mut c = Conn {
            s: BufReader::with_capacity(CHUNK, tls),
            ver: 1,
        };
        // ADOPTED (2026-12-31, §Connections): offer version 2, speak what the server answers
        let mut hello = b"HELLO 2\n".to_vec();
        if let Some(t) = &self.token {
            hello.extend_from_slice(b"AUTH ");
            hello.extend_from_slice(t);
            hello.push(b'\n');
        }
        c.send(&hello).await?;
        let l = c.line().await?;
        c.ver = match &l[..] {
            b"OK 1" => 1,
            b"OK 2" => 2,
            _ => return Err(Fail(format!("HELLO: {}", reply_text(&l)))),
        };
        if self.token.is_some() {
            let l = c.line().await?;
            if !l.starts_with(b"OK ") {
                return Err(Fail(format!("AUTH: {}", reply_text(&l))));
            }
        }
        Ok(c)
    }

    /// Send `req` and read the reply line on a pooled connection (a new one if none is idle),
    /// within the deadline. A reused connection that fails before the reply line is complete
    /// is replaced once (§Connections). The permit is held until the caller is done.
    async fn ask(
        &self,
        srv: &Server,
        req: &[u8],
    ) -> Result<(Conn, Vec<u8>, tokio::sync::OwnedSemaphorePermit), Fail> {
        let work = async {
            let permit = Arc::clone(&srv.permits)
                .acquire_owned()
                .await
                .map_err(|_| Fail("closed".into()))?;
            let reused = lock(&srv.idle).pop();
            if let Some(mut c) = reused {
                let res = async {
                    c.send(req).await?;
                    c.line().await
                }
                .await;
                if let Ok(line) = res {
                    return Ok((c, line, permit));
                }
            }
            let mut c = self.dial(srv).await?;
            c.send(req).await?;
            let line = c.line().await?;
            Ok((c, line, permit))
        };
        tokio::time::timeout(self.deadline, work)
            .await
            .map_err(|_| Fail("deadline".into()))?
    }

    fn give_back(srv: &Server, c: Conn) {
        lock(&srv.idle).push(c);
    }

    /// Register `key` as being fetched by this process (§Local GET step 2): the leader, or
    /// the running fetch's receiver to wait on.
    fn lead(self: &Arc<Self>, key: &[u8]) -> Result<Leader, watch::Receiver<()>> {
        let mut inflight = lock(&self.inflight);
        if let Some(rx) = inflight.get(key) {
            return Err(rx.clone());
        }
        let (tx, rx) = watch::channel(());
        inflight.insert(key.to_vec(), rx);
        Ok(Leader {
            up: Arc::clone(self),
            key: key.to_vec(),
            _tx: tx,
        })
    }

    /// §Local GET steps 1 to 4 with §Read-ahead, for a `trigger` key the local store missed
    /// and the `candidates` pipelined behind it. On return, the values upstream had are in
    /// the local store; the caller looks the trigger up again. Returns the candidates that
    /// were sent upstream, which their own GETs will not ask about again.
    pub async fn fill(
        up: &Arc<Self>,
        ctx: &Arc<Ctx>,
        trigger: &[u8],
        candidates: Vec<Vec<u8>>,
    ) -> Vec<Vec<u8>> {
        if validate_put(trigger, 0).is_err() {
            return Vec::new();
        }
        let first = match up.lead(trigger) {
            Ok(l) => l,
            Err(mut rx) => {
                // the leader drops its sender when it is done
                while rx.changed().await.is_ok() {}
                return Vec::new();
            }
        };
        let mut seen = HashSet::from([trigger.to_vec()]);
        let mut batch = vec![(trigger.to_vec(), Some(first))];
        for k in candidates {
            if validate_put(&k, 0).is_err() || !seen.insert(k.clone()) || ctx.store.contains(&k) {
                continue;
            }
            if let Ok(l) = up.lead(&k) {
                batch.push((k, Some(l)));
            }
        }
        let mut sent = Vec::new();
        let groups = up.group(batch, |k| sent.push(k.to_vec()), trigger);
        let mut tasks = Vec::new();
        for (srv, keys) in groups {
            let (u, c) = (Arc::clone(up), Arc::clone(ctx));
            tasks.push(tokio::spawn(async move {
                u.fetch_group(&c, srv, keys).await;
            }));
        }
        for t in tasks {
            let _ = t.await;
        }
        sent
    }

    /// §Read-ahead step 3: the keys by server in order, without the servers whose breaker
    /// is closed to them. `on_sent` sees every key other than `trigger` that will be sent.
    fn group<T>(
        &self,
        batch: Vec<(Vec<u8>, T)>,
        mut on_sent: impl FnMut(&[u8]),
        trigger: &[u8],
    ) -> Vec<Group<T>> {
        let mut groups: Vec<Group<T>> = Vec::new();
        for (k, t) in batch {
            let srv = self.server_for(&k);
            match groups.iter_mut().find(|(s, _)| *s == srv) {
                Some((_, g)) => g.push((k, t)),
                None => groups.push((srv, vec![(k, t)])),
            }
        }
        groups.retain(|(srv, _)| Self::admit(&self.servers[*srv]));
        for (_, g) in &groups {
            for (k, _) in g {
                if k != trigger {
                    on_sent(k);
                }
            }
        }
        groups
    }

    /// §Read-ahead steps 4 to 6 for one server's GETs. Each leader is dropped once its key
    /// is answered (stored locally, or not), which wakes the fills waiting on it.
    async fn fetch_group(&self, ctx: &Arc<Ctx>, idx: usize, keys: Vec<(Vec<u8>, Option<Leader>)>) {
        let srv = &self.servers[idx];
        self.gets.fetch_add(keys.len() as i64, Ordering::Relaxed);
        let req = requests(b"GET ", &keys);
        let (mut c, mut line, permit) = match self.ask(srv, &req).await {
            Ok(r) => r,
            Err(f) => return self.failed(srv, &f),
        };
        for (i, (key, lead)) in keys.into_iter().enumerate() {
            if i > 0 {
                line = match c.line().await {
                    Ok(l) => l,
                    Err(f) => return self.failed(srv, &f),
                };
            }
            if line == b"MISS" || is_soft_err(&line) {
                continue;
            }
            let n = match ok_len(&line) {
                Some(n) if n <= MAX_VALUE as u64 => n,
                _ => return self.failed(srv, &Fail(reply_text(&line))),
            };
            let body = match self.read_body(ctx, &mut c, n).await {
                Ok(b) => b,
                Err(f) => return self.failed(srv, &f),
            };
            self.hits.fetch_add(1, Ordering::Relaxed);
            // §Local GET step 3: decode, then the local PUT; a body that does not decode is
            // `upstream fill <key>: bad value` and a miss. ADOPTED (2026-12-31): at version 2
            // the body is the value
            let (cx, k, raw) = (Arc::clone(ctx), key.clone(), c.ver >= 2);
            let res = blocking(move || {
                if raw {
                    return cx.store.put(&k, n as i64, body);
                }
                let (size, body) =
                    crate::framing::decode_body(body, n as i64, || cx.store.create_spool())
                        .map_err(crate::framing::DecodeError::into_goerr)?;
                cx.store.put(&k, size, body)
            })
            .await
            .unwrap_or_else(|| Err(crate::goerr::GoErr::msg("put panicked")));
            if let Err(e) = res {
                let mut msg = b"upstream fill ".to_vec();
                msg.extend_from_slice(&key);
                msg.extend_from_slice(b": ");
                msg.extend_from_slice(&e.text());
                self.log.log(&msg);
            }
            drop(lead);
        }
        Self::give_back(srv, c);
        drop(permit);
        self.succeeded(srv);
    }

    /// The value's bytes, as a local PUT body: memory below 4 MiB, else a spool in tier 0.
    async fn read_body(&self, ctx: &Arc<Ctx>, c: &mut Conn, n: u64) -> Result<Body, Fail> {
        let len = usize::try_from(n).map_err(|_| Fail("too large".into()))?;
        if (n as i64) < SPOOL_MIN {
            let mut buf = vec![0u8; len];
            c.s.read_exact(&mut buf).await?;
            return Ok(Body::Mem(buf));
        }
        let cx = Arc::clone(ctx);
        let (mut file, name) = blocking(move || cx.store.create_spool())
            .await
            .ok_or_else(|| Fail("spool panicked".into()))?
            .map_err(|e| Fail(String::from_utf8_lossy(&e.text()).into_owned()))?;
        let mut left = len;
        let mut chunk = vec![0u8; CHUNK.min(left)];
        while left > 0 {
            let want = chunk.len().min(left);
            let got = c.s.read(&mut chunk[..want]).await?;
            if got == 0 {
                return Err(Fail("connection closed".into()));
            }
            let res;
            (file, chunk, res) = blocking(move || {
                let res = std::io::Write::write_all(&mut file, &chunk[..got]);
                (file, chunk, res)
            })
            .await
            .ok_or_else(|| Fail("spool panicked".into()))?;
            res?;
            left -= got;
        }
        Ok(Body::Spool { file, name })
    }

    /// §Local HAS with §Read-ahead: does the trigger's server have it, and the answers for
    /// the candidates that were sent upstream (a failure answers `false`).
    pub async fn has(
        up: &Arc<Self>,
        ctx: &Arc<Ctx>,
        trigger: &[u8],
        candidates: Vec<Vec<u8>>,
    ) -> (bool, Vec<(Vec<u8>, bool)>) {
        if trigger.is_empty() {
            return (false, Vec::new());
        }
        let mut seen = HashSet::from([trigger.to_vec()]);
        let mut batch = vec![(trigger.to_vec(), ())];
        for k in candidates {
            if !k.is_empty() && seen.insert(k.clone()) && !ctx.store.contains(&k) {
                batch.push((k, ()));
            }
        }
        let groups = up.group(batch, |_| {}, trigger);
        let mut tasks = Vec::new();
        for (srv, keys) in groups {
            let u = Arc::clone(up);
            let keys: Vec<Vec<u8>> = keys.into_iter().map(|(k, ())| k).collect();
            tasks.push(tokio::spawn(async move { u.has_group(srv, keys).await }));
        }
        let mut found = false;
        let mut answers = Vec::new();
        for t in tasks {
            for (k, a) in t.await.unwrap_or_default() {
                if k == trigger {
                    found = a;
                } else {
                    answers.push((k, a));
                }
            }
        }
        (found, answers)
    }

    /// One server's pipelined HASes: every key with its answer.
    async fn has_group(&self, idx: usize, keys: Vec<Vec<u8>>) -> Vec<(Vec<u8>, bool)> {
        let srv = &self.servers[idx];
        let req = requests(
            b"HAS ",
            &keys.iter().map(|k| (k.clone(), ())).collect::<Vec<_>>(),
        );
        let mut out: Vec<(Vec<u8>, bool)> = keys.iter().map(|k| (k.clone(), false)).collect();
        let (mut c, mut line, permit) = match self.ask(srv, &req).await {
            Ok(r) => r,
            Err(f) => {
                self.failed(srv, &f);
                return out;
            }
        };
        for (i, slot) in out.iter_mut().enumerate() {
            if i > 0 {
                line = match c.line().await {
                    Ok(l) => l,
                    Err(f) => {
                        self.failed(srv, &f);
                        return out;
                    }
                };
            }
            if line == b"1" {
                slot.1 = true;
            } else if line != b"0" && !is_soft_err(&line) {
                self.failed(srv, &Fail(reply_text(&line)));
                return out;
            }
        }
        Self::give_back(srv, c);
        drop(permit);
        self.succeeded(srv);
        out
    }

    /// §Write-behind: queue a key the local store just took.
    pub fn enqueue(&self, key: &[u8]) {
        if !self.upload {
            return;
        }
        let srv = &self.servers[self.server_for(key)];
        if srv.uploads_denied.load(Ordering::Relaxed) {
            return;
        }
        {
            let mut q = lock(&self.queue);
            if q.set.contains(key) {
                return;
            }
            if q.keys.len() >= self.queue_entries {
                drop(q);
                self.dropped.fetch_add(1, Ordering::Relaxed);
                return;
            }
            q.keys.push_back(key.to_vec());
            q.set.insert(key.to_vec());
        }
        self.queued.notify_one();
    }

    /// The uploader: runs until the local context is gone (§Write-behind).
    pub async fn uploader(self: Arc<Self>, ctx: Weak<Ctx>) {
        loop {
            let next = {
                let mut q = lock(&self.queue);
                let k = q.keys.pop_front();
                if let Some(k) = &k {
                    q.set.remove(k);
                    // under the queue lock, so `pending` never misses the key
                    self.uploading.fetch_add(1, Ordering::SeqCst);
                }
                k
            };
            let Some(key) = next else {
                self.queued.notified().await;
                continue;
            };
            let Some(ctx) = ctx.upgrade() else {
                self.uploading.fetch_sub(1, Ordering::SeqCst);
                return;
            };
            self.upload_one(&ctx, &key).await;
            self.uploading.fetch_sub(1, Ordering::SeqCst);
        }
    }

    async fn upload_one(&self, ctx: &Arc<Ctx>, key: &[u8]) {
        let srv = &self.servers[self.server_for(key)];
        if srv.uploads_denied.load(Ordering::Relaxed) {
            return;
        }
        // §Write-behind (adopted 2026-12-31): read and check the value first, so that nothing
        // local reaches the server's breaker; a version-1 connection gets it framed
        let Some(raw) = self.local_body(ctx, key, false).await else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let mut framed: Option<Arc<Framed>> = None;
        if !Self::admit(srv) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let mut slot = srv.upload.lock().await;
        let mut outcome = Err(Fail("not sent".into()));
        // a kept connection the server may have closed is replaced once
        for attempt in 0..2 {
            let fresh = slot.is_none();
            let conn = match slot.take() {
                Some(c) => c,
                None => match tokio::time::timeout(self.deadline, self.dial(srv)).await {
                    Ok(Ok(c)) => c,
                    Ok(Err(f)) => {
                        outcome = Err(f);
                        break;
                    }
                    Err(_) => {
                        outcome = Err(Fail("deadline".into()));
                        break;
                    }
                },
            };
            let body = if conn.ver >= 2 {
                Arc::clone(&raw)
            } else if let Some(f) = &framed {
                Arc::clone(f)
            } else if let Some(f) = self.local_body(ctx, key, true).await {
                framed = Some(Arc::clone(&f));
                f
            } else {
                // gone or bad since it was read: dropped, the connection kept
                *slot = Some(conn);
                drop(slot);
                self.dropped.fetch_add(1, Ordering::Relaxed);
                return;
            };
            match self.send_put(conn, key, body).await {
                Ok((c, line)) => {
                    *slot = Some(c);
                    outcome = Ok(line);
                    break;
                }
                Err(f) => {
                    outcome = Err(f);
                    if fresh || attempt == 1 {
                        break;
                    }
                }
            }
        }
        drop(slot);
        match outcome {
            Ok(line) if line == b"OK" => {
                self.puts.fetch_add(1, Ordering::Relaxed);
                self.succeeded(srv);
            }
            Ok(line) if line == b"ERR denied" => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                self.succeeded(srv);
                if !srv.uploads_denied.swap(true, Ordering::Relaxed) {
                    self.log
                        .log(format!("upstream {}: uploads denied", srv.label).as_bytes());
                }
            }
            Ok(line) if is_soft_err(&line) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                self.succeeded(srv);
            }
            Ok(line) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                *srv.upload.lock().await = None;
                self.failed(srv, &Fail(reply_text(&line)));
            }
            Err(f) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                self.failed(srv, &f);
            }
        }
    }

    /// The value from the local store, framed at level 1 (§Write-behind, B2) or, adopted
    /// 2026-12-31 for version 2, as it is, read and checked in full. `None` if it is no longer
    /// there, its record is bad (the reader logged it and dropped the entry), or reading or
    /// framing it failed locally (logged as `upstream upload <key>: <error>`).
    async fn local_body(&self, ctx: &Arc<Ctx>, key: &[u8], framed: bool) -> Option<Arc<Framed>> {
        let (cx, k) = (Arc::clone(ctx), key.to_vec());
        let framed = blocking(move || {
            let v = cx.store.get(&k)?;
            let spool = || cx.store.create_spool();
            Some(if framed {
                crate::framing::frame_value(v, spool)
            } else {
                crate::framing::read_value(v, spool)
            })
        })
        .await
        .flatten()?;
        match framed {
            Ok(f) => Some(Arc::new(f)),
            // ecd-store.md §Integrity: the reader logged it and dropped the entry
            Err(e) if crate::store::is_crc_error(&e) => None,
            Err(e) => {
                let mut msg = b"upstream upload ".to_vec();
                msg.extend_from_slice(key);
                msg.extend_from_slice(format!(": {e}").as_bytes());
                self.log.log(&msg);
                None
            }
        }
    }

    /// `PUT <key> <n>` and the body (`<n>` its length): framed at version 1, raw at version 2;
    /// then the reply line.
    async fn send_put(
        &self,
        mut c: Conn,
        key: &[u8],
        framed: Arc<Framed>,
    ) -> Result<(Conn, Vec<u8>), Fail> {
        let mut head = b"PUT ".to_vec();
        head.extend_from_slice(key);
        head.extend_from_slice(format!(" {}\n", framed.len()).as_bytes());
        let w = c.s.get_mut();
        w.write_all(&head).await.map_err(Fail::from)?;
        crate::server::send_framed(c.s.get_mut(), framed)
            .await
            .map_err(Fail::from)?;
        c.s.get_mut().flush().await.map_err(Fail::from)?;
        let line = tokio::time::timeout(self.deadline, c.line())
            .await
            .map_err(|_| Fail("deadline".into()))??;
        Ok((c, line))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ok_len_is_strict() {
        assert_eq!(ok_len(b"OK 0"), Some(0));
        assert_eq!(ok_len(b"OK 123"), Some(123));
        for bad in [
            &b"OK"[..],
            b"OK ",
            b"OK 01",
            b"OK -1",
            b"OK 1 ",
            b"MISS",
            b"OK 99999999999999999999",
        ] {
            assert_eq!(ok_len(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn breaker_opens_probes_and_backs_off() {
        let t0 = Instant::now();
        let mut b = Breaker::new();
        assert!(b.admit(t0));
        assert_eq!(b.failure(3, t0), None);
        assert_eq!(b.failure(3, t0), None);
        // a success resets the count
        assert!(!b.success());
        assert_eq!(b.failure(3, t0), None);
        assert_eq!(b.failure(3, t0), None);
        assert_eq!(b.failure(3, t0), Some(Duration::from_secs(1)));
        assert!(b.is_open() && !b.admit(t0));
        // after the period one probe goes through, the rest wait
        let t1 = t0 + Duration::from_secs(1);
        assert!(b.admit(t1));
        assert!(!b.admit(t1));
        // a failed probe reopens with the doubled period
        assert_eq!(b.failure(3, t1), Some(Duration::from_secs(2)));
        let t2 = t1 + Duration::from_secs(2);
        assert!(b.admit(t2));
        assert!(b.success());
        assert!(!b.is_open() && b.admit(t2));
        // closing resets the period
        for _ in 0..3 {
            b.failure(3, t2);
        }
        assert!(b.is_open());
        assert_eq!(b.next, Duration::from_secs(2));
    }

    #[test]
    fn breaker_period_caps_at_a_minute() {
        let mut t = Instant::now();
        let mut b = Breaker::new();
        let mut last = Duration::ZERO;
        b.failure(1, t);
        for _ in 0..10 {
            t += BREAKER_MAX;
            assert!(b.admit(t));
            last = b.failure(1, t).unwrap();
        }
        assert_eq!(last, BREAKER_MAX);
    }
}
