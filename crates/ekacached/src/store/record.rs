//! Record and hint-entry layouts (`ecd-store.md` §Pack file format, §Hint file format).
//!
//! A record is `magic, u32 crc32c, u32 klen, u32 vlen, i64 time, u8 w, writer, key, value`; a
//! hint entry is `u64 record offset, u32 klen, u32 vlen, i64 time, u8 w, writer, key`. All
//! integers little-endian; the CRC covers bytes 8 to the end of the record.

/// Bytes of record header (before the writer).
pub const REC_HEADER: usize = 25;
/// Bytes of hint entry header (before the writer).
pub const HINT_HEADER: usize = 25;
/// The magic of a record.
pub const MAGIC: [u8; 4] = *b"EKR1";
/// The magic of a record whose PUT failed after its range was reserved.
pub const MAGIC_DEAD: [u8; 4] = *b"EKRD";

/// The fixed fields of a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Head {
    pub magic: [u8; 4],
    pub crc: u32,
    pub klen: u32,
    pub vlen: u32,
    pub time: i64,
    pub wlen: u8,
}

impl Head {
    /// Bytes from the record's start to its value.
    pub fn head_len(&self) -> u64 {
        REC_HEADER as u64 + u64::from(self.wlen) + u64::from(self.klen)
    }

    /// The whole record's length.
    pub fn rec_len(&self) -> u64 {
        self.head_len() + u64::from(self.vlen)
    }
}

/// A record's bytes up to its value, with a CRC field of zero (filled in after the value).
pub(crate) fn record_head(time: i64, writer: &[u8], key: &[u8], vlen: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(REC_HEADER + writer.len() + key.len());
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(key.len() as u32).to_le_bytes());
    out.extend_from_slice(&vlen.to_le_bytes());
    out.extend_from_slice(&time.to_le_bytes());
    out.push(writer.len() as u8);
    out.extend_from_slice(writer);
    out.extend_from_slice(key);
    out
}

fn u32_at(h: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([h[i], h[i + 1], h[i + 2], h[i + 3]])
}

fn i64_at(h: &[u8], i: usize) -> i64 {
    let mut t = [0u8; 8];
    t.copy_from_slice(&h[i..i + 8]);
    i64::from_le_bytes(t)
}

pub(crate) fn parse_record_header(h: &[u8; REC_HEADER]) -> Head {
    Head {
        magic: [h[0], h[1], h[2], h[3]],
        crc: u32_at(h, 4),
        klen: u32_at(h, 8),
        vlen: u32_at(h, 12),
        time: i64_at(h, 16),
        wlen: h[24],
    }
}

/// Append one hint entry.
pub(crate) fn push_hint_entry(
    out: &mut Vec<u8>,
    rec_off: u64,
    key: &[u8],
    vlen: u32,
    time: i64,
    writer: &[u8],
) {
    out.extend_from_slice(&rec_off.to_le_bytes());
    out.extend_from_slice(&(key.len() as u32).to_le_bytes());
    out.extend_from_slice(&vlen.to_le_bytes());
    out.extend_from_slice(&time.to_le_bytes());
    out.push(writer.len() as u8);
    out.extend_from_slice(writer);
    out.extend_from_slice(key);
}

/// One hint entry header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HintHead {
    pub off: u64,
    pub klen: u32,
    pub vlen: u32,
    pub time: i64,
    pub wlen: u8,
}

pub(crate) fn parse_hint_header(h: &[u8; HINT_HEADER]) -> HintHead {
    let mut o = [0u8; 8];
    o.copy_from_slice(&h[0..8]);
    HintHead {
        off: u64::from_le_bytes(o),
        klen: u32_at(h, 8),
        vlen: u32_at(h, 12),
        time: i64_at(h, 16),
        wlen: h[24],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // the worked examples in ecd-store.md §Pack file format, §Hint file format
    #[test]
    fn examples_from_the_spec() {
        let mut rec = record_head(1, b"ci", b"ci/o", 3);
        rec.extend_from_slice(b"xyz");
        let crc = crate::crc32c::crc32c(&rec[8..]);
        rec[4..8].copy_from_slice(&crc.to_le_bytes());
        let want: Vec<u8> = [
            &b"EKR1"[..],
            &crc.to_le_bytes(),
            &[4, 0, 0, 0, 3, 0, 0, 0],
            &[1, 0, 0, 0, 0, 0, 0, 0],
            &[2],
            b"ci",
            b"ci/o",
            b"xyz",
        ]
        .concat();
        assert_eq!(rec, want);
        assert_eq!(crc, SPEC_CRC, "{crc:#010x}");
        let h: [u8; REC_HEADER] = rec[..REC_HEADER].try_into().unwrap();
        let h = parse_record_header(&h);
        assert_eq!(
            (h.magic, h.klen, h.vlen, h.time, h.wlen),
            (MAGIC, 4, 3, 1, 2)
        );
        assert_eq!((h.head_len(), h.rec_len()), (31, 34));

        let mut hint = Vec::new();
        push_hint_entry(&mut hint, 7, b"ci/o", 3, 1, b"ci");
        let hh: [u8; HINT_HEADER] = hint[..HINT_HEADER].try_into().unwrap();
        let hh = parse_hint_header(&hh);
        assert_eq!(
            (hh.off, hh.klen, hh.vlen, hh.time, hh.wlen),
            (7, 4, 3, 1, 2)
        );
        assert_eq!(&hint[HINT_HEADER..], b"cici/o");
    }

    const SPEC_CRC: u32 = 0x7b50_9868;
}
