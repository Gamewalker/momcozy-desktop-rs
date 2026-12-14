//! Minimal protobuf wire codec, a port of goopdl's `protobuf.ProtoDecoder` and
//! the `_varint`/`_proto_*` encoders of `goopdl/auth.py`.

/// A decoding failure (`EOFError`/`ValueError` in goopdl).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DecodeError;

/// One field value: varint/fixed values as integers, length-delimited and
/// group payloads as bytes. Python integers are unbounded; a 10-byte varint
/// can carry up to 70 bits, so u128 holds every value exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Value<'a> {
    Int(u128),
    Bytes(&'a [u8]),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Field<'a> {
    pub number: u128,
    pub wire: u8,
    pub value: Value<'a>,
}

struct Decoder<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    fn varint(&mut self) -> Result<u128, DecodeError> {
        let (mut result, mut shift) = (0u128, 0u32);
        loop {
            let byte = *self.data.get(self.pos).ok_or(DecodeError)?;
            self.pos += 1;
            result |= u128::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(result);
            }
            shift += 7;
            if shift >= 64 {
                return Err(DecodeError);
            }
        }
    }

    fn advance(&mut self, by: u128) {
        // Like Python, skipping may move past the end; the caller then stops.
        self.pos = self
            .pos
            .saturating_add(usize::try_from(by).unwrap_or(usize::MAX));
    }

    fn take(&mut self, len: u128) -> Result<&'a [u8], DecodeError> {
        let len = usize::try_from(len).map_err(|_| DecodeError)?;
        let end = self.pos.checked_add(len).ok_or(DecodeError)?;
        let value = self.data.get(self.pos..end).ok_or(DecodeError)?;
        self.pos = end;
        Ok(value)
    }

    /// `_read_group`, iterative: nested groups are skipped until their own
    /// END_GROUP; an END_GROUP with a different number is ignored.
    fn group(&mut self, number: u128) -> Result<&'a [u8], DecodeError> {
        let start = self.pos;
        let mut open = vec![number];
        while self.pos < self.data.len() {
            let tag_start = self.pos;
            let tag = self.varint()?;
            let (fn_, wt) = (tag >> 3, (tag & 7) as u8);
            match wt {
                0 => {
                    self.varint()?;
                }
                1 => self.advance(8),
                2 => {
                    // goopdl's `self.pos += self._read_varint()` reads `pos`
                    // before the length varint advances it; keep that quirk.
                    let before = self.pos;
                    let len = self.varint()?;
                    self.pos = before;
                    self.advance(len);
                }
                5 => self.advance(4),
                3 => open.push(fn_),
                4 => {
                    if open.last() == Some(&fn_) {
                        open.pop();
                        if open.is_empty() {
                            return self.data.get(start..tag_start).ok_or(DecodeError);
                        }
                    }
                }
                _ => return Err(DecodeError),
            }
        }
        Err(DecodeError)
    }

    fn field(&mut self) -> Result<Field<'a>, DecodeError> {
        let tag = self.varint()?;
        let (number, wire) = (tag >> 3, (tag & 7) as u8);
        let value = match wire {
            0 => Value::Int(self.varint()?),
            1 => Value::Int(u128::from(u64::from_le_bytes(
                self.take(8)?.try_into().map_err(|_| DecodeError)?,
            ))),
            2 => {
                let len = self.varint()?;
                Value::Bytes(self.take(len)?)
            }
            5 => Value::Int(u128::from(u32::from_le_bytes(
                self.take(4)?.try_into().map_err(|_| DecodeError)?,
            ))),
            3 => Value::Bytes(self.group(number)?),
            _ => return Err(DecodeError),
        };
        Ok(Field {
            number,
            wire,
            value,
        })
    }
}

/// `ProtoDecoder(data).read_all_ordered()`.
pub(crate) fn decode(data: &[u8]) -> Result<Vec<Field<'_>>, DecodeError> {
    let mut decoder = Decoder { data, pos: 0 };
    let mut out = Vec::new();
    while decoder.pos < data.len() {
        out.push(decoder.field()?);
    }
    Ok(out)
}

/// `ProtoDecoder.decode_string`: UTF-8, else Latin-1.
pub(crate) fn decode_string(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => bytes.iter().map(|&b| char::from(b)).collect(),
    }
}

/// `api._first_bytes`: first length-delimited field `num`.
pub(crate) fn first_bytes<'a>(fields: &[Field<'a>], num: u128) -> Option<&'a [u8]> {
    fields.iter().find_map(|f| match f.value {
        Value::Bytes(b) if f.number == num && f.wire == 2 => Some(b),
        _ => None,
    })
}

/// `api._first_string`.
pub(crate) fn first_string(fields: &[Field<'_>], num: u128) -> String {
    first_bytes(fields, num)
        .map(decode_string)
        .unwrap_or_default()
}

/// `api._first_int` (`None` maps to 0 at every call site: `... or 0`).
pub(crate) fn first_int(fields: &[Field<'_>], num: u128) -> Option<u128> {
    fields.iter().find_map(|f| match f.value {
        Value::Int(v) if f.number == num && f.wire == 0 => Some(v),
        _ => None,
    })
}

/// `api._all_bytes`.
pub(crate) fn all_bytes<'a>(fields: &[Field<'a>], num: u128) -> Vec<&'a [u8]> {
    fields
        .iter()
        .filter_map(|f| match f.value {
            Value::Bytes(b) if f.number == num && f.wire == 2 => Some(b),
            _ => None,
        })
        .collect()
}

/// `api._navigate`.
pub(crate) fn navigate<'a>(raw: &'a [u8], path: &[u128]) -> Result<Vec<Field<'a>>, DecodeError> {
    let mut data = raw;
    for &num in path {
        match first_bytes(&decode(data)?, num) {
            Some(sub) => data = sub,
            None => return Ok(Vec::new()),
        }
    }
    decode(data)
}

/// `protobuf.extract_strings`: strings of length-delimited fields, recursing
/// into non-UTF-8 payloads; a decode error keeps what was found so far.
pub(crate) fn extract_strings(data: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    extract_into(data, &mut out);
    out
}

fn extract_into(data: &[u8], out: &mut Vec<String>) {
    let mut decoder = Decoder { data, pos: 0 };
    while decoder.pos < data.len() {
        let Ok(field) = decoder.field() else { return };
        if let (2, Value::Bytes(bytes)) = (field.wire, field.value) {
            match std::str::from_utf8(bytes) {
                Ok(text) if is_printable(text) || text.contains('\n') => out.push(text.to_owned()),
                Ok(_) => {}
                Err(_) => extract_into(bytes, out),
            }
        }
    }
}

// shortcut: approximates Python's str.isprintable() (no Unicode category
// table); exact for ASCII, which is all a download URL can pass later.
fn is_printable(text: &str) -> bool {
    text.chars()
        .all(|c| c == ' ' || !(c.is_control() || c.is_whitespace()))
}

/// `auth._varint`.
pub(crate) fn varint(mut value: u64, out: &mut Vec<u8>) {
    while value > 0x7f {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// `auth._proto_varint`.
pub(crate) fn put_varint(out: &mut Vec<u8>, field: u64, value: u64) {
    varint(field << 3, out);
    varint(value, out);
}

/// `auth._proto_bytes`.
pub(crate) fn put_bytes(out: &mut Vec<u8>, field: u64, value: &[u8]) {
    varint((field << 3) | 2, out);
    varint(value.len() as u64, out);
    out.extend_from_slice(value);
}
