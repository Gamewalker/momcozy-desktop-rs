//! Minimal lenient BER reader (definite and indefinite lengths), matching how
//! asn1crypto accepts the PKCS#7 blobs found in real APKs. Strict DER crates
//! reject the BER that some JAR signers emit, so this stays hand-written.
use crate::pyio::{R, fatal};

#[derive(Clone, Copy)]
pub struct Tlv<'a> {
    /// First identifier octet (class, constructed bit, low tag number).
    pub tag: u8,
    pub content: &'a [u8],
    /// Header, content and end-of-contents octets, as `dump()` returns them.
    pub raw: &'a [u8],
}

/// Parse the first TLV of `data`; trailing bytes are ignored like
/// asn1crypto's non-strict `load`.
pub fn parse(data: &[u8]) -> R<Tlv<'_>> {
    parse_at(data, 0)
}

fn parse_at(data: &[u8], depth: u32) -> R<Tlv<'_>> {
    if depth > 64 {
        return fatal("BER nesting too deep");
    }
    let Some(&tag) = data.first() else {
        return fatal("Insufficient data");
    };
    let mut pos = 1;
    if tag & 0x1F == 0x1F {
        loop {
            let Some(&b) = data.get(pos) else {
                return fatal("Insufficient data");
            };
            pos += 1;
            if b & 0x80 == 0 {
                break;
            }
        }
    }
    let Some(&first) = data.get(pos) else {
        return fatal("Insufficient data");
    };
    pos += 1;
    if first == 0x80 {
        if tag & 0x20 == 0 {
            return fatal("Indefinite length on a primitive value");
        }
        let start = pos;
        loop {
            match data.get(pos..pos + 2) {
                Some([0, 0]) => {
                    return Ok(Tlv {
                        tag,
                        content: &data[start..pos],
                        raw: &data[..pos + 2],
                    });
                }
                Some(_) => pos += parse_at(&data[pos..], depth + 1)?.raw.len(),
                None => return fatal("Insufficient data"),
            }
        }
    }
    let len = if first & 0x80 == 0 {
        usize::from(first)
    } else {
        let n = usize::from(first & 0x7F);
        let Some(bytes) = data.get(pos..pos + n) else {
            return fatal("Insufficient data");
        };
        pos += n;
        let mut len: usize = 0;
        for &b in bytes {
            len = len
                .checked_mul(256)
                .and_then(|l| l.checked_add(usize::from(b)))
                .ok_or_else(|| crate::pyio::Fatal("length".into()))?;
        }
        len
    };
    let Some(end) = pos.checked_add(len).filter(|&e| e <= data.len()) else {
        return fatal("Insufficient data");
    };
    Ok(Tlv {
        tag,
        content: &data[pos..end],
        raw: &data[..end],
    })
}

/// The child TLVs of a constructed value.
pub fn children(content: &[u8]) -> R<Vec<Tlv<'_>>> {
    let mut out = Vec::new();
    let mut rest = content;
    while !rest.is_empty() {
        let t = parse(rest)?;
        rest = &rest[t.raw.len()..];
        out.push(t);
    }
    Ok(out)
}

/// The children of `t`, which must carry `tag`.
pub fn seq<'a>(t: &Tlv<'a>, tag: u8) -> R<Vec<Tlv<'a>>> {
    if t.tag != tag {
        return fatal(format!(
            "unexpected tag 0x{:02x}, wanted 0x{tag:02x}",
            t.tag
        ));
    }
    children(t.content)
}

/// Dotted OID string.
pub fn oid(t: &Tlv) -> R<String> {
    if t.tag != 0x06 || t.content.is_empty() {
        return fatal("not an OBJECT IDENTIFIER");
    }
    let mut arcs: Vec<u128> = Vec::new();
    let mut acc: u128 = 0;
    for &b in t.content {
        acc = acc
            .checked_mul(128)
            .ok_or_else(|| crate::pyio::Fatal("OID arc too large".into()))?
            | u128::from(b & 0x7F);
        if b & 0x80 == 0 {
            arcs.push(acc);
            acc = 0;
        }
    }
    let Some(&first) = arcs.first() else {
        return fatal("truncated OID");
    };
    let (a, b) = if first < 40 {
        (0, first)
    } else if first < 80 {
        (1, first - 40)
    } else {
        (2, first - 80)
    };
    let mut s = format!("{a}.{b}");
    for arc in &arcs[1..] {
        s.push('.');
        s.push_str(&arc.to_string());
    }
    Ok(s)
}

/// INTEGER content in a canonical two's complement form, for comparisons.
pub fn int_canonical(content: &[u8]) -> Vec<u8> {
    let mut b = content;
    while b.len() > 1 && ((b[0] == 0 && b[1] & 0x80 == 0) || (b[0] == 0xFF && b[1] & 0x80 != 0)) {
        b = &b[1..];
    }
    if b.is_empty() { vec![0] } else { b.to_vec() }
}
