//! The `__vsprintf_chk` emulation of `decode_tuya_key.py`: its two regular
//! expressions and Python's `str % tuple` formatting, for int and str values.

#[derive(Clone, Debug, PartialEq)]
pub enum Val {
    Int(i128),
    Str(String),
}

const FLAGS: &[u8] = b"-+ #0123456789.*";

/// Conversions found by `re.finditer(r'%(?!%)[-+ #0-9.*]*(?:ll|l|z)?([sdouxXcp])', fmt)`.
pub fn conversions(fmt: &[u8]) -> Vec<u8> {
    let conv = |k: usize| fmt.get(k).copied().filter(|c| b"sdouxXcp".contains(c));
    let mut out = Vec::new();
    let mut i = 0;
    while i < fmt.len() {
        if fmt[i] == b'%' && fmt.get(i + 1) != Some(&b'%') {
            let mut j = i + 1;
            while j < fmt.len() && FLAGS.contains(&fmt[j]) {
                j += 1;
            }
            let found = if fmt[j..].starts_with(b"ll") && conv(j + 2).is_some() {
                Some(j + 2)
            } else if (fmt[j..].starts_with(b"l") || fmt[j..].starts_with(b"z"))
                && conv(j + 1).is_some()
            {
                Some(j + 1)
            } else if conv(j).is_some() {
                Some(j)
            } else {
                None
            };
            if let Some(k) = found {
                out.push(fmt[k]);
                i = k + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// `re.sub(r'%(.*?)(?:ll|l|z)([diouxX])', r'%\1\2', fmt)`.
pub fn cook(fmt: &[u8]) -> Vec<u8> {
    let conv = |k: usize| fmt.get(k).copied().filter(|c| b"diouxX".contains(c));
    let mut out = Vec::new();
    let mut i = 0;
    'outer: while i < fmt.len() {
        if fmt[i] == b'%' {
            let mut k = i + 1;
            while k <= fmt.len() {
                let rest = &fmt[k..];
                let hit = if rest.starts_with(b"ll") && conv(k + 2).is_some() {
                    Some((k + 2, 3))
                } else if (rest.starts_with(b"l") || rest.starts_with(b"z"))
                    && conv(k + 1).is_some()
                {
                    Some((k + 1, 2))
                } else {
                    None
                };
                if let Some((c, len)) = hit {
                    out.push(b'%');
                    out.extend_from_slice(&fmt[i + 1..k]);
                    out.push(fmt[c]);
                    i = k + len;
                    continue 'outer;
                }
                if k == fmt.len() || fmt[k] == b'\n' {
                    break;
                }
                k += 1;
            }
        }
        out.push(fmt[i]);
        i += 1;
    }
    out
}

fn err<T>(msg: &str) -> Result<T, String> {
    Err(msg.to_string())
}

/// Python `fmt % tuple(values)`; `Err` stands for the raised exception.
pub fn percent(fmt: &str, values: &[Val]) -> Result<String, String> {
    let f: Vec<char> = fmt.chars().collect();
    let mut args = values.iter();
    let mut out = String::new();
    let mut i = 0;
    let next_int = |args: &mut std::slice::Iter<Val>| match args.next() {
        Some(Val::Int(v)) => Ok(*v),
        Some(Val::Str(_)) => err("* wants int"),
        None => err("not enough arguments for format string"),
    };
    while i < f.len() {
        if f[i] != '%' {
            out.push(f[i]);
            i += 1;
            continue;
        }
        i += 1;
        let at = |i: usize| {
            f.get(i)
                .copied()
                .ok_or_else(|| "incomplete format".to_string())
        };
        if at(i)? == '(' {
            return err("format requires a mapping");
        }
        if f[i] == '%' {
            out.push('%');
            i += 1;
            continue;
        }
        let (mut left, mut plus, mut space, mut alt, mut zero) =
            (false, false, false, false, false);
        loop {
            match at(i)? {
                '-' => left = true,
                '+' => plus = true,
                ' ' => space = true,
                '#' => alt = true,
                '0' => zero = true,
                _ => break,
            }
            i += 1;
        }
        let mut width: i128 = -1;
        if at(i)? == '*' {
            width = next_int(&mut args)?;
            if width < 0 {
                left = true;
                width = -width;
            }
            i += 1;
        } else {
            while let Some(d) = f.get(i).and_then(|c| c.to_digit(10)) {
                width = width.max(0) * 10 + i128::from(d);
                i += 1;
            }
        }
        let mut prec: i128 = -1;
        if at(i)? == '.' {
            i += 1;
            prec = 0;
            if at(i)? == '*' {
                prec = next_int(&mut args)?.max(0);
                i += 1;
            } else {
                while let Some(d) = f.get(i).and_then(|c| c.to_digit(10)) {
                    prec = prec * 10 + i128::from(d);
                    i += 1;
                }
            }
        }
        // Python ignores a single length modifier.
        if matches!(at(i)?, 'h' | 'l' | 'L') {
            i += 1;
        }
        // Output this large cannot be written back into the emulator's memory
        // (Python fails there or with MemoryError); refuse before allocating.
        if width > 1 << 24 || prec > 1 << 24 {
            return err("MemoryError");
        }
        let c = at(i)?;
        i += 1;
        let arg = match c {
            's' | 'r' | 'a' | 'd' | 'i' | 'u' | 'o' | 'x' | 'X' | 'e' | 'E' | 'f' | 'F' | 'g'
            | 'G' | 'c' => args
                .next()
                .ok_or_else(|| "not enough arguments for format string".to_string())?,
            _ => return Err(format!("unsupported format character '{c}'")),
        };
        let (body, numeric) = match (c, arg) {
            ('s', Val::Str(s)) => (s.clone(), false),
            ('s', Val::Int(v)) => (v.to_string(), false),
            ('c', Val::Int(v)) => {
                let ch = u32::try_from(*v).ok().and_then(char::from_u32);
                (
                    ch.ok_or("%c arg not in range(0x110000)")?.to_string(),
                    false,
                )
            }
            ('c', Val::Str(s)) if s.chars().count() == 1 => (s.clone(), false),
            ('d' | 'i' | 'u' | 'o' | 'x' | 'X', Val::Int(v)) => (int_body(*v, c, prec, alt), true),
            ('e' | 'E' | 'f' | 'F' | 'g' | 'G', Val::Int(v)) => {
                (float_body(*v as f64, c, prec, alt), true)
            }
            ('r' | 'a', Val::Int(v)) => (v.to_string(), false),
            ('r' | 'a', Val::Str(s)) => (repr(s, c == 'a'), false),
            _ => return err("unsupported argument for conversion"),
        };
        let body = if matches!(c, 's' | 'r' | 'a') && prec >= 0 {
            body.chars().take(prec as usize).collect()
        } else {
            body
        };
        let (sign, digits) = if numeric {
            let (neg, rest) = match body.strip_prefix('-') {
                Some(r) => (true, r.to_string()),
                None => (false, body),
            };
            let sign = if neg {
                "-"
            } else if plus {
                "+"
            } else if space {
                " "
            } else {
                ""
            };
            (sign.to_string(), rest)
        } else {
            (String::new(), body)
        };
        let len = (sign.chars().count() + digits.chars().count()) as i128;
        let pad = (width - len).max(0) as usize;
        if left {
            out.push_str(&sign);
            out.push_str(&digits);
            out.extend(std::iter::repeat_n(' ', pad));
        } else if zero && numeric {
            // The zero fill goes after the sign and a `#` prefix.
            let split = if alt && matches!(c, 'o' | 'x' | 'X') {
                2
            } else {
                0
            };
            out.push_str(&sign);
            out.push_str(&digits[..split]);
            out.extend(std::iter::repeat_n('0', pad));
            out.push_str(&digits[split..]);
        } else {
            out.extend(std::iter::repeat_n(' ', pad));
            out.push_str(&sign);
            out.push_str(&digits);
        }
    }
    if args.next().is_some() {
        return err("not all arguments converted during string formatting");
    }
    Ok(out)
}

/// Python `%e`/`%f`/`%g` of a finite float.
fn float_body(x: f64, c: char, prec: i128, alt: bool) -> String {
    let p = if prec < 0 { 6 } else { prec as usize };
    let exp = |x: f64, p: usize, upper: bool| {
        let s = format!("{x:.p$e}");
        let (mant, e) = s.split_once('e').unwrap_or((&s, "0"));
        let e: i32 = e.parse().unwrap_or(0);
        let mant = if alt && p == 0 {
            format!("{mant}.")
        } else {
            mant.to_string()
        };
        let out = format!("{mant}e{}{:02}", if e < 0 { '-' } else { '+' }, e.abs());
        if upper { out.to_uppercase() } else { out }
    };
    match c {
        'f' | 'F' => {
            let s = format!("{x:.p$}");
            if alt && p == 0 { s + "." } else { s }
        }
        'e' | 'E' => exp(x, p, c == 'E'),
        _ => {
            let p = p.max(1);
            let probe = format!("{x:.prec$e}", prec = p - 1);
            let e: i64 = probe
                .split_once('e')
                .and_then(|(_, e)| e.parse().ok())
                .unwrap_or(0);
            let mut s = if -4 <= e && e < p as i64 {
                format!("{x:.prec$}", prec = (p as i64 - 1 - e) as usize)
            } else {
                exp(x, p - 1, c == 'G')
            };
            if !alt {
                let (mant, tail) = match s.find(['e', 'E']) {
                    Some(i) => (s[..i].to_string(), s[i..].to_string()),
                    None => (s.clone(), String::new()),
                };
                let mant = if mant.contains('.') {
                    mant.trim_end_matches('0').trim_end_matches('.').to_string()
                } else {
                    mant
                };
                s = mant + &tail;
            } else if !s.contains('.') {
                match s.find(['e', 'E']) {
                    Some(i) => s.insert(i, '.'),
                    None => s.push('.'),
                }
            }
            s
        }
    }
}

/// Python `repr()`/`ascii()` of a str whose characters are all below U+0100.
fn repr(s: &str, ascii: bool) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::from(quote);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            ' '..='~' => out.push(ch),
            c if !ascii && c > '\u{a0}' && c != '\u{ad}' && u32::from(c) < 0x100 => out.push(c),
            c if u32::from(c) < 0x100 => out.push_str(&format!("\\x{:02x}", u32::from(c))),
            c => out.push_str(&format!("\\u{:04x}", u32::from(c))),
        }
    }
    out.push(quote);
    out
}

/// Digits of an integer conversion, with precision zeros and `#` prefix.
fn int_body(v: i128, c: char, prec: i128, alt: bool) -> String {
    let mag = v.unsigned_abs();
    let mut digits = match c {
        'o' => format!("{mag:o}"),
        'x' => format!("{mag:x}"),
        'X' => format!("{mag:X}"),
        _ => mag.to_string(),
    };
    if prec > digits.len() as i128 {
        digits = "0".repeat(prec as usize - digits.len()) + &digits;
    }
    let prefix = match (alt, c) {
        (true, 'o') => "0o",
        (true, 'x') => "0x",
        (true, 'X') => "0X",
        _ => "",
    };
    format!("{}{prefix}{digits}", if v < 0 { "-" } else { "" })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Cases recorded from CPython 3.14 by `tests/fixtures/pyfmt_cases.py`.
    #[test]
    fn matches_python() {
        let cases: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/pyfmt-cases.json"))
                .unwrap_or_default();
        let mut checked = 0;
        for case in cases["format"].as_array().into_iter().flatten() {
            let fmt = case[0].as_str().unwrap_or_default();
            let vals: Vec<Val> = case[1]
                .as_array()
                .into_iter()
                .flatten()
                .map(|v| match v.as_i64() {
                    Some(i) => Val::Int(i128::from(i)),
                    None => Val::Str(v.as_str().unwrap_or_default().to_string()),
                })
                .collect();
            let got = percent(fmt, &vals);
            match case[2].as_str() {
                Some(want) => assert_eq!(got.as_deref(), Ok(want), "{fmt:?} % {vals:?}"),
                None => assert!(got.is_err(), "{fmt:?} % {vals:?} should fail, got {got:?}"),
            }
            checked += 1;
        }
        for case in cases["scan"].as_array().into_iter().flatten() {
            let fmt = case[0].as_str().unwrap_or_default().as_bytes();
            assert_eq!(
                conversions(fmt),
                case[1].as_str().unwrap_or_default().as_bytes(),
                "{fmt:?}"
            );
            assert_eq!(
                cook(fmt),
                case[2].as_str().unwrap_or_default().as_bytes(),
                "{fmt:?}"
            );
            checked += 1;
        }
        assert!(checked > 1000);
    }
}
