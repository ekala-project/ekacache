//! The network listener against an in-process central server on 127.0.0.1
//! (`behaviors/ecd-remote.md`): HELLO and AUTH, mTLS identities, namespaces, every `ERR` code and
//! whether it closes, PUT bodies consumed after `denied`/`badkey`/`busy`, spooled values,
//! timeouts, connection caps, reload and STATS.

// helpers outside #[test] fns: a panic is the failure report
#![allow(clippy::unwrap_used)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ekacache_core::frame;
use ekacached::central::CentralStore;
use ekacached::config::Config;
use ekacached::log::{LogCapture, Logger};
use ekacached::net::{self, NetCtx};
use rcgen::{
    BasicConstraints, Certificate, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa,
    KeyPair, SanType,
};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use tokio::sync::Notify;

const PATIENCE: Duration = Duration::from_secs(10);

fn sha256_hex(b: &[u8]) -> String {
    use sha2::Digest;
    use std::fmt::Write as _;
    sha2::Sha256::digest(b)
        .iter()
        .fold(String::new(), |mut s, x| {
            let _ = write!(s, "{x:02x}");
            s
        })
}

/// A CA and certificates it signs.
struct Pki {
    ca: Certificate,
    ca_key: KeyPair,
}

struct Leaf {
    cert: Certificate,
    key: KeyPair,
}

impl Pki {
    fn new(name: &str) -> Pki {
        let ca_key = KeyPair::generate().unwrap();
        let mut p = CertificateParams::new(Vec::<String>::new()).unwrap();
        p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        p.distinguished_name.push(DnType::CommonName, name);
        let ca = p.self_signed(&ca_key).unwrap();
        Pki { ca, ca_key }
    }

    fn leaf(&self, dns: &str, purpose: ExtendedKeyUsagePurpose) -> Leaf {
        let key = KeyPair::generate().unwrap();
        let mut p = CertificateParams::new(vec![dns.to_owned()]).unwrap();
        p.subject_alt_names
            .push(SanType::IpAddress("127.0.0.1".parse().unwrap()));
        p.extended_key_usages = vec![purpose];
        let cert = p.signed_by(&key, &self.ca, &self.ca_key).unwrap();
        Leaf { cert, key }
    }
}

/// The central server in this process.
struct Central {
    rt: Option<tokio::runtime::Runtime>,
    addr: SocketAddr,
    ctx: Arc<NetCtx>,
    logs: LogCapture,
    stop: Arc<Notify>,
    dir: tempfile::TempDir,
    pki: Pki,
}

const CI: &str = "ci-token-0123456789abcdef";
const PR: &str = "pr-token-0123456789abcdef";
const RO: &str = "ro-token-0123456789abcdef";

impl Central {
    /// A server whose config is `{"listen": [...], "store": ..., <extra>}`; `extra` may use
    /// `{CI}`, `{PR}` and `{RO}` for the token hashes.
    fn start(extra: &str) -> Central {
        let dir = tempfile::tempdir().unwrap();
        let pki = Pki::new("test ca");
        let server = pki.leaf("localhost", ExtendedKeyUsagePurpose::ServerAuth);
        let p = |n: &str| dir.path().join(n).to_str().unwrap().to_owned();
        std::fs::write(p("cert.pem"), server.cert.pem()).unwrap();
        std::fs::write(p("key.pem"), server.key.serialize_pem()).unwrap();
        std::fs::write(p("ca.pem"), pki.ca.pem()).unwrap();
        let extra = extra
            .replace("{CI}", &sha256_hex(CI.as_bytes()))
            .replace("{PR}", &sha256_hex(PR.as_bytes()))
            .replace("{RO}", &sha256_hex(RO.as_bytes()));
        let json = format!(
            r#"{{"listen": [{{"address": "127.0.0.1:0",
                 "tls": {{"cert": "{}", "key": "{}", "client_ca": "{}"}}}}],
                "store": {{"dir": "{}", "size": "1G", "shards": 4}}{}{}}}"#,
            p("cert.pem"),
            p("key.pem"),
            p("ca.pem"),
            p("central"),
            if extra.is_empty() { "" } else { ", " },
            extra
        );
        std::fs::write(p("ekacache.json"), &json).unwrap();
        let cfg = Config::parse(json.as_bytes())
            .unwrap_or_else(|e| panic!("{}", String::from_utf8_lossy(&e)));
        let (log, logs) = Logger::capture();
        let tls = net::tls::server_config(&cfg.listen[0].tls).unwrap();
        let store = CentralStore::open(cfg.store.as_ref().unwrap(), &log).unwrap();
        let tcp = ekacached::daemon::listen_tcp(cfg.listen[0].address).unwrap();
        let addr = tcp.local_addr().unwrap();
        let ctx = Arc::new(NetCtx::new(
            store,
            cfg.identities,
            cfg.limits,
            vec![tls],
            log,
        ));
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let listener = {
            let _g = rt.enter();
            tokio::net::TcpListener::from_std(tcp).unwrap()
        };
        let stop = Arc::new(Notify::new());
        let (c, s) = (Arc::clone(&ctx), Arc::clone(&stop));
        rt.spawn(async move { net::accept_loop(&listener, 0, &c, &s).await });
        Central {
            rt: Some(rt),
            addr,
            ctx,
            logs,
            stop,
            dir,
            pki,
        }
    }

    fn client_config(&self, cert: Option<&Leaf>, alpn: &[&[u8]]) -> Arc<rustls::ClientConfig> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(self.pki.ca.der().clone()).unwrap();
        let b = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots);
        let mut cfg = match cert {
            None => b.with_no_client_auth(),
            Some(l) => b
                .with_client_auth_cert(
                    vec![l.cert.der().clone()],
                    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(l.key.serialize_der())),
                )
                .unwrap(),
        };
        cfg.alpn_protocols = alpn.iter().map(|a| a.to_vec()).collect();
        Arc::new(cfg)
    }

    /// A TLS client, handshake done (with ALPN `ekacache/1`).
    fn connect(&self) -> Client {
        self.connect_cert(None)
    }

    fn connect_cert(&self, cert: Option<&Leaf>) -> Client {
        Client::new(self.addr, self.client_config(cert, &[b"ekacache/1"])).unwrap()
    }

    /// HELLO, then AUTH with `token`.
    fn session(&self, token: &str) -> Client {
        let mut c = self.connect();
        c.send(format!("HELLO 1\nAUTH {token}\n").as_bytes());
        assert_eq!(c.line(), "OK 1\n");
        assert!(c.line().starts_with("OK "));
        c
    }

    fn logs(&self) -> Vec<String> {
        self.logs
            .lines()
            .iter()
            .map(|l| String::from_utf8_lossy(l).into_owned())
            .collect()
    }
}

impl Drop for Central {
    fn drop(&mut self) {
        self.stop.notify_one();
        if let Some(rt) = self.rt.take() {
            rt.shutdown_timeout(Duration::from_secs(5));
        }
    }
}

struct Client {
    s: rustls::StreamOwned<rustls::ClientConnection, TcpStream>,
    buf: Vec<u8>,
}

impl Client {
    fn new(addr: SocketAddr, cfg: Arc<rustls::ClientConfig>) -> std::io::Result<Client> {
        let tcp = TcpStream::connect(addr)?;
        tcp.set_read_timeout(Some(PATIENCE))?;
        let name = ServerName::try_from("localhost").unwrap();
        let conn = rustls::ClientConnection::new(cfg, name).unwrap();
        let mut s = rustls::StreamOwned::new(conn, tcp);
        while s.conn.is_handshaking() {
            s.conn.complete_io(&mut s.sock)?;
        }
        Ok(Client { s, buf: Vec::new() })
    }

    fn send(&mut self, b: &[u8]) {
        self.s.write_all(b).unwrap();
        self.s.flush().unwrap();
    }

    /// More bytes, or false at EOF / error.
    fn fill(&mut self) -> bool {
        let mut chunk = vec![0u8; 65536];
        match self.s.read(&mut chunk) {
            Ok(0) | Err(_) => false,
            Ok(n) => {
                self.buf.extend_from_slice(&chunk[..n]);
                true
            }
        }
    }

    fn line(&mut self) -> String {
        loop {
            if let Some(i) = self.buf.iter().position(|&b| b == b'\n') {
                let l: Vec<u8> = self.buf.drain(..=i).collect();
                return String::from_utf8_lossy(&l).into_owned();
            }
            assert!(self.fill(), "EOF before a line; have {:?}", self.buf);
        }
    }

    fn exact(&mut self, n: usize) -> Vec<u8> {
        while self.buf.len() < n {
            assert!(self.fill(), "EOF before {n} bytes");
        }
        self.buf.drain(..n).collect()
    }

    /// The server closed the connection (nothing more to read).
    fn closed(&mut self) -> bool {
        self.buf.is_empty() && !self.fill()
    }

    /// PUT `val` framed (§Bodies) and the reply line.
    fn put(&mut self, key: &str, val: &[u8]) -> String {
        self.put_body(key, &frame::encode(val).unwrap())
    }

    /// PUT exactly `body` and the reply line.
    fn put_body(&mut self, key: &str, body: &[u8]) -> String {
        let mut req = format!("PUT {key} {}\n", body.len()).into_bytes();
        req.extend_from_slice(body);
        self.send(&req);
        self.line()
    }

    /// GET and the value the framed reply decodes to.
    fn get(&mut self, key: &str) -> Option<Vec<u8>> {
        let wire = self.get_body(key)?;
        Some(frame::decode(&wire).unwrap_or_else(|| panic!("GET {key}: not a framed value")))
    }

    /// GET and the bytes of the reply as they are.
    fn get_body(&mut self, key: &str) -> Option<Vec<u8>> {
        self.send(format!("GET {key}\n").as_bytes());
        self.reply_body()
    }

    /// One GET reply: the decoded value, or `None` for `MISS`.
    fn reply_value(&mut self) -> Option<Vec<u8>> {
        self.reply_body()
            .map(|w| frame::decode(&w).unwrap_or_else(|| panic!("not a framed value")))
    }

    /// One GET reply as it is.
    fn reply_body(&mut self) -> Option<Vec<u8>> {
        let l = self.line();
        if l == "MISS\n" {
            return None;
        }
        let n: usize = l
            .strip_prefix("OK ")
            .and_then(|r| r.trim_end().parse().ok())
            .unwrap_or_else(|| panic!("{l:?}"));
        Some(self.exact(n))
    }
}

/// `n` bytes zstd cannot shrink, so a framed value is a little longer than the value.
fn noise(n: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn framed_len(v: &[u8]) -> usize {
    frame::encode(v).unwrap().len()
}

const IDENTITIES: &str = r#""identities": [
    {"name": "ci", "token_sha256": "{CI}", "read": ["ci"], "write": "ci"},
    {"name": "pr1", "token_sha256": "{PR}", "read": ["ci", "pr1"], "write": "pr1"},
    {"name": "ro", "token_sha256": "{RO}", "read": ["ci"]}
]"#;

#[test]
fn namespaces_isolate_writers_and_reads_follow_the_list() {
    let srv = Central::start(IDENTITIES);
    let mut ci = srv.connect();
    ci.send(format!("HELLO 1\nAUTH {CI}\n").as_bytes());
    assert_eq!(ci.line(), "OK 1\n");
    assert_eq!(ci.line(), "OK ci\n");
    assert_eq!(ci.put("o/a", b"from-ci"), "OK\n");

    let mut pr = srv.session(PR);
    assert_eq!(pr.put("o/a", b"from-pr"), "OK\n");
    assert_eq!(pr.put("o/b", b"pr-only"), "OK\n");
    // the trusted namespace comes first in pr1's list
    assert_eq!(pr.get("o/a").unwrap(), b"from-ci");
    assert_eq!(pr.get("o/b").unwrap(), b"pr-only");
    // ci never sees what pr1 wrote
    assert_eq!(ci.get("o/a").unwrap(), b"from-ci");
    assert_eq!(ci.get("o/b"), None);
    ci.send(b"HAS o/b\nHAS o/a\n");
    assert_eq!((ci.line(), ci.line()), ("0\n".into(), "1\n".into()));

    // read-only: the body is read and dropped, and the connection stays usable
    let mut ro = srv.session(RO);
    assert_eq!(ro.put("o/c", b"xyz"), "ERR denied\n");
    assert_eq!(ro.get("o/a").unwrap(), b"from-ci");
    ro.send(b"PING\n");
    assert_eq!(ro.line(), "OK\n");

    // stored as <ns>/<key> in the shard FNV-1a picks
    let st = &srv.ctx.store;
    assert!(st.shard(b"ci/o/a").get(b"ci/o/a").is_some());
    assert!(st.shard(b"pr1/o/a").get(b"pr1/o/a").is_some());
    let stats = srv.ctx.stats_line();
    let stats = String::from_utf8_lossy(&stats);
    assert!(
        stats.starts_with(
            "gets=5 hits=4 puts=3 conns=3 refused=0 tls_errors=0 busy=0 denied=1 crc_errors=0 keys=3 "
        ),
        "{stats}"
    );
    assert!(std::fs::read(srv.dir.path().join("central/SHARDS")).unwrap() == b"4\n");
}

#[test]
fn opening_errors_close_the_connection() {
    let srv = Central::start(IDENTITIES);
    let cases: &[(&[u8], &[&str])] = &[
        (b"GET k\n", &["ERR hello\n"]),
        (b"HELLO 0\n", &["ERR version\n"]),
        (b"HELLO 02\n", &["ERR hello\n"]),
        (b"HELLO 1\nGET k\n", &["OK 1\n", "ERR auth\n"]),
        (b"HELLO 1\nAUTH wrong\n", &["OK 1\n", "ERR denied\n"]),
        (b"HELLO 1\nHELLO 1\n", &["OK 1\n", "ERR auth\n"]),
    ];
    for (req, want) in cases {
        let mut c = srv.connect();
        c.send(req);
        for w in *want {
            assert_eq!(&c.line(), w, "{}", String::from_utf8_lossy(req));
        }
        assert!(c.closed(), "{}", String::from_utf8_lossy(req));
    }
    // an over-long first line is a framing error, not a bad HELLO
    let mut c = srv.connect();
    c.send(format!("HELLO {}\n", "9".repeat(70_000)).as_bytes());
    assert_eq!(c.line(), "ERR badreq\n");
    assert!(c.closed());
    assert!(
        srv.logs()
            .iter()
            .any(|l| l.starts_with("auth 127.0.0.1:") && l.ends_with(": denied")),
        "{:?}",
        srv.logs()
    );
}

#[test]
fn request_errors() {
    let srv = Central::start(IDENTITIES);
    let closing: &[(&str, &str)] = &[
        ("SLOT b\n", "ERR badreq\n"),
        ("IDS 1\n", "ERR badreq\n"),
        ("GET  k\n", "ERR badreq\n"),
        ("GET k \n", "ERR badreq\n"),
        ("HELLO 1\n", "ERR badreq\n"),
        ("PUT k x\n", "ERR badreq\n"),
        ("PUT k 01\n", "ERR badreq\n"),
        ("PUT k 2147483649\n", "ERR toolarge\n"),
        ("PUT k 99999999999999999999\n", "ERR toolarge\n"),
        ("PING\nAUTH x\n", "OK\n"),
    ];
    for (req, want) in closing {
        let mut c = srv.session(CI);
        c.send(req.as_bytes());
        assert_eq!(&c.line(), want, "{req:?}");
        if req.starts_with("PING") {
            assert_eq!(c.line(), "ERR badreq\n");
        }
        assert!(c.closed(), "{req:?}");
    }
    // badkey: the key is too long with its namespace; the body is consumed
    let mut c = srv.session(CI);
    let long = "k".repeat(4096 - 2);
    assert_eq!(c.put(&long, b"abc"), "ERR badkey\n");
    assert_eq!(c.put(&"k".repeat(4096 - 3), b"abc"), "OK\n");
    // a too-long key misses rather than failing
    assert_eq!(c.get(&long), None);
    // a line longer than 65 535 bytes
    let mut c = srv.session(CI);
    c.send(format!("GET {}\n", "k".repeat(70_000)).as_bytes());
    assert_eq!(c.line(), "ERR badreq\n");
    assert!(c.closed());
}

/// §Framing (adopted 2026-12-31): pipelined replies are coalesced, in order, and a close sends
/// the replies before it: those of requests answered before an `ERR` that closes, and those
/// before a body that ends early.
#[test]
fn pipelined_replies_are_coalesced_and_survive_a_close() {
    let srv = Central::start(IDENTITIES);
    let mut c = srv.session(CI);
    let mut req = b"PING\nHAS nope\n".to_vec();
    req.extend_from_slice(b"PUT o/k ");
    let body = frame::encode(b"val").unwrap();
    req.extend_from_slice(format!("{}\n", body.len()).as_bytes());
    req.extend_from_slice(&body);
    req.extend_from_slice(b"GET o/k\nSTATS\nSLOT b\n");
    c.send(&req);
    for want in ["OK\n", "0\n", "OK\n"] {
        assert_eq!(c.line(), want);
    }
    assert_eq!(c.reply_value().unwrap(), b"val");
    assert!(c.line().starts_with("gets=1 hits=1 puts=1 "));
    assert_eq!(c.line(), "ERR badreq\n");
    assert!(c.closed());
    // the body never comes: the PING's reply is sent before the close
    let mut c = srv.session(CI);
    c.send(b"PING\nPUT o/j 9\nabc");
    c.s.conn.send_close_notify();
    let _ = c.s.flush();
    assert_eq!(c.line(), "OK\n");
    assert!(c.closed());
}

#[test]
fn large_values_are_spooled_and_pipelined() {
    let srv = Central::start(IDENTITIES);
    let mut c = srv.session(CI);
    let big = noise((5 << 20) + 3, 1);
    let wire = frame::encode(&big).unwrap();
    let mut req = format!("PUT big {}\n", wire.len()).into_bytes();
    req.extend_from_slice(&wire);
    let hi = frame::encode(b"hi").unwrap();
    req.extend_from_slice(format!("PUT small {}\n", hi.len()).as_bytes());
    req.extend_from_slice(&hi);
    req.extend_from_slice(b"GET small\nGET big\nGET nope\n");
    c.send(&req);
    assert_eq!(c.line(), "OK\n");
    assert_eq!(c.line(), "OK\n");
    assert_eq!(c.reply_value().unwrap(), b"hi");
    assert!(c.reply_value().unwrap() == big);
    assert_eq!(c.reply_value(), None);
    // stored decoded
    assert!(read_all(&srv.ctx.store, "ci", b"big").unwrap() == big);
}

/// §Bodies (B2): a PUT body that is not a framed value is `ERR badvalue`, logged, nothing is
/// stored and the connection stays open; a GET reply is framed.
/// §Bodies, version 2 (adopted 2026-12-31): HELLO 2 or more gets `OK 2` and bodies are raw;
/// a version-1 connection reads the same values framed and its framed PUTs read back raw; a
/// server limited to version 1, as one from before it, answers `OK 1`.
#[test]
fn version_2_bodies_are_raw() {
    let srv = Central::start(IDENTITIES);
    let mut c = srv.connect();
    c.send(format!("HELLO 7\nAUTH {CI}\n").as_bytes());
    assert_eq!(c.line(), "OK 2\n");
    assert_eq!(c.line(), "OK ci\n");
    // bytes that are not a framed value are fine: no badvalue
    assert_eq!(c.put_body("o/raw", b"abc"), "OK\n");
    assert_eq!(c.get_body("o/raw").unwrap(), b"abc");
    assert_eq!(c.put_body("o/empty", b""), "OK\n");
    assert_eq!(c.get_body("o/empty").unwrap(), b"");
    assert_eq!(c.get_body("o/none"), None);
    // spooled on the way in, streamed in chunks on the way out
    let big = noise(5 << 20, 3);
    assert_eq!(c.put_body("o/big", &big), "OK\n");
    assert!(c.get_body("o/big").unwrap() == big);
    // pipelined: the replies come in order
    c.send(b"GET o/raw\nHAS o/big\nGET o/empty\n");
    assert_eq!(c.reply_body().unwrap(), b"abc");
    assert_eq!(c.line(), "1\n");
    assert_eq!(c.reply_body().unwrap(), b"");

    let mut old = srv.session(CI);
    assert_eq!(old.get("o/raw").unwrap(), b"abc");
    assert!(old.get("o/big").unwrap() == big);
    assert_eq!(old.put("o/old", b"framed"), "OK\n");
    assert_eq!(c.get_body("o/old").unwrap(), b"framed");
    let f = ident_figures(&srv, "ci");
    assert_eq!(f.hits, 8);

    srv.ctx.limit_version(1);
    let mut c = srv.connect();
    c.send(b"HELLO 2\n");
    assert_eq!(c.line(), "OK 1\n");
}

#[test]
fn bodies_are_framed_values() {
    let srv = Central::start(IDENTITIES);
    let mut c = srv.session(CI);
    let good = frame::encode(b"hello world").unwrap();
    let mut long = good.clone();
    long.push(0);
    let mut wrong = good.clone();
    wrong[0] += 1;
    let mut huge = ((2u32 << 30) + 1).to_le_bytes().to_vec();
    huge.extend_from_slice(&good[4..]);
    for body in [
        &b""[..],
        b"abc",
        &good[..good.len() - 1],
        &long,
        &wrong,
        &huge,
        &[1, 0, 0, 0],
    ] {
        assert_eq!(c.put_body("o/bad", body), "ERR badvalue\n", "{body:?}");
    }
    // a framed value of 4 MiB and more is spooled before it is decoded; a bad one too
    let big = noise(5 << 20, 2);
    let mut bad_big = frame::encode(&big).unwrap();
    // one byte short (frames carry no checksum, so a changed byte would still decode)
    bad_big.pop();
    assert_eq!(c.put_body("o/bad", &bad_big), "ERR badvalue\n");
    assert_eq!(c.get_body("o/bad"), None);
    assert_eq!(srv.logs(), vec!["put ci/o/bad: bad value"; 8]);
    // valid: the empty value with no frames, concatenated frames
    assert_eq!(c.put_body("o/empty", &[0, 0, 0, 0]), "OK\n");
    let mut two = 6u32.to_le_bytes().to_vec();
    two.extend(&frame::encode(b"abc").unwrap()[4..]);
    two.extend(&frame::encode(b"def").unwrap()[4..]);
    assert_eq!(c.put_body("o/two", &two), "OK\n");
    assert_eq!(c.get("o/empty").unwrap(), b"");
    assert_eq!(c.get("o/two").unwrap(), b"abcdef");
    assert_eq!(
        read_all(&srv.ctx.store, "ci", b"o/two").as_deref(),
        Some(&b"abcdef"[..])
    );
    // the GET reply is framed: a raw value written into the store comes back framed
    put(&srv.ctx.store, b"ci/o/raw", b"raw bytes", "ci");
    let wire = c.get_body("o/raw").unwrap();
    assert_eq!(wire, frame::encode(b"raw bytes").unwrap());
    let stats = String::from_utf8_lossy(&srv.ctx.stats_line()).into_owned();
    assert!(stats.contains(" puts=2 "), "{stats}");
}

#[test]
fn client_certificates_map_to_identities() {
    let srv = Central::start(
        r#""identities": [
            {"name": "host-a", "cert_dns": "host-a.example", "read": ["ci", "host-a"], "write": "host-a"},
            {"name": "pinned", "cert_sha256": "0000000000000000000000000000000000000000000000000000000000000000", "read": ["host-a"]},
            {"name": "ci", "token_sha256": "{CI}", "read": ["ci"], "write": "ci"}
        ]"#,
    );
    // certificates from the server's CA
    let host_a = srv
        .pki
        .leaf("host-a.example", ExtendedKeyUsagePurpose::ClientAuth);
    let other = srv
        .pki
        .leaf("other.example", ExtendedKeyUsagePurpose::ClientAuth);
    let pinned = srv
        .pki
        .leaf("pinned.example", ExtendedKeyUsagePurpose::ClientAuth);
    // the fingerprint identity: reload with the real hash
    let mut ids = (*srv.ctx.identities()).clone();
    ids[1].cert_sha256 = Some(net::tls::sha256(pinned.cert.der()));
    srv.ctx.set_identities(ids);

    let mut host_a_conn = srv.connect_cert(Some(&host_a));
    host_a_conn.send(b"HELLO 1\n");
    assert_eq!(host_a_conn.line(), "OK 1\n");
    assert_eq!(host_a_conn.put("o/x", b"a"), "OK\n");

    let mut pin_conn = srv.connect_cert(Some(&pinned));
    pin_conn.send(b"HELLO 1\n");
    assert_eq!(pin_conn.line(), "OK 1\n");
    assert_eq!(pin_conn.get("o/x").unwrap(), b"a");
    assert_eq!(pin_conn.put("o/y", b"b"), "ERR denied\n");

    // a verified certificate that maps to nothing must still AUTH
    let mut other_conn = srv.connect_cert(Some(&other));
    other_conn.send(b"HELLO 1\nGET o/x\n");
    assert_eq!(other_conn.line(), "OK 1\n");
    assert_eq!(other_conn.line(), "ERR auth\n");
    let mut other_conn = srv.connect_cert(Some(&other));
    other_conn.send(format!("HELLO 1\nAUTH {CI}\n").as_bytes());
    assert_eq!(other_conn.line(), "OK 1\n");
    assert_eq!(other_conn.line(), "OK ci\n");

    // a certificate from another CA fails the handshake
    let rogue_ca = Pki::new("rogue");
    let rogue = rogue_ca.leaf("host-a.example", ExtendedKeyUsagePurpose::ClientAuth);
    let res = Client::new(srv.addr, srv.client_config(Some(&rogue), &[b"ekacache/1"])).and_then(
        |mut c| {
            // TLS 1.3: the client learns of the rejection on its first read
            c.s.write_all(b"HELLO 1\n")?;
            let mut b = [0u8; 16];
            c.s.read(&mut b)
        },
    );
    assert!(!matches!(res, Ok(n) if n > 0), "{res:?}");
    // ALPN other than ekacache/1
    let res = Client::new(srv.addr, srv.client_config(None, &[b"h2"]));
    assert!(res.is_err());
    // no ALPN at all is accepted
    let mut no_alpn = Client::new(srv.addr, srv.client_config(None, &[])).unwrap();
    no_alpn.send(b"HELLO 1\n");
    assert_eq!(no_alpn.line(), "OK 1\n");
    let start = Instant::now();
    while !String::from_utf8_lossy(&srv.ctx.stats_line()).contains("tls_errors=2 ") {
        assert!(
            start.elapsed() < PATIENCE,
            "{}",
            String::from_utf8_lossy(&srv.ctx.stats_line())
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn put_memory_limit_answers_busy_and_keeps_the_connection() {
    let srv = Central::start(&format!(
        r#"{IDENTITIES}, "limits": {{"max_put_memory": "1M"}}"#
    ));
    let mut c = srv.session(CI);
    assert_eq!(c.put("o/big", &noise(2 << 20, 1)), "ERR busy\n");
    assert_eq!(c.put("o/small", &[1u8; 1000]), "OK\n");
    // 4 MiB and more is spooled and does not count
    assert_eq!(c.put("o/spooled", &noise(4 << 20, 2)), "OK\n");
    assert!(String::from_utf8_lossy(&srv.ctx.stats_line()).contains(" busy=1 "));
}

#[test]
fn timeouts_close_silently() {
    let srv = Central::start(&format!(
        r#"{IDENTITIES}, "limits": {{"handshake_timeout_ms": 300, "idle_timeout_ms": 300}}"#
    ));
    // TLS done, no HELLO
    let mut c = srv.connect();
    let t = Instant::now();
    assert!(c.closed());
    assert!(t.elapsed() < Duration::from_secs(5));
    // HELLO, no AUTH: the handshake deadline still holds
    let mut c = srv.connect();
    c.send(b"HELLO 1\n");
    assert_eq!(c.line(), "OK 1\n");
    assert!(c.closed());
    // authenticated and idle
    let mut c = srv.session(CI);
    std::thread::sleep(Duration::from_millis(100));
    c.send(b"PING\n");
    assert_eq!(c.line(), "OK\n");
    let t = Instant::now();
    assert!(c.closed());
    assert!(t.elapsed() >= Duration::from_millis(200));
    // a raw TCP connection that never starts TLS
    let mut raw = TcpStream::connect(srv.addr).unwrap();
    raw.set_read_timeout(Some(PATIENCE)).unwrap();
    let mut b = [0u8; 1];
    assert!(matches!(raw.read(&mut b), Ok(0) | Err(_)));
}

/// The idle timeout, not the handshake deadline, governs an authenticated connection: the TLS
/// layer leaves a read pending from before AUTH, and it once kept the handshake's timeout.
#[test]
fn an_idle_session_outlives_the_handshake_timeout() {
    let srv = Central::start(&format!(
        r#"{IDENTITIES}, "limits": {{"handshake_timeout_ms": 200}}"#
    ));
    let mut c = srv.session(CI);
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(c.put("o/k", b"v"), "OK\n");
    std::thread::sleep(Duration::from_millis(800));
    c.send(b"PING\n");
    assert_eq!(c.line(), "OK\n");
}

#[test]
fn connection_caps() {
    let srv = Central::start(
        r#""identities": [
            {"name": "ci", "token_sha256": "{CI}", "read": ["ci"], "write": "ci", "max_connections": 1}
        ], "limits": {"max_connections": 2}"#,
    );
    let mut a = srv.session(CI);
    // a second connection of the same identity
    let mut b = srv.connect();
    b.send(format!("HELLO 1\nAUTH {CI}\n").as_bytes());
    assert_eq!(b.line(), "OK 1\n");
    assert_eq!(b.line(), "ERR busy\n");
    assert!(b.closed());
    drop(b);
    // wait until the server has counted b out
    let start = Instant::now();
    while srv.ctx.conns() != 1 {
        assert!(start.elapsed() < PATIENCE);
        std::thread::sleep(Duration::from_millis(5));
    }
    let _c = srv.connect();
    // the third connection is over the global cap: closed before TLS
    assert!(Client::new(srv.addr, srv.client_config(None, &[b"ekacache/1"])).is_err());
    a.send(b"PING\n");
    assert_eq!(a.line(), "OK\n");
    let stats = String::from_utf8_lossy(&srv.ctx.stats_line()).into_owned();
    assert!(
        stats.contains(" refused=1 ") && stats.contains(" busy=1 "),
        "{stats}"
    );
}

#[test]
fn reload_updates_and_revokes_identities() {
    let srv = Central::start(IDENTITIES);
    let mut pr = srv.session(PR);
    let mut ro = srv.session(RO);
    let path = srv.dir.path().join("ekacache.json");
    let pathb = path.as_os_str().as_encoded_bytes().to_vec();
    let running = Config::load(&pathb).unwrap();
    // a broken file keeps the old identities
    std::fs::write(&path, b"{").unwrap();
    ekacached::daemon::reload(&srv.ctx, &running, &pathb);
    assert_eq!(pr.put("o/p", b"1"), "OK\n");
    // pr1 removed, ro may now write
    let ro_hash = sha256_hex(RO.as_bytes());
    let new = format!(
        r#"{{"listen": [{{"address": "127.0.0.1:1", "tls": {{"cert": "c", "key": "k"}}}}],
             "store": {{"dir": "d"}},
             "identities": [{{"name": "ro", "token_sha256": "{ro_hash}", "read": ["ci"], "write": "ci"}}]}}"#
    );
    std::fs::write(&path, new).unwrap();
    ekacached::daemon::reload(&srv.ctx, &running, &pathb);
    pr.send(b"PING\n");
    assert_eq!(pr.line(), "ERR auth\n");
    assert!(pr.closed());
    assert_eq!(ro.put("o/r", b"2"), "OK\n");
    let logs = srv.logs();
    let p = path.display();
    assert!(
        logs.iter()
            .any(|l| l.starts_with(&format!("reload {p}: ")) && l.contains("EOF")),
        "{logs:?}"
    );
    assert!(
        logs.contains(&format!("reload {p}: 1 identities")),
        "{logs:?}"
    );
    assert!(
        logs.contains(&format!(
            "reload {p}: listen addresses, store, upstream and admin_listen need a restart"
        )),
        "{logs:?}"
    );
}

#[test]
fn shard_count_is_fixed_at_creation() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().join("c");
    let cfg = |n: u32| ekacached::config::StoreCfg {
        dir: d.as_os_str().as_encoded_bytes().to_vec(),
        size: 1 << 30,
        shards: n,
        cold_dir: None,
        cold_size: 0,
    };
    let (log, _) = Logger::capture();
    let s = CentralStore::open(&cfg(4), &log).unwrap();
    assert_eq!(s.shard_count(), 4);
    assert!(d.join("shard-003").is_dir());
    s.close().unwrap();
    let e = CentralStore::open(&cfg(8), &log).unwrap_err();
    assert_eq!(
        String::from_utf8_lossy(&e),
        format!("central store {}: has 4 shards, config says 8", d.display())
    );
}

const ADMIN_IDENTITIES: &str = r#""identities": [
    {"name": "ci", "token_sha256": "{CI}", "read": ["ci"], "write": "ci", "admin": true},
    {"name": "pr1", "token_sha256": "{PR}", "read": ["ci", "pr1"], "write": "pr1"},
    {"name": "ro", "token_sha256": "{RO}", "read": ["ci"]}
]"#;

#[test]
fn purge_verbs_need_admin_and_drop_matching_entries() {
    let srv = Central::start(ADMIN_IDENTITIES);
    let mut ci = srv.session(CI);
    let mut pr = srv.session(PR);
    assert_eq!(ci.put("o/a", b"ci-a"), "OK\n");
    assert_eq!(ci.put("o/b", b"ci-b"), "OK\n");
    assert_eq!(pr.put("o/c", b"pr-c"), "OK\n");
    assert_eq!(pr.put("o/d", b"pr-d"), "OK\n");

    // not an admin: denied, and the connection stays open
    pr.send(b"PURGE NS ci\n");
    assert_eq!(pr.line(), "ERR denied\n");
    assert_eq!(pr.get("o/a").unwrap(), b"ci-a");

    ci.send(b"PURGE WRITER pr1\n");
    assert_eq!(ci.line(), "OK 2\n");
    assert_eq!(pr.get("o/c"), None);
    assert_eq!(pr.get("o/a").unwrap(), b"ci-a");
    // a write after the purge is kept
    assert_eq!(pr.put("o/c", b"pr-c2"), "OK\n");
    assert_eq!(pr.get("o/c").unwrap(), b"pr-c2");

    ci.send(b"PURGE NS ci\n");
    assert_eq!(ci.line(), "OK 2\n");
    assert_eq!(ci.get("o/a"), None);
    ci.send(b"PURGE NS ci\n");
    assert_eq!(ci.line(), "OK 0\n");

    ci.send(b"CUTOFF 1\n");
    assert_eq!(ci.line(), "OK 0\n");
    let now = srv.ctx.store.now();
    ci.send(format!("CUTOFF {now}\n").as_bytes());
    assert_eq!(ci.line(), "OK 1\n");
    assert_eq!(pr.get("o/c"), None);

    let rules = std::fs::read(srv.dir.path().join("central/PURGES")).unwrap();
    let lines: Vec<&[u8]> = rules.split(|&b| b == b'\n').collect();
    assert_eq!(lines.len(), 6, "{}", String::from_utf8_lossy(&rules));
    assert!(lines[0].ends_with(b" writer pr1"));
    assert!(lines[1].ends_with(b" ns ci"));
    assert_eq!(lines[3], b"1 cutoff");
    assert_eq!(lines[4], format!("{now} cutoff").as_bytes());
}

#[test]
fn bad_purge_requests_close() {
    let srv = Central::start(ADMIN_IDENTITIES);
    let future = srv.ctx.store.now() + 3_600_000_000_000;
    for req in [
        "PURGE NS\n".to_owned(),
        "PURGE NS a/b\n".to_owned(),
        "PURGE KEY x\n".to_owned(),
        "PURGE WRITER bad!name\n".to_owned(),
        "CUTOFF x\n".to_owned(),
        format!("CUTOFF {future}\n"),
    ] {
        let mut ci = srv.session(CI);
        ci.send(req.as_bytes());
        assert_eq!(ci.line(), "ERR badreq\n", "{req:?}");
        assert!(ci.closed(), "{req:?}");
    }
    assert!(!srv.dir.path().join("central/PURGES").exists());
}

fn central_cfg(d: &std::path::Path) -> ekacached::config::StoreCfg {
    ekacached::config::StoreCfg {
        dir: d.as_os_str().as_encoded_bytes().to_vec(),
        size: 1 << 30,
        shards: 2,
        cold_dir: None,
        cold_size: 0,
    }
}

fn put(s: &CentralStore, key: &[u8], val: &[u8], writer: &str) {
    s.put(
        key,
        val.len() as i64,
        ekacached::store::Body::Mem(val.to_vec()),
        writer,
    )
    .unwrap();
}

fn read_all(s: &CentralStore, ns: &str, key: &[u8]) -> Option<Vec<u8>> {
    let mut v = s.get(&[ns.to_owned()], key)?;
    let mut out = Vec::new();
    v.read_to_end(&mut out).unwrap();
    Some(out)
}

#[test]
fn purges_persist_and_filter_records_on_load() {
    use ekacached::central::{Purge, Rule};
    use ekacached::store::TestClock;
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().join("c");
    let clock = Arc::new(TestClock::fixed(100));
    let (log, logs) = Logger::capture();
    let s = CentralStore::open_with_clock(&central_cfg(&d), &log, clock.clone()).unwrap();
    put(&s, b"ci/a", b"old-a", "ci");
    put(&s, b"pr1/b", b"old-b", "pr1");
    clock.set(200);
    let rule = Rule {
        time: 200,
        what: Purge::Writer("pr1".into()),
    };
    assert_eq!(s.purge(&rule).unwrap(), 1);
    put(&s, b"pr1/c", b"new-c", "pr1");
    s.close().unwrap();
    drop(s);

    // reopen: the rule is loaded and the shards are filtered with it
    let s = CentralStore::open_with_clock(&central_cfg(&d), &log, clock.clone()).unwrap();
    assert_eq!(read_all(&s, "ci", b"a").unwrap(), b"old-a");
    assert_eq!(read_all(&s, "pr1", b"b"), None);
    assert_eq!(read_all(&s, "pr1", b"c").unwrap(), b"new-c");
    s.close().unwrap();
    drop(s);

    // a rule written but not walked (a crash between append and walk) applies on load
    let path = d.join("PURGES");
    let mut rules = std::fs::read(&path).unwrap();
    rules.extend_from_slice(b"150 ns ci\n");
    rules.extend_from_slice(b"999 cut"); // torn
    std::fs::write(&path, &rules).unwrap();
    let s = CentralStore::open_with_clock(&central_cfg(&d), &log, clock.clone()).unwrap();
    assert_eq!(read_all(&s, "ci", b"a"), None);
    assert_eq!(read_all(&s, "pr1", b"c").unwrap(), b"new-c");
    s.close().unwrap();
    drop(s);
    assert!(
        logs.lines()
            .iter()
            .any(|l| l == b"PURGES: dropped torn last line")
    );
    assert_eq!(
        std::fs::read(&path).unwrap(),
        b"200 writer pr1\n150 ns ci\n"
    );

    // any other bad line is fatal
    std::fs::write(&path, b"200 writer pr1\n150 bogus\n").unwrap();
    let e = CentralStore::open_with_clock(&central_cfg(&d), &log, clock).unwrap_err();
    assert_eq!(
        String::from_utf8_lossy(&e),
        format!("central store {}: PURGES line 2: bad rule", d.display())
    );
}

// ---- R4: §Operations ----

fn metrics_of(srv: &Central) -> String {
    let src = ekacached::metrics::Sources {
        start_ms: 1_700_000_000_123,
        draining: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        local: None,
        net: Some(Arc::clone(&srv.ctx)),
    };
    String::from_utf8(ekacached::metrics::render(&src)).unwrap()
}

fn ident_figures(srv: &Central, name: &str) -> net::IdentFigures {
    srv.ctx
        .figures()
        .identities
        .into_iter()
        .find(|i| i.name == name)
        .unwrap()
}

#[test]
fn rate_limit_throttles_then_answers_busy() {
    let srv = Central::start(
        r#""identities": [
            {"name": "slow", "token_sha256": "{CI}", "read": ["ci"], "write": "ci",
             "requests_per_second": 2}
        ], "limits": {"throttle_max_ms": 900}"#,
    );
    // 2 tokens, so the first two requests run at once however slow the machine is; the third
    // waits for the refill, up to 500 ms (less the time the first two took): throttled, not
    // refused
    let mut s = srv.session(CI);
    let start = Instant::now();
    for _ in 0..2 {
        assert_eq!(s.get("o/x"), None);
    }
    assert_eq!(ident_figures(&srv, "slow").throttled_ns, 0);
    assert_eq!(s.get("o/x"), None);
    assert!(start.elapsed() >= Duration::from_millis(400));
    // PING and STATS are free
    s.send(b"PING\n");
    assert_eq!(s.line(), "OK\n");
    let f = ident_figures(&srv, "slow");
    assert_eq!(f.requests, [3, 0, 0]);
    assert!(f.throttled_ns > 0, "{f:?}");
    assert_eq!(f.rate_busy, 0);

    // 2 tokens, then a wait of 500 ms > 100: busy, the PUT body is skipped, and the
    // connection stays open. Its own server, so the refill during the first two requests has
    // 400 ms to eat into before the wait drops to the limit (slow runners).
    let srv = Central::start(
        r#""identities": [
            {"name": "tight", "token_sha256": "{RO}", "read": ["ci"], "write": "ci",
             "requests_per_second": 2}
        ], "limits": {"throttle_max_ms": 100}"#,
    );
    let mut t = srv.session(RO);
    assert_eq!(t.put("o/a", b"1"), "OK\n");
    t.send(b"HAS o/a\n");
    assert_eq!(t.line(), "1\n");
    assert_eq!(t.put("o/b", b"body"), "ERR busy\n");
    t.send(b"HAS o/a\n");
    assert_eq!(t.line(), "ERR busy\n");
    t.send(b"PING\n");
    assert_eq!(t.line(), "OK\n");
    let f = ident_figures(&srv, "tight");
    assert_eq!(f.requests, [0, 2, 2]);
    assert_eq!(f.rate_busy, 2);
    assert_eq!(f.received, (framed_len(b"1") + framed_len(b"body")) as i64);
    let stats = String::from_utf8_lossy(&srv.ctx.stats_line()).into_owned();
    assert!(stats.contains(" busy=2 "), "{stats}");
}

#[test]
fn byte_rate_debt_delays_the_next_request() {
    let srv = Central::start(
        r#""identities": [
            {"name": "ci", "token_sha256": "{CI}", "read": ["ci"], "write": "ci",
             "bytes_per_second": "1M"}
        ], "limits": {"throttle_max_ms": 100}"#,
    );
    let mut s = srv.session(CI);
    // a full bucket of 1 MiB; 2 MiB leaves a debt of a second
    let big = noise(2 << 20, 1);
    assert_eq!(s.put("o/big", &big), "OK\n");
    s.send(b"GET o/big\n");
    assert_eq!(s.line(), "ERR busy\n");
    let f = ident_figures(&srv, "ci");
    assert_eq!(f.received, framed_len(&big) as i64);
    assert_eq!(f.rate_busy, 1);
}

#[test]
fn metrics_page_lists_central_families() {
    let srv = Central::start(IDENTITIES);
    let mut ci = srv.session(CI);
    assert_eq!(ci.put("o/a", b"hello"), "OK\n");
    assert_eq!(ci.get("o/a").unwrap(), b"hello");
    assert_eq!(ci.get("o/missing"), None);
    let mut pr = srv.session(PR);
    assert_eq!(pr.put("o/b", b"x"), "OK\n");
    let m = metrics_of(&srv);
    for want in [
        "# TYPE ekacache_build_info gauge\n",
        &format!(
            "ekacache_build_info{{version=\"{}\"}} 1\n",
            env!("CARGO_PKG_VERSION")
        ),
        "ekacache_start_time_seconds 1700000000.123\n",
        "ekacache_draining 0\n",
        "ekacache_store_keys{role=\"central\"} 2\n",
        "ekacache_store_bytes{role=\"central\",tier=\"0\"} ",
        "ekacache_store_budget_bytes{role=\"central\",tier=\"0\"} 1073741824\n",
        "ekacache_store_namespace_keys{role=\"central\",namespace=\"ci\"} 1\n",
        "ekacache_store_namespace_live_bytes{role=\"central\",namespace=\"ci\"} 5\n",
        "ekacache_store_namespace_keys{role=\"central\",namespace=\"pr1\"} 1\n",
        "ekacache_net_connections 2\n",
        "ekacache_net_requests_total{identity=\"ci\",verb=\"get\"} 2\n",
        "ekacache_net_requests_total{identity=\"ci\",verb=\"put\"} 1\n",
        "ekacache_net_requests_total{identity=\"pr1\",verb=\"put\"} 1\n",
        "ekacache_net_hits_total{identity=\"ci\"} 1\n",
        "ekacache_net_hits_total{identity=\"pr1\"} 0\n",
        &format!(
            "ekacache_net_received_bytes_total{{identity=\"ci\"}} {}\n",
            framed_len(b"hello")
        ),
        &format!(
            "ekacache_net_sent_bytes_total{{identity=\"ci\"}} {}\n",
            framed_len(b"hello")
        ),
        "ekacache_net_throttled_seconds_total{identity=\"ci\"} 0.000\n",
    ] {
        assert!(m.contains(want), "missing {want:?} in\n{m}");
    }
    // never-used verbs are left out; the local role is not running
    assert!(!m.contains("verb=\"has\""), "{m}");
    assert!(!m.contains("ekacache_local_"), "{m}");
    // families in table order
    let at = |s: &str| m.find(s).unwrap();
    assert!(at("ekacache_build_info") < at("ekacache_store_keys"));
    assert!(at("ekacache_store_keys") < at("ekacache_store_namespace_keys"));
    assert!(at("ekacache_store_namespace_live_bytes") < at("ekacache_net_connections"));
    assert!(at("ekacache_net_requests_total") < at("ekacache_net_hits_total"));
}

#[test]
fn namespace_prefixes_follow_puts_and_purges() {
    use ekacached::central::{Purge, Rule};
    let dir = tempfile::tempdir().unwrap();
    let (log, _) = Logger::capture();
    let s = CentralStore::open(&central_cfg(&dir.path().join("c")), &log).unwrap();
    put(&s, b"ci/a", b"12345", "ci");
    put(&s, b"ci/b", b"1", "ci");
    put(&s, b"ci/b", b"123", "ci");
    put(&s, b"pr1/c", b"xy", "pr1");
    // a prefix over 64 bytes
    let long = format!("{}/d", "a".repeat(65));
    put(&s, long.as_bytes(), b"z", "ci");
    let find = |s: &CentralStore, p: &[u8]| {
        s.figures()
            .prefixes
            .into_iter()
            .find(|e| e.0 == p)
            .map(|e| (e.1, e.2))
    };
    assert_eq!(find(&s, b"ci"), Some((2, 8)));
    assert_eq!(find(&s, b"pr1"), Some((1, 2)));
    assert_eq!(find(&s, b"_other"), Some((1, 1)));
    let rule = Rule {
        time: s.now(),
        what: Purge::Ns("pr1".into()),
    };
    assert_eq!(s.purge(&rule).unwrap(), 1);
    // listed with 0 once its entries are gone
    assert_eq!(find(&s, b"pr1"), Some((0, 0)));
    s.close().unwrap();
}

/// One HTTP exchange with the admin endpoint.
fn http(addr: SocketAddr, req: &[u8]) -> String {
    let mut c = TcpStream::connect(addr).unwrap();
    c.set_read_timeout(Some(PATIENCE)).unwrap();
    c.write_all(req).unwrap();
    let mut out = Vec::new();
    c.read_to_end(&mut out).unwrap();
    String::from_utf8(out).unwrap()
}

#[test]
fn admin_endpoint_replies() {
    let srv = Central::start(IDENTITIES);
    let draining = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let src = Arc::new(ekacached::metrics::Sources {
        start_ms: 0,
        draining: Arc::clone(&draining),
        local: None,
        net: Some(Arc::clone(&srv.ctx)),
    });
    let rt = srv.rt.as_ref().unwrap();
    let listener = {
        let _g = rt.enter();
        let tcp = ekacached::daemon::listen_tcp("127.0.0.1:0".parse().unwrap()).unwrap();
        tokio::net::TcpListener::from_std(tcp).unwrap()
    };
    let addr = listener.local_addr().unwrap();
    let (log, _) = Logger::capture();
    rt.spawn(ekacached::admin::serve(listener, src, log));

    let text = |code: &str, body: &str| {
        format!(
            "HTTP/1.1 {code}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    };
    assert_eq!(
        http(addr, b"GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n"),
        text("200 OK", "ok\n")
    );
    assert_eq!(
        http(addr, b"GET /readyz?probe=1 HTTP/1.0\n\n"),
        text("200 OK", "ready\n")
    );
    assert_eq!(
        http(addr, b"GET /nope HTTP/1.1\r\n\r\n"),
        text("404 Not Found", "not found\n")
    );
    assert_eq!(
        http(addr, b"GET  / HTTP/1.1\r\n\r\n"),
        text("400 Bad Request", "bad request\n")
    );
    let mut long = b"GET / HTTP/1.1\r\nX: ".to_vec();
    long.extend(std::iter::repeat_n(b'a', 9000));
    assert_eq!(http(addr, &long), text("400 Bad Request", "bad request\n"));
    assert_eq!(
        http(addr, b"POST /metrics HTTP/1.1\r\n\r\n"),
        "HTTP/1.1 405 Method Not Allowed\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: 19\r\nConnection: close\r\nAllow: GET, HEAD\r\n\r\nmethod not allowed\n"
    );
    let head = http(addr, b"HEAD /healthz HTTP/1.1\r\n\r\n");
    assert_eq!(head, text("200 OK", "ok\n").replace("ok\n", ""));
    let m = http(addr, b"GET /metrics HTTP/1.1\r\n\r\n");
    assert!(
        m.starts_with(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4; charset=utf-8\r\n"
        ),
        "{m}"
    );
    assert!(m.contains("\r\n\r\n# HELP ekacache_build_info "), "{m}");
    draining.store(true, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        http(addr, b"GET /readyz HTTP/1.1\r\n\r\n"),
        text("503 Service Unavailable", "draining\n")
    );
    // a connection that sends nothing is closed with no reply (after 5 s; not waited for here)
}

#[test]
fn drain_closes_idle_and_finishes_buffered_requests() {
    let srv = Central::start(
        r#""identities": [
            {"name": "ci", "token_sha256": "{CI}", "read": ["ci"], "write": "ci",
             "requests_per_second": 2},
            {"name": "ro", "token_sha256": "{RO}", "read": ["ci"]}
        ], "limits": {"throttle_max_ms": 2000}"#,
    );
    let mut idle = srv.session(RO);
    let mut hello = srv.connect();
    hello.send(b"HELLO 1\n");
    assert_eq!(hello.line(), "OK 1\n");
    // three pipelined GETs: two run at once, the third waits ~500 ms for a token; the drain
    // starts meanwhile, and all three lines were already received
    let mut busy = srv.session(CI);
    busy.send(b"GET o/1\nGET o/2\nGET o/3\n");
    assert_eq!(busy.line(), "MISS\n");
    srv.ctx.start_drain();
    assert!(srv.ctx.draining());
    assert!(idle.closed());
    assert!(hello.closed());
    assert_eq!(busy.line(), "MISS\n");
    assert_eq!(busy.line(), "MISS\n");
    assert!(busy.closed());
    let start = Instant::now();
    while srv.ctx.conns() != 0 {
        assert!(start.elapsed() < PATIENCE);
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn reload_swaps_tls_files_and_limits() {
    let srv = Central::start(IDENTITIES);
    let path = srv.dir.path().join("ekacache.json");
    let pathb = path.as_os_str().as_encoded_bytes().to_vec();
    let running = Config::load(&pathb).unwrap();
    let json = std::fs::read_to_string(&path).unwrap();
    let peer = |c: &Client| c.s.conn.peer_certificates().unwrap()[0].to_vec();
    let old = peer(&srv.connect());

    // a broken certificate: nothing changes, not even the limits
    let cert = srv.dir.path().join("cert.pem");
    let good = std::fs::read(&cert).unwrap();
    std::fs::write(&cert, b"junk").unwrap();
    let limited = json.replacen(
        "\"identities\"",
        "\"limits\": {\"max_connections\": 7, \"throttle_max_ms\": 5}, \"identities\"",
        1,
    );
    std::fs::write(&path, &limited).unwrap();
    ekacached::daemon::reload(&srv.ctx, &running, &pathb);
    let p = path.display();
    let c = cert.display();
    let logs = srv.logs();
    assert!(
        logs.iter()
            .any(|l| l.starts_with(&format!("reload {p}: tls cert {c}: "))),
        "{logs:?}"
    );
    assert_eq!(srv.ctx.limits().max_connections, 1024);
    std::fs::write(&cert, &good).unwrap();

    // a rotated certificate under the same name, and new limits
    let leaf = srv
        .pki
        .leaf("localhost", ExtendedKeyUsagePurpose::ServerAuth);
    std::fs::write(&cert, leaf.cert.pem()).unwrap();
    std::fs::write(srv.dir.path().join("key.pem"), leaf.key.serialize_pem()).unwrap();
    ekacached::daemon::reload(&srv.ctx, &running, &pathb);
    assert_eq!(srv.ctx.limits().max_connections, 7);
    assert_eq!(srv.ctx.limits().throttle_max, Duration::from_millis(5));
    let new = peer(&srv.connect());
    assert_ne!(old, new);
    assert_eq!(new, leaf.cert.der().to_vec());
    let logs = srv.logs();
    assert!(
        logs.contains(&format!("reload {p}: 3 identities")),
        "{logs:?}"
    );
    assert!(
        !logs.iter().any(|l| l.contains("need a restart")),
        "{logs:?}"
    );
}

/// A GET body sent while the client is not reading fills the socket; tokio-rustls then holds
/// the last records until the stream is flushed. Found by the R4 load test: without the flush
/// of the TLS stream after each request, the client waits for the tail forever.
#[test]
fn a_large_get_to_a_slow_reader_is_flushed_to_the_end() {
    let srv = Central::start(IDENTITIES);
    let mut ci = srv.session(CI);
    // the bug was a wait forever; a slow runner can take seconds over 24 MiB of TLS
    ci.s.sock
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let value = noise(24 << 20, 3);
    assert_eq!(ci.put("o/big", &value), "OK\n");
    for _ in 0..3 {
        ci.send(b"GET o/big\n");
        std::thread::sleep(Duration::from_millis(300));
        assert!(ci.reply_value().unwrap() == value);
    }
}
