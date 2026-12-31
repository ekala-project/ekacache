//! The `EKACACHED_CONFIG` file (`behaviors/ecd-remote.md` §Command line and environment, §The
//! config file, §Config errors, §Reload; adopted 2026-11-30).
//!
//! The file is parsed with serde into raw structs that refuse unknown fields, then checked into
//! [`Config`], whose fields are ready to use: addresses parsed, budgets in bytes, hashes as
//! bytes, timeouts as `Duration`s. Every problem is one message, which the caller prints as
//! `ecd: config <path>: <message>` (startup, exit 2) or logs as `reload <path>: <message>`.
//! Paths in the file are JSON strings, so they are UTF-8 (Q-REMOTE-6). The `upstream` section is
//! §Upstream §Config (R3a). The `local` section is §Local sockets and namespaces (adopted
//! 2026-12-23), with the Unix sockets' cap and timeouts (adopted Q-PROTO-9, 2026-12-31,
//! `ecd-protocol.md` §Limits and timeouts).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::net::SocketAddr;
use std::time::Duration;

use serde::Deserialize;

use crate::daemon::parse_budget;
use crate::gofs;

/// Default of `store.shards`.
pub const DEFAULT_SHARDS: u32 = 16;
/// Largest `store.shards`.
pub const MAX_SHARDS: u32 = 256;
const MAX_INT: u64 = (1 << 31) - 1;

/// A checked config file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub listen: Vec<Listener>,
    pub store: Option<StoreCfg>,
    pub identities: Vec<Identity>,
    pub limits: Limits,
    pub upstream: Option<UpstreamCfg>,
    /// the plain HTTP endpoint for metrics and health checks (§Admin endpoint, R4)
    pub admin_listen: Option<SocketAddr>,
    /// more Unix sockets and the local namespaces they read and write (§Local sockets and
    /// namespaces)
    pub local: Option<LocalCfg>,
}

/// The name that means the local role's own store, the one `ecd <socket>` serves.
pub const MAIN_NAMESPACE: &str = "main";
/// Default `size` of a local namespace: 10 GiB.
pub const DEFAULT_LOCAL_NS_SIZE: i64 = 10 << 30;

/// The `local` section (§Local sockets and namespaces).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalCfg {
    /// the declared namespaces, sorted by name; `main` is never among them
    pub namespaces: Vec<LocalNamespace>,
    /// the sockets besides the one on the command line, in config order
    pub sockets: Vec<LocalSocket>,
    /// the cap and timeouts of every local socket
    pub limits: LocalLimits,
}

/// The Unix sockets' connection cap and timeouts (adopted Q-PROTO-9, `ecd-protocol.md`
/// §Limits and timeouts). The defaults apply without a config too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalLimits {
    /// open connections on every local socket together
    pub max_connections: u32,
    /// waiting for a request line while the connection holds no slot token
    pub idle_timeout: Duration,
    /// one read or write inside a request, or of a reply, making no progress
    pub io_timeout: Duration,
}

impl Default for LocalLimits {
    fn default() -> LocalLimits {
        LocalLimits {
            max_connections: 8192,
            idle_timeout: Duration::from_millis(3_600_000),
            io_timeout: Duration::from_millis(60_000),
        }
    }
}

/// A local namespace: a store of its own with its own budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalNamespace {
    pub name: String,
    /// bytes, `0` = unbounded
    pub size: i64,
}

/// A Unix socket of the local role and what its connections may read and write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalSocket {
    pub path: Vec<u8>,
    /// namespaces GET and HAS search, in order (`main` or a declared namespace)
    pub read: Vec<String>,
    /// the namespace PUT stores into; `None`: PUTs are read, dropped and answered `OK`
    pub write: Option<String>,
}

/// The local role's link to central servers (§Upstream).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamCfg {
    /// 1 to [`MAX_UPSTREAMS`] servers, with the configured spelling (rendezvous hashing uses it)
    pub servers: Vec<(String, SocketAddr)>,
    pub ca: String,
    /// the client certificate and key
    pub cert: Option<(String, String)>,
    pub server_name: Option<String>,
    pub token_file: Option<String>,
    pub upload: bool,
    pub queue_entries: u32,
    pub connections: u32,
    pub deadline: Duration,
    pub breaker_failures: u32,
}

/// Most `upstream.servers`.
pub const MAX_UPSTREAMS: usize = 16;
/// Most `upstream.connections`.
pub const MAX_UPSTREAM_CONNECTIONS: u64 = 64;

/// One network listener.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listener {
    pub address: SocketAddr,
    pub tls: TlsFiles,
}

/// The PEM files of a listener.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsFiles {
    pub cert: String,
    pub key: String,
    pub client_ca: Option<String>,
}

/// The central store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreCfg {
    pub dir: Vec<u8>,
    /// total hot budget in bytes, `0` = unbounded
    pub size: i64,
    pub shards: u32,
    pub cold_dir: Option<Vec<u8>>,
    pub cold_size: i64,
}

/// Who may connect, and what they may read and write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub name: String,
    pub token_sha256: Option<[u8; 32]>,
    pub cert_dns: Option<String>,
    pub cert_sha256: Option<[u8; 32]>,
    /// namespaces GET and HAS search, in order
    pub read: Vec<String>,
    /// the namespace PUT writes; `None` = read-only
    pub write: Option<String>,
    /// `0` = only the global cap
    pub max_connections: u32,
    /// may send the purge verbs (`ecd-remote.md` §Purges)
    pub admin: bool,
    /// GET, HAS and PUT requests per second, `0` = unlimited (§Rate limits)
    pub requests_per_second: u32,
    /// value bytes per second, `0` = unlimited (§Rate limits)
    pub bytes_per_second: i64,
}

/// Timeouts and caps for every listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_connections: u32,
    pub handshake_timeout: Duration,
    pub idle_timeout: Duration,
    pub io_timeout: Duration,
    /// bytes, `0` = unlimited
    pub max_put_memory: i64,
    /// the longest wait for a rate limit before `ERR busy` (§Rate limits)
    pub throttle_max: Duration,
    /// the longest shutdown waits for connections and uploads (§Drain)
    pub drain_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            max_connections: 1024,
            handshake_timeout: Duration::from_millis(10_000),
            idle_timeout: Duration::from_millis(300_000),
            io_timeout: Duration::from_millis(30_000),
            max_put_memory: 1 << 30,
            throttle_max: Duration::from_millis(1000),
            drain_timeout: Duration::from_millis(10_000),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    #[serde(default)]
    listen: Vec<RawListener>,
    store: Option<RawStore>,
    #[serde(default)]
    identities: Vec<RawIdentity>,
    limits: Option<RawLimits>,
    upstream: Option<RawUpstream>,
    admin_listen: Option<String>,
    local: Option<RawLocal>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLocal {
    #[serde(default)]
    namespaces: BTreeMap<String, RawLocalNamespace>,
    #[serde(default)]
    sockets: Vec<RawLocalSocket>,
    max_connections: Option<u64>,
    idle_timeout_ms: Option<u64>,
    io_timeout_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLocalNamespace {
    size: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLocalSocket {
    path: String,
    read: Option<Vec<String>>,
    write: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawUpstream {
    servers: Vec<String>,
    tls: RawUpstreamTls,
    token_file: Option<String>,
    upload: Option<bool>,
    queue_entries: Option<u64>,
    connections: Option<u64>,
    deadline_ms: Option<u64>,
    breaker_failures: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawUpstreamTls {
    ca: String,
    cert: Option<String>,
    key: Option<String>,
    server_name: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawListener {
    address: String,
    tls: RawTls,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTls {
    cert: String,
    key: String,
    client_ca: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStore {
    dir: String,
    size: Option<String>,
    shards: Option<u64>,
    cold_dir: Option<String>,
    cold_size: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawIdentity {
    name: String,
    token_sha256: Option<String>,
    cert_dns: Option<String>,
    cert_sha256: Option<String>,
    #[serde(default)]
    read: Vec<String>,
    write: Option<String>,
    max_connections: Option<u64>,
    #[serde(default)]
    admin: bool,
    requests_per_second: Option<u64>,
    bytes_per_second: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLimits {
    max_connections: Option<u64>,
    handshake_timeout_ms: Option<u64>,
    idle_timeout_ms: Option<u64>,
    io_timeout_ms: Option<u64>,
    max_put_memory: Option<String>,
    throttle_max_ms: Option<u64>,
    drain_timeout_ms: Option<u64>,
}

impl Config {
    /// Read and check the file at `path`.
    pub fn load(path: &[u8]) -> Result<Config, Vec<u8>> {
        let mut text = Vec::new();
        gofs::open(path)
            .and_then(|mut f| {
                f.read_to_end(&mut text)
                    .map_err(|e| crate::goerr::GoErr::path("read", path, &e))
            })
            .map_err(|e| e.text())?;
        Config::parse(&text)
    }

    /// Check the JSON text of a config file.
    pub fn parse(text: &[u8]) -> Result<Config, Vec<u8>> {
        let raw: RawConfig =
            serde_json::from_slice(text).map_err(|e| e.to_string().into_bytes())?;
        check(raw).map_err(String::into_bytes)
    }

    /// The identity named `name`.
    pub fn identity(&self, name: &str) -> Option<&Identity> {
        self.identities.iter().find(|i| i.name == name)
    }
}

fn check(raw: RawConfig) -> Result<Config, String> {
    if !raw.listen.is_empty() && raw.store.is_none() {
        return Err("listen needs a store".into());
    }
    let listen = raw
        .listen
        .into_iter()
        .map(|l| {
            let address: SocketAddr = l
                .address
                .parse()
                .map_err(|_| format!("listen address \"{}\": want ip:port", l.address))?;
            Ok(Listener {
                address,
                tls: TlsFiles {
                    cert: l.tls.cert,
                    key: l.tls.key,
                    client_ca: l.tls.client_ca,
                },
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    let store = raw.store.map(check_store).transpose()?;
    let identities = check_identities(raw.identities)?;
    let limits = raw
        .limits
        .as_ref()
        .map_or(Ok(Limits::default()), check_limits)?;
    let upstream = raw.upstream.map(check_upstream).transpose()?;
    let admin_listen = raw
        .admin_listen
        .map(|a| {
            a.parse::<SocketAddr>()
                .map_err(|_| format!("admin_listen address \"{a}\": want ip:port"))
        })
        .transpose()?;
    let local = raw.local.map(check_local).transpose()?;
    Ok(Config {
        listen,
        store,
        identities,
        limits,
        upstream,
        admin_listen,
        local,
    })
}

/// §Local sockets and namespaces: names, budgets, paths, and every namespace a socket names
/// declared (or `main`).
fn check_local(l: RawLocal) -> Result<LocalCfg, String> {
    let mut namespaces = Vec::new();
    for (name, ns) in l.namespaces {
        if name == MAIN_NAMESPACE {
            return Err(format!("local namespace \"{name}\": reserved"));
        }
        if !good_namespace(&name) {
            return Err(format!("local namespace \"{name}\": bad name"));
        }
        let section = format!("local namespace \"{name}\"");
        let size = budget(&section, "size", ns.size.as_deref(), DEFAULT_LOCAL_NS_SIZE)?;
        namespaces.push(LocalNamespace { name, size });
    }
    let known = |n: &str| n == MAIN_NAMESPACE || namespaces.iter().any(|ns| ns.name == n);
    let mut paths = HashSet::new();
    let mut sockets = Vec::new();
    for s in l.sockets {
        let p = &s.path;
        if p.is_empty() || p.contains('\0') {
            return Err(format!("local socket \"{p}\": bad path"));
        }
        if !paths.insert(p.clone()) {
            return Err(format!("local socket \"{p}\": duplicate path"));
        }
        let read = s.read.unwrap_or_else(|| vec![MAIN_NAMESPACE.to_owned()]);
        for n in read.iter().chain(&s.write) {
            if !known(n) {
                return Err(format!("local socket \"{p}\": unknown namespace \"{n}\""));
            }
        }
        sockets.push(LocalSocket {
            path: s.path.into_bytes(),
            read,
            write: s.write,
        });
    }
    // adopted Q-PROTO-9: integers as in §Limits
    let d = LocalLimits::default();
    let int = |field: &str, v: Option<u64>, default: u64| -> Result<u64, String> {
        match v {
            None => Ok(default),
            Some(n) if (1..=MAX_INT).contains(&n) => Ok(n),
            Some(_) => Err(format!("local {field}: out of range")),
        }
    };
    let ms = |field: &str, v: Option<u64>, default: Duration| -> Result<Duration, String> {
        int(field, v, default.as_millis() as u64).map(Duration::from_millis)
    };
    let limits = LocalLimits {
        max_connections: int(
            "max_connections",
            l.max_connections,
            u64::from(d.max_connections),
        )? as u32,
        idle_timeout: ms("idle_timeout_ms", l.idle_timeout_ms, d.idle_timeout)?,
        io_timeout: ms("io_timeout_ms", l.io_timeout_ms, d.io_timeout)?,
    };
    Ok(LocalCfg {
        namespaces,
        sockets,
        limits,
    })
}

fn check_upstream(u: RawUpstream) -> Result<UpstreamCfg, String> {
    if u.servers.is_empty() || u.servers.len() > MAX_UPSTREAMS {
        return Err(format!("upstream servers: want 1..{MAX_UPSTREAMS} entries"));
    }
    let servers = u
        .servers
        .into_iter()
        .map(|a| match a.parse::<SocketAddr>() {
            Ok(addr) => Ok((a, addr)),
            Err(_) => Err(format!("upstream server \"{a}\": want ip:port")),
        })
        .collect::<Result<Vec<_>, String>>()?;
    let cert = match (u.tls.cert, u.tls.key) {
        (Some(c), Some(k)) => Some((c, k)),
        (None, None) => None,
        _ => return Err("upstream tls: cert and key go together".into()),
    };
    if let Some(n) = &u.tls.server_name
        && rustls::pki_types::DnsName::try_from(n.as_str()).is_err()
    {
        return Err(format!("upstream tls server_name \"{n}\": not a DNS name"));
    }
    let int = |field: &str, v: Option<u64>, default: u64, max: u64| -> Result<u32, String> {
        match v {
            None => Ok(default as u32),
            Some(n) if (1..=max).contains(&n) => Ok(n as u32),
            Some(_) => Err(format!("upstream {field}: out of range")),
        }
    };
    Ok(UpstreamCfg {
        servers,
        ca: u.tls.ca,
        cert,
        server_name: u.tls.server_name,
        token_file: u.token_file,
        upload: u.upload.unwrap_or(true),
        queue_entries: int("queue_entries", u.queue_entries, 10_000, MAX_INT)?,
        connections: int("connections", u.connections, 4, MAX_UPSTREAM_CONNECTIONS)?,
        deadline: Duration::from_millis(u64::from(int(
            "deadline_ms",
            u.deadline_ms,
            2000,
            MAX_INT,
        )?)),
        breaker_failures: int("breaker_failures", u.breaker_failures, 5, MAX_INT)?,
    })
}

fn budget(section: &str, field: &str, v: Option<&str>, default: i64) -> Result<i64, String> {
    let Some(v) = v else {
        return Ok(default);
    };
    parse_budget(v.as_bytes())
        .ok_or_else(|| format!("{section} {field} \"{v}\": want <n>[M|G|T], 0 = unbounded"))
}

fn check_store(s: RawStore) -> Result<StoreCfg, String> {
    let shards = s.shards.unwrap_or(u64::from(DEFAULT_SHARDS));
    if !(1..=u64::from(MAX_SHARDS)).contains(&shards) {
        return Err(format!("store shards {shards}: want 1..{MAX_SHARDS}"));
    }
    Ok(StoreCfg {
        dir: s.dir.into_bytes(),
        size: budget("store", "size", s.size.as_deref(), 50 << 30)?,
        shards: shards as u32,
        cold_dir: s.cold_dir.map(String::into_bytes),
        cold_size: budget("store", "cold_size", s.cold_size.as_deref(), 0)?,
    })
}

fn check_limits(l: &RawLimits) -> Result<Limits, String> {
    let d = Limits::default();
    let int = |field: &str, v: Option<u64>, default: u64| -> Result<u64, String> {
        match v {
            None => Ok(default),
            Some(n) if (1..=MAX_INT).contains(&n) => Ok(n),
            Some(_) => Err(format!("limits {field}: out of range")),
        }
    };
    let ms = |field: &str, v: Option<u64>, default: Duration| -> Result<Duration, String> {
        int(field, v, default.as_millis() as u64).map(Duration::from_millis)
    };
    Ok(Limits {
        max_connections: int(
            "max_connections",
            l.max_connections,
            u64::from(d.max_connections),
        )? as u32,
        handshake_timeout: ms(
            "handshake_timeout_ms",
            l.handshake_timeout_ms,
            d.handshake_timeout,
        )?,
        idle_timeout: ms("idle_timeout_ms", l.idle_timeout_ms, d.idle_timeout)?,
        io_timeout: ms("io_timeout_ms", l.io_timeout_ms, d.io_timeout)?,
        max_put_memory: budget(
            "limits",
            "max_put_memory",
            l.max_put_memory.as_deref(),
            d.max_put_memory,
        )?,
        throttle_max: ms("throttle_max_ms", l.throttle_max_ms, d.throttle_max)?,
        drain_timeout: ms("drain_timeout_ms", l.drain_timeout_ms, d.drain_timeout)?,
    })
}

/// `[A-Za-z0-9._-]{1,64}`.
pub fn good_name(n: &str) -> bool {
    (1..=64).contains(&n.len())
        && n.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// `[a-z0-9][a-z0-9._-]{0,63}`.
pub fn good_namespace(n: &str) -> bool {
    let b = n.as_bytes();
    (1..=64).contains(&b.len())
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter().all(|&c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-')
        })
}

/// 64 lowercase hex digits as 32 bytes.
fn hex32(s: &str) -> Option<[u8; 32]> {
    let b = s.as_bytes();
    if b.len() != 64 {
        return None;
    }
    let nib = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = nib(b[2 * i])? << 4 | nib(b[2 * i + 1])?;
    }
    Some(out)
}

fn check_identities(raw: Vec<RawIdentity>) -> Result<Vec<Identity>, String> {
    let mut names: HashSet<String> = HashSet::new();
    let mut tokens: HashMap<[u8; 32], String> = HashMap::new();
    let mut certs: HashMap<[u8; 32], String> = HashMap::new();
    let mut out = Vec::with_capacity(raw.len());
    for r in raw {
        let n = r.name;
        if !good_name(&n) {
            return Err(format!("identity \"{n}\": bad name"));
        }
        if !names.insert(n.clone()) {
            return Err(format!("identity \"{n}\": duplicate name"));
        }
        if r.token_sha256.is_none() && r.cert_dns.is_none() && r.cert_sha256.is_none() {
            return Err(format!(
                "identity \"{n}\": needs token_sha256, cert_dns or cert_sha256"
            ));
        }
        let hash = |field: &str,
                    v: Option<&str>,
                    seen: &mut HashMap<[u8; 32], String>|
         -> Result<Option<[u8; 32]>, String> {
            let Some(v) = v else {
                return Ok(None);
            };
            let h = hex32(v).ok_or_else(|| {
                format!("identity \"{n}\": {field} must be 64 lowercase hex digits")
            })?;
            if let Some(other) = seen.insert(h, n.clone()) {
                return Err(format!(
                    "identity \"{n}\": {field} already used by \"{other}\""
                ));
            }
            Ok(Some(h))
        };
        let token_sha256 = hash("token_sha256", r.token_sha256.as_deref(), &mut tokens)?;
        let cert_sha256 = hash("cert_sha256", r.cert_sha256.as_deref(), &mut certs)?;
        if let Some(d) = &r.cert_dns
            && rustls::pki_types::DnsName::try_from(d.as_str()).is_err()
        {
            return Err(format!("identity \"{n}\": bad cert_dns \"{d}\""));
        }
        for ns in r.read.iter().chain(r.write.iter()) {
            if !good_namespace(ns) {
                return Err(format!("identity \"{n}\": bad namespace \"{ns}\""));
            }
        }
        let max_connections = match r.max_connections {
            None => 0,
            Some(m) if m <= MAX_INT => m as u32,
            Some(_) => return Err(format!("identity \"{n}\": max_connections out of range")),
        };
        let requests_per_second = match r.requests_per_second {
            None => 0,
            Some(m) if m <= MAX_INT => m as u32,
            Some(_) => {
                return Err(format!(
                    "identity \"{n}\": requests_per_second out of range"
                ));
            }
        };
        let bytes_per_second = budget(
            &format!("identity \"{n}\""),
            "bytes_per_second",
            r.bytes_per_second.as_deref(),
            0,
        )?;
        out.push(Identity {
            name: n,
            token_sha256,
            cert_dns: r.cert_dns,
            cert_sha256,
            read: r.read,
            write: r.write,
            max_connections,
            admin: r.admin,
            requests_per_second,
            bytes_per_second,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: &str = "a8572351faaa77afbb7861be9a42c2b1e3c25d90eb62e11a46fb865148977525";

    fn err(text: &str) -> String {
        String::from_utf8(Config::parse(text.as_bytes()).unwrap_err()).unwrap_or_default()
    }

    fn ident(fields: &str) -> String {
        format!(r#"{{"identities": [{{"name": "a", {fields}}}]}}"#)
    }

    #[test]
    fn r4_fields() {
        let c = Config::parse(
            br#"{"admin_listen": "127.0.0.1:9643",
                 "limits": {"throttle_max_ms": 250, "drain_timeout_ms": 5000},
                 "identities": [{"name": "a", "cert_dns": "a.example",
                                 "requests_per_second": 100, "bytes_per_second": "10M"}]}"#,
        )
        .unwrap();
        assert_eq!(c.admin_listen, Some("127.0.0.1:9643".parse().unwrap()));
        assert_eq!(c.limits.throttle_max, Duration::from_millis(250));
        assert_eq!(c.limits.drain_timeout, Duration::from_millis(5000));
        assert_eq!(c.identities[0].requests_per_second, 100);
        assert_eq!(c.identities[0].bytes_per_second, 10 << 20);
        assert_eq!(Limits::default().drain_timeout, Duration::from_secs(10));
        assert_eq!(
            err(r#"{"admin_listen": "localhost:1"}"#),
            r#"admin_listen address "localhost:1": want ip:port"#
        );
        assert_eq!(
            err(&ident(
                r#""token_sha256": "a8572351faaa77afbb7861be9a42c2b1e3c25d90eb62e11a46fb865148977525", "requests_per_second": 2147483648"#
            )),
            r#"identity "a": requests_per_second out of range"#
        );
        assert_eq!(
            err(&ident(
                r#""cert_dns": "a.example", "bytes_per_second": "1K""#
            )),
            r#"identity "a" bytes_per_second "1K": want <n>[M|G|T], 0 = unbounded"#
        );
        assert_eq!(
            err(r#"{"limits": {"drain_timeout_ms": 0}}"#),
            "limits drain_timeout_ms: out of range"
        );
    }

    #[test]
    fn empty_config_has_defaults() {
        let c = Config::parse(b"{}").unwrap();
        assert!(c.listen.is_empty() && c.store.is_none() && c.identities.is_empty());
        assert_eq!(c.limits, Limits::default());
        assert_eq!(c.limits.max_put_memory, 1 << 30);
    }

    #[test]
    fn full_config() {
        let c = Config::parse(
            format!(
                r#"{{
              "listen": [{{"address": "[::1]:7420",
                          "tls": {{"cert": "c.pem", "key": "k.pem", "client_ca": "ca.pem"}}}}],
              "store": {{"dir": "/srv/ec", "size": "2T", "shards": 4,
                         "cold_dir": "/cold", "cold_size": "500"}},
              "identities": [
                {{"name": "ci", "token_sha256": "{H}", "read": ["ci"], "write": "ci"}},
                {{"name": "host-a.x_1", "cert_dns": "a.example", "read": ["ci", "host-a"],
                  "write": "host-a", "max_connections": 8}}
              ],
              "limits": {{"max_connections": 10, "idle_timeout_ms": 5, "max_put_memory": "0"}}
            }}"#
            )
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(c.listen[0].address, "[::1]:7420".parse().unwrap());
        assert_eq!(c.listen[0].tls.client_ca.as_deref(), Some("ca.pem"));
        let s = c.store.as_ref().unwrap();
        assert_eq!((s.size, s.shards, s.cold_size), (2 << 40, 4, 500 << 30));
        assert_eq!(c.identities[0].token_sha256.unwrap()[0], 0xa8);
        assert_eq!(c.identity("host-a.x_1").unwrap().max_connections, 8);
        assert_eq!(c.identity("host-a.x_1").unwrap().read, ["ci", "host-a"]);
        assert_eq!(c.limits.max_connections, 10);
        assert_eq!(c.limits.idle_timeout, Duration::from_millis(5));
        assert_eq!(c.limits.io_timeout, Duration::from_millis(30_000));
        assert_eq!(c.limits.max_put_memory, 0);
    }

    #[test]
    fn messages() {
        let tls = r#""tls": {"cert": "c", "key": "k"}"#;
        assert_eq!(
            err(&format!(
                r#"{{"listen": [{{"address": "1.2.3.4:5", {tls}}}]}}"#
            )),
            "listen needs a store"
        );
        assert_eq!(
            err(&format!(
                r#"{{"listen": [{{"address": "localhost:5", {tls}}}], "store": {{"dir": "d"}}}}"#
            )),
            "listen address \"localhost:5\": want ip:port"
        );
        assert_eq!(
            err(r#"{"store": {"dir": "d", "size": "5X"}}"#),
            "store size \"5X\": want <n>[M|G|T], 0 = unbounded"
        );
        assert_eq!(
            err(r#"{"store": {"dir": "d", "cold_size": "-1"}}"#),
            "store cold_size \"-1\": want <n>[M|G|T], 0 = unbounded"
        );
        assert_eq!(
            err(r#"{"limits": {"max_put_memory": ""}}"#),
            "limits max_put_memory \"\": want <n>[M|G|T], 0 = unbounded"
        );
        assert_eq!(
            err(r#"{"store": {"dir": "d", "shards": 0}}"#),
            "store shards 0: want 1..256"
        );
        assert_eq!(
            err(r#"{"store": {"dir": "d", "shards": 257}}"#),
            "store shards 257: want 1..256"
        );
        assert_eq!(
            err(r#"{"identities": [{"name": "a b", "cert_dns": "x"}]}"#),
            "identity \"a b\": bad name"
        );
        assert_eq!(
            err(&format!(
                r#"{{"identities": [{{"name": "a", "cert_dns": "x"}}, {{"name": "a", "token_sha256": "{H}"}}]}}"#
            )),
            "identity \"a\": duplicate name"
        );
        assert_eq!(
            err(&ident(r#""read": ["ci"]"#)),
            "identity \"a\": needs token_sha256, cert_dns or cert_sha256"
        );
        assert_eq!(
            err(&ident(&format!(
                r#""token_sha256": "{}""#,
                H.to_uppercase()
            ))),
            "identity \"a\": token_sha256 must be 64 lowercase hex digits"
        );
        assert_eq!(
            err(&ident(r#""cert_sha256": "00""#)),
            "identity \"a\": cert_sha256 must be 64 lowercase hex digits"
        );
        assert_eq!(
            err(&format!(
                r#"{{"identities": [{{"name": "a", "token_sha256": "{H}"}}, {{"name": "b", "token_sha256": "{H}"}}]}}"#
            )),
            "identity \"b\": token_sha256 already used by \"a\""
        );
        assert_eq!(
            err(&ident(r#""cert_dns": "x", "read": ["CI"]"#)),
            "identity \"a\": bad namespace \"CI\""
        );
        assert_eq!(
            err(&ident(r#""cert_dns": "x", "write": "-pr""#)),
            "identity \"a\": bad namespace \"-pr\""
        );
        assert_eq!(
            err(&ident(r#""cert_dns": "not a name""#)),
            "identity \"a\": bad cert_dns \"not a name\""
        );
        assert_eq!(
            err(r#"{"limits": {"io_timeout_ms": 0}}"#),
            "limits io_timeout_ms: out of range"
        );
        assert_eq!(
            err(r#"{"limits": {"max_connections": 2147483648}}"#),
            "limits max_connections: out of range"
        );
        // serde's own messages for the rest (informative)
        assert!(err(r#"{"listen": [], "bogus": 1}"#).starts_with("unknown field `bogus`"));
        assert!(err("{").contains("EOF"));
    }

    #[test]
    fn upstream_section() {
        let c = Config::parse(
            br#"{"upstream": {"servers": ["10.0.0.5:7643", "[::1]:1"],
                 "tls": {"ca": "ca.pem", "cert": "c.pem", "key": "k.pem", "server_name": "cache.example"},
                 "token_file": "t", "upload": false, "connections": 64}}"#,
        )
        .unwrap();
        let u = c.upstream.unwrap();
        assert_eq!(u.servers[0].0, "10.0.0.5:7643");
        assert_eq!(u.servers[1].1, "[::1]:1".parse().unwrap());
        assert_eq!(u.cert, Some(("c.pem".into(), "k.pem".into())));
        assert!(!u.upload);
        assert_eq!(
            (
                u.queue_entries,
                u.connections,
                u.deadline,
                u.breaker_failures
            ),
            (10_000, 64, Duration::from_millis(2000), 5)
        );
        let up = |body: &str| err(&format!(r#"{{"upstream": {{{body}}}}}"#));
        assert_eq!(
            up(r#""servers": [], "tls": {"ca": "c"}"#),
            "upstream servers: want 1..16 entries"
        );
        let many = vec!["\"1.1.1.1:1\""; 17].join(",");
        assert_eq!(
            up(&format!(r#""servers": [{many}], "tls": {{"ca": "c"}}"#)),
            "upstream servers: want 1..16 entries"
        );
        assert_eq!(
            up(r#""servers": ["cache:1"], "tls": {"ca": "c"}"#),
            "upstream server \"cache:1\": want ip:port"
        );
        assert_eq!(
            up(r#""servers": ["1.1.1.1:1"], "tls": {"ca": "c", "cert": "x"}"#),
            "upstream tls: cert and key go together"
        );
        assert_eq!(
            up(r#""servers": ["1.1.1.1:1"], "tls": {"ca": "c", "server_name": "a b"}"#),
            "upstream tls server_name \"a b\": not a DNS name"
        );
        assert_eq!(
            up(r#""servers": ["1.1.1.1:1"], "tls": {"ca": "c"}, "connections": 65"#),
            "upstream connections: out of range"
        );
        assert_eq!(
            up(r#""servers": ["1.1.1.1:1"], "tls": {"ca": "c"}, "deadline_ms": 0"#),
            "upstream deadline_ms: out of range"
        );
    }

    #[test]
    fn local_section() {
        let c = Config::parse(
            br#"{"local": {
                 "namespaces": {"scratch": {"size": "2G"}, "pr": {}},
                 "sockets": [
                   {"path": "/run/u/socket", "read": ["main", "scratch"], "write": "scratch"},
                   {"path": "/run/r/socket"}]}}"#,
        )
        .unwrap();
        let l = c.local.unwrap();
        assert_eq!(
            l.namespaces,
            vec![
                LocalNamespace {
                    name: "pr".into(),
                    size: DEFAULT_LOCAL_NS_SIZE
                },
                LocalNamespace {
                    name: "scratch".into(),
                    size: 2 << 30
                },
            ]
        );
        assert_eq!(l.sockets[0].path, b"/run/u/socket");
        assert_eq!(l.sockets[0].read, vec!["main", "scratch"]);
        assert_eq!(l.sockets[0].write.as_deref(), Some("scratch"));
        // defaults: read main, write nothing
        assert_eq!(l.sockets[1].read, vec!["main"]);
        assert_eq!(l.sockets[1].write, None);
        assert_eq!(Config::parse(b"{}").unwrap().local, None);

        let local = |body: &str| err(&format!(r#"{{"local": {{{body}}}}}"#));
        assert_eq!(
            local(r#""namespaces": {"main": {}}"#),
            "local namespace \"main\": reserved"
        );
        assert_eq!(
            local(r#""namespaces": {"Bad": {}}"#),
            "local namespace \"Bad\": bad name"
        );
        assert_eq!(
            local(r#""namespaces": {"s": {"size": "x"}}"#),
            "local namespace \"s\" size \"x\": want <n>[M|G|T], 0 = unbounded"
        );
        assert_eq!(
            local(r#""sockets": [{"path": ""}]"#),
            "local socket \"\": bad path"
        );
        assert_eq!(
            local(r#""sockets": [{"path": "/a"}, {"path": "/a"}]"#),
            "local socket \"/a\": duplicate path"
        );
        assert_eq!(
            local(r#""sockets": [{"path": "/a", "read": ["scratch"]}]"#),
            "local socket \"/a\": unknown namespace \"scratch\""
        );
        assert_eq!(
            local(r#""sockets": [{"path": "/a", "write": "x"}]"#),
            "local socket \"/a\": unknown namespace \"x\""
        );
        assert!(local(r#""sockets": [{"path": "/a", "mode": 1}]"#).starts_with("unknown field"));
    }

    /// Adopted Q-PROTO-9 (`ecd-protocol.md` §Limits and timeouts): the Unix sockets' cap and
    /// timeouts, their defaults, and their range check.
    #[test]
    fn local_limits() {
        let d = LocalLimits::default();
        assert_eq!(d.max_connections, 8192);
        assert_eq!(d.idle_timeout, Duration::from_secs(3600));
        assert_eq!(d.io_timeout, Duration::from_secs(60));
        let c = Config::parse(br#"{"local": {}}"#).unwrap();
        assert_eq!(c.local.unwrap().limits, d);
        let c = Config::parse(
            br#"{"local": {"max_connections": 3, "idle_timeout_ms": 250, "io_timeout_ms": 100}}"#,
        )
        .unwrap();
        assert_eq!(
            c.local.unwrap().limits,
            LocalLimits {
                max_connections: 3,
                idle_timeout: Duration::from_millis(250),
                io_timeout: Duration::from_millis(100),
            }
        );
        for (field, v) in [
            ("max_connections", "0"),
            ("idle_timeout_ms", "0"),
            ("io_timeout_ms", "2147483648"),
        ] {
            assert_eq!(
                err(&format!(r#"{{"local": {{"{field}": {v}}}}}"#)),
                format!("local {field}: out of range")
            );
        }
    }

    #[test]
    fn unreadable_file() {
        let e = Config::load(b"/nonexistent/ekacache.json").unwrap_err();
        assert_eq!(
            String::from_utf8(e).unwrap(),
            "open /nonexistent/ekacache.json: no such file or directory"
        );
    }

    #[test]
    fn namespaces() {
        for ok in ["ci", "0", "pr-123", "a.b_c", &"x".repeat(64)] {
            assert!(good_namespace(ok), "{ok}");
        }
        for bad in ["", "Ci", "_a", "a/b", "a b", &"x".repeat(65)] {
            assert!(!good_namespace(bad), "{bad}");
        }
    }
}
