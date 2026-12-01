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
        let ctx = Arc::new(NetCtx::new(store, cfg.identities, cfg.limits, log));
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
        rt.spawn(async move { net::accept_loop(&listener, tls, &c, &s).await });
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

    /// A TLS client, handshake done (with ALPN `ekacache/2`).
    fn connect(&self) -> Client {
        self.connect_cert(None)
    }

    fn connect_cert(&self, cert: Option<&Leaf>) -> Client {
        Client::new(self.addr, self.client_config(cert, &[b"ekacache/2"])).unwrap()
    }

    /// HELLO, then AUTH with `token`.
    fn session(&self, token: &str) -> Client {
        let mut c = self.connect();
        c.send(format!("HELLO 2\nAUTH {token}\n").as_bytes());
        assert_eq!(c.line(), "OK 2\n");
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

    fn put(&mut self, key: &str, val: &[u8]) -> String {
        let mut req = format!("PUT {key} {}\n", val.len()).into_bytes();
        req.extend_from_slice(val);
        self.send(&req);
        self.line()
    }

    fn get(&mut self, key: &str) -> Option<Vec<u8>> {
        self.send(format!("GET {key}\n").as_bytes());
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

const IDENTITIES: &str = r#""identities": [
    {"name": "ci", "token_sha256": "{CI}", "read": ["ci"], "write": "ci"},
    {"name": "pr1", "token_sha256": "{PR}", "read": ["ci", "pr1"], "write": "pr1"},
    {"name": "ro", "token_sha256": "{RO}", "read": ["ci"]}
]"#;

#[test]
fn namespaces_isolate_writers_and_reads_follow_the_list() {
    let srv = Central::start(IDENTITIES);
    let mut ci = srv.connect();
    ci.send(format!("HELLO 7\nAUTH {CI}\n").as_bytes());
    assert_eq!(ci.line(), "OK 2\n");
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
            "gets=5 hits=4 puts=3 conns=3 refused=0 tls_errors=0 busy=0 denied=1 keys=3 "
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
        (b"HELLO 1\n", &["ERR version\n"]),
        (b"HELLO 0\n", &["ERR version\n"]),
        (b"HELLO 02\n", &["ERR hello\n"]),
        (b"HELLO 2\nGET k\n", &["OK 2\n", "ERR auth\n"]),
        (b"HELLO 2\nAUTH wrong\n", &["OK 2\n", "ERR denied\n"]),
        (b"HELLO 2\nHELLO 2\n", &["OK 2\n", "ERR auth\n"]),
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
        ("HELLO 2\n", "ERR badreq\n"),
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

#[test]
fn large_values_are_spooled_and_pipelined() {
    let srv = Central::start(IDENTITIES);
    let mut c = srv.session(CI);
    let big: Vec<u8> = (0u32..(5 << 20) + 3).map(|i| (i % 251) as u8).collect();
    let mut req = format!("PUT big {}\n", big.len()).into_bytes();
    req.extend_from_slice(&big);
    req.extend_from_slice(b"PUT small 2\nhiGET small\nGET big\nGET nope\n");
    c.send(&req);
    assert_eq!(c.line(), "OK\n");
    assert_eq!(c.line(), "OK\n");
    assert_eq!(c.line(), "OK 2\n");
    assert_eq!(c.exact(2), b"hi");
    assert_eq!(c.line(), format!("OK {}\n", big.len()));
    assert!(c.exact(big.len()) == big);
    assert_eq!(c.line(), "MISS\n");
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
    host_a_conn.send(b"HELLO 2\n");
    assert_eq!(host_a_conn.line(), "OK 2\n");
    assert_eq!(host_a_conn.put("o/x", b"a"), "OK\n");

    let mut pin_conn = srv.connect_cert(Some(&pinned));
    pin_conn.send(b"HELLO 2\n");
    assert_eq!(pin_conn.line(), "OK 2\n");
    assert_eq!(pin_conn.get("o/x").unwrap(), b"a");
    assert_eq!(pin_conn.put("o/y", b"b"), "ERR denied\n");

    // a verified certificate that maps to nothing must still AUTH
    let mut other_conn = srv.connect_cert(Some(&other));
    other_conn.send(b"HELLO 2\nGET o/x\n");
    assert_eq!(other_conn.line(), "OK 2\n");
    assert_eq!(other_conn.line(), "ERR auth\n");
    let mut other_conn = srv.connect_cert(Some(&other));
    other_conn.send(format!("HELLO 2\nAUTH {CI}\n").as_bytes());
    assert_eq!(other_conn.line(), "OK 2\n");
    assert_eq!(other_conn.line(), "OK ci\n");

    // a certificate from another CA fails the handshake
    let rogue_ca = Pki::new("rogue");
    let rogue = rogue_ca.leaf("host-a.example", ExtendedKeyUsagePurpose::ClientAuth);
    let res = Client::new(srv.addr, srv.client_config(Some(&rogue), &[b"ekacache/2"])).and_then(
        |mut c| {
            // TLS 1.3: the client learns of the rejection on its first read
            c.s.write_all(b"HELLO 2\n")?;
            let mut b = [0u8; 16];
            c.s.read(&mut b)
        },
    );
    assert!(!matches!(res, Ok(n) if n > 0), "{res:?}");
    // ALPN other than ekacache/2
    let res = Client::new(srv.addr, srv.client_config(None, &[b"h2"]));
    assert!(res.is_err());
    // no ALPN at all is accepted
    let mut no_alpn = Client::new(srv.addr, srv.client_config(None, &[])).unwrap();
    no_alpn.send(b"HELLO 2\n");
    assert_eq!(no_alpn.line(), "OK 2\n");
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
    assert_eq!(c.put("o/big", &vec![7u8; 2 << 20]), "ERR busy\n");
    assert_eq!(c.put("o/small", &[1u8; 1000]), "OK\n");
    // 4 MiB and more is spooled and does not count
    assert_eq!(c.put("o/spooled", &vec![2u8; 4 << 20]), "OK\n");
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
    c.send(b"HELLO 2\n");
    assert_eq!(c.line(), "OK 2\n");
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
    b.send(format!("HELLO 2\nAUTH {CI}\n").as_bytes());
    assert_eq!(b.line(), "OK 2\n");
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
    assert!(Client::new(srv.addr, srv.client_config(None, &[b"ekacache/2"])).is_err());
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
            "reload {p}: listen, store and limits need a restart"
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
