//! A cursor with Python `io.BytesIO` semantics: short reads, `read(-1)` reads
//! to the end, positions may lie past the end, and `struct.unpack` on a short
//! read is an error. The ported androguard parsers rely on all of these.

/// A failure that escapes as a Python exception in the original.
#[derive(Debug)]
pub struct Fatal(pub String);

pub type R<T> = Result<T, Fatal>;

pub fn fatal<T>(msg: impl Into<String>) -> R<T> {
    Err(Fatal(msg.into()))
}

pub struct Cur<'a> {
    pub data: &'a [u8],
    pos: i128,
}

impl<'a> Cur<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Cur { data, pos: 0 }
    }

    pub fn len(&self) -> i128 {
        self.data.len() as i128
    }

    pub fn tell(&self) -> i128 {
        self.pos
    }

    /// `seek(pos)`; negative positions raise `ValueError` like `BytesIO`.
    pub fn seek(&mut self, pos: i128) -> R<()> {
        if pos < 0 {
            return fatal(format!("negative seek value {pos}"));
        }
        self.pos = pos;
        Ok(())
    }

    /// `read(n)`; a negative `n` reads everything that is left.
    pub fn read(&mut self, n: i128) -> &'a [u8] {
        let len = self.len();
        if self.pos >= len {
            return &[];
        }
        let end = if n < 0 { len } else { (self.pos + n).min(len) };
        let start = self.pos as usize;
        self.pos = end;
        &self.data[start..end as usize]
    }

    pub fn exact<const N: usize>(&mut self) -> R<[u8; N]> {
        let got = self.read(N as i128);
        <[u8; N]>::try_from(got)
            .or_else(|_| fatal(format!("unpack requires a buffer of {N} bytes")))
    }

    pub fn u16(&mut self) -> R<u16> {
        self.exact::<2>().map(u16::from_le_bytes)
    }

    pub fn u32(&mut self) -> R<u32> {
        self.exact::<4>().map(u32::from_le_bytes)
    }

    pub fn u64(&mut self) -> R<u64> {
        self.exact::<8>().map(u64::from_le_bytes)
    }
}

/// `bytes.decode("utf-8", "ignore")`.
pub fn utf8_ignore(bytes: &[u8]) -> String {
    bytes.utf8_chunks().map(|c| c.valid()).collect()
}

/// Python `int(text)` for the decimal strings androguard converts.
/// shortcut: ASCII digits only (Python also accepts other Unicode digits).
pub fn py_int(text: &str) -> Option<i128> {
    let t = text.trim_matches(|c: char| c.is_whitespace());
    let (neg, digits) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let b = digits.as_bytes();
    if b.is_empty() || !b[0].is_ascii_digit() || !b[b.len() - 1].is_ascii_digit() {
        return None;
    }
    let mut value: i128 = 0;
    let mut prev_underscore = false;
    for &c in b {
        if c == b'_' {
            if prev_underscore {
                return None;
            }
            prev_underscore = true;
            continue;
        }
        if !c.is_ascii_digit() {
            return None;
        }
        prev_underscore = false;
        value = value
            .saturating_mul(10)
            .saturating_add(i128::from(c - b'0'));
    }
    Some(if neg { -value } else { value })
}
