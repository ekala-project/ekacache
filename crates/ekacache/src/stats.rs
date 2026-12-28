//! `ec stats [--admin <ip:port>]` (`behaviors/ec-cache-commands.md §ec stats`, ADOPTED
//! 2026-12-23): ecd's figures for a person to read.
//!
//! - §Grammar: [`run`].
//! - §Admin address: `--admin`, else `admin_listen` from `EKACACHED_CONFIG`, or from
//!   `/etc/ekacache/ecd.json` when `EKACACHE_SOCK` is unset ([`config_file`],
//!   [`admin_listen`]), with an unspecified IP made loopback.
//! - §Reading /metrics: one HTTP/1.1 `GET` to the admin endpoint (`ecd-remote.md §Admin
//!   endpoint`), its body parsed by [`Page::parse`] (`ecd-remote.md §Metrics`).
//! - §Reading STATS: the socket's `STATS` line (`ecd-protocol.md §STATS`), [`Stats::parse`].
//! - §Output: [`render_page`] and [`render_stats`], with the query outcomes (adopted
//!   2026-12-27, `ecd-protocol.md §Query outcomes`) and the time saved (adopted 2026-12-28,
//!   `ecd-protocol.md §Time saved`) in [`queries`].
//!
//! Everything here runs only when asked for; the compile path never reaches it.

use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ekacache_core::bytes::{concat, find, os_path, parse_uint};

use crate::Ctx;
use crate::client::Client;

/// The usage text (§Grammar).
pub const USAGE: &[u8] = b"usage: ec stats [--admin <ip:port>]\n";
/// The default daemon's config file, where the NixOS module links it (§Admin address).
const DEFAULT_CONFIG: &[u8] = b"/etc/ekacache/ecd.json";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// Each read and the write of the request.
const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// The most of a `/metrics` reply that is kept.
const MAX_REPLY: usize = 16 << 20;

/// `ec stats …` (§Grammar): 0 after a report, 1 when there are no figures, 2 for a usage error.
pub fn run(args: &[Vec<u8>], ctx: &mut Ctx) -> i32 {
    let admin = match args {
        [] => config_file(ctx).and_then(config_admin),
        [flag] if flag == b"--help" || flag == b"-h" => {
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(USAGE);
            let _ = out.flush();
            return 0;
        }
        [flag, addr] if flag == b"--admin" => {
            let Some(a) = parse_addr(addr) else {
                warn(&[b"bad address \"", addr, b"\": want ip:port"]);
                return 2;
            };
            Some(a)
        }
        _ => {
            let _ = std::io::stderr().write_all(USAGE);
            return 2;
        }
    };
    let mut out = Vec::new();
    if let Some(addr) = admin.map(loopback_if_unspecified) {
        match fetch_metrics(addr) {
            Ok(page) => {
                render_page(&mut out, addr, &page, now());
                return emit(&out);
            }
            Err(reason) => {
                let msg = format!("http://{addr}/metrics: {reason}; asking the socket");
                warn(&[msg.as_bytes()]);
            }
        }
    }
    let socket = &ctx.socket;
    let mut client = Client::new();
    if !client.connect(socket) {
        warn(&[b"cannot connect to ", socket]);
        return 1;
    }
    let Some(line) = client.stats() else {
        warn(&[socket, b" hung up; on Linux, run as root or as ecd's user"]);
        return 1;
    };
    let Some(stats) = Stats::parse(&line) else {
        warn(&[socket, b": bad reply"]);
        return 1;
    };
    render_stats(&mut out, socket, &stats);
    emit(&out)
}

/// `ec: stats: <parts>\n` on stderr, in one write.
fn warn(parts: &[&[u8]]) {
    let line = concat(&[b"ec: stats: ", &concat(parts), b"\n"]);
    let _ = std::io::stderr().write_all(&line);
}

/// The report on stdout; exit 0.
fn emit(report: &[u8]) -> i32 {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(report);
    let _ = out.flush();
    0
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// `ip:port` as `admin_listen` takes it (`ecd-remote.md §Top level`).
fn parse_addr(text: &[u8]) -> Option<SocketAddr> {
    std::str::from_utf8(text).ok()?.parse().ok()
}

/// §Admin address: an unspecified IP is the loopback address of its family.
fn loopback_if_unspecified(a: SocketAddr) -> SocketAddr {
    match a.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => {
            SocketAddr::new(Ipv4Addr::LOCALHOST.into(), a.port())
        }
        IpAddr::V6(ip) if ip.is_unspecified() => {
            SocketAddr::new(Ipv6Addr::LOCALHOST.into(), a.port())
        }
        _ => a,
    }
}

/// §Admin address: the config file to read, if any. `/etc/ekacache/ecd.json` describes the
/// default daemon, so it is not read when `EKACACHE_SOCK` names another socket.
fn config_file(ctx: &Ctx) -> Option<&[u8]> {
    match ctx.env.non_empty("EKACACHED_CONFIG") {
        Some(path) => Some(path),
        None => ctx
            .env
            .get("EKACACHE_SOCK")
            .is_none()
            .then_some(DEFAULT_CONFIG),
    }
}

/// §Admin address: the config file's `admin_listen`. A missing file is silently no address;
/// any other problem says so on stderr.
fn config_admin(path: &[u8]) -> Option<SocketAddr> {
    let parsed = match std::fs::read(os_path(path)) {
        Ok(data) => admin_listen(&data),
        Err(e) if e.kind() == ErrorKind::NotFound => return None,
        Err(_) => Err(()),
    };
    parsed.unwrap_or_else(|()| {
        warn(&[path, b": no usable admin_listen"]);
        None
    })
}

/// The top-level `admin_listen` of a config file: `Ok(None)` when absent or null, `Err` when the
/// file is not a JSON object or the field is not an `ip:port` string.
fn admin_listen(config: &[u8]) -> Result<Option<SocketAddr>, ()> {
    let v: serde_json::Value = serde_json::from_slice(config).map_err(drop)?;
    match v.as_object().ok_or(())?.get("admin_listen") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(s)) => s.parse().map(Some).map_err(drop),
        Some(_) => Err(()),
    }
}

/// §Reading /metrics, steps 1-6. The error is the `<reason>` of the warning.
fn fetch_metrics(addr: SocketAddr) -> Result<Page, String> {
    let io = |e: std::io::Error| e.to_string();
    let mut s = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).map_err(io)?;
    s.set_read_timeout(Some(IO_TIMEOUT)).map_err(io)?;
    s.set_write_timeout(Some(IO_TIMEOUT)).map_err(io)?;
    let request = format!("GET /metrics HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    s.write_all(request.as_bytes()).map_err(io)?;
    let mut reply = Vec::new();
    (&mut s)
        .take(MAX_REPLY as u64 + 1)
        .read_to_end(&mut reply)
        .map_err(io)?;
    if reply.len() > MAX_REPLY {
        return Err("reply too large".into());
    }
    let page = Page::parse(http_body(&reply)?);
    if page.find("ekacache_build_info", &[]).is_none() {
        return Err("not an ecd metrics page".into());
    }
    Ok(page)
}

/// Step 4: the body of a `200` reply, or the reason it is not one.
fn http_body(reply: &[u8]) -> Result<&[u8], String> {
    if reply.is_empty() {
        return Err("empty reply".into());
    }
    let first = &reply[..find(reply, b"\r\n").unwrap_or(reply.len())];
    let ok = first.starts_with(b"HTTP/1.")
        && first.get(7).is_some_and(u8::is_ascii_digit)
        && first[8..].starts_with(b" 200 ");
    if !ok {
        return Err(String::from_utf8_lossy(first).into_owned());
    }
    Ok(find(reply, b"\r\n\r\n").map_or(&[][..], |i| &reply[i + 4..]))
}

/// An optional `-` and decimal digits, as ecd prints its values.
fn parse_int(text: &[u8]) -> Option<i64> {
    let (neg, digits) = match text.strip_prefix(b"-") {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let mut v: i64 = 0;
    for &c in digits {
        v = v.checked_mul(10)?.checked_add(i64::from(c - b'0'))?;
    }
    Some(if neg { -v } else { v })
}

/// One sample of a `/metrics` page.
#[derive(Debug, PartialEq, Eq)]
pub struct Sample {
    pub name: Vec<u8>,
    pub labels: Vec<(Vec<u8>, Vec<u8>)>,
    /// The integer part; `_seconds` values lose their fraction.
    pub value: i64,
}

impl Sample {
    /// A sample of `name` that carries every one of `labels`.
    fn is(&self, name: &str, labels: &[(&str, &str)]) -> bool {
        self.name == name.as_bytes()
            && labels
                .iter()
                .all(|(k, v)| self.label(k) == Some(v.as_bytes()))
    }

    fn label(&self, key: &str) -> Option<&[u8]> {
        self.labels
            .iter()
            .find(|(k, _)| k == key.as_bytes())
            .map(|(_, v)| v.as_slice())
    }

    /// Step 5: `<name>[{<label>="<value>",…}] <value>`, or `None` for a line that is not one.
    fn parse(line: &[u8]) -> Option<Self> {
        let name_end = line.iter().position(|&c| c == b'{' || c == b' ')?;
        let name = line[..name_end].to_vec();
        if name.is_empty() || name[0] == b'#' {
            return None;
        }
        let mut rest = &line[name_end..];
        let mut labels = Vec::new();
        if let Some(mut r) = rest.strip_prefix(b"{") {
            // each pass ends at `}` or consumes a whole `<label>="<value>"` and its `,`
            loop {
                if let Some(after) = r.strip_prefix(b"}") {
                    r = after;
                    break;
                }
                let eq = r.iter().position(|&c| c == b'=')?;
                let key = r[..eq].to_vec();
                r = r[eq + 1..].strip_prefix(b"\"")?;
                let mut value = Vec::new();
                loop {
                    match *r.first()? {
                        b'"' => break,
                        b'\\' => {
                            value.push(match *r.get(1)? {
                                b'n' => b'\n',
                                c => c,
                            });
                            r = &r[2..];
                        }
                        c => {
                            value.push(c);
                            r = &r[1..];
                        }
                    }
                }
                r = &r[1..];
                labels.push((key, value));
                r = r.strip_prefix(b",").unwrap_or(r);
            }
            rest = r;
        }
        let text = rest.strip_prefix(b" ")?;
        let text = &text[..text.iter().position(|&c| c == b' ').unwrap_or(text.len())];
        let (int, frac) = match text.iter().position(|&c| c == b'.') {
            Some(i) => (&text[..i], &text[i + 1..]),
            None => (text, &b""[..]),
        };
        if !frac.iter().all(u8::is_ascii_digit) {
            return None;
        }
        let value = parse_int(int)?;
        Some(Self {
            name,
            labels,
            value,
        })
    }
}

/// A parsed `/metrics` page (§Reading /metrics).
#[derive(Debug, Default)]
pub struct Page {
    pub samples: Vec<Sample>,
}

impl Page {
    /// Every line that parses as a sample; the rest are skipped.
    #[must_use]
    pub fn parse(body: &[u8]) -> Self {
        let samples = body
            .split(|&c| c == b'\n')
            .filter_map(Sample::parse)
            .collect();
        Self { samples }
    }

    fn find(&self, name: &str, labels: &[(&str, &str)]) -> Option<&Sample> {
        self.samples.iter().find(|s| s.is(name, labels))
    }

    /// The value, 0 when the page lacks it (§Output).
    fn get(&self, name: &str, labels: &[(&str, &str)]) -> i64 {
        self.find(name, labels).map_or(0, |s| s.value)
    }
}

/// The ten base fields of a `STATS` line, in order (`ecd-protocol.md §STATS`).
const STATS_FIELDS: [&[u8]; 10] = [
    b"gets", b"hits", b"puts", b"ids", b"slots", b"waiting", b"keys", b"packs", b"bytes", b"live",
];

/// The tools of `ecd-protocol.md §Query outcomes`: the STATS field prefix and metric label,
/// and the report's name.
const TOOLS: [(&str, &str); 3] = [("cc", "C/C++"), ("rustc", "Rust"), ("go", "Go")];
/// The outcomes, hits first: the STATS field suffix, the metric's `outcome` label, and the
/// miss reason as `EKACACHE_LOG` spells it.
const OUTCOMES: [(&str, &str, &str); 4] = [
    ("hits", "hit", ""),
    ("new", "new_key", "new-key"),
    ("changed", "inputs_changed", "inputs-changed"),
    ("gone", "object_gone", "object-gone"),
];

/// Each tool's query outcomes, in [`TOOLS`] and [`OUTCOMES`] order.
type Queries = [[i64; 4]; 3];

/// The time saved (adopted 2026-12-28): the STATS field suffix and the metric, in
/// [`Saved`] order. Go has none.
const SAVED: [(&str, &str); 3] = [
    ("timed", "ekacache_local_timed_hits_total"),
    ("saved_cpu_us", "ekacache_local_saved_cpu_seconds_total"),
    ("saved_wall_us", "ekacache_local_saved_wall_seconds_total"),
];

/// Each tool's timed hits, CPU and wall-clock microseconds saved, in [`TOOLS`] order.
type Saved = [[i64; 3]; 3];

/// A `STATS` line's base fields, the query outcomes and the time saved (0 when absent).
#[derive(Debug, PartialEq, Eq)]
pub struct Stats([i64; 10], Queries, Saved);

impl Stats {
    /// §Reading STATS: every base field as `<name>=<integer>` among the space-separated words;
    /// the query fields are taken when present, and other words are ignored.
    #[must_use]
    pub fn parse(line: &[u8]) -> Option<Self> {
        let mut got = [None; 10];
        let mut queries = Queries::default();
        let mut saved = Saved::default();
        for word in line.split(|&c| c == b' ') {
            let Some(eq) = word.iter().position(|&c| c == b'=') else {
                continue;
            };
            let (name, value) = (&word[..eq], &word[eq + 1..]);
            if let Some(i) = STATS_FIELDS.iter().position(|f| *f == name) {
                got[i] = parse_int(value);
            } else if let Some((t, o)) = query_field(name) {
                queries[t][o] = parse_int(value).unwrap_or(0);
            } else if let Some((t, w)) = saved_field(name) {
                saved[t][w] = parse_int(value).unwrap_or(0);
            }
        }
        let mut v = [0; 10];
        for (slot, g) in v.iter_mut().zip(got) {
            *slot = g?;
        }
        Some(Self(v, queries, saved))
    }

    fn field(&self, name: &str) -> i64 {
        STATS_FIELDS
            .iter()
            .position(|f| *f == name.as_bytes())
            .map_or(0, |i| self.0[i])
    }
}

/// `<tool>_<outcome>` as indexes into [`Queries`].
fn query_field(name: &[u8]) -> Option<(usize, usize)> {
    TOOLS.iter().enumerate().find_map(|(t, (tool, _))| {
        let rest = name.strip_prefix(tool.as_bytes())?.strip_prefix(b"_")?;
        let o = OUTCOMES.iter().position(|(f, _, _)| f.as_bytes() == rest)?;
        Some((t, o))
    })
}

/// `<tool>_<figure>` of the time saved as indexes into [`Saved`]; not for `go`.
fn saved_field(name: &[u8]) -> Option<(usize, usize)> {
    TOOLS[..2].iter().enumerate().find_map(|(t, (tool, _))| {
        let rest = name.strip_prefix(tool.as_bytes())?.strip_prefix(b"_")?;
        let w = SAVED.iter().position(|(f, _)| f.as_bytes() == rest)?;
        Some((t, w))
    })
}

/// `n / unit` rounded half up to tenths, as `<int>.<tenth>` (§Output).
fn tenths(n: i64, unit: i64) -> String {
    let t = (i128::from(n) * 10 + i128::from(unit) / 2) / i128::from(unit);
    format!("{}.{}", t / 10, t % 10)
}

/// A byte figure (§Output): `<n> B` below 1 KiB, else one decimal in the largest unit that fits.
fn human_bytes(n: i64) -> String {
    const UNITS: [(&str, i64); 4] = [
        ("TiB", 1 << 40),
        ("GiB", 1 << 30),
        ("MiB", 1 << 20),
        ("KiB", 1 << 10),
    ];
    match UNITS.iter().find(|(_, size)| n >= *size) {
        Some((name, size)) => format!("{} {name}", tenths(n, *size)),
        None => format!("{n} B"),
    }
}

/// `100 × part / whole` with one decimal; `whole` must be above 0.
fn percent(part: i64, whole: i64) -> String {
    tenths(part.saturating_mul(100), whole)
}

/// `<n> <noun>`, with a plural `s` unless `n` is 1.
fn count(n: i64, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

/// At most two units: `<d>d <h>h`, `<h>h <m>m`, `<m>m <s>s` or `<s>s`; negative is `0s`.
fn uptime(secs: i64) -> String {
    let s = secs.max(0);
    let (d, h, m) = (s / 86_400, s / 3600 % 24, s / 60 % 60);
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else if m > 0 {
        format!("{m}m {}s", s % 60)
    } else {
        format!("{s}s")
    }
}

/// A top line: the label and colon padded to 10 columns.
fn top(out: &mut Vec<u8>, label: &str, value: &str) {
    let _ = writeln!(out, "{:<10}{value}", format!("{label}:"));
}

/// A section line: two spaces, the label and colon padded to 14 columns.
fn line(out: &mut Vec<u8>, label: &str, value: &str) {
    let _ = writeln!(out, "  {:<14}{value}", format!("{label}:"));
}

fn lookups(out: &mut Vec<u8>, gets: i64, hits: i64, puts: i64) {
    let rate = if gets > 0 {
        format!(" ({}%)", percent(hits.clamp(0, gets), gets))
    } else {
        String::new()
    };
    top(
        out,
        "Lookups",
        &format!("{gets} gets, {hits} hits{rate}, {puts} puts"),
    );
}

/// The query section: per tool with queries, the total, hits and rate, then the misses by
/// reason, then the time saved; `Queries:  none` when no tool has any.
fn queries(out: &mut Vec<u8>, q: &Queries, saved: &Saved) {
    out.push(b'\n');
    let totals = q.map(|o| o.iter().fold(0i64, |a, &n| a.saturating_add(n.max(0))));
    if totals.iter().all(|&t| t == 0) {
        top(out, "Queries", "none");
        return;
    }
    out.extend_from_slice(b"Queries:\n");
    for ((t, (_, name)), total) in TOOLS.iter().enumerate().zip(totals) {
        if total == 0 {
            continue;
        }
        let hits = q[t][0].clamp(0, total);
        let noun = if total == 1 { "query" } else { "queries" };
        let value = format!(
            "{total} {noun}, {} ({}%)",
            count(hits, "hit"),
            percent(hits, total)
        );
        line(out, name, &value);
        let misses = total - hits;
        if misses > 0 {
            misses_line(out, &q[t], misses);
        }
        // adopted 2026-12-28: only for a tool with timed hits
        let [timed, cpu, wall] = saved[t];
        if timed > 0 {
            let _ = writeln!(
                out,
                "{:16}saved {} CPU, {} wall over {}",
                "",
                uptime(cpu / 1_000_000),
                uptime(wall / 1_000_000),
                count(timed, "timed hit")
            );
        }
    }
}

/// A tool's second line: its misses by reason.
fn misses_line(out: &mut Vec<u8>, counts: &[i64; 4], misses: i64) {
    let reasons: Vec<String> = OUTCOMES
        .iter()
        .zip(counts)
        .skip(1)
        .filter(|(_, n)| **n > 0)
        .map(|((_, _, reason), n)| format!("{n} {reason}"))
        .collect();
    let noun = if misses == 1 { "miss" } else { "misses" };
    let _ = writeln!(out, "{:16}{misses} {noun}: {}", "", reasons.join(", "));
}

/// `<live> of <bytes> (<pct>%)`: pack bytes also hold record framing and entries since
/// replaced or dropped, so live bytes are a share of them.
fn live(out: &mut Vec<u8>, live: i64, bytes: i64) {
    let share = if bytes > 0 {
        format!(" ({}%)", percent(live.clamp(0, bytes), bytes))
    } else {
        String::new()
    };
    let value = format!("{} of {}{share}", human_bytes(live), human_bytes(bytes));
    line(out, "Live", &value);
}

/// §Output, from STATS.
pub fn render_stats(out: &mut Vec<u8>, socket: &[u8], s: &Stats) {
    out.extend_from_slice(&concat(&[b"ecd at ", socket, b"\n\n"]));
    lookups(out, s.field("gets"), s.field("hits"), s.field("puts"));
    let (slots, waiting) = (s.field("slots"), s.field("waiting"));
    top(out, "Slots", &format!("{slots} in use, {waiting} waiting"));
    queries(out, &s.1, &s.2);
    out.extend_from_slice(b"\nStore:\n");
    let entries = format!("{} in {}", s.field("keys"), count(s.field("packs"), "pack"));
    line(out, "Entries", &entries);
    line(out, "On disk", &human_bytes(s.field("bytes")));
    live(out, s.field("live"), s.field("bytes"));
}

/// §Output, from `/metrics`; `now` is the current unix time.
pub fn render_page(out: &mut Vec<u8>, addr: SocketAddr, p: &Page, now: i64) {
    let version = p
        .find("ekacache_build_info", &[])
        .and_then(|s| s.label("version"))
        .unwrap_or_default();
    let up = uptime(now.saturating_sub(p.get("ekacache_start_time_seconds", &[])));
    let draining = if p.get("ekacache_draining", &[]) == 1 {
        ", draining"
    } else {
        ""
    };
    out.extend_from_slice(b"ecd ");
    out.extend_from_slice(version);
    let _ = writeln!(out, " at {addr}, up {up}{draining}");

    if p.find("ekacache_local_gets_total", &[]).is_some() {
        out.push(b'\n');
        let local = |name: &str| p.get(name, &[]);
        lookups(
            out,
            local("ekacache_local_gets_total"),
            local("ekacache_local_hits_total"),
            local("ekacache_local_puts_total"),
        );
        let slots = format!(
            "{} of {} in use, {} waiting",
            local("ekacache_local_slots"),
            local("ekacache_local_slots_limit"),
            local("ekacache_local_slots_waiting"),
        );
        top(out, "Slots", &slots);
        let mut q = Queries::default();
        for (t, (tool, _)) in TOOLS.iter().enumerate() {
            for (o, (_, outcome, _)) in OUTCOMES.iter().enumerate() {
                q[t][o] = p.get(
                    "ekacache_local_queries_total",
                    &[("tool", tool), ("outcome", outcome)],
                );
            }
        }
        // the page has whole seconds; the report works in microseconds as STATS does
        let mut saved = Saved::default();
        for (t, (tool, _)) in TOOLS[..2].iter().enumerate() {
            for (w, (_, metric)) in SAVED.iter().enumerate() {
                let v = p.get(metric, &[("tool", tool)]);
                saved[t][w] = if w == 0 {
                    v
                } else {
                    v.saturating_mul(1_000_000)
                };
            }
        }
        queries(out, &q, &saved);
    }

    for (role, title) in [("local", "Store"), ("central", "Central store")] {
        if p.find("ekacache_store_keys", &[("role", role)]).is_some() {
            store_section(out, p, role, title);
        }
    }
}

/// One store's section of §Output, from `/metrics`: `role` is `local` or `central`.
fn store_section(out: &mut Vec<u8>, p: &Page, role: &str, title: &str) {
    let r = [("role", role)];
    let get = |name: &str| p.get(name, &r);
    let _ = write!(out, "\n{title}:\n");
    let entries = format!(
        "{} in {}",
        get("ekacache_store_keys"),
        count(get("ekacache_store_packs"), "pack")
    );
    line(out, "Entries", &entries);

    let mut tiers: Vec<(u64, i64)> = p
        .samples
        .iter()
        .filter(|s| s.is("ekacache_store_bytes", &r))
        .filter_map(|s| Some((parse_uint(s.label("tier")?)?, s.value)))
        .collect();
    tiers.sort_unstable();
    let mut total: i64 = 0;
    for (tier, bytes) in tiers {
        total = total.saturating_add(bytes);
        let t = tier.to_string();
        let budget = p.get(
            "ekacache_store_budget_bytes",
            &[("role", role), ("tier", &t)],
        );
        let label = match tier {
            0 => "Main tier".to_owned(),
            1 => "Cold tier".to_owned(),
            n => format!("Tier {n}"),
        };
        let value = if budget > 0 {
            let (b, cap, pct) = (
                human_bytes(bytes),
                human_bytes(budget),
                percent(bytes, budget),
            );
            format!("{b} of {cap} ({pct}%)")
        } else {
            format!("{}, unbounded", human_bytes(bytes))
        };
        line(out, &label, &value);
    }
    live(out, get("ekacache_store_live_bytes"), total);

    if role == "local" {
        let queued = get("ekacache_store_queue_puts");
        let queue = if queued == 0 {
            "empty".to_owned()
        } else {
            format!(
                "{}, {} ({} in memory)",
                count(queued, "write"),
                human_bytes(get("ekacache_store_queue_bytes")),
                human_bytes(get("ekacache_store_queue_memory_bytes")),
            )
        };
        line(out, "Write queue", &queue);
        let dropped = get("ekacache_store_puts_dropped_total");
        line(out, "Duplicates", &format!("{dropped} dropped"));
    }

    let errors: Vec<String> = [
        ("ekacache_store_crc_errors_total", "checksum error"),
        ("ekacache_store_dangling_total", "dangling lookup"),
        ("ekacache_store_verify_errors_total", "verify error"),
        ("ekacache_store_queue_failed_total", "failed write"),
    ]
    .iter()
    .map(|(name, noun)| (get(name), noun))
    .filter(|(n, _)| *n != 0)
    .map(|(n, noun)| count(n, noun))
    .collect();
    let errors = if errors.is_empty() {
        "none".to_owned()
    } else {
        errors.join(", ")
    };
    line(out, "Errors", &errors);
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    const STATS: &[u8] =
        b"gets=18234 hits=15022 puts=3480 ids=9120 slots=6 waiting=0 keys=41877 packs=37 bytes=8811204608 live=8402107392";

    #[test]
    fn usage_matches_the_doc() {
        let doc = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../behaviors/ec-cache-commands.md"
        ))
        .unwrap();
        let start = doc.find("```\nusage: ec stats").unwrap() + 4;
        let end = start + doc[start..].find("```").unwrap();
        assert_eq!(&doc.as_bytes()[start..end], USAGE);
    }

    #[test]
    fn stats_line() {
        let s = Stats::parse(STATS).unwrap();
        assert_eq!(s.field("gets"), 18234);
        assert_eq!(s.field("live"), 8_402_107_392);
        // upstream fields after the base ones are ignored
        let up = [STATS, b" up_gets=1 up_hits=0 up_fails=0"].concat();
        assert_eq!(Stats::parse(&up), Some(s));
        // a missing or non-integer base field is a bad reply
        assert_eq!(Stats::parse(b"gets=1 hits=1"), None);
        let bad = [&STATS[..STATS.len() - 1], b"x"].concat();
        assert_eq!(Stats::parse(&bad), None);
        assert_eq!(Stats::parse(b""), None);
    }

    #[test]
    fn samples() {
        let s = Sample::parse(b"ekacache_draining 0").unwrap();
        assert_eq!(
            (s.name.as_slice(), s.labels.len(), s.value),
            (&b"ekacache_draining"[..], 0, 0)
        );
        let s = Sample::parse(br#"x{identity="a\"b\\c\nd",verb="get"} 12"#).unwrap();
        assert_eq!(s.label("identity"), Some(&b"a\"b\\c\nd"[..]));
        assert_eq!(s.label("verb"), Some(&b"get"[..]));
        assert_eq!(s.value, 12);
        assert_eq!(
            Sample::parse(b"ekacache_start_time_seconds 1766448000.250")
                .unwrap()
                .value,
            1_766_448_000
        );
        assert_eq!(Sample::parse(b"t -0.500").unwrap().value, 0);
        assert_eq!(Sample::parse(b"t -7").unwrap().value, -7);
        for bad in [
            &b"# HELP x y"[..],
            b"# TYPE x gauge",
            b"",
            b"x",
            b"x +Inf",
            b"x 1.2e3",
            b"x{a=\"b\" 1",
            b"x{a=b} 1",
            b"x{a=\"b\\",
            b"x 99999999999999999999",
        ] {
            assert_eq!(Sample::parse(bad), None, "{}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn http_bodies() {
        let ok = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nbody";
        assert_eq!(http_body(ok), Ok(&b"body"[..]));
        assert_eq!(http_body(b"HTTP/1.1 200 OK\r\n"), Ok(&b""[..]));
        assert_eq!(
            http_body(b"HTTP/1.1 404 Not Found\r\n\r\nnot found\n"),
            Err("HTTP/1.1 404 Not Found".into())
        );
        assert_eq!(
            http_body(b"HTTP/2 200 OK\r\n\r\n"),
            Err("HTTP/2 200 OK".into())
        );
        assert_eq!(
            http_body(b"HTTP/1.1 2000\r\n\r\n"),
            Err("HTTP/1.1 2000".into())
        );
        assert_eq!(http_body(b""), Err("empty reply".into()));
    }

    #[test]
    fn config_fields() {
        let a: SocketAddr = "127.0.0.1:9643".parse().unwrap();
        assert_eq!(
            admin_listen(br#"{"admin_listen": "127.0.0.1:9643", "listen": []}"#),
            Ok(Some(a))
        );
        assert_eq!(admin_listen(br#"{"listen": []}"#), Ok(None));
        assert_eq!(admin_listen(br#"{"admin_listen": null}"#), Ok(None));
        assert_eq!(admin_listen(br#"{"admin_listen": "localhost:1"}"#), Err(()));
        assert_eq!(admin_listen(br#"{"admin_listen": 9643}"#), Err(()));
        assert_eq!(admin_listen(b"[]"), Err(()));
        assert_eq!(admin_listen(b"{"), Err(()));
        let v6: SocketAddr = "[::1]:1".parse().unwrap();
        assert_eq!(
            admin_listen(br#"{"admin_listen": "[::1]:1"}"#),
            Ok(Some(v6))
        );
    }

    #[test]
    fn unspecified_is_loopback() {
        let p = |s: &str| s.parse::<SocketAddr>().unwrap();
        assert_eq!(
            loopback_if_unspecified(p("0.0.0.0:9643")),
            p("127.0.0.1:9643")
        );
        assert_eq!(loopback_if_unspecified(p("[::]:9643")), p("[::1]:9643"));
        assert_eq!(loopback_if_unspecified(p("10.0.0.1:1")), p("10.0.0.1:1"));
    }

    #[test]
    fn formatting() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(1023), "1023 B");
        assert_eq!(human_bytes(1024), "1.0 KiB");
        assert_eq!(human_bytes(409_097_216), "390.1 MiB");
        assert_eq!(human_bytes(8_811_204_608), "8.2 GiB");
        assert_eq!(human_bytes(50 << 30), "50.0 GiB");
        assert_eq!(human_bytes(3 << 40), "3.0 TiB");
        assert_eq!(human_bytes(i64::MAX), "8388608.0 TiB");
        assert_eq!(percent(15022, 18234), "82.4");
        assert_eq!(percent(1, 3), "33.3");
        assert_eq!(percent(2, 3), "66.7");
        assert_eq!(count(1, "pack"), "1 pack");
        assert_eq!(count(0, "pack"), "0 packs");
        assert_eq!(uptime(-5), "0s");
        assert_eq!(uptime(59), "59s");
        assert_eq!(uptime(61), "1m 1s");
        assert_eq!(uptime(3600 * 5 + 60 * 12 + 7), "5h 12m");
        assert_eq!(uptime(86_400 * 3 + 3600 * 4 + 1), "3d 4h");
    }

    #[test]
    fn report_from_stats() {
        let mut out = Vec::new();
        render_stats(
            &mut out,
            b"/nix/var/nix/ekacache/socket",
            &Stats::parse(STATS).unwrap(),
        );
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "ecd at /nix/var/nix/ekacache/socket\n\
             \n\
             Lookups:  18234 gets, 15022 hits (82.4%), 3480 puts\n\
             Slots:    6 in use, 0 waiting\n\
             \n\
             Queries:  none\n\
             \n\
             Store:\n\
             \x20 Entries:      41877 in 37 packs\n\
             \x20 On disk:      8.2 GiB\n\
             \x20 Live:         7.8 GiB of 8.2 GiB (95.4%)\n"
        );
        // no gets: no rate; live above bytes (not a snapshot): at most 100%
        let mut out = Vec::new();
        let s = Stats::parse(
            b"gets=0 hits=0 puts=0 ids=0 slots=0 waiting=0 keys=1 packs=1 bytes=10 live=20",
        )
        .unwrap();
        render_stats(&mut out, b"s", &s);
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("Lookups:  0 gets, 0 hits, 0 puts\n"), "{out}");
        assert!(out.contains("Entries:      1 in 1 pack\n"), "{out}");
        assert!(
            out.contains("Live:         20 B of 10 B (100.0%)\n"),
            "{out}"
        );
    }

    #[test]
    fn queries_from_stats() {
        let line = [
            STATS,
            b" up_gets=1 up_open=0 cc_hits=0 cc_new=1 cc_changed=0 cc_gone=0 \
              rustc_hits=402 rustc_new=150 rustc_changed=52 rustc_gone=6 \
              go_hits=1 go_new=0 go_changed=0 go_gone=0 \
              cc_timed=0 cc_saved_cpu_us=0 cc_saved_wall_us=0 \
              rustc_timed=300 rustc_saved_cpu_us=7384000000 rustc_saved_wall_us=3000000000",
        ]
        .concat();
        let s = Stats::parse(&line).unwrap();
        assert_eq!(s.0, Stats::parse(STATS).unwrap().0);
        let mut out = Vec::new();
        render_stats(&mut out, b"s", &s);
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.contains(
                "Slots:    6 in use, 0 waiting\n\
                 \n\
                 Queries:\n\
                 \x20 C/C++:        1 query, 0 hits (0.0%)\n\
                 \x20               1 miss: 1 new-key\n\
                 \x20 Rust:         610 queries, 402 hits (65.9%)\n\
                 \x20               208 misses: 150 new-key, 52 inputs-changed, 6 object-gone\n\
                 \x20               saved 2h 3m CPU, 50m 0s wall over 300 timed hits\n\
                 \x20 Go:           1 query, 1 hit (100.0%)\n\
                 \n\
                 Store:\n"
            ),
            "{out}"
        );
        // unknown tools and outcomes, and bad values, are ignored
        let odd = [
            STATS,
            b" cc_hits=x d_hits=3 cc_more=1 cc=2 go_timed=4 cc_saved_cpu_us=y",
        ]
        .concat();
        assert_eq!(Stats::parse(&odd), Stats::parse(STATS));
        // a timed hit with no time worth a second still says so
        let line = [STATS, b" cc_hits=1 cc_timed=1 cc_saved_cpu_us=999999"].concat();
        let mut out = Vec::new();
        render_stats(&mut out, b"s", &Stats::parse(&line).unwrap());
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.contains(
                "\x20 C/C++:        1 query, 1 hit (100.0%)\n\
                 \x20               saved 0s CPU, 0s wall over 1 timed hit\n"
            ),
            "{out}"
        );
    }

    const PAGE: &str = r#"# HELP ekacache_build_info 1; version the package version, e.g. 0.2.0
# TYPE ekacache_build_info gauge
ekacache_build_info{version="0.2.0"} 1
ekacache_start_time_seconds 1000.500
ekacache_draining 0
ekacache_store_keys{role="local"} 41877
ekacache_store_packs{role="local"} 37
ekacache_store_bytes{role="local",tier="0"} 8811204608
ekacache_store_bytes{role="local",tier="1"} 1181116006
ekacache_store_budget_bytes{role="local",tier="0"} 53687091200
ekacache_store_budget_bytes{role="local",tier="1"} 0
ekacache_store_live_bytes{role="local"} 8402107392
ekacache_store_crc_errors_total{role="local"} 0
ekacache_store_namespace_keys{role="local",namespace="o"} 100
ekacache_store_dangling_total{role="local"} 0
ekacache_store_verify_errors_total{role="local"} 0
ekacache_store_puts_dropped_total{role="local"} 120
ekacache_store_queue_puts{role="local"} 0
ekacache_store_queue_bytes{role="local"} 0
ekacache_store_queue_memory_bytes{role="local"} 0
ekacache_store_queue_failed_total{role="local"} 0
ekacache_local_gets_total 18234
ekacache_local_hits_total 15022
ekacache_local_puts_total 3480
ekacache_local_ids 9120
ekacache_local_slots 6
ekacache_local_slots_waiting 0
ekacache_local_slots_limit 16
ekacache_local_queries_total{tool="cc",outcome="hit"} 2580
ekacache_local_queries_total{tool="cc",outcome="inputs_changed"} 110
ekacache_local_queries_total{tool="cc",outcome="new_key"} 410
ekacache_local_queries_total{tool="cc",outcome="object_gone"} 20
ekacache_local_queries_total{tool="go",outcome="hit"} 9800
ekacache_local_queries_total{tool="go",outcome="inputs_changed"} 0
ekacache_local_queries_total{tool="go",outcome="new_key"} 0
ekacache_local_queries_total{tool="go",outcome="object_gone"} 0
ekacache_local_queries_total{tool="rustc",outcome="hit"} 0
ekacache_local_queries_total{tool="rustc",outcome="inputs_changed"} 0
ekacache_local_queries_total{tool="rustc",outcome="new_key"} 0
ekacache_local_queries_total{tool="rustc",outcome="object_gone"} 0
ekacache_local_timed_hits_total{tool="cc"} 2400
ekacache_local_timed_hits_total{tool="rustc"} 0
ekacache_local_saved_cpu_seconds_total{tool="cc"} 45296.250000
ekacache_local_saved_cpu_seconds_total{tool="rustc"} 0.000000
ekacache_local_saved_wall_seconds_total{tool="cc"} 4000.500000
ekacache_local_saved_wall_seconds_total{tool="rustc"} 0.000000
"#;

    fn render(page: &str, now: i64) -> String {
        let mut out = Vec::new();
        let addr = "127.0.0.1:9643".parse().unwrap();
        render_page(&mut out, addr, &Page::parse(page.as_bytes()), now);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn report_from_metrics() {
        let now = 1000 + 86_400 * 3 + 3600 * 4 + 300;
        assert_eq!(
            render(PAGE, now),
            "ecd 0.2.0 at 127.0.0.1:9643, up 3d 4h\n\
             \n\
             Lookups:  18234 gets, 15022 hits (82.4%), 3480 puts\n\
             Slots:    6 of 16 in use, 0 waiting\n\
             \n\
             Queries:\n\
             \x20 C/C++:        3120 queries, 2580 hits (82.7%)\n\
             \x20               540 misses: 410 new-key, 110 inputs-changed, 20 object-gone\n\
             \x20               saved 12h 34m CPU, 1h 6m wall over 2400 timed hits\n\
             \x20 Go:           9800 queries, 9800 hits (100.0%)\n\
             \n\
             Store:\n\
             \x20 Entries:      41877 in 37 packs\n\
             \x20 Main tier:    8.2 GiB of 50.0 GiB (16.4%)\n\
             \x20 Cold tier:    1.1 GiB, unbounded\n\
             \x20 Live:         7.8 GiB of 9.3 GiB (84.1%)\n\
             \x20 Write queue:  empty\n\
             \x20 Duplicates:   120 dropped\n\
             \x20 Errors:       none\n"
        );
    }

    #[test]
    fn report_from_metrics_with_trouble() {
        let page = PAGE
            .replace("ekacache_draining 0", "ekacache_draining 1")
            .replace(
                "crc_errors_total{role=\"local\"} 0",
                "crc_errors_total{role=\"local\"} 1",
            )
            .replace(
                "queue_failed_total{role=\"local\"} 0",
                "queue_failed_total{role=\"local\"} 3",
            )
            .replace(
                "queue_puts{role=\"local\"} 0",
                "queue_puts{role=\"local\"} 12",
            )
            .replace(
                "queue_bytes{role=\"local\"} 0",
                "queue_bytes{role=\"local\"} 3565158",
            )
            .replace(
                "queue_memory_bytes{role=\"local\"} 0",
                "queue_memory_bytes{role=\"local\"} 1048576",
            );
        let out = render(&page, 1060);
        assert!(
            out.starts_with("ecd 0.2.0 at 127.0.0.1:9643, up 1m 0s, draining\n"),
            "{out}"
        );
        assert!(
            out.contains("  Write queue:  12 writes, 3.4 MiB (1.0 MiB in memory)\n"),
            "{out}"
        );
        assert!(
            out.contains("  Errors:       1 checksum error, 3 failed writes\n"),
            "{out}"
        );
    }

    #[test]
    fn report_from_a_central_server() {
        // no local role: no Lookups/Slots, no write queue or duplicates
        let page = r#"ekacache_build_info{version="0.2.0"} 1
ekacache_start_time_seconds 0.000
ekacache_draining 0
ekacache_store_keys{role="central"} 5
ekacache_store_packs{role="central"} 2
ekacache_store_bytes{role="central",tier="0"} 4096
ekacache_store_budget_bytes{role="central",tier="0"} 0
ekacache_store_live_bytes{role="central"} 1024
ekacache_store_dangling_total{role="central"} 2
ekacache_net_connections 3
"#;
        assert_eq!(
            render(page, 59),
            "ecd 0.2.0 at 127.0.0.1:9643, up 59s\n\
             \n\
             Central store:\n\
             \x20 Entries:      5 in 2 packs\n\
             \x20 Main tier:    4.0 KiB, unbounded\n\
             \x20 Live:         1.0 KiB of 4.0 KiB (25.0%)\n\
             \x20 Errors:       2 dangling lookups\n"
        );
    }
}
