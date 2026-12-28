//! The value of a `t/<k2>` entry: what the compile that stored the entry cost (adopted
//! 2026-12-28; `behaviors/ec-keys.md` §Key types and prefixes, §Compile cost).
//!
//! ec writes it with the rest of a cc or rustc store, and ecd adds it up for the hits it
//! counts (`behaviors/ecd-protocol.md` §Time saved). The text is
//! `<cpu_us> <wall_us>\n`: the compiler's CPU time (user plus system, its waited-for
//! descendants included) and its wall-clock time, in microseconds, in decimal with no sign or
//! leading zeros.

use std::time::Duration;

/// A compile's cost, in microseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cost {
    pub cpu_us: u64,
    pub wall_us: u64,
}

/// The longest value [`Cost::parse`] reads: two 20-digit numbers, a space and a newline.
pub const MAX_LEN: usize = 42;

impl Cost {
    /// From durations, saturating at `u64::MAX` microseconds.
    #[must_use]
    pub fn new(cpu: Duration, wall: Duration) -> Self {
        let us = |d: Duration| u64::try_from(d.as_micros()).unwrap_or(u64::MAX);
        Self {
            cpu_us: us(cpu),
            wall_us: us(wall),
        }
    }

    /// The stored text.
    #[must_use]
    pub fn encode(self) -> Vec<u8> {
        format!("{} {}\n", self.cpu_us, self.wall_us).into_bytes()
    }

    /// The stored text read back. Anything that is not exactly what [`Cost::encode`] writes
    /// is `None`.
    #[must_use]
    pub fn parse(text: &[u8]) -> Option<Self> {
        let body = text.strip_suffix(b"\n")?;
        let mut parts = body.split(|&b| b == b' ');
        let (cpu, wall) = (parts.next()?, parts.next()?);
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            cpu_us: number(cpu)?,
            wall_us: number(wall)?,
        })
    }
}

/// A decimal `u64` with no sign and no leading zeros.
fn number(digits: &[u8]) -> Option<u64> {
    if digits.is_empty()
        || !digits.iter().all(u8::is_ascii_digit)
        || (digits.len() > 1 && digits[0] == b'0')
    {
        return None;
    }
    std::str::from_utf8(digits).ok()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let c = Cost::new(Duration::from_millis(1500), Duration::from_micros(2));
        assert_eq!(c.encode(), b"1500000 2\n");
        assert_eq!(Cost::parse(&c.encode()), Some(c));
        let max = Cost {
            cpu_us: u64::MAX,
            wall_us: 0,
        };
        assert_eq!(max.encode().len(), MAX_LEN - 19);
        assert_eq!(Cost::parse(&max.encode()), Some(max));
        assert_eq!(
            Cost::new(Duration::MAX, Duration::ZERO).cpu_us,
            u64::MAX,
            "saturates"
        );
    }

    #[test]
    fn rejects_anything_else() {
        for bad in [
            &b""[..],
            b"1 2",
            b"1 2\n\n",
            b"1\n",
            b"1 2 3\n",
            b"01 2\n",
            b"+1 2\n",
            b"-1 2\n",
            b"1  2\n",
            b" 1 2\n",
            b"1 x\n",
            b"18446744073709551616 0\n",
        ] {
            assert_eq!(Cost::parse(bad), None, "{bad:?}");
        }
    }
}
