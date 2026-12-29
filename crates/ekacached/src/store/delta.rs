//! zstd deltas for the delta-compression study (`implementation/17-delta-compression.md`
//! §Store, phase C0): a value stored as one zstd frame compressed against an earlier value, its
//! base. Not part of any normative format; nothing in the store calls it yet. The `delta`
//! example and the `delta/` benchmarks use it.
//!
//! A delta is the target compressed with the base as a single-use prefix (`ZSTD_CCtx_refPrefix`),
//! long-distance matching on and a window covering base and target, which is what
//! `zstd --patch-from` does. Decoding needs the same base bytes and a window limit at least as
//! large. The frame records the target's length, so a decoder can size its buffer and refuse a
//! delta that claims more than it should.
//!
//! [`decode_with`] streams: it decodes [`STEP`] bytes at a time into one buffer and hands each
//! piece on, as a GET writes a value to its socket a chunk at a time (`server::CHUNK`), so a
//! large value is never held whole. The base is: zstd needs the whole prefix in memory.

use zstd::zstd_safe::{self, CCtx, CParameter, DCtx, DParameter, InBuffer, OutBuffer};

/// The largest value or base a delta is made from (§Store, `deltaMax`).
pub const DELTA_MAX: usize = 128 << 20;

/// A delta is kept only if it is under this share of the target's whole zstd-1 size (§Store,
/// `r`); otherwise the target is stored whole and becomes the family's base.
pub const KEEP_RATIO: f64 = 0.8;

/// How many bytes [`decode_with`] hands its sink at most at a time: a GET's chunk.
pub const STEP: usize = 256 << 10;

/// zstd's largest window log: `ZSTD_WINDOWLOG_MAX_64`, or `ZSTD_WINDOWLOG_MAX_32` on a 32-bit
/// host, where zstd refuses 31.
const WINDOW_LOG_MAX: u32 = if usize::BITS == 64 { 31 } else { 30 };

/// Why a delta could not be made or decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The target or the base is over [`DELTA_MAX`].
    TooLarge,
    /// The frame does not say how long its content is.
    NoContentSize,
    /// The frame's content is not the length the caller expects.
    WrongSize { want: usize, got: u64 },
    /// zstd refused: its error name.
    Zstd(&'static str),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::TooLarge => write!(f, "value or base over {DELTA_MAX} bytes"),
            Error::NoContentSize => f.write_str("delta frame without a content size"),
            Error::WrongSize { want, got } => {
                write!(f, "delta decodes to {got} bytes, expected {want}")
            }
            Error::Zstd(e) => write!(f, "zstd: {e}"),
        }
    }
}

impl std::error::Error for Error {}

fn zerr(code: usize) -> Error {
    Error::Zstd(zstd_safe::get_error_name(code))
}

/// The window log that covers `base` and `target` together: at least 10, at most
/// [`WINDOW_LOG_MAX`].
#[must_use]
pub fn window_log(base: usize, target: usize) -> u32 {
    let n = base.saturating_add(target).max(1 << 10);
    let log = usize::BITS - (n - 1).leading_zeros();
    log.clamp(10, WINDOW_LOG_MAX)
}

/// The delta of `target` against `base` at zstd `level`.
pub fn encode(target: &[u8], base: &[u8], level: i32) -> Result<Vec<u8>, Error> {
    if target.len() > DELTA_MAX || base.len() > DELTA_MAX {
        return Err(Error::TooLarge);
    }
    let mut c = CCtx::create();
    c.set_parameter(CParameter::CompressionLevel(level))
        .map_err(zerr)?;
    c.set_parameter(CParameter::WindowLog(window_log(base.len(), target.len())))
        .map_err(zerr)?;
    c.set_parameter(CParameter::EnableLongDistanceMatching(true))
        .map_err(zerr)?;
    c.set_parameter(CParameter::ContentSizeFlag(true))
        .map_err(zerr)?;
    c.ref_prefix(base).map_err(zerr)?;
    let mut out = Vec::with_capacity(zstd_safe::compress_bound(target.len()));
    c.compress2(&mut out, target).map_err(zerr)?;
    Ok(out)
}

/// The length a delta decodes to, from its frame header.
pub fn content_size(delta: &[u8]) -> Result<u64, Error> {
    match zstd_safe::get_frame_content_size(delta) {
        Ok(Some(n)) => Ok(n),
        Ok(None) => Err(Error::NoContentSize),
        Err(_) => Err(Error::Zstd("not a zstd frame")),
    }
}

/// Decodes a delta made against `base`. `want` is the value's length as the store recorded
/// it; a frame claiming another length is refused before anything is allocated.
pub fn decode(delta: &[u8], base: &[u8], want: usize) -> Result<Vec<u8>, Error> {
    // checked here too, so that a bad frame allocates nothing
    check_size(delta, base, want)?;
    let mut out = Vec::with_capacity(want);
    let mut buf = Vec::new();
    decode_with(delta, base, want, &mut buf, |piece| {
        out.extend_from_slice(piece);
        Ok::<_, Error>(())
    })?;
    Ok(out)
}

/// The frame's content size is `want`, and neither it nor the base is over [`DELTA_MAX`].
fn check_size(delta: &[u8], base: &[u8], want: usize) -> Result<(), Error> {
    let got = content_size(delta)?;
    if got != want as u64 {
        return Err(Error::WrongSize { want, got });
    }
    if want > DELTA_MAX || base.len() > DELTA_MAX {
        return Err(Error::TooLarge);
    }
    Ok(())
}

/// [`decode`], streamed: the value goes to `sink` in order, at most [`STEP`] bytes at a time,
/// decoded into `buf` (resized to [`STEP`], and kept by the caller for the next value). An
/// empty `base` decodes a plain zstd frame. The frame must be the whole of `delta` and decode
/// to exactly `want` bytes; when it does not, the error comes after the pieces before it were
/// handed on, as a GET's reply is cut short. A sink's error stops the decode and is returned.
pub fn decode_with<E: From<Error>>(
    delta: &[u8],
    base: &[u8],
    want: usize,
    buf: &mut Vec<u8>,
    mut sink: impl FnMut(&[u8]) -> Result<(), E>,
) -> Result<(), E> {
    check_size(delta, base, want)?;
    let mut d = DCtx::create();
    d.set_parameter(DParameter::WindowLogMax(WINDOW_LOG_MAX))
        .map_err(zerr)?;
    d.ref_prefix(base).map_err(zerr)?;
    buf.resize(STEP, 0);
    let mut input = InBuffer::around(delta);
    let mut total = 0usize;
    loop {
        let mut out = OutBuffer::around(&mut buf[..]);
        let left = d.decompress_stream(&mut out, &mut input).map_err(zerr)?;
        let n = out.pos();
        total += n;
        if total > want {
            return Err(Error::WrongSize {
                want,
                got: total as u64,
            }
            .into());
        }
        if n > 0 {
            sink(&buf[..n])?;
        }
        if left == 0 {
            break;
        }
        if n == 0 && input.pos() == delta.len() {
            return Err(Error::Zstd("truncated frame").into());
        }
    }
    if input.pos() != delta.len() {
        return Err(Error::Zstd("bytes after the frame").into());
    }
    if total != want {
        return Err(Error::WrongSize {
            want,
            got: total as u64,
        }
        .into());
    }
    Ok(())
}

/// Whether a delta of `delta_len` bytes is worth keeping against the target's whole zstd-1
/// size.
#[must_use]
pub fn worth_keeping(delta_len: usize, whole_len: usize) -> bool {
    #[allow(clippy::cast_precision_loss)] // sizes under DELTA_MAX are exact in f64
    let keep = (delta_len as f64) < KEEP_RATIO * whole_len as f64;
    keep
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn object_like(n: usize, seed: u64) -> Vec<u8> {
        ekacache_testkit::bench::object_like_bytes(n, seed)
    }

    /// `base` with a few edits: bytes changed in place, a run inserted, a run removed.
    fn bumped(base: &[u8]) -> Vec<u8> {
        let mut t = base.to_vec();
        let n = t.len();
        for i in (0..n).step_by(4093) {
            t[i] ^= 0x5a;
        }
        t.splice(n / 3..n / 3, b"inserted by the bump".iter().copied());
        t.drain(2 * n / 3..2 * n / 3 + 100);
        t
    }

    #[test]
    fn window_logs() {
        assert_eq!(window_log(0, 0), 10);
        assert_eq!(window_log(512, 512), 10);
        assert_eq!(window_log(512, 513), 11);
        assert_eq!(window_log(1 << 20, 1 << 20), 21);
        assert_eq!(window_log(DELTA_MAX, DELTA_MAX), 28);
        assert_eq!(window_log(usize::MAX, 1), WINDOW_LOG_MAX);
    }

    #[test]
    fn a_bump_round_trips_and_is_small() {
        let base = object_like(1 << 20, 7);
        let target = bumped(&base);
        let d = encode(&target, &base, 1).unwrap();
        assert_eq!(decode(&d, &base, target.len()).unwrap(), target);
        let whole = zstd::bulk::compress(&target, 1).unwrap().len();
        assert!(worth_keeping(d.len(), whole), "{} vs {whole}", d.len());
        assert!(d.len() * 10 < whole, "{} vs {whole}", d.len());
    }

    #[test]
    fn an_empty_base_is_plain_compression() {
        let target = object_like(64 << 10, 3);
        let d = encode(&target, b"", 1).unwrap();
        assert_eq!(decode(&d, b"", target.len()).unwrap(), target);
        let whole = zstd::bulk::compress(&target, 1).unwrap().len();
        assert!(!worth_keeping(d.len(), whole));
    }

    #[test]
    fn the_wrong_base_does_not_decode_to_the_target() {
        let base = object_like(256 << 10, 1);
        let target = bumped(&base);
        let d = encode(&target, &base, 1).unwrap();
        let other = object_like(256 << 10, 2);
        assert_ne!(decode(&d, &other, target.len()).ok(), Some(target));
    }

    #[test]
    fn sizes_are_checked_before_decoding() {
        let base = object_like(4096, 1);
        let d = encode(&base, &base, 1).unwrap();
        assert_eq!(
            decode(&d, &base, 4095),
            Err(Error::WrongSize {
                want: 4095,
                got: 4096
            })
        );
        assert!(matches!(decode(b"junk", &base, 4), Err(Error::Zstd(_))));
        assert_eq!(content_size(&d), Ok(4096));
    }

    #[test]
    fn values_over_the_limit_are_refused() {
        let big = vec![0u8; DELTA_MAX + 1];
        assert_eq!(encode(&big, b"", 1), Err(Error::TooLarge));
        assert_eq!(encode(b"x", &big, 1), Err(Error::TooLarge));
    }

    #[test]
    fn a_streamed_decode_hands_on_steps_in_order() {
        let base = object_like(1 << 20, 5);
        let target = bumped(&base);
        let d = encode(&target, &base, 1).unwrap();
        let (mut got, mut pieces, mut buf) = (Vec::new(), 0, Vec::new());
        decode_with(&d, &base, target.len(), &mut buf, |p| {
            assert!(!p.is_empty() && p.len() <= STEP);
            pieces += 1;
            got.extend_from_slice(p);
            Ok::<_, Error>(())
        })
        .unwrap();
        assert_eq!(got, target);
        assert!(pieces >= target.len() / STEP, "{pieces}");
        // a plain zstd frame decodes with an empty base
        let z = zstd::bulk::compress(&target, 1).unwrap();
        got.clear();
        decode_with(&z, b"", target.len(), &mut buf, |p| {
            got.extend_from_slice(p);
            Ok::<_, Error>(())
        })
        .unwrap();
        assert_eq!(got, target);
    }

    #[test]
    fn a_streamed_decode_stops_at_the_sinks_error_and_at_a_cut_frame() {
        let base = object_like(1 << 20, 6);
        let target = bumped(&base);
        let d = encode(&target, &base, 1).unwrap();
        let mut buf = Vec::new();
        let mut calls = 0;
        let r = decode_with(&d, &base, target.len(), &mut buf, |_| {
            calls += 1;
            Err(Error::TooLarge)
        });
        assert_eq!((r, calls), (Err(Error::TooLarge), 1));
        let cut = &d[..d.len() - 1];
        let mut got = 0;
        let r = decode_with(cut, &base, target.len(), &mut buf, |p| {
            got += p.len();
            Ok::<_, Error>(())
        });
        assert!(matches!(r, Err(Error::Zstd(_))), "{r:?}");
        assert!(got < target.len());
        let mut long = d.clone();
        long.push(0);
        assert!(matches!(
            decode(&long, &base, target.len()),
            Err(Error::Zstd(_))
        ));
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]
        #[test]
        fn any_pair_round_trips(
            base in proptest::collection::vec(any::<u8>(), 0..8192),
            target in proptest::collection::vec(any::<u8>(), 0..8192),
            level in 1i32..4,
        ) {
            let d = encode(&target, &base, level).unwrap();
            prop_assert_eq!(decode(&d, &base, target.len()).unwrap(), target);
        }

        #[test]
        fn garbage_never_panics(
            junk in proptest::collection::vec(any::<u8>(), 0..512),
            base in proptest::collection::vec(any::<u8>(), 0..512),
            want in 0usize..4096,
        ) {
            let _ = decode(&junk, &base, want);
        }
    }
}
