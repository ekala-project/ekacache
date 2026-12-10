//! A small benchmark harness for the `benches/` targets (`doc/benchmarks.md`).
//!
//! It has no dependencies, so no new crate enters the lock (`implementation/01-workspace.md`
//! §Dependencies). Each benchmark is calibrated to an iteration count that takes about
//! [`Bench::sample_time`], then timed over a number of samples. The report gives the median
//! time per iteration, the 10th to 90th percentile spread and, for benchmarks that move bytes,
//! the throughput at the median.
//!
//! The arguments come after `--` on the `cargo bench` command line:
//!
//! ```text
//! cargo bench -p ekacached --bench store -- [FILTER…] [--quick] [--list]
//!     [--save FILE] [--baseline FILE]
//! ```
//!
//! - `FILTER`: run only the benchmarks whose name contains one of these substrings.
//! - `--quick`: fewer and shorter samples, for a smoke run.
//! - `--list`: print the names and run nothing.
//! - `--save FILE`: merge the results into a TSV file (`name`, `median ns`, `p10 ns`,
//!   `p90 ns`), replacing rows of the same name, so several bench binaries can share one file.
//! - `--baseline FILE`: compare each result with a saved run and print the change.
//!
//! `EKACACHE_BENCH_SAVE` and `EKACACHE_BENCH_BASELINE` set the last two for every binary of a
//! `cargo bench --workspace` run.

// nanosecond counts and byte totals become f64 for the statistics; 52 bits are plenty
#![allow(clippy::cast_precision_loss)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::hint::black_box;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// One finished benchmark.
#[derive(Debug, Clone)]
pub struct Measurement {
    pub name: String,
    /// nanoseconds per iteration
    pub median: f64,
    pub p10: f64,
    pub p90: f64,
    /// bytes processed per iteration (0 = not a throughput benchmark)
    pub bytes: u64,
}

/// The harness: parse the arguments once, then [`Bench::run`] each benchmark.
#[derive(Debug)]
pub struct Bench {
    filters: Vec<String>,
    list: bool,
    save: Option<PathBuf>,
    /// name → (median, relative spread) of the saved run
    baseline: BTreeMap<String, (f64, f64)>,
    samples: usize,
    /// target duration of one sample
    pub sample_time: Duration,
    done: Vec<Measurement>,
    header: bool,
}

impl Bench {
    /// The harness for this process's arguments and environment.
    ///
    /// # Panics
    /// On an unreadable `--baseline` file or a flag without its value.
    #[must_use]
    pub fn from_args() -> Bench {
        let mut b = Bench {
            filters: Vec::new(),
            list: false,
            save: std::env::var_os("EKACACHE_BENCH_SAVE").map(PathBuf::from),
            baseline: BTreeMap::new(),
            samples: 25,
            sample_time: Duration::from_millis(40),
            done: Vec::new(),
            header: false,
        };
        let mut baseline = std::env::var_os("EKACACHE_BENCH_BASELINE").map(PathBuf::from);
        let mut args = std::env::args().skip(1);
        while let Some(a) = args.next() {
            match a.as_str() {
                // cargo passes --bench; libtest's flags are accepted and ignored
                "--bench" | "--nocapture" | "--test" => {}
                "--quick" => {
                    b.samples = 8;
                    b.sample_time = Duration::from_millis(10);
                }
                "--list" => b.list = true,
                "--save" => b.save = Some(args.next().expect("--save FILE").into()),
                "--baseline" => baseline = Some(args.next().expect("--baseline FILE").into()),
                f if f.starts_with("--") => eprintln!("bench: ignoring {f}"),
                f => b.filters.push(f.to_owned()),
            }
        }
        if let Some(p) = baseline {
            let text = std::fs::read_to_string(&p)
                .unwrap_or_else(|e| panic!("bench: baseline {}: {e}", p.display()));
            b.baseline = parse_tsv(&text)
                .into_iter()
                .map(|m| (m.name.clone(), (m.median, spread(&m))))
                .collect();
        }
        b
    }

    /// Does `name` pass the filters?
    #[must_use]
    pub fn wants(&self, name: &str) -> bool {
        self.filters.is_empty() || self.filters.iter().any(|f| name.contains(f.as_str()))
    }

    /// Does any benchmark starting with `prefix` pass the filters? For skipping expensive setup.
    #[must_use]
    pub fn wants_group(&self, prefix: &str) -> bool {
        self.filters.is_empty()
            || self
                .filters
                .iter()
                .any(|f| prefix.contains(f.as_str()) || f.starts_with(prefix))
    }

    /// `--list`: names are printed and nothing runs.
    #[must_use]
    pub fn listing(&self) -> bool {
        self.list
    }

    /// Time `f`. `bytes` is the data one call processes (0 for none).
    pub fn run<R>(&mut self, name: &str, bytes: u64, mut f: impl FnMut() -> R) {
        if !self.wants(name) {
            return;
        }
        if self.list {
            println!("{name}");
            return;
        }
        // warm up and calibrate: double the batch until it takes a tenth of a sample
        let mut iters: u64 = 1;
        loop {
            let t = Instant::now();
            for _ in 0..iters {
                black_box(f());
            }
            let dt = t.elapsed();
            if dt >= self.sample_time / 10 || iters >= 1 << 30 {
                let per = dt.as_secs_f64() / iters as f64;
                iters = ((self.sample_time.as_secs_f64() / per.max(1e-9)) as u64).max(1);
                break;
            }
            iters *= 2;
        }
        let mut per_iter = Vec::with_capacity(self.samples);
        for _ in 0..self.samples {
            let t = Instant::now();
            for _ in 0..iters {
                black_box(f());
            }
            per_iter.push(t.elapsed().as_nanos() as f64 / iters as f64);
        }
        self.record(name, bytes, per_iter);
    }

    /// Time `f` on a fresh input from `setup` each call; only `f` is timed. For benchmarks
    /// that consume or change their input (a PUT of a new key, a cold cache).
    pub fn run_with_setup<S, R>(
        &mut self,
        name: &str,
        bytes: u64,
        mut setup: impl FnMut() -> S,
        mut f: impl FnMut(S) -> R,
    ) {
        if !self.wants(name) {
            return;
        }
        if self.list {
            println!("{name}");
            return;
        }
        // calibrate on whole calls, setup included, so slow setups don't stall the run
        let deadline = Instant::now() + self.sample_time * self.samples as u32;
        let mut per_iter = Vec::new();
        let mut timed = Duration::ZERO;
        let min = self.samples.max(5);
        while per_iter.len() < min || (Instant::now() < deadline && per_iter.len() < 100_000) {
            let s = setup();
            let t = Instant::now();
            black_box(f(s));
            let dt = t.elapsed();
            timed += dt;
            per_iter.push(dt.as_nanos() as f64);
            if per_iter.len() >= min && timed > self.sample_time * self.samples as u32 {
                break;
            }
        }
        self.record(name, bytes, per_iter);
    }

    /// Record a measurement taken some other way (an external process, a pipelined batch),
    /// as nanoseconds per operation for each sample.
    pub fn record(&mut self, name: &str, bytes: u64, mut per_iter: Vec<f64>) {
        per_iter.sort_by(f64::total_cmp);
        let m = Measurement {
            name: name.to_owned(),
            median: percentile(&per_iter, 0.5),
            p10: percentile(&per_iter, 0.1),
            p90: percentile(&per_iter, 0.9),
            bytes,
        };
        self.print(&m);
        self.done.push(m);
    }

    fn print(&mut self, m: &Measurement) {
        if !self.header {
            self.header = true;
            println!(
                "{:<44} {:>10} {:>23} {:>12} {:>9}",
                "benchmark", "median", "p10 .. p90", "throughput", "change"
            );
        }
        let mut line = format!(
            "{:<44} {:>10} {:>10} .. {:<10} ",
            m.name,
            fmt_ns(m.median),
            fmt_ns(m.p10),
            fmt_ns(m.p90)
        );
        if m.bytes > 0 {
            let _ = write!(line, "{:>12}", fmt_rate(m.bytes as f64 / (m.median * 1e-9)));
        } else {
            let _ = write!(line, "{:>12}", "");
        }
        if let Some(&(base, base_spread)) = self.baseline.get(&m.name) {
            let change = (m.median - base) / base * 100.0;
            // half the wider p10..p90 spread of the two runs, in percent: inside it is noise
            let noise = (spread(m).max(base_spread) * 50.0).max(2.0);
            let tag = if change.abs() <= noise {
                "  ~"
            } else if change < 0.0 {
                "  faster"
            } else {
                "  slower"
            };
            let _ = write!(line, " {change:>+8.1}%{tag}");
        }
        println!("{}", line.trim_end());
    }

    /// Write `--save` and return the measurements.
    ///
    /// # Panics
    /// When the save file cannot be written.
    pub fn finish(self) -> Vec<Measurement> {
        if let Some(p) = self.save.as_ref().filter(|_| !self.list) {
            let mut all: BTreeMap<String, Measurement> = std::fs::read_to_string(p)
                .map(|t| parse_tsv(&t))
                .unwrap_or_default()
                .into_iter()
                .map(|m| (m.name.clone(), m))
                .collect();
            for m in &self.done {
                all.insert(m.name.clone(), m.clone());
            }
            let mut out = String::from("# name\tmedian_ns\tp10_ns\tp90_ns\tbytes\n");
            for m in all.values() {
                let _ = writeln!(
                    out,
                    "{}\t{:.1}\t{:.1}\t{:.1}\t{}",
                    m.name, m.median, m.p10, m.p90, m.bytes
                );
            }
            if let Some(d) = p.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            std::fs::write(p, out).unwrap_or_else(|e| panic!("bench: save {}: {e}", p.display()));
        }
        self.done
    }
}

/// `(p90 - p10) / median`.
fn spread(m: &Measurement) -> f64 {
    (m.p90 - m.p10) / m.median
}

fn percentile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let i = ((sorted.len() - 1) as f64 * q).round() as usize;
    sorted[i]
}

fn parse_tsv(text: &str) -> Vec<Measurement> {
    text.lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
        .filter_map(|l| {
            let mut f = l.split('\t');
            Some(Measurement {
                name: f.next()?.to_owned(),
                median: f.next()?.parse().ok()?,
                p10: f.next()?.parse().ok()?,
                p90: f.next()?.parse().ok()?,
                bytes: f.next().and_then(|b| b.parse().ok()).unwrap_or(0),
            })
        })
        .collect()
}

/// `1.23 µs`, `456 ns`, `7.89 ms`.
#[must_use]
pub fn fmt_ns(ns: f64) -> String {
    if ns < 1e3 {
        format!("{ns:.1} ns")
    } else if ns < 1e6 {
        format!("{:.2} µs", ns / 1e3)
    } else if ns < 1e9 {
        format!("{:.2} ms", ns / 1e6)
    } else {
        format!("{:.2} s", ns / 1e9)
    }
}

fn fmt_rate(bytes_per_s: f64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes_per_s >= GIB {
        format!("{:.2} GiB/s", bytes_per_s / GIB)
    } else {
        format!("{:.1} MiB/s", bytes_per_s / MIB)
    }
}

/// Deterministic pseudo-random bytes (xorshift), for incompressible test data.
#[must_use]
pub fn random_bytes(n: usize, seed: u64) -> Vec<u8> {
    let mut s = seed | 1;
    let mut out = Vec::with_capacity(n + 8);
    while out.len() < n {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        out.extend_from_slice(&s.to_le_bytes());
    }
    out.truncate(n);
    out
}

/// Bytes that compress about as well as object code: random words drawn from a small
/// vocabulary, with runs of zeros.
#[must_use]
pub fn object_like_bytes(n: usize, seed: u64) -> Vec<u8> {
    let vocab = random_bytes(4096, seed ^ 0x9e37_79b9);
    let mut pick = random_bytes(n / 4 + 8, seed);
    let mut out = Vec::with_capacity(n + 64);
    let mut i = 0;
    while out.len() < n {
        let r = pick[i % pick.len()] as usize;
        i += 1;
        if r < 24 {
            out.resize(out.len() + (r + 1) * 4, 0);
        } else {
            let at = (r * 16) % (vocab.len() - 16);
            let len = 4 + r % 12;
            out.extend_from_slice(&vocab[at..at + len]);
        }
        if i % pick.len() == 0 {
            pick.rotate_left(1);
        }
    }
    out.truncate(n);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tsv_round_trip() {
        let t = "# h\na/b\t10.0\t9.0\t11.0\t4096\nc\t1.5\t1.0\t2.0\t0\n";
        let m = parse_tsv(t);
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].name, "a/b");
        assert_eq!(m[0].bytes, 4096);
        assert!((m[1].median - 1.5).abs() < 1e-9);
    }

    #[test]
    fn data_generators_are_deterministic() {
        assert_eq!(random_bytes(100, 7), random_bytes(100, 7));
        assert_eq!(object_like_bytes(1000, 7).len(), 1000);
    }
}
