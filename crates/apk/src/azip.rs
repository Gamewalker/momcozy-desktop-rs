//! Port of the tamper-tolerant zip reader androguard 4.1.4 uses
//! (`apkInspector.headers.ZipEntry` and `extract_file_based_on_header_info`).
use crate::pyio::{Cur, Fatal, R, fatal, utf8_ignore};
use flate2::{Decompress, FlushDecompress, Status};

const CAP: u64 = 1 << 30;

struct Central {
    csize: u32,
    usize: u32,
    lho: u32,
}

struct Local {
    method: u16,
    csize: u32,
    usize: u32,
    name_len: u16,
    extra_len: u16,
}

pub struct ZipEntry<'a> {
    raw: &'a [u8],
    /// Central directory, Python-dict semantics: first position, last value.
    names: Vec<String>,
    central: Vec<Central>,
    locals: Vec<(String, Local)>,
}

fn find_eocd(raw: &[u8]) -> Option<usize> {
    raw.windows(4).rposition(|w| w == b"PK\x05\x06")
}

impl<'a> ZipEntry<'a> {
    pub fn parse(raw: &'a [u8]) -> R<Self> {
        let Some(eocd) = find_eocd(raw) else {
            return fatal("End of central directory record (EOCD) signature not found");
        };
        let mut c = Cur::new(raw);
        c.seek(eocd as i128 + 4)?;
        for _ in 0..4 {
            c.u16()?;
        }
        c.u32()?;
        let cd_offset = c.u32()?;
        let comment_len = c.u16()?;
        if c.read(i128::from(comment_len)).len() != usize::from(comment_len) {
            return fatal("unpack requires a longer comment");
        }
        let mut names: Vec<String> = Vec::new();
        let mut central: Vec<Central> = Vec::new();
        c.seek(i128::from(cd_offset))?;
        loop {
            if c.read(4) != b"PK\x01\x02" {
                break;
            }
            c.exact::<6>()?;
            c.u16()?;
            c.exact::<8>()?;
            let csize = c.u32()?;
            let usize = c.u32()?;
            let name_len = c.u16()?;
            let extra_len = c.u16()?;
            let comment_len = c.u16()?;
            c.exact::<8>()?;
            let lho = c.u32()?;
            let mut field = |n: u16| -> R<&'a [u8]> {
                let got = c.read(i128::from(n));
                if got.len() == usize::from(n) {
                    Ok(got)
                } else {
                    fatal("short central directory field")
                }
            };
            let name = utf8_ignore(field(name_len)?);
            field(extra_len)?;
            field(comment_len)?;
            let entry = Central { csize, usize, lho };
            match names.iter().position(|n| *n == name) {
                Some(i) => central[i] = entry,
                None => {
                    names.push(name);
                    central.push(entry);
                }
            }
        }
        let mut locals: Vec<(String, Local)> = Vec::new();
        for (cd_name, entry) in names.iter().zip(&central) {
            c.seek(i128::from(entry.lho))?;
            if c.read(4) != b"PK\x03\x04" {
                continue;
            }
            c.exact::<4>()?;
            let method = c.u16()?;
            c.exact::<8>()?;
            let csize = c.u32()?;
            let usize = c.u32()?;
            let name_len = c.u16()?;
            let extra_len = c.u16()?;
            let got = c.read(i128::from(name_len));
            let extra = c.read(i128::from(extra_len));
            // A short name or extra field falls back to the central directory name.
            let name =
                if got.len() == usize::from(name_len) && extra.len() == usize::from(extra_len) {
                    utf8_ignore(got)
                } else {
                    cd_name.clone()
                };
            let local = Local {
                method,
                csize,
                usize,
                name_len,
                extra_len,
            };
            match locals.iter().position(|(n, _)| *n == name) {
                Some(i) => locals[i].1 = local,
                None => locals.push((name, local)),
            }
        }
        Ok(ZipEntry {
            raw,
            names,
            central,
            locals,
        })
    }

    /// `namelist()`: central directory names in first-seen order.
    pub fn names(&self) -> &[String] {
        &self.names
    }

    pub fn contains(&self, name: &str) -> bool {
        self.names.iter().any(|n| n == name)
    }

    /// `ZipEntry.read(name)`; `Ok(None)` stands for the `KeyError` of a missing entry.
    pub fn read(&self, name: &str) -> R<Option<Vec<u8>>> {
        let Some(local) = self.locals.iter().find(|(n, _)| n == name).map(|(_, l)| l) else {
            return Ok(None);
        };
        let Some(cd) = self
            .names
            .iter()
            .position(|n| n == name)
            .map(|i| &self.central[i])
        else {
            return Ok(None);
        };
        let (csize, usize) = if local.csize == 0 || local.usize == 0 {
            (cd.csize, cd.usize)
        } else {
            (local.csize, local.usize)
        };
        let mut c = Cur::new(self.raw);
        c.seek(i128::from(cd.lho) + 30 + i128::from(local.name_len) + i128::from(local.extra_len))?;
        let declared = u64::from(local.usize.max(cd.usize));
        let stored = |c: &mut Cur<'a>| c.read(i128::from(u64::from(usize).min(CAP))).to_vec();
        Ok(Some(match local.method {
            0 => stored(&mut c),
            8 => {
                let data = c.read(i128::from(csize));
                inflate(data, declared)?
            }
            _ if csize == usize => stored(&mut c),
            _ => {
                let start = c.tell();
                let data = c.read(i128::from(csize));
                match inflate_strict(data, declared) {
                    Some(out) => out,
                    None => {
                        c.seek(start)?;
                        stored(&mut c)
                    }
                }
            }
        }))
    }
}

/// State after `zlib.decompressobj(-15).decompress(data, limit)`.
struct Inflated<'d> {
    d: Decompress,
    data: &'d [u8],
    out: Vec<u8>,
    eof: bool,
}

impl Inflated<'_> {
    /// `unconsumed_tail` (before the end) or `unused_data` (after it) is non-empty.
    fn leftover(&self) -> bool {
        (self.d.total_in() as usize) < self.data.len()
    }

    /// `bool(d.decompress(d.unconsumed_tail, 1))`; may also reach the end.
    fn probe(&mut self) -> R<bool> {
        let consumed = self.d.total_in() as usize;
        let before = self.d.total_out();
        let mut one = [0u8; 1];
        let status = self
            .d
            .decompress(&self.data[consumed..], &mut one, FlushDecompress::None)
            .map_err(|e| Fatal(format!("Error -3 while decompressing data: {e}")))?;
        if status == Status::StreamEnd {
            self.eof = true;
        }
        Ok(self.d.total_out() > before)
    }
}

fn raw_inflate(data: &[u8], limit: u64) -> R<Inflated<'_>> {
    let mut d = Decompress::new(false);
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    let mut out = Vec::with_capacity(limit.min(1 << 20));
    let mut chunk = vec![0u8; 1 << 16];
    loop {
        let room = (limit - out.len()).min(chunk.len());
        if room == 0 {
            break;
        }
        let consumed = d.total_in() as usize;
        let produced = d.total_out();
        let status = d
            .decompress(&data[consumed..], &mut chunk[..room], FlushDecompress::None)
            .map_err(|e| Fatal(format!("Error -3 while decompressing data: {e}")))?;
        let n = (d.total_out() - produced) as usize;
        out.extend_from_slice(&chunk[..n]);
        if status == Status::StreamEnd {
            return Ok(Inflated {
                d,
                data,
                out,
                eof: true,
            });
        }
        if n == 0 && d.total_in() as usize == consumed {
            break;
        }
    }
    Ok(Inflated {
        d,
        data,
        out,
        eof: false,
    })
}

fn limit_for(declared: u64) -> u64 {
    if declared == 0 {
        CAP
    } else {
        declared.min(CAP)
    }
}

/// `_inflate_bounded`.
fn inflate(data: &[u8], declared: u64) -> R<Vec<u8>> {
    let mut r = raw_inflate(data, limit_for(declared))?;
    if !r.eof && r.leftover() && r.probe()? {
        return Ok(r.out);
    }
    if !r.eof {
        return fatal("Error -5 while decompressing data: incomplete or truncated stream");
    }
    Ok(r.out)
}

/// The DEFLATED_TAMPERED attempt; `None` falls back to the stored bytes.
fn inflate_strict(data: &[u8], declared: u64) -> Option<Vec<u8>> {
    let limit = limit_for(declared);
    let mut r = raw_inflate(data, limit).ok()?;
    let capped =
        limit == CAP && r.out.len() as u64 >= CAP && !r.eof && r.leftover() && r.probe().ok()?;
    if !capped && (!r.eof || r.leftover()) {
        return None;
    }
    Some(r.out)
}
