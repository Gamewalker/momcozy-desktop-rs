//! Port of androguard 4.1.4 `AXMLParser`/`AXMLPrinter` (binary XML to an
//! element list). Only what `prepare_apk.py` observes is kept: element tags,
//! attribute values as strings, document order, validity and the exceptions.
use crate::pyio::{Cur, Fatal, R, fatal};

pub const NS_ANDROID: &str = "{http://schemas.android.com/apk/res/android}";

const RES_XML_TYPE: u16 = 0x0003;
const RES_STRING_POOL_TYPE: u16 = 0x0001;
const RES_XML_FIRST_CHUNK_TYPE: u16 = 0x0100;
const RES_XML_START_NAMESPACE_TYPE: u16 = 0x0100;
const RES_XML_END_NAMESPACE_TYPE: u16 = 0x0101;
const RES_XML_START_ELEMENT_TYPE: u16 = 0x0102;
const RES_XML_END_ELEMENT_TYPE: u16 = 0x0103;
const RES_XML_CDATA_TYPE: u16 = 0x0104;
const RES_XML_LAST_CHUNK_TYPE: u16 = 0x017F;
const RES_XML_RESOURCE_MAP_TYPE: u16 = 0x0180;
const NO_INDEX: u32 = 0xFFFF_FFFF;

/// Public framework attribute ids (`public.SYSTEM_RESOURCES['attributes']`),
/// as id ranges, plus the names this crate can observe.
const PUBLIC_ATTR_RANGES: [(u32, u32); 5] = [
    (0x0101_0000, 0x0101_0266),
    (0x0101_0268, 0x0101_03a7),
    (0x0101_03a9, 0x0101_03c2),
    (0x0101_03c4, 0x0101_040d),
    (0x0101_0429, 0x0101_056d),
];
const PUBLIC_ATTR_NAMES: [(u32, &str); 5] = [
    (0x0101_0003, "name"),
    (0x0101_0024, "value"),
    (0x0101_020c, "minSdkVersion"),
    (0x0101_021b, "versionCode"),
    (0x0101_021c, "versionName"),
];
/// Stands for any other public attribute name; contains a character no real
/// attribute lookup asks for, so it can never match.
const OTHER_PUBLIC: &str = "public:other";

pub struct Element {
    pub tag: String,
    attrs: Vec<(String, String)>,
}

impl Element {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    fn set(&mut self, key: String, value: String) {
        match self.attrs.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = value,
            None => self.attrs.push((key, value)),
        }
    }
}

/// `ResParserError` versus any other exception.
enum Err {
    Soft,
    Hard(Fatal),
}

impl From<Fatal> for Err {
    fn from(f: Fatal) -> Self {
        Err::Hard(f)
    }
}

struct Header {
    start: i128,
    typ: u16,
    header_size: u16,
    size: u32,
}

impl Header {
    fn end(&self) -> i128 {
        self.start + i128::from(self.size)
    }
}

/// `ARSCHeader(buff, expected_type)`.
fn header(c: &mut Cur, expected: Option<u16>) -> Result<Header, Err> {
    let start = c.tell();
    if c.len() < start + 8 {
        return Err(Err::Soft);
    }
    let (typ, header_size, size) = loop {
        let cur = c.tell();
        let typ = c.u16()?;
        let hs = c.u16()?;
        let mut size = c.u32()?;
        if size < 8 && c.len() == cur + i128::from(hs) + 8 {
            size = 24;
        }
        if cur == 0 || (hs >= 8 && size >= u32::from(hs)) {
            break (typ, hs, size);
        }
        // Dummy data between chunks: retry one byte further.
        c.seek(cur + 1)?;
    };
    if expected.is_some_and(|e| e != typ)
        || header_size < 8
        || size < 8
        || size < u32::from(header_size)
    {
        return Err(Err::Soft);
    }
    Ok(Header {
        start,
        typ,
        header_size,
        size,
    })
}

struct StringBlock<'a> {
    count: i128,
    offsets: Vec<u32>,
    utf8: bool,
    chars: &'a [u8],
}

impl<'a> StringBlock<'a> {
    fn parse(c: &mut Cur<'a>, h: &Header) -> R<Self> {
        let mut count = i128::from(c.u32()?);
        let style_count = i128::from(c.u32()?);
        let flags = c.u32()?;
        let strings_offset = i128::from(c.u32()?);
        let fixed = strings_offset - (style_count * 4 + 28);
        // `(a / 4) != count` with true division, then `int(a / 4)`.
        if fixed % 4 != 0 || fixed / 4 != count {
            count = fixed / 4;
        }
        let styles_offset = i128::from(c.u32()?);
        let mut offsets = Vec::new();
        for _ in 0..count.max(0) {
            offsets.push(c.u32()?);
        }
        for _ in 0..style_count {
            c.u32()?;
        }
        let with_styles = styles_offset != 0 && style_count != 0;
        let size = if with_styles {
            styles_offset - strings_offset
        } else {
            i128::from(h.size) - strings_offset
        };
        let chars = c.read(size);
        if with_styles {
            let size = i128::from(h.size) - styles_offset;
            for _ in 0..size.div_euclid(4).max(0) {
                c.u32()?;
            }
        }
        Ok(StringBlock {
            count,
            offsets,
            utf8: flags & (1 << 8) != 0,
            chars,
        })
    }

    /// `StringBlock.getString` (`sb[idx]`).
    fn get(&self, idx: i128) -> R<String> {
        if idx < 0 || self.offsets.is_empty() || idx >= self.count {
            return Ok(String::new());
        }
        let Some(&offset) = self.offsets.get(idx as usize) else {
            return Ok(String::new());
        };
        let offset = offset as usize;
        if self.utf8 {
            self.decode8(offset)
        } else {
            self.decode16(offset)
        }
    }

    fn length(&self, offset: usize, wide: bool) -> R<(usize, usize)> {
        let unit = if wide { 2 } else { 1 };
        let Some(b) = self.chars.get(offset..offset + 2 * unit) else {
            return fatal("unpack requires a buffer of string length bytes");
        };
        let (l1, l2) = if wide {
            (
                usize::from(u16::from_le_bytes([b[0], b[1]])),
                usize::from(u16::from_le_bytes([b[2], b[3]])),
            )
        } else {
            (usize::from(b[0]), usize::from(b[1]))
        };
        let high = 0x80 << (8 * (unit - 1));
        Ok(if l1 & high != 0 {
            (((l1 & !high) << (8 * unit)) | l2, 2 * unit)
        } else {
            (l1, unit)
        })
    }

    fn decode8(&self, offset: usize) -> R<String> {
        let (_, skip) = self.length(offset, false)?;
        let offset = offset + skip;
        let (encoded, skip) = self.length(offset, false)?;
        let offset = offset + skip;
        if self.chars.len() < offset + encoded {
            return Ok(String::new());
        }
        match self.chars.get(offset + encoded) {
            None => fatal("index out of range"),
            Some(0) => {
                Ok(String::from_utf8_lossy(&self.chars[offset..offset + encoded]).into_owned())
            }
            Some(_) => Ok(String::new()),
        }
    }

    fn decode16(&self, offset: usize) -> R<String> {
        let (len, skip) = self.length(offset, true)?;
        let offset = offset + skip;
        let encoded = len * 2;
        if self.chars.len() < offset + encoded {
            return Ok(String::new());
        }
        if self.chars.get(offset + encoded..offset + encoded + 2) != Some(&[0, 0][..]) {
            return fatal("UTF-16 String is not null terminated!");
        }
        Ok(utf16(&self.chars[offset..offset + encoded]))
    }
}

/// `bytes.decode("utf-16", "replace")`: optional BOM, little endian otherwise.
fn utf16(data: &[u8]) -> String {
    let (big, body) = match data {
        [0xFF, 0xFE, rest @ ..] => (false, rest),
        [0xFE, 0xFF, rest @ ..] => (true, rest),
        _ => (false, data),
    };
    let units = body.as_chunks::<2>().0.iter().map(|p| {
        if big {
            u16::from_be_bytes([p[0], p[1]])
        } else {
            u16::from_le_bytes([p[0], p[1]])
        }
    });
    char::decode_utf16(units)
        .map(|r| r.unwrap_or('\u{FFFD}'))
        .collect()
}

#[derive(PartialEq)]
enum Event {
    None,
    EndDocument,
    StartTag,
    EndTag,
    Text,
}

struct Parser<'a> {
    c: Cur<'a>,
    valid: bool,
    filesize: i128,
    sb: StringBlock<'a>,
    resource_ids: Vec<u32>,
    namespaces: Vec<(u32, u32)>,
    event: Event,
    name: i128,
    ns_uri: u32,
    comment: u32,
    attrs: Vec<[u32; 5]>,
}

impl<'a> Parser<'a> {
    /// `Ok(None)` when the parser is not valid right after construction.
    fn open(raw: &'a [u8]) -> R<Option<Self>> {
        let mut c = Cur::new(raw);
        if raw.len() < 8 {
            return Ok(None);
        }
        let h = match header(&mut c, None) {
            Ok(h) => h,
            Err(Err::Soft) => return Ok(None),
            Err(Err::Hard(f)) => return Err(f),
        };
        let filesize = i128::from(h.size);
        if h.header_size != 8 || filesize > c.len() {
            return Ok(None);
        }
        let _tampered = h.typ != RES_XML_TYPE;
        let pool = match header(&mut c, Some(RES_STRING_POOL_TYPE)) {
            Ok(p) => p,
            Err(Err::Soft) => return Ok(None),
            Err(Err::Hard(f)) => return Err(f),
        };
        if pool.header_size != 0x1C {
            return Ok(None);
        }
        let sb = StringBlock::parse(&mut c, &pool)?;
        c.seek(i128::from(h.header_size) + i128::from(pool.size))?;
        Ok(Some(Parser {
            c,
            valid: true,
            filesize,
            sb,
            resource_ids: Vec::new(),
            namespaces: Vec::new(),
            event: Event::None,
            name: -1,
            ns_uri: NO_INDEX,
            comment: NO_INDEX,
            attrs: Vec::new(),
        }))
    }

    /// `_do_next`.
    fn next(&mut self) -> R<()> {
        if self.event == Event::EndDocument {
            return Ok(());
        }
        self.event = Event::None;
        self.name = -1;
        self.ns_uri = NO_INDEX;
        self.attrs.clear();
        let mut last: Option<i128> = None;
        while self.valid {
            if self.c.tell() == self.filesize {
                self.event = Event::EndDocument;
                break;
            }
            let h = match header(&mut self.c, None) {
                Ok(h) => h,
                Err(Err::Soft) => {
                    self.valid = false;
                    return Ok(());
                }
                Err(Err::Hard(f)) => return Err(f),
            };
            last = Some(h.end());
            if h.typ == RES_XML_RESOURCE_MAP_TYPE {
                if h.size < 8 || h.size % 4 != 0 {
                    self.valid = false;
                    return Ok(());
                }
                for _ in 0..(h.size - u32::from(h.header_size)) / 4 {
                    let id = self.c.u32()?;
                    self.resource_ids.push(id);
                }
                continue;
            }
            if !(RES_XML_FIRST_CHUNK_TYPE..=RES_XML_LAST_CHUNK_TYPE).contains(&h.typ)
                || h.header_size != 0x10
            {
                self.c.seek(h.end())?;
                continue;
            }
            self.c.u32()?;
            self.comment = self.c.u32()?;
            let ns_chunk =
                h.typ == RES_XML_START_NAMESPACE_TYPE || h.typ == RES_XML_END_NAMESPACE_TYPE;
            if self.comment != NO_INDEX && ns_chunk {
                self.sb.get(i128::from(self.comment))?;
            }
            match h.typ {
                RES_XML_START_NAMESPACE_TYPE => {
                    let prefix = self.c.u32()?;
                    let uri = self.c.u32()?;
                    self.sb.get(i128::from(prefix))?;
                    self.sb.get(i128::from(uri))?;
                    self.namespaces.push((prefix, uri));
                    continue;
                }
                RES_XML_END_NAMESPACE_TYPE => {
                    let pair = (self.c.u32()?, self.c.u32()?);
                    if let Some(i) = self.namespaces.iter().position(|p| *p == pair) {
                        self.namespaces.remove(i);
                    }
                    continue;
                }
                RES_XML_START_ELEMENT_TYPE => {
                    self.ns_uri = self.c.u32()?;
                    self.name = i128::from(self.c.u32()?);
                    self.c.u16()?;
                    let at_size = self.c.u16()?;
                    let count = self.c.u32()? & 0xFFFF;
                    self.c.u32()?;
                    for _ in 0..count {
                        let mut a = [0u32; 5];
                        for v in &mut a {
                            *v = self.c.u32()?;
                        }
                        a[3] >>= 24;
                        if at_size != 20 {
                            self.c.read(i128::from(at_size) - 20);
                        }
                        self.attrs.push(a);
                    }
                    self.event = Event::StartTag;
                    break;
                }
                RES_XML_END_ELEMENT_TYPE => {
                    self.ns_uri = self.c.u32()?;
                    self.name = i128::from(self.c.u32()?);
                    self.event = Event::EndTag;
                    break;
                }
                RES_XML_CDATA_TYPE => {
                    self.name = i128::from(self.c.u32()?);
                    self.c.exact::<8>()?;
                    self.event = Event::Text;
                    break;
                }
                _ => self.c.seek(h.end())?,
            }
        }
        if let Some(end) = last
            && self.c.tell() != end
        {
            self.c.seek(end)?;
        }
        Ok(())
    }

    fn tag_name(&self) -> R<String> {
        if self.name == -1 || !matches!(self.event, Event::StartTag | Event::EndTag) {
            return Ok(String::new());
        }
        self.sb.get(self.name)
    }

    fn tag_namespace(&self) -> R<String> {
        if self.name == -1
            || !matches!(self.event, Event::StartTag | Event::EndTag)
            || self.ns_uri == NO_INDEX
        {
            return Ok(String::new());
        }
        self.sb.get(i128::from(self.ns_uri))
    }

    /// `nsmap`: prefix -> stripped uri for open, non-empty mappings.
    fn nsmap(&self) -> R<Vec<(String, String)>> {
        let mut map: Vec<(String, String)> = Vec::new();
        let mut seen = Vec::new();
        // shortcut: Python iterates a set here; with one uri per prefix the order does not matter.
        for pair in &self.namespaces {
            if seen.contains(pair) {
                continue;
            }
            seen.push(*pair);
            let prefix = self.sb.get(i128::from(pair.0))?;
            let uri = self.sb.get(i128::from(pair.1))?;
            if !uri.is_empty() && !prefix.is_empty() {
                let uri = uri.trim().to_string();
                match map.iter_mut().find(|(p, _)| *p == prefix) {
                    Some(slot) => slot.1 = uri,
                    None => map.push((prefix, uri)),
                }
            }
        }
        Ok(map)
    }

    fn attr_name(&self, a: &[u32; 5]) -> R<String> {
        let name = a[1];
        let mut res = self.sb.get(i128::from(name))?;
        let mut attr = 0;
        if (name as usize) < self.resource_ids.len() {
            attr = self.resource_ids[name as usize];
            if PUBLIC_ATTR_RANGES
                .iter()
                .any(|&(lo, hi)| (lo..=hi).contains(&attr))
            {
                res = PUBLIC_ATTR_NAMES
                    .iter()
                    .find(|(id, _)| *id == attr)
                    .map_or(OTHER_PUBLIC, |(_, n)| n)
                    .to_string();
            }
        }
        if res.is_empty() || res == ":" {
            // The random fallback of the original never names an attribute we read.
            res = format!(
                "android:UNKNOWN_SYSTEM_ATTRIBUTE_{:08x}",
                if attr != 0 { attr } else { 1 }
            );
        }
        Ok(res)
    }

    fn attr_value(&self, a: &[u32; 5]) -> R<String> {
        let (typ, data) = (a[3], a[4]);
        format_value(typ, data, || {
            if typ == 0x03 {
                self.sb.get(i128::from(a[2]))
            } else {
                Ok(String::new())
            }
        })
    }
}

fn py_float(v: f64) -> String {
    if v.is_nan() {
        "nan".into()
    } else {
        format!("{v:.6}")
    }
}

/// `axml.format_value`.
fn format_value(typ: u32, data: u32, string: impl FnOnce() -> R<String>) -> R<String> {
    let android = |x: u32| if x >> 24 == 1 { "android:" } else { "" };
    let complex = |x: u32| {
        const RADIX: [f64; 4] = [0.00390625, 3.051758e-005, 1.192093e-007, 4.656613e-010];
        f64::from(x & 0xFFFF_FF00) * RADIX[((x >> 4) & 3) as usize]
    };
    Ok(match typ {
        0x03 => string()?,
        0x02 => format!("?{}{data:08X}", android(data)),
        0x01 => format!("@{}{data:08X}", android(data)),
        0x04 => py_float(f64::from(f32::from_bits(data))),
        0x11 => format!("0x{data:08X}"),
        0x12 => (if data == 0 { "false" } else { "true" }).into(),
        0x05 => {
            const UNITS: [&str; 6] = ["px", "dip", "sp", "pt", "in", "mm"];
            let Some(unit) = UNITS.get((data & 0xF) as usize) else {
                return fatal("list index out of range");
            };
            format!("{}{unit}", py_float(complex(data)))
        }
        0x06 => {
            const UNITS: [&str; 2] = ["%", "%p"];
            let Some(unit) = UNITS.get((data & 0xF) as usize) else {
                return fatal("list index out of range");
            };
            format!("{}{unit}", py_float(complex(data) * 100.0))
        }
        0x1C..=0x1F => format!("#{data:08X}"),
        0x10..=0x1F => (data as i32).to_string(),
        _ => format!("<0x{data:X}, type 0x{typ:02X}>"),
    })
}

fn xml_char(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r' | '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..)
}

/// `_fix_value`.
fn fix_value(value: String) -> String {
    let value = match value.find('\0') {
        Some(i) => value[..i].to_string(),
        None => value,
    };
    value
        .chars()
        .map(|c| if xml_char(c) { c } else { '_' })
        .collect()
}

fn name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')
}

/// `_fix_name` followed by lxml's name validation.
fn fix_name(prefix: String, name: String, nsmap: &[(String, String)]) -> R<(String, String)> {
    let mut prefix = prefix;
    let mut name = name;
    let lookup = |p: &str| {
        nsmap
            .iter()
            .find(|(k, _)| k == p)
            .map(|(_, v)| format!("{{{v}}}"))
    };
    if name
        .chars()
        .next()
        .is_some_and(|c| !c.is_alphabetic() && c != '_')
    {
        name = format!("_{name}");
    }
    if name.starts_with("android:") && prefix.is_empty() && lookup("android").is_some() {
        prefix = lookup("android").unwrap_or_default();
        name = name["android:".len()..].to_string();
    } else if prefix.is_empty()
        && let Some((embedded, rest)) = name.split_once(':')
        && let Some(uri) = lookup(embedded)
    {
        prefix = uri;
        name = rest.to_string();
    }
    // Python's `$` also matches before one trailing newline, which lxml then rejects.
    let body = name.strip_suffix('\n').unwrap_or(&name);
    if body.chars().all(name_char) {
        if body.len() != name.len() {
            return fatal("Invalid tag name");
        }
    } else {
        name = name
            .chars()
            .map(|c| if name_char(c) { c } else { '_' })
            .collect();
    }
    if !name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
    {
        return fatal(format!("Invalid tag name {name:?}"));
    }
    Ok((prefix, name))
}

fn print_ns(uri: String) -> String {
    if uri.is_empty() {
        uri
    } else {
        format!("{{{uri}}}")
    }
}

/// `AXMLPrinter(raw)`: `Ok(None)` when `is_valid()` is false afterwards,
/// otherwise the elements in document order (root first; may be empty).
pub fn parse(raw: &[u8]) -> R<Option<Vec<Element>>> {
    let mut p = match Parser::open(raw)? {
        None => return Ok(None),
        Some(p) => p,
    };
    let mut elements: Vec<Element> = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    while p.valid {
        p.next()?;
        match p.event {
            Event::StartTag => {
                let raw_name = p.tag_name()?;
                if raw_name.is_empty() {
                    continue;
                }
                let nsmap = p.nsmap()?;
                let (prefix, name) = fix_name(print_ns(p.tag_namespace()?), raw_name, &nsmap)?;
                if p.comment != NO_INDEX {
                    let comment = p.sb.get(i128::from(p.comment))?;
                    if !comment.is_empty() && !elements.is_empty() {
                        if stack.is_empty() {
                            return fatal("list index out of range");
                        }
                        if comment.contains("--") || comment.ends_with('-') {
                            return fatal("Comment may not contain '--' or end with '-'");
                        }
                    }
                }
                let mut elem = Element {
                    tag: prefix + &name,
                    attrs: Vec::new(),
                };
                for a in p.attrs.clone() {
                    let ns = if a[0] == NO_INDEX {
                        String::new()
                    } else {
                        p.sb.get(i128::from(a[0]))?
                    };
                    let (prefix, name) = fix_name(print_ns(ns), p.attr_name(&a)?, &nsmap)?;
                    let value = fix_value(p.attr_value(&a)?);
                    elem.set(prefix + &name, value);
                }
                if !elements.is_empty() && stack.is_empty() {
                    break;
                }
                elements.push(elem);
                stack.push(elements.len() - 1);
            }
            Event::EndTag => {
                if !stack.is_empty() && p.tag_name()?.is_empty() {
                    continue;
                }
                p.tag_name()?;
                p.tag_namespace()?;
                if stack.pop().is_none() {
                    return fatal("list index out of range");
                }
            }
            Event::Text => {
                let text = if p.name == -1 {
                    String::new()
                } else {
                    p.sb.get(p.name)?
                };
                if stack.is_empty() {
                    return fatal("list index out of range");
                }
                if !text.chars().all(xml_char) {
                    return fatal("All strings must be XML compatible");
                }
            }
            Event::EndDocument => break,
            Event::None => {}
        }
    }
    Ok(if p.valid { Some(elements) } else { None })
}
