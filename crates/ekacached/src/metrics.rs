//! The Prometheus text exposition of the admin endpoint (`behaviors/ecd-remote.md` §Metrics).
//!
//! Families come in the order of the spec's tables, and a family whose role is not running is
//! left out. Series inside a family are sorted by their label values (bytes compared). Every
//! figure is read when the page is rendered, each separately, as STATS does.

use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::net::NetCtx;
use crate::queries::{Outcome, Saved, TIMED_TOOLS, Tool};
use crate::server::{Ctx, Ns};
use crate::store::StoreFigures;

/// What the page is rendered from.
pub struct Sources {
    /// unix time the process started, in milliseconds
    pub start_ms: i64,
    pub draining: Arc<AtomicBool>,
    pub local: Option<Arc<Ctx>>,
    pub net: Option<Arc<NetCtx>>,
}

/// A value: an integer, or seconds printed with three decimals.
#[derive(Clone, Copy)]
enum Val {
    Int(i64),
    /// milliseconds, printed as seconds
    Ms(i64),
    /// microseconds, printed as seconds
    Us(i64),
}

/// A series: its labels (name, value) and its value.
type Series = (Vec<(&'static str, Vec<u8>)>, Val);
/// A per-tier figure of a store.
type TierGet = fn(&StoreFigures) -> &[i64];
/// A figure of one (prefix, keys, live bytes) entry.
type PrefixGet = fn(&(Vec<u8>, i64, i64)) -> i64;
/// A per-identity figure.
type IdentGet = fn(&crate::net::IdentFigures) -> Val;

/// One family being written.
struct Family<'a> {
    out: &'a mut String,
    name: &'a str,
    series: Vec<Series>,
}

impl Family<'_> {
    fn add(&mut self, labels: Vec<(&'static str, Vec<u8>)>, v: Val) {
        self.series.push((labels, v));
    }
}

impl Drop for Family<'_> {
    fn drop(&mut self) {
        self.series.sort_by(|a, b| {
            let ka = a.0.iter().map(|l| &l.1);
            let kb = b.0.iter().map(|l| &l.1);
            ka.cmp(kb)
        });
        for (labels, v) in &self.series {
            self.out.push_str(self.name);
            if !labels.is_empty() {
                self.out.push('{');
                for (i, (k, val)) in labels.iter().enumerate() {
                    if i > 0 {
                        self.out.push(',');
                    }
                    let _ = write!(self.out, "{k}=\"{}\"", escape(val));
                }
                self.out.push('}');
            }
            let _ = match *v {
                Val::Int(n) => writeln!(self.out, " {n}"),
                Val::Ms(ms) => {
                    let sign = if ms < 0 { "-" } else { "" };
                    let a = ms.unsigned_abs();
                    writeln!(self.out, " {sign}{}.{:03}", a / 1000, a % 1000)
                }
                Val::Us(us) => {
                    let sign = if us < 0 { "-" } else { "" };
                    let a = us.unsigned_abs();
                    writeln!(self.out, " {sign}{}.{:06}", a / 1_000_000, a % 1_000_000)
                }
            };
        }
    }
}

/// A label value as the format wants it: `\\`, `\"` and `\n` escaped. Bytes that are not
/// UTF-8 are replaced (prefixes are ASCII; identity names are JSON strings).
fn escape(v: &[u8]) -> String {
    let mut s = String::new();
    for c in String::from_utf8_lossy(v).chars() {
        match c {
            '\\' => s.push_str("\\\\"),
            '"' => s.push_str("\\\""),
            '\n' => s.push_str("\\n"),
            c => s.push(c),
        }
    }
    s
}

fn family<'a>(out: &'a mut String, name: &'a str, kind: &str, help: &str) -> Family<'a> {
    let _ = writeln!(out, "# HELP {name} {help}");
    let _ = writeln!(out, "# TYPE {name} {kind}");
    Family {
        out,
        name,
        series: Vec::new(),
    }
}

/// A family with one unlabelled series.
fn single(out: &mut String, name: &str, kind: &str, help: &str, v: Val) {
    family(out, name, kind, help).add(Vec::new(), v);
}

fn lab(k: &'static str, v: &str) -> (&'static str, Vec<u8>) {
    (k, v.as_bytes().to_vec())
}

/// The page.
pub fn render(src: &Sources) -> Vec<u8> {
    let mut o = String::new();
    family(
        &mut o,
        "ekacache_build_info",
        "gauge",
        "1; version the package version",
    )
    .add(vec![lab("version", env!("CARGO_PKG_VERSION"))], Val::Int(1));
    single(
        &mut o,
        "ekacache_start_time_seconds",
        "gauge",
        "the unix time the process started",
        Val::Ms(src.start_ms),
    );
    single(
        &mut o,
        "ekacache_draining",
        "gauge",
        "1 during the drain, else 0",
        Val::Int(i64::from(src.draining.load(Ordering::SeqCst))),
    );

    let mut stores: Vec<(String, StoreFigures)> = Vec::new();
    if let Some(l) = &src.local {
        stores.push(("local".to_owned(), l.store.figures()));
        // §Local sockets and namespaces: each local namespace's store as `local/<name>`
        for (name, store) in &l.namespaces {
            let role = format!("local/{}", String::from_utf8_lossy(name));
            stores.push((role, store.figures()));
        }
    }
    if let Some(n) = &src.net {
        stores.push(("central".to_owned(), n.store.figures()));
    }
    if !stores.is_empty() {
        store_families(&mut o, &stores);
    }
    if let Some(l) = &src.local {
        local_families(&mut o, l);
    }
    if let Some(n) = &src.net {
        net_families(&mut o, n);
    }
    o.into_bytes()
}

fn store_families(o: &mut String, stores: &[(String, StoreFigures)]) {
    type Get = fn(&StoreFigures) -> i64;
    let simple: [(&str, &str, &str, Get); 2] = [
        ("ekacache_store_keys", "gauge", "STATS keys", |f| {
            f.stats.keys as i64
        }),
        ("ekacache_store_packs", "gauge", "STATS packs", |f| {
            f.stats.packs as i64
        }),
    ];
    for (name, kind, help, get) in simple {
        let mut f = family(o, name, kind, help);
        for (role, s) in stores {
            f.add(vec![lab("role", role)], Val::Int(get(s)));
        }
    }
    let tiers: [(&str, &str, TierGet); 2] = [
        ("ekacache_store_bytes", "bytes of packs in tier tier", |f| {
            &f.tier_bytes
        }),
        (
            "ekacache_store_budget_bytes",
            "that tier's budget, 0 = unbounded",
            |f| &f.budgets,
        ),
    ];
    for (name, help, get) in tiers {
        let mut f = family(o, name, "gauge", help);
        for (role, s) in stores {
            for (i, v) in get(s).iter().enumerate() {
                f.add(
                    vec![lab("role", role), lab("tier", &i.to_string())],
                    Val::Int(*v),
                );
            }
        }
    }
    let more: [(&str, &str, &str, Get); 2] = [
        ("ekacache_store_live_bytes", "gauge", "STATS live", |f| {
            f.stats.live
        }),
        (
            "ekacache_store_crc_errors_total",
            "counter",
            "GETs that found a bad record",
            |f| f.crc_errors,
        ),
    ];
    for (name, kind, help, get) in more {
        let mut f = family(o, name, kind, help);
        for (role, s) in stores {
            f.add(vec![lab("role", role)], Val::Int(get(s)));
        }
    }
    let ns: [(&str, &str, PrefixGet); 2] = [
        (
            "ekacache_store_namespace_keys",
            "index entries whose key's prefix is namespace",
            |p| p.1,
        ),
        (
            "ekacache_store_namespace_live_bytes",
            "their value bytes",
            |p| p.2,
        ),
    ];
    for (name, help, get) in ns {
        let mut f = family(o, name, "gauge", help);
        for (role, s) in stores {
            for p in &s.prefixes {
                f.add(
                    vec![lab("role", role), ("namespace", p.0.clone())],
                    Val::Int(get(p)),
                );
            }
        }
    }
    // B2 (ecd-store.md §In-memory state)
    let blocks: [(&str, &str, &str, Get); 6] = [
        ("ekacache_store_blocks", "gauge", "block entries", |f| {
            f.blocks
        }),
        (
            "ekacache_store_block_bytes",
            "gauge",
            "their stored bytes (s, compressed or not)",
            |f| f.block_bytes,
        ),
        (
            "ekacache_store_block_raw_bytes",
            "gauge",
            "their raw bytes (r)",
            |f| f.block_raw_bytes,
        ),
        (
            "ekacache_store_dangling_total",
            "counter",
            "GETs and HASes that found a recipe naming a block no longer stored",
            |f| f.dangling,
        ),
        (
            "ekacache_store_verify_errors_total",
            "counter",
            "blocks whose zstd frame did not decode back to the block at PUT and were stored raw",
            |f| f.verify_errors,
        ),
        (
            "ekacache_store_puts_dropped_total",
            "counter",
            "PUTs of a write-once key already stored, dropped",
            |f| f.puts_dropped,
        ),
    ];
    // ecd-store.md §Put queue (adopted 2026-12-08)
    let queue: [(&str, &str, &str, Get); 4] = [
        (
            "ekacache_store_queue_puts",
            "gauge",
            "PUTs answered and not yet stored",
            |f| f.queue.puts,
        ),
        (
            "ekacache_store_queue_bytes",
            "gauge",
            "their value bytes",
            |f| f.queue.bytes,
        ),
        (
            "ekacache_store_queue_memory_bytes",
            "gauge",
            "bytes of PUT bodies held in memory for the queue",
            |f| f.queue.mem,
        ),
        (
            "ekacache_store_queue_failed_total",
            "counter",
            "queued PUTs whose store failed after they were answered",
            |f| f.queue.failed,
        ),
    ];
    for (name, kind, help, get) in blocks.into_iter().chain(queue) {
        let mut f = family(o, name, kind, help);
        for (role, s) in stores {
            f.add(vec![lab("role", role)], Val::Int(get(s)));
        }
    }
}

fn local_families(o: &mut String, l: &Ctx) {
    let (gets, hits, puts) = l.counts();
    let (out, waiting) = l.slots.stats();
    let rows: [(&str, &str, &str, i64); 7] = [
        ("ekacache_local_gets_total", "counter", "STATS gets", gets),
        ("ekacache_local_hits_total", "counter", "STATS hits", hits),
        ("ekacache_local_puts_total", "counter", "STATS puts", puts),
        (
            "ekacache_local_ids",
            "gauge",
            "STATS ids",
            l.idents.len() as i64,
        ),
        ("ekacache_local_slots", "gauge", "STATS slots", out),
        (
            "ekacache_local_slots_waiting",
            "gauge",
            "STATS waiting",
            waiting as i64,
        ),
        (
            "ekacache_local_slots_limit",
            "gauge",
            "the slot limit",
            l.slots.limit(),
        ),
    ];
    for (name, kind, help, v) in rows {
        single(o, name, kind, help, Val::Int(v));
    }
    // 2026-12-27 (ecd-protocol.md §Query outcomes): every tool and outcome, zeros included
    {
        let mut f = family(
            o,
            "ekacache_local_queries_total",
            "counter",
            "front-end queries by how they ended",
        );
        for t in Tool::ALL {
            for oc in Outcome::ALL {
                f.add(
                    vec![lab("tool", t.name()), lab("outcome", oc.label())],
                    Val::Int(l.queries.get(t, oc)),
                );
            }
        }
    }
    // 2026-12-28 (ecd-protocol.md §Time saved): cc and rustc, zeros included
    for (name, help, which) in [
        (
            "ekacache_local_timed_hits_total",
            "hits whose compile cost was known",
            Saved::Timed,
        ),
        (
            "ekacache_local_saved_cpu_seconds_total",
            "compiler CPU time the hits replayed",
            Saved::CpuUs,
        ),
        (
            "ekacache_local_saved_wall_seconds_total",
            "compiler wall-clock time the hits replayed",
            Saved::WallUs,
        ),
    ] {
        let mut f = family(o, name, "counter", help);
        for t in TIMED_TOOLS {
            let v = l.queries.saved(t, which);
            let v = if which == Saved::Timed {
                Val::Int(v)
            } else {
                Val::Us(v)
            };
            f.add(vec![lab("tool", t.name())], v);
        }
    }
    // §Local sockets and namespaces: only with sockets besides the command line's
    if l.extra_sockets > 0 {
        single(
            o,
            "ekacache_local_puts_denied_total",
            "counter",
            "PUTs dropped on a socket with no write namespace",
            Val::Int(l.puts_denied()),
        );
        // N3 (ecd-remote.md §Unread answers)
        let mut f = family(
            o,
            "ekacache_local_unread_hits_total",
            "counter",
            "query GETs that missed on their socket and that a namespace it does not read holds",
        );
        let names = std::iter::once((Ns::Main, &b"main"[..])).chain(
            l.namespaces
                .iter()
                .enumerate()
                .map(|(i, (n, _))| (Ns::Extra(i), n.as_slice())),
        );
        for (ns, name) in names {
            for t in Tool::ALL {
                f.add(
                    vec![
                        lab("namespace", &String::from_utf8_lossy(name)),
                        lab("tool", t.name()),
                    ],
                    Val::Int(l.unread(ns, t)),
                );
            }
        }
    }
    // adopted Q-PROTO-9 (2026-12-31, ecd-protocol.md §Limits and timeouts)
    let c = l.conn_figures();
    for (name, kind, help, v) in [
        (
            "ekacache_local_connections",
            "gauge",
            "connections open on the local role's Unix sockets",
            c.open,
        ),
        (
            "ekacache_local_refused_total",
            "counter",
            "connections closed at accept by local.max_connections",
            c.refused,
        ),
        (
            "ekacache_local_timeouts_total",
            "counter",
            "connections closed by local.idle_timeout_ms or local.io_timeout_ms",
            c.timeouts,
        ),
    ] {
        single(o, name, kind, help, Val::Int(v));
    }
    let Some(up) = &l.upstream else {
        return;
    };
    let f = up.figures();
    let rows: [(&str, &str, &str, i64); 7] = [
        ("ekacache_upstream_gets_total", "counter", "up_gets", f.gets),
        ("ekacache_upstream_hits_total", "counter", "up_hits", f.hits),
        (
            "ekacache_upstream_failures_total",
            "counter",
            "up_fails",
            f.fails,
        ),
        ("ekacache_upstream_queued", "gauge", "up_queued", f.queued),
        ("ekacache_upstream_puts_total", "counter", "up_puts", f.puts),
        (
            "ekacache_upstream_dropped_total",
            "counter",
            "up_dropped",
            f.dropped,
        ),
        ("ekacache_upstream_open_servers", "gauge", "up_open", f.open),
    ];
    for (name, kind, help, v) in rows {
        single(o, name, kind, help, Val::Int(v));
    }
}

fn net_families(o: &mut String, n: &NetCtx) {
    let f = n.figures();
    let rows: [(&str, &str, &str, i64); 6] = [
        ("ekacache_net_connections", "gauge", "STATS conns", f.conns),
        (
            "ekacache_net_refused_total",
            "counter",
            "STATS refused",
            f.refused,
        ),
        (
            "ekacache_net_tls_errors_total",
            "counter",
            "STATS tls_errors",
            f.tls_errors,
        ),
        (
            "ekacache_net_denied_total",
            "counter",
            "STATS denied",
            f.denied,
        ),
        ("ekacache_net_busy_total", "counter", "STATS busy", f.busy),
        (
            "ekacache_net_put_memory_bytes",
            "gauge",
            "PUT body bytes held in memory now",
            f.put_mem,
        ),
    ];
    for (name, kind, help, v) in rows {
        single(o, name, kind, help, Val::Int(v));
    }
    {
        let mut fam = family(
            o,
            "ekacache_net_requests_total",
            "counter",
            "GET, HAS and PUT requests read from authenticated connections",
        );
        for i in &f.identities {
            for (v, name) in crate::net::VERB_NAMES.iter().enumerate() {
                if i.requests[v] > 0 {
                    fam.add(
                        vec![lab("identity", &i.name), lab("verb", name)],
                        Val::Int(i.requests[v]),
                    );
                }
            }
        }
    }
    let per: [(&str, &str, IdentGet); 5] = [
        ("ekacache_net_hits_total", "GETs answered OK", |i| {
            Val::Int(i.hits)
        }),
        (
            "ekacache_net_received_bytes_total",
            "PUT body bytes read",
            |i| Val::Int(i.received),
        ),
        (
            "ekacache_net_sent_bytes_total",
            "GET value bytes written",
            |i| Val::Int(i.sent),
        ),
        (
            "ekacache_net_rate_busy_total",
            "ERR busy from the rate limit",
            |i| Val::Int(i.rate_busy),
        ),
        (
            "ekacache_net_throttled_seconds_total",
            "time requests waited for the rate limit",
            |i| Val::Ms(i.throttled_ns / 1_000_000),
        ),
    ];
    for (name, help, get) in per {
        let mut fam = family(o, name, "counter", help);
        for i in &f.identities {
            fam.add(vec![lab("identity", &i.name)], get(i));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_and_escapes() {
        let mut o = String::new();
        {
            let mut f = family(&mut o, "x", "gauge", "h");
            f.add(vec![("a", b"z".to_vec())], Val::Int(2));
            f.add(vec![("a", b"q\"\\\n".to_vec())], Val::Ms(1500));
        }
        single(&mut o, "y", "counter", "k", Val::Ms(7));
        single(&mut o, "u", "counter", "k", Val::Us(2_000_042));
        assert_eq!(
            o,
            "# HELP x h\n# TYPE x gauge\nx{a=\"q\\\"\\\\\\n\"} 1.500\nx{a=\"z\"} 2\n\
             # HELP y k\n# TYPE y counter\ny 0.007\n\
             # HELP u k\n# TYPE u counter\nu 2.000042\n"
        );
    }
}
