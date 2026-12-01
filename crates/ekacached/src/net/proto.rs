//! Protocol v2 request lines (`behaviors/ecd-remote.md` §Framing, §Connection opening,
//! §Requests, §Field counts).
//!
//! Fields are separated by exactly one space; there is no other white space, and an empty field
//! is malformed. Numbers are ASCII decimal with no sign and no leading zeros.

/// One parsed request. Anything else is `ERR badreq`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Req<'a> {
    Hello(Num),
    Auth(&'a [u8]),
    Get(&'a [u8]),
    Has(&'a [u8]),
    Put(&'a [u8], Num),
    Ping,
    Stats,
}

/// A number field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Num {
    Ok(u64),
    /// digits, but more than fit in a u64
    TooBig,
    /// not a number
    Bad,
}

/// The highest protocol version: the network side speaks only v2.
pub const VERSION: u64 = 2;

/// Parse a number field.
pub fn num(s: &[u8]) -> Num {
    if s.is_empty() || !s.iter().all(u8::is_ascii_digit) || (s.len() > 1 && s[0] == b'0') {
        return Num::Bad;
    }
    let mut n: u64 = 0;
    for &d in s {
        match n
            .checked_mul(10)
            .and_then(|n| n.checked_add(u64::from(d - b'0')))
        {
            Some(v) => n = v,
            None => return Num::TooBig,
        }
    }
    Num::Ok(n)
}

/// Parse a request line (without its `\n`).
pub fn parse(line: &[u8]) -> Option<Req<'_>> {
    let mut f = [&[][..]; 3];
    let mut n = 0;
    for field in line.split(|&b| b == b' ') {
        if field.is_empty() || n == f.len() {
            return None;
        }
        f[n] = field;
        n += 1;
    }
    Some(match (f[0], n) {
        (b"HELLO", 2) => Req::Hello(num(f[1])),
        (b"AUTH", 2) => Req::Auth(f[1]),
        (b"GET", 2) => Req::Get(f[1]),
        (b"HAS", 2) => Req::Has(f[1]),
        (b"PUT", 3) => Req::Put(f[1], num(f[2])),
        (b"PING", 1) => Req::Ping,
        (b"STATS", 1) => Req::Stats,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests() {
        assert_eq!(parse(b"HELLO 2"), Some(Req::Hello(Num::Ok(2))));
        assert_eq!(parse(b"AUTH t\tk"), Some(Req::Auth(b"t\tk")));
        assert_eq!(
            parse(b"GET o/\xc2\xa0x\r"),
            Some(Req::Get(b"o/\xc2\xa0x\r"))
        );
        assert_eq!(parse(b"PUT k 0"), Some(Req::Put(b"k", Num::Ok(0))));
        assert_eq!(parse(b"PING"), Some(Req::Ping));
        assert_eq!(parse(b"STATS"), Some(Req::Stats));
        for bad in [
            &b""[..],
            b" GET k",
            b"GET k ",
            b"GET  k",
            b"GET",
            b"GET a b",
            b"PUT k",
            b"PUT k 1 2",
            b"get k",
            b"SLOT b",
            b"IDS 1",
            b"PING x",
        ] {
            assert_eq!(parse(bad), None, "{}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn numbers() {
        assert_eq!(num(b"0"), Num::Ok(0));
        assert_eq!(num(b"2147483648"), Num::Ok(1 << 31));
        assert_eq!(num(b"18446744073709551615"), Num::Ok(u64::MAX));
        assert_eq!(num(b"18446744073709551616"), Num::TooBig);
        for bad in [&b""[..], b"01", b"+1", b"-1", b"1x", b" 1"] {
            assert_eq!(num(bad), Num::Bad);
        }
    }
}
