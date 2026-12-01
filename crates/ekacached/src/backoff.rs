//! The accept-error backoff of every listener (`behaviors/ecd-remote.md` §Accept errors;
//! `ecd-daemon.md` Q-DAEMON-5, adopted 2026-11-30).
//!
//! An accept error no longer ends the loop: it is logged as
//! `accept: <error>; retrying in <d>`, and the loop sleeps `<d>`, which starts at 5 ms, doubles
//! after each consecutive error and stops growing at 1 s. A successful accept resets it.

use std::time::Duration;

const FIRST: Duration = Duration::from_millis(5);
const MAX: Duration = Duration::from_secs(1);

/// The delay before the next accept after consecutive errors.
#[derive(Debug, Default)]
pub struct Backoff {
    last: Option<Duration>,
}

impl Backoff {
    pub fn new() -> Backoff {
        Backoff::default()
    }

    /// An accept failed: the delay to wait before the next one.
    pub fn failed(&mut self) -> Duration {
        let d = self.last.map_or(FIRST, |d| (d * 2).min(MAX));
        self.last = Some(d);
        d
    }

    /// An accept succeeded.
    pub fn reset(&mut self) {
        self.last = None;
    }
}

/// `time.Duration.String()` for the whole milliseconds and seconds the backoff produces:
/// `5ms`, `640ms`, `1s`.
pub fn go_duration(d: Duration) -> String {
    let ms = d.as_millis();
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{}s", d.as_secs_f64())
    }
}

/// The log line for an accept error: `accept: <error>; retrying in <d>`.
pub fn log_line(err: &[u8], d: Duration) -> Vec<u8> {
    let mut msg = b"accept: ".to_vec();
    msg.extend_from_slice(err);
    msg.extend_from_slice(format!("; retrying in {}", go_duration(d)).as_bytes());
    msg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doubles_to_one_second_and_resets() {
        let mut b = Backoff::new();
        let got: Vec<String> = (0..10).map(|_| go_duration(b.failed())).collect();
        assert_eq!(
            got,
            [
                "5ms", "10ms", "20ms", "40ms", "80ms", "160ms", "320ms", "640ms", "1s", "1s"
            ]
        );
        b.reset();
        assert_eq!(b.failed(), FIRST);
    }
}
