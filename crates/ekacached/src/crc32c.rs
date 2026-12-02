//! CRC32C (Castagnoli, reflected polynomial `0x82F63B78`, as in iSCSI and ext4), for records
//! (`behaviors/ecd-store.md` §Pack file format, §Integrity).
//!
//! The SSE4.2 `crc32` instruction on x86-64 and the `crc` extension on aarch64 when the CPU has
//! them, else slice-by-8 tables. All three give the same result; the tests check them against
//! each other and against the RFC 3720 vectors.

/// A running CRC32C. `Crc::new().update(a).update(b).finish()` is the CRC of `a ++ b`.
#[derive(Debug, Clone, Copy)]
pub struct Crc(u32);

impl Default for Crc {
    fn default() -> Crc {
        Crc::new()
    }
}

impl Crc {
    pub fn new() -> Crc {
        Crc(!0)
    }

    #[must_use]
    pub fn update(self, b: &[u8]) -> Crc {
        Crc(update(self.0, b))
    }

    pub fn finish(self) -> u32 {
        !self.0
    }
}

/// The CRC32C of `b`.
pub fn crc32c(b: &[u8]) -> u32 {
    Crc::new().update(b).finish()
}

const POLY: u32 = 0x82F6_3B78;

const fn tables() -> [[u32; 256]; 8] {
    let mut t = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 == 1 { (c >> 1) ^ POLY } else { c >> 1 };
            k += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut i = 0;
    while i < 256 {
        let mut s = 1;
        while s < 8 {
            let prev = t[s - 1][i];
            t[s][i] = (prev >> 8) ^ t[0][(prev & 0xff) as usize];
            s += 1;
        }
        i += 1;
    }
    t
}

static TABLES: [[u32; 256]; 8] = tables();

fn update_soft(mut c: u32, b: &[u8]) -> u32 {
    let t = &TABLES;
    let mut chunks = b.chunks_exact(8);
    for w in &mut chunks {
        let lo = c ^ u32::from_le_bytes([w[0], w[1], w[2], w[3]]);
        c = t[7][(lo & 0xff) as usize]
            ^ t[6][((lo >> 8) & 0xff) as usize]
            ^ t[5][((lo >> 16) & 0xff) as usize]
            ^ t[4][(lo >> 24) as usize]
            ^ t[3][w[4] as usize]
            ^ t[2][w[5] as usize]
            ^ t[1][w[6] as usize]
            ^ t[0][w[7] as usize];
    }
    for &x in chunks.remainder() {
        c = (c >> 8) ^ t[0][((c ^ u32::from(x)) & 0xff) as usize];
    }
    c
}

#[cfg(target_arch = "x86_64")]
fn update(c: u32, b: &[u8]) -> u32 {
    if std::arch::is_x86_feature_detected!("sse4.2") {
        // SAFETY: the CPU has SSE4.2, checked just above.
        #[allow(unsafe_code)]
        unsafe {
            update_x86(c, b)
        }
    } else {
        update_soft(c, b)
    }
}

#[cfg(target_arch = "x86_64")]
#[allow(unsafe_code)]
#[target_feature(enable = "sse4.2")]
fn update_x86(mut c: u32, b: &[u8]) -> u32 {
    use std::arch::x86_64::{_mm_crc32_u8, _mm_crc32_u64};
    let mut chunks = b.chunks_exact(8);
    let mut c64 = u64::from(c);
    for w in &mut chunks {
        let v = u64::from_le_bytes([w[0], w[1], w[2], w[3], w[4], w[5], w[6], w[7]]);
        c64 = _mm_crc32_u64(c64, v);
    }
    c = c64 as u32;
    for &x in chunks.remainder() {
        c = _mm_crc32_u8(c, x);
    }
    c
}

#[cfg(target_arch = "aarch64")]
fn update(c: u32, b: &[u8]) -> u32 {
    if std::arch::is_aarch64_feature_detected!("crc") {
        // SAFETY: the CPU has the crc extension, checked just above.
        #[allow(unsafe_code)]
        unsafe {
            update_arm(c, b)
        }
    } else {
        update_soft(c, b)
    }
}

#[cfg(target_arch = "aarch64")]
#[allow(unsafe_code)]
#[target_feature(enable = "crc")]
fn update_arm(mut c: u32, b: &[u8]) -> u32 {
    use std::arch::aarch64::{__crc32cb, __crc32cd};
    let mut chunks = b.chunks_exact(8);
    for w in &mut chunks {
        let v = u64::from_le_bytes([w[0], w[1], w[2], w[3], w[4], w[5], w[6], w[7]]);
        c = __crc32cd(c, v);
    }
    for &x in chunks.remainder() {
        c = __crc32cb(c, x);
    }
    c
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn update(c: u32, b: &[u8]) -> u32 {
    update_soft(c, b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_value() {
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
        assert_eq!(crc32c(b""), 0);
    }

    // RFC 3720 §B.4
    #[test]
    fn iscsi_vectors() {
        assert_eq!(crc32c(&[0u8; 32]), 0x8A91_36AA);
        assert_eq!(crc32c(&[0xffu8; 32]), 0x62A8_AB43);
        let inc: Vec<u8> = (0u8..32).collect();
        assert_eq!(crc32c(&inc), 0x46DD_794E);
        let dec: Vec<u8> = (0u8..32).rev().collect();
        assert_eq!(crc32c(&dec), 0x113F_DB5C);
    }

    #[test]
    fn hardware_and_tables_agree_and_chain() {
        let data: Vec<u8> = (0..10_000u32).map(|i| (i * 7 + i / 13) as u8).collect();
        for len in [0, 1, 7, 8, 9, 63, 64, 1000, 10_000] {
            let d = &data[..len];
            assert_eq!(update(!0, d), update_soft(!0, d), "len {len}");
            for cut in [0, len / 3, len] {
                let c = Crc::new().update(&d[..cut]).update(&d[cut..]).finish();
                assert_eq!(c, crc32c(d));
            }
        }
    }
}
