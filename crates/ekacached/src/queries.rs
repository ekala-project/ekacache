//! Query outcomes on the local socket (`behaviors/ecd-protocol.md` §Query outcomes, adopted
//! 2026-12-27; `ecd-remote.md` §Metrics `ekacache_local_queries_total`).
//!
//! A query is one lookup by a front end: a cc or rustc manifest (`m/`), or a Go action
//! (`go/a/`). Each connection follows its open query through the GETs that come after it and
//! settles it as exactly one [`Outcome`]. The counts are shared by every local socket.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicI64, Ordering};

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

/// The counts, one per tool and outcome.
#[derive(Debug, Default)]
pub struct Queries {
    counts: [[AtomicI64; 4]; 3],
}

impl Queries {
    fn add(&self, tool: Tool, outcome: Outcome) {
        self.counts[tool as usize][outcome as usize].fetch_add(1, Ordering::Relaxed);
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
        s
    }
}

/// One connection's open query: the tool, and for cc whether `r/` was found.
#[derive(Debug, Default)]
pub struct Tracker {
    open: Option<(Tool, bool)>,
}

impl Tracker {
    /// A GET of `key` was answered, a hit when `found`.
    pub fn get(&mut self, q: &Queries, key: &[u8], found: bool) {
        let kind = slot::kind(key);
        let tool = match kind {
            Kind::CcManifest => Some(Tool::Cc),
            Kind::RustcManifest => Some(Tool::Rustc),
            Kind::GoAction => Some(Tool::Go),
            _ => None,
        };
        if let Some(tool) = tool {
            self.settle(q);
            if found {
                self.open = Some((tool, false));
            } else {
                q.add(tool, Outcome::NewKey);
            }
            return;
        }
        match (kind, self.open) {
            (Kind::ExitStatus, Some((Tool::Cc, _))) if found => {
                self.open = Some((Tool::Cc, true));
            }
            (Kind::Object, Some((t @ (Tool::Cc | Tool::Rustc), r)))
            | (Kind::GoOutput, Some((t @ Tool::Go, r))) => {
                self.open = None;
                q.add(
                    t,
                    if found || r {
                        Outcome::Hit
                    } else {
                        Outcome::ObjectGone
                    },
                );
            }
            _ => {}
        }
    }

    /// A request other than GET or IDS, or the end of the connection: the open query is over.
    /// A cc query whose `r/` was found is a hit (a cached failure); any other never asked for
    /// its result.
    pub fn settle(&mut self, q: &Queries) {
        if let Some((tool, r)) = self.open.take() {
            q.add(
                tool,
                if r {
                    Outcome::Hit
                } else {
                    Outcome::InputsChanged
                },
            );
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
             go_hits=0 go_new=0 go_changed=0 go_gone=0"
        );
    }
}
