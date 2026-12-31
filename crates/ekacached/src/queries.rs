//! Query outcomes on the local socket (`behaviors/ecd-protocol.md` §Query outcomes, adopted
//! 2026-12-27; `ecd-remote.md` §Metrics `ekacache_local_queries_total`).
//!
//! A query is one lookup by a front end: a cc or rustc manifest (`m/`), or a Go action
//! (`go/a/`). Each connection follows its open query through the GETs that come after it and
//! settles it as exactly one [`Outcome`]. The counts are shared by every local socket.
//!
//! Adopted 2026-12-28 (`ecd-protocol.md` §Time saved): a cc or rustc query that a found
//! `GET t/<k2>` gave a [`Cost`] adds it, if it ends a hit, to its tool's time saved.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicI64, Ordering};

use ekacache_core::cost::Cost;
use ekacache_core::keys::slot::{self, Kind};

/// The front end a query came from, in STATS order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    Cc,
    Rustc,
    Go,
}

impl Tool {
    pub const ALL: [Tool; 3] = [Tool::Cc, Tool::Rustc, Tool::Go];

    /// The STATS field prefix and the metric's `tool` label, as `EKACACHE_LOG` names the tools.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Tool::Cc => "cc",
            Tool::Rustc => "rustc",
            Tool::Go => "go",
        }
    }
}

/// How a query ended, in STATS order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// the result was found (for cc, `o/` or a cached failure's `r/`)
    Hit,
    /// the manifest or action was not found
    NewKey,
    /// the manifest was found but no result was asked for: ec found the inputs changed
    InputsChanged,
    /// the result was asked for and not found
    ObjectGone,
}

impl Outcome {
    pub const ALL: [Outcome; 4] = [
        Outcome::Hit,
        Outcome::NewKey,
        Outcome::InputsChanged,
        Outcome::ObjectGone,
    ];

    /// The STATS field suffix.
    #[must_use]
    pub fn field(self) -> &'static str {
        match self {
            Outcome::Hit => "hits",
            Outcome::NewKey => "new",
            Outcome::InputsChanged => "changed",
            Outcome::ObjectGone => "gone",
        }
    }

    /// The metric's `outcome` label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Outcome::Hit => "hit",
            Outcome::NewKey => "new_key",
            Outcome::InputsChanged => "inputs_changed",
            Outcome::ObjectGone => "object_gone",
        }
    }
}

/// The time saved by one tool's hits (§Time saved), in STATS order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Saved {
    /// hits whose query had a cost
    Timed,
    /// the sum of their CPU times, in microseconds
    CpuUs,
    /// the sum of their wall-clock times, in microseconds
    WallUs,
}

impl Saved {
    pub const ALL: [Saved; 3] = [Saved::Timed, Saved::CpuUs, Saved::WallUs];

    /// The STATS field suffix.
    #[must_use]
    pub fn field(self) -> &'static str {
        match self {
            Saved::Timed => "timed",
            Saved::CpuUs => "saved_cpu_us",
            Saved::WallUs => "saved_wall_us",
        }
    }
}

/// The tool whose query `key` opens: a cc or rustc manifest, or a Go action.
#[must_use]
pub fn query_tool(key: &[u8]) -> Option<Tool> {
    match slot::kind(key) {
        Kind::CcManifest => Some(Tool::Cc),
        Kind::RustcManifest => Some(Tool::Rustc),
        Kind::GoAction => Some(Tool::Go),
        _ => None,
    }
}

/// The tools whose hits have a time saved: Go's `put` does not say what an action cost.
pub const TIMED_TOOLS: [Tool; 2] = [Tool::Cc, Tool::Rustc];

/// The counts, one per tool and outcome, and the time saved per tool.
#[derive(Debug, Default)]
pub struct Queries {
    counts: [[AtomicI64; 4]; 3],
    saved: [[AtomicI64; 3]; 3],
}

impl Queries {
    fn add(&self, tool: Tool, outcome: Outcome) {
        self.counts[tool as usize][outcome as usize].fetch_add(1, Ordering::Relaxed);
    }

    /// A hit of `tool` that had `cost`. The sums stop at `i64::MAX` rather than wrap (a
    /// `t/` value is whatever a client stored).
    fn add_saved(&self, tool: Tool, cost: Cost) {
        let row = &self.saved[tool as usize];
        let sat = |a: &AtomicI64, n: u64| {
            let n = i64::try_from(n).unwrap_or(i64::MAX);
            // A CAS loop: `fetch_update` is deprecated on newer toolchains and its
            // replacement `try_update` is unstable on the one CI pins.
            let mut v = a.load(Ordering::Relaxed);
            while let Err(now) = a.compare_exchange_weak(
                v,
                v.saturating_add(n),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                v = now;
            }
        };
        sat(&row[Saved::Timed as usize], 1);
        sat(&row[Saved::CpuUs as usize], cost.cpu_us);
        sat(&row[Saved::WallUs as usize], cost.wall_us);
    }

    /// `tool`'s time-saved figure `which`.
    #[must_use]
    pub fn saved(&self, tool: Tool, which: Saved) -> i64 {
        self.saved[tool as usize][which as usize].load(Ordering::Relaxed)
    }

    /// The count of `tool`'s queries that ended in `outcome`.
    #[must_use]
    pub fn get(&self, tool: Tool, outcome: Outcome) -> i64 {
        self.counts[tool as usize][outcome as usize].load(Ordering::Relaxed)
    }

    /// The STATS fields: ` <tool>_<outcome>=<n>` for each tool and outcome, in order.
    #[must_use]
    pub fn stats_suffix(&self) -> String {
        let mut s = String::new();
        for t in Tool::ALL {
            for o in Outcome::ALL {
                let _ = write!(s, " {}_{}={}", t.name(), o.field(), self.get(t, o));
            }
        }
        // §Time saved (2026-12-28): six fields after the twelve
        for t in TIMED_TOOLS {
            for w in Saved::ALL {
                let _ = write!(s, " {}_{}={}", t.name(), w.field(), self.saved(t, w));
            }
        }
        s
    }
}

/// One connection's open query.
#[derive(Clone, Copy, Debug)]
struct Open {
    tool: Tool,
    /// cc: `r/` was found (a cached failure)
    failed: bool,
    /// §Time saved: the cost a found `t/` gave
    cost: Option<Cost>,
}

/// One connection's open query, if any.
#[derive(Debug, Default)]
pub struct Tracker {
    open: Option<Open>,
}

impl Tracker {
    /// Whether a found GET of `key` should give the open query its cost (§Time saved): `key`
    /// is a `t/` key and a cc or rustc query is open. The caller reads the value and passes it
    /// to [`Tracker::cost`].
    #[must_use]
    pub fn wants_cost(&self, key: &[u8]) -> bool {
        slot::kind(key) == Kind::Cost
            && self
                .open
                .is_some_and(|o| matches!(o.tool, Tool::Cc | Tool::Rustc))
    }

    /// The value of the `t/` entry [`Tracker::wants_cost`] asked for. One that does not parse
    /// gives no cost.
    pub fn cost(&mut self, value: &[u8]) {
        if let Some(o) = &mut self.open {
            o.cost = Cost::parse(value);
        }
    }

    /// Settle `o` as `outcome`, with its time saved if it is a hit that had a cost.
    fn end(q: &Queries, o: Open, outcome: Outcome) {
        q.add(o.tool, outcome);
        if outcome == Outcome::Hit
            && let Some(c) = o.cost
        {
            q.add_saved(o.tool, c);
        }
    }

    /// A GET of `key` was answered, a hit when `found`.
    pub fn get(&mut self, q: &Queries, key: &[u8], found: bool) {
        let kind = slot::kind(key);
        if let Some(tool) = query_tool(key) {
            self.settle(q);
            if found {
                self.open = Some(Open {
                    tool,
                    failed: false,
                    cost: None,
                });
            } else {
                q.add(tool, Outcome::NewKey);
            }
            return;
        }
        let Some(o) = self.open else {
            return;
        };
        match (kind, o.tool) {
            (Kind::ExitStatus, Tool::Cc) if found => {
                self.open = Some(Open { failed: true, ..o });
            }
            (Kind::Object, Tool::Cc | Tool::Rustc) | (Kind::GoOutput, Tool::Go) => {
                self.open = None;
                let outcome = if found || o.failed {
                    Outcome::Hit
                } else {
                    Outcome::ObjectGone
                };
                Self::end(q, o, outcome);
            }
            _ => {}
        }
    }

    /// A request other than GET or IDS, or the end of the connection: the open query is over.
    /// A cc query whose `r/` was found is a hit (a cached failure); any other never asked for
    /// its result.
    pub fn settle(&mut self, q: &Queries) {
        if let Some(o) = self.open.take() {
            let outcome = if o.failed {
                Outcome::Hit
            } else {
                Outcome::InputsChanged
            };
            Self::end(q, o, outcome);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(steps: &[(&[u8], bool)], close: bool) -> Queries {
        let q = Queries::default();
        let mut t = Tracker::default();
        for (key, found) in steps {
            if key.is_empty() {
                t.settle(&q);
            } else {
                t.get(&q, key, *found);
            }
        }
        if close {
            t.settle(&q);
        }
        q
    }

    fn only(q: &Queries, tool: Tool, outcome: Outcome) {
        for t in Tool::ALL {
            for o in Outcome::ALL {
                let want = i64::from(t == tool && o == outcome);
                assert_eq!(q.get(t, o), want, "{t:?} {o:?}");
            }
        }
    }

    #[test]
    fn cc_lookups() {
        // a hit: the manifest, then r/ o/ d/ e/ pipelined
        let hit: &[(&[u8], bool)] = &[
            (b"m/aa", true),
            (b"r/bb", false),
            (b"o/bb", true),
            (b"d/bb", false),
            (b"e/bb", true),
        ];
        only(&run(hit, true), Tool::Cc, Outcome::Hit);
        // a cached failure: r/ found, no o/
        let failed: &[(&[u8], bool)] = &[(b"m/aa", true), (b"r/bb", true), (b"o/bb", false)];
        only(&run(failed, true), Tool::Cc, Outcome::Hit);
        only(&run(&[(b"m/aa", false)], true), Tool::Cc, Outcome::NewKey);
        let gone: &[(&[u8], bool)] = &[(b"m/aa", true), (b"r/bb", false), (b"o/bb", false)];
        only(&run(gone, true), Tool::Cc, Outcome::ObjectGone);
        // validation failed: the compile's PUTs (here a settle) follow the manifest
        only(
            &run(&[(b"m/aa", true), (b"", false)], false),
            Tool::Cc,
            Outcome::InputsChanged,
        );
        // ... or the connection ends
        only(
            &run(&[(b"m/aa", true)], true),
            Tool::Cc,
            Outcome::InputsChanged,
        );
        // ... or the next query starts
        let q = run(&[(b"m/aa", true), (b"m/cc", false)], true);
        assert_eq!(q.get(Tool::Cc, Outcome::InputsChanged), 1);
        assert_eq!(q.get(Tool::Cc, Outcome::NewKey), 1);
    }

    #[test]
    fn rustc_and_go() {
        let hit: &[(&[u8], bool)] = &[(b"m/rs/aa", true), (b"o/bb", true), (b"e/bb", false)];
        only(&run(hit, true), Tool::Rustc, Outcome::Hit);
        // r/ is cc's alone
        let gone: &[(&[u8], bool)] = &[(b"m/rs/aa", true), (b"r/bb", true), (b"o/bb", false)];
        only(&run(gone, true), Tool::Rustc, Outcome::ObjectGone);
        only(
            &run(&[(b"m/rs/aa", false)], true),
            Tool::Rustc,
            Outcome::NewKey,
        );
        let go: &[(&[u8], bool)] = &[(b"go/a/aa", true), (b"go/o/bb", true)];
        only(&run(go, true), Tool::Go, Outcome::Hit);
        let go: &[(&[u8], bool)] = &[(b"go/a/aa", true), (b"go/o/bb", false)];
        only(&run(go, true), Tool::Go, Outcome::ObjectGone);
        only(
            &run(&[(b"go/a/aa", false)], true),
            Tool::Go,
            Outcome::NewKey,
        );
    }

    #[test]
    fn stray_gets_count_nothing() {
        // results with no open query, another tool's result, other keys
        let q = run(
            &[
                (b"o/bb", true),
                (b"go/o/bb", false),
                (b"r/bb", true),
                (b"e/bb", true),
                (b"user-key", true),
            ],
            true,
        );
        assert_eq!(q.stats_suffix(), Queries::default().stats_suffix());
        // a Go action's query is not settled by o/
        let q = run(&[(b"go/a/aa", true), (b"o/bb", true)], true);
        only(&q, Tool::Go, Outcome::InputsChanged);
    }

    #[test]
    fn stats_fields() {
        let q = Queries::default();
        q.add(Tool::Rustc, Outcome::ObjectGone);
        assert_eq!(
            q.stats_suffix(),
            " cc_hits=0 cc_new=0 cc_changed=0 cc_gone=0 \
             rustc_hits=0 rustc_new=0 rustc_changed=0 rustc_gone=1 \
             go_hits=0 go_new=0 go_changed=0 go_gone=0 \
             cc_timed=0 cc_saved_cpu_us=0 cc_saved_wall_us=0 \
             rustc_timed=0 rustc_saved_cpu_us=0 rustc_saved_wall_us=0"
        );
    }

    /// Steps with a `t/` value: (key, found, the value a wanted `t/` GET read).
    fn timed(steps: &[(&[u8], bool, &[u8])]) -> Queries {
        let q = Queries::default();
        let mut t = Tracker::default();
        for (key, found, value) in steps {
            if key.is_empty() {
                t.settle(&q);
                continue;
            }
            if *found && t.wants_cost(key) {
                t.cost(value);
            }
            t.get(&q, key, *found);
        }
        t.settle(&q);
        q
    }

    fn saved(q: &Queries, tool: Tool) -> [i64; 3] {
        Saved::ALL.map(|w| q.saved(tool, w))
    }

    #[test]
    fn time_saved() {
        // a cc hit: r/ t/ o/ d/ e/
        let q = timed(&[
            (b"m/aa", true, b""),
            (b"r/bb", false, b""),
            (b"t/bb", true, b"1500 2000\n"),
            (b"o/bb", true, b""),
            (b"e/bb", true, b""),
        ]);
        assert_eq!(saved(&q, Tool::Cc), [1, 1500, 2000]);
        assert_eq!(saved(&q, Tool::Rustc), [0, 0, 0]);
        // a cached failure: r/ found, no o/
        let q = timed(&[
            (b"m/aa", true, b""),
            (b"r/bb", true, b""),
            (b"t/bb", true, b"7 9\n"),
            (b"o/bb", false, b""),
        ]);
        assert_eq!(saved(&q, Tool::Cc), [1, 7, 9]);
        // ... and one whose connection ends after the t/
        let q = timed(&[
            (b"m/aa", true, b""),
            (b"r/bb", true, b""),
            (b"t/bb", true, b"7 9\n"),
        ]);
        assert_eq!(saved(&q, Tool::Cc), [1, 7, 9]);
        // rustc: t/ o/ e/; two hits add up
        let q = timed(&[
            (b"m/rs/aa", true, b""),
            (b"t/bb", true, b"10 20\n"),
            (b"o/bb", true, b""),
            (b"m/rs/cc", true, b""),
            (b"t/dd", true, b"1 2\n"),
            (b"o/dd", true, b""),
        ]);
        assert_eq!(saved(&q, Tool::Rustc), [2, 11, 22]);
        assert_eq!(q.get(Tool::Rustc, Outcome::Hit), 2);
    }

    #[test]
    fn time_saved_only_for_timed_hits() {
        let none = [0, 0, 0];
        // no t/, a t/ miss, a bad value: a hit without time
        for steps in [
            &[(&b"m/aa"[..], true, &b""[..]), (b"o/bb", true, b"")][..],
            &[
                (b"m/aa", true, b""),
                (b"t/bb", false, b"1 2\n"),
                (b"o/bb", true, b""),
            ],
            &[
                (b"m/aa", true, b""),
                (b"t/bb", true, b"junk"),
                (b"o/bb", true, b""),
            ],
        ] {
            let q = timed(steps);
            assert_eq!(q.get(Tool::Cc, Outcome::Hit), 1);
            assert_eq!(saved(&q, Tool::Cc), none);
        }
        // the object is gone, or the inputs changed: nothing saved
        let gone = timed(&[
            (b"m/aa", true, b""),
            (b"t/bb", true, b"1 2\n"),
            (b"o/bb", false, b""),
        ]);
        assert_eq!(gone.get(Tool::Cc, Outcome::ObjectGone), 1);
        assert_eq!(saved(&gone, Tool::Cc), none);
        let changed = timed(&[(b"m/aa", true, b""), (b"t/bb", true, b"1 2\n")]);
        assert_eq!(changed.get(Tool::Cc, Outcome::InputsChanged), 1);
        assert_eq!(saved(&changed, Tool::Cc), none);
        // a t/ with no query, or in a Go query, is not wanted
        let t = Tracker::default();
        assert!(!t.wants_cost(b"t/bb"));
        let q = Queries::default();
        let mut t = Tracker::default();
        t.get(&q, b"go/a/aa", true);
        assert!(!t.wants_cost(b"t/bb"));
        t.get(&q, b"m/aa", true);
        assert!(t.wants_cost(b"t/bb"));
        assert!(!t.wants_cost(b"o/bb"));
        // the cost belongs to its query: the next query starts without one
        let q = timed(&[
            (b"m/aa", true, b""),
            (b"t/bb", true, b"1 2\n"),
            (b"m/cc", true, b""),
            (b"o/dd", true, b""),
        ]);
        assert_eq!(q.get(Tool::Cc, Outcome::Hit), 1);
        assert_eq!(saved(&q, Tool::Cc), none);
    }

    #[test]
    fn time_saved_saturates() {
        let q = Queries::default();
        let big = Cost {
            cpu_us: u64::MAX,
            wall_us: 1,
        };
        q.add_saved(Tool::Cc, big);
        q.add_saved(Tool::Cc, big);
        assert_eq!(saved(&q, Tool::Cc), [2, i64::MAX, 2]);
    }
}
