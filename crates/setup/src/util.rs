//! Python semantics the original relied on: json.dumps, truthiness, int(),
//! Path.resolve/expanduser, shutil.which, private files and directories.
use crate::Error;
use momcozy_common::SetupError;
use serde_json::Value;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Component, Path, PathBuf};

/// `json.dumps(value)` (`compact == false`) or
/// `json.dumps(value, separators=(',', ':'), ensure_ascii=False)`.
pub fn dumps(value: &Value, compact: bool) -> String {
    let mut out = String::new();
    write_value(&mut out, value, compact);
    out
}

fn write_value(out: &mut String, value: &Value, compact: bool) {
    let (item, pair) = if compact { (",", ":") } else { (", ", ": ") };
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => match n.as_f64() {
            Some(f) if !n.is_i64() && !n.is_u64() => out.push_str(&py_float(f)),
            _ => out.push_str(&n.to_string()),
        },
        Value::String(s) => write_string(out, s, compact),
        Value::Array(items) => {
            out.push('[');
            for (i, v) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(item);
                }
                write_value(out, v, compact);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(item);
                }
                write_string(out, k, compact);
                out.push_str(pair);
                write_value(out, v, compact);
            }
            out.push('}');
        }
    }
}

fn write_string(out: &mut String, s: &str, unicode: bool) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            c if unicode && c >= ' ' => out.push(c),
            c => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
        }
    }
    out.push('"');
}

/// `repr(float)`: shortest round-trip digits, exponent outside [1e-4, 1e16).
fn py_float(f: f64) -> String {
    let sci = format!("{f:e}");
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    if (-4..16).contains(&exp) {
        let plain = format!("{f}");
        if plain.contains('.') {
            plain
        } else {
            plain + ".0"
        }
    } else {
        format!(
            "{mantissa}e{}{:02}",
            if exp < 0 { '-' } else { '+' },
            exp.abs()
        )
    }
}

/// Python truthiness of `request.get(key)`.
pub fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// `int(value)` for the JSON types; anything Python would reject is Internal.
pub fn py_int(value: &Value) -> Result<i64, Error> {
    match value {
        Value::Bool(b) => Ok(i64::from(*b)),
        Value::Number(n) => n
            .as_i64()
            .or_else(|| {
                n.as_f64()
                    .filter(|f| f.is_finite() && f.abs() < 9.0e18)
                    .map(|f| f.trunc() as i64)
            })
            .ok_or(Error::Internal),
        Value::String(s) => s.trim().parse().map_err(|_| Error::Internal),
        _ => Err(Error::Internal),
    }
}

/// A value used as a set member or `in {...}` operand: lists and dicts raise
/// TypeError in Python; non-strings simply never match.
pub fn hashable_str(value: &Value) -> Result<Option<&str>, Error> {
    match value {
        Value::Array(_) | Value::Object(_) => Err(Error::Internal),
        Value::String(s) => Ok(Some(s)),
        _ => Ok(None),
    }
}

/// `d[key]` (KeyError/TypeError -> Internal).
pub fn item<'a>(value: &'a Value, key: &str) -> Result<&'a Value, Error> {
    value
        .as_object()
        .and_then(|m| m.get(key))
        .ok_or(Error::Internal)
}

pub fn string(value: &Value) -> Result<&str, Error> {
    value.as_str().ok_or(Error::Internal)
}

/// `Path(value)` for a JSON value.
pub fn path_value(value: Option<&Value>) -> Result<PathBuf, Error> {
    match value {
        Some(Value::String(s)) => Ok(PathBuf::from(s)),
        _ => Err(Error::Internal),
    }
}

pub fn setup(code: &str, message: &str) -> Error {
    Error::Setup(SetupError::new(code, message))
}

/// `json.loads(path.read_text(...))`; `sig` strips a UTF-8 BOM like `utf-8-sig`.
pub fn read_json(path: &Path, sig: bool) -> Result<Value, Error> {
    let bytes = fs::read(path)?;
    let bytes = match bytes.strip_prefix(b"\xef\xbb\xbf") {
        Some(rest) if sig => rest,
        _ => &bytes,
    };
    Ok(serde_json::from_slice(bytes)?)
}

/// Write a file that is created owner-only (the scripts ran with umask 077).
pub fn write_private(path: &Path, contents: &[u8]) -> io::Result<()> {
    create_private(path)?.write_all(contents)
}

pub fn write_json(path: &Path, value: &Value) -> io::Result<()> {
    write_private(path, dumps(value, false).as_bytes())
}

/// `shutil.copyfile` (content only, no metadata).
pub fn copy_private(source: &Path, target: &Path) -> io::Result<()> {
    let mut reader = File::open(source)?;
    io::copy(&mut reader, &mut create_private(target)?)?;
    Ok(())
}

fn create_private(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// `Path.expanduser()` for `~` and `~/...`.
pub fn expanduser(path: &Path) -> PathBuf {
    let mut components = path.components();
    match (components.next(), std::env::home_dir()) {
        (Some(Component::Normal(first)), Some(home)) if first == "~" => {
            home.join(components.as_path())
        }
        _ => path.to_path_buf(),
    }
}

/// `Path.resolve()` (non-strict realpath): absolute, symlinks of the existing
/// prefix resolved, `..` applied after resolution.
pub fn resolve(path: &Path) -> io::Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            Component::Normal(_) => {
                out.push(component);
                if let Ok(real) = fs::canonicalize(&out) {
                    out = simplify(real);
                }
            }
            _ => out.push(component),
        }
    }
    Ok(out)
}

#[cfg(windows)]
fn simplify(path: PathBuf) -> PathBuf {
    // canonicalize returns \\?\ paths; Python's resolve does not.
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        _ => path,
    }
}

#[cfg(not(windows))]
fn simplify(path: PathBuf) -> PathBuf {
    path
}

/// `path.mkdir(parents=True, exist_ok=True, mode=0o700)` plus the chmod or
/// the Windows ACL reset of `setup_wizard.private_dir`.
pub fn private_dir(path: &Path) -> Result<(), Error> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        builder.mode(0o700).create(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        builder.create(path)?;
        // getpass.getuser(): first non-empty of these variables.
        let user = ["LOGNAME", "USER", "LNAME", "USERNAME"]
            .iter()
            .find_map(|key| std::env::var(key).ok().filter(|v| !v.is_empty()))
            .ok_or(Error::Internal)?;
        let status = Command::new("icacls")
            .arg(path)
            .args(["/inheritance:r", "/grant:r"])
            .arg(format!("{user}:(OI)(CI)F"))
            .arg("*S-1-5-18:(OI)(CI)F")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(0x0800_0000)
            .status()?;
        if !status.success() {
            return Err(setup(
                "private_directory",
                "Could not protect the private setup directory.",
            ));
        }
    }
    #[cfg(not(any(unix, windows)))]
    builder.create(path)?;
    Ok(())
}

/// `shutil.which(name)` (without Windows' implicit current directory).
pub fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    #[cfg(windows)]
    let extensions: Vec<String> = std::env::var("PATHEXT")
        .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD;.VBS;.JS;.WS;.MSC".into())
        .split(';')
        .filter(|e| !e.is_empty())
        .map(|e| format!("{name}{e}"))
        .collect();
    #[cfg(not(windows))]
    let extensions = [name.to_string()];
    std::env::split_paths(&path)
        .flat_map(|dir| extensions.iter().map(move |file| dir.join(file)))
        .find(|candidate| executable(candidate))
}

fn executable(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    meta.is_file()
}

pub fn os_random(buf: &mut [u8]) -> Result<(), Error> {
    use rsa::rand_core::{OsRng, RngCore};
    OsRng.try_fill_bytes(buf).map_err(|_| Error::Internal)
}

pub fn unix_time() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `secrets.token_hex(n)`.
pub fn token_hex(
    random: &dyn Fn(&mut [u8]) -> Result<(), Error>,
    n: usize,
) -> Result<String, Error> {
    let mut bytes = vec![0u8; n];
    random(&mut bytes)?;
    Ok(hex::encode(bytes))
}

/// `uuid.uuid4()` bytes.
pub fn uuid4(random: &dyn Fn(&mut [u8]) -> Result<(), Error>) -> Result<[u8; 16], Error> {
    let mut bytes = [0u8; 16];
    random(&mut bytes)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(bytes)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dumps_matches_python() {
        let value = json!({"a": [1, -2, 1.5, 1e16, 1.5e-5, 1e15, 0.0001, true, null],
                           "s": "\u{dc}\"\\\n\u{1}\u{7f}\u{1F600}/"});
        assert_eq!(
            dumps(&value, false),
            r#"{"a": [1, -2, 1.5, 1e+16, 1.5e-05, 1000000000000000.0, 0.0001, true, null], "s": "\u00dc\"\\\n\u0001\u007f\ud83d\ude00/"}"#
        );
        assert_eq!(
            dumps(&json!({"d": "ä x", "n": [1, {}]}), true),
            "{\"d\":\"ä x\",\"n\":[1,{}]}"
        );
    }
}
