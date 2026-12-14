//! APK reading, SDK parameter extraction and the emulated native key decoder.
//! Port of `client/prepare_apk.py`, `client/decode_tuya_key.py` and the
//! signing-data derivation of `client/tuya_mobile.py::parameters`.
use std::fs;
use std::io;
use std::path::Path;

mod axml;
mod azip;
mod ber;
mod emu;
mod json;
mod pyfmt;
mod pyio;
mod sig;

use axml::{Element, NS_ANDROID};

/// A parsed APK: manifest values and signing certificates (DER).
pub struct Apk {
    /// androguard filled `androidversion`; otherwise reading a version raises `KeyError`.
    analysed: bool,
    package: Option<String>,
    version_name: Option<String>,
    version_code: Option<String>,
    meta_data: Vec<(String, Option<String>)>,
    certificates: Result<Vec<Vec<u8>>, String>,
}

/// Why reading an APK failed. The message is never shown to users.
#[derive(Debug)]
pub struct ApkError(pub String);

impl From<pyio::Fatal> for ApkError {
    fn from(f: pyio::Fatal) -> Self {
        ApkError(f.0)
    }
}

/// androguard `get_attribute_value(tag, attr)` over the matching elements.
fn attribute(tags: &[&Element], attr: &str) -> Option<String> {
    tags.iter().find_map(|t| {
        let value = t
            .get(&format!("{NS_ANDROID}{attr}"))
            .filter(|v| !v.is_empty())
            .or_else(|| t.get(attr));
        value.map(str::to_string)
    })
}

impl Apk {
    /// Open and parse an APK (zip + binary AndroidManifest.xml + signatures).
    pub fn open(path: &Path) -> Result<Apk, ApkError> {
        let raw = fs::read(path).map_err(|e| ApkError(e.to_string()))?;
        let zip = azip::ZipEntry::parse(&raw)?;
        let tree = match zip.read("AndroidManifest.xml")? {
            Some(manifest) => axml::parse(&manifest)?,
            None => None,
        };
        let elements = tree.unwrap_or_default();
        let root_is_manifest = elements.first().is_some_and(|r| r.tag == "manifest");
        let root: Vec<&Element> = elements
            .first()
            .filter(|_| root_is_manifest)
            .into_iter()
            .collect();
        let uses_sdk: Vec<&Element> = elements
            .iter()
            .skip(1)
            .filter(|e| e.tag == "uses-sdk" || e.tag == format!("{NS_ANDROID}uses-sdk"))
            .collect();
        let min_sdk = attribute(&uses_sdk, "minSdkVersion");
        if root_is_manifest {
            // `load_api_specific_resource_module` calls int() on both levels.
            for level in [attribute(&uses_sdk, "targetSdkVersion"), min_sdk.clone()]
                .into_iter()
                .flatten()
            {
                if !level.is_empty() && pyio::py_int(&level).is_none() {
                    return Err(ApkError(format!("invalid literal for int(): {level:?}")));
                }
            }
        }
        let meta_data = elements
            .iter()
            .filter(|e| e.tag == "meta-data")
            .filter_map(|e| {
                let name = e.get(&format!("{NS_ANDROID}name"))?.to_string();
                Some((
                    name,
                    e.get(&format!("{NS_ANDROID}value")).map(str::to_string),
                ))
            })
            .collect();
        let certificates = sig::certificates(&zip, &raw, min_sdk.as_deref()).map_err(|e| e.0);
        Ok(Apk {
            analysed: root_is_manifest,
            package: attribute(&root, "package"),
            version_name: attribute(&root, "versionName"),
            version_code: attribute(&root, "versionCode"),
            meta_data,
            certificates,
        })
    }
    /// `manifest/@package`.
    pub fn package(&self) -> &str {
        self.package.as_deref().unwrap_or_default()
    }
    /// `android:versionName`, if present.
    pub fn version_name(&self) -> Option<&str> {
        self.version_name.as_deref()
    }
    /// `android:versionCode` as a decimal string, if present.
    pub fn version_code(&self) -> Option<&str> {
        self.version_code.as_deref()
    }
    /// All `<meta-data android:name android:value>` pairs, in document order.
    pub fn meta_data(&self) -> &[(String, Option<String>)] {
        &self.meta_data
    }
    /// DER signing certificates (v1, v2 and v3 schemes, de-duplicated), like
    /// androguard's `APK.get_certificates()` + `cert.dump()`. Empty when
    /// androguard would have raised; see [`Apk::certificates_checked`].
    pub fn certificates(&self) -> &[Vec<u8>] {
        self.certificates.as_deref().unwrap_or_default()
    }
    /// Like [`Apk::certificates`], but reports the signature parsing failure
    /// androguard raises from `get_certificates()`.
    pub fn certificates_checked(&self) -> Result<&[Vec<u8>], ApkError> {
        self.certificates
            .as_deref()
            .map_err(|e| ApkError(e.clone()))
    }
    /// Whether androguard's manifest analysis completed (a `<manifest>` root);
    /// otherwise reading a version raises `KeyError` in the original.
    pub fn manifest_analysed(&self) -> bool {
        self.analysed
    }
}

/// Whether the zip at `path` has an entry named exactly `name`.
pub fn has_entry(path: &Path, name: &str) -> Result<bool, ApkError> {
    let file = fs::File::open(path).map_err(|e| ApkError(e.to_string()))?;
    let archive = zip::ZipArchive::new(file).map_err(|e| ApkError(e.to_string()))?;
    Ok(archive.index_for_name(name).is_some())
}

/// Failures of [`prepare`], one per `parser.error(...)` in `prepare_apk.py`.
/// `Display` yields the exact English message of the original.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrepareError {
    /// "Expected a versioned com.lute.momcozy package."
    NotMomcozy,
    /// "Base and ARM64 APKs must belong to the same app build."
    BuildMismatch,
    /// "Base and ARM64 APKs must carry matching signing certificates."
    CertificateMismatch,
    /// "SDK manifest values are missing or require resource resolution."
    ManifestValues,
    /// "The ARM64 APK does not contain the required Momcozy native library."
    NativeLibraryMissing,
    /// "One of the selected files is not a valid APK."
    InvalidApk,
    /// "The Tuya key could not be decoded from this app version."
    KeyDecode,
    /// "SDK signing data could not be derived from this app version."
    SigningData,
    /// "Signing configuration already exists. Use a fresh MOMCOZY_DATA_DIR for another APK."
    SigningExists,
    /// Any other failure (I/O and similar); message for logs only.
    Other(String),
}

impl std::fmt::Display for PrepareError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            PrepareError::NotMomcozy => "Expected a versioned com.lute.momcozy package.",
            PrepareError::BuildMismatch => "Base and ARM64 APKs must belong to the same app build.",
            PrepareError::CertificateMismatch => "Base and ARM64 APKs must carry matching signing certificates.",
            PrepareError::ManifestValues => "SDK manifest values are missing or require resource resolution.",
            PrepareError::NativeLibraryMissing => "The ARM64 APK does not contain the required Momcozy native library.",
            PrepareError::InvalidApk => "One of the selected files is not a valid APK.",
            PrepareError::KeyDecode => "The Tuya key could not be decoded from this app version.",
            PrepareError::SigningData => "SDK signing data could not be derived from this app version.",
            PrepareError::SigningExists => {
                "Signing configuration already exists. Use a fresh MOMCOZY_DATA_DIR for another APK."
            }
            PrepareError::Other(message) => message,
        })
    }
}

impl std::error::Error for PrepareError {}

const NATIVE: &str = "lib/arm64-v8a/libthing_security_algorithm.so";
const NAMES: [&str; 2] = ["THING_SMART_APPKEY", "THING_SMART_SECRET"];

fn other(e: impl std::fmt::Display) -> PrepareError {
    PrepareError::Other(e.to_string())
}

/// Files and folders get the owner-only modes `state.py` sets via `umask(0o077)`.
fn private_dir(path: &Path, recursive: bool) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(recursive);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    match builder.create(path) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
        other => other,
    }
}

fn private_file(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    io::Write::write_all(&mut private_file(path)?, bytes)
}

/// `zipfile.ZipFile(path).read(name)` with `prepare_apk.py`'s error mapping.
fn read_native(arm: &Path) -> Result<Vec<u8>, PrepareError> {
    let file = fs::File::open(arm).map_err(|_| PrepareError::InvalidApk)?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| match e {
        zip::result::ZipError::UnsupportedArchive(m) => other(m),
        _ => PrepareError::InvalidApk,
    })?;
    let mut entry = archive.by_name(NATIVE).map_err(|e| match e {
        zip::result::ZipError::FileNotFound => PrepareError::NativeLibraryMissing,
        zip::result::ZipError::UnsupportedArchive(m) => other(m),
        _ => PrepareError::InvalidApk,
    })?;
    let mut native = Vec::new();
    io::Read::read_to_end(&mut entry, &mut native).map_err(|_| PrepareError::InvalidApk)?;
    Ok(native)
}

/// `zipfile.ZipFile(path).read(name)` for the decoder's BMP asset.
fn zip_read(path: &Path, name: &str) -> Result<Vec<u8>, String> {
    let file = fs::File::open(path).map_err(|e| e.to_string())?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
    let mut entry = archive.by_name(name).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    io::Read::read_to_end(&mut entry, &mut out).map_err(|e| e.to_string())?;
    Ok(out)
}

/// `bytes.fromhex(text).decode()`.
fn from_hex_utf8(text: &str) -> Option<String> {
    let digits: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    // bytes.fromhex only allows whitespace between byte pairs.
    let mut pairs = text
        .split(|c: char| c.is_ascii_whitespace())
        .filter(|s| !s.is_empty());
    if pairs.any(|s| !s.len().is_multiple_of(2)) || !digits.len().is_multiple_of(2) {
        return None;
    }
    let bytes = digits
        .chunks(2)
        .map(|p| u8::from_str_radix(std::str::from_utf8(p).ok()?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    String::from_utf8(bytes).ok()
}

/// `decode_tuya_key.py` against the files `prepare` wrote under `data`.
fn decode_keys(data: &Path, appkey: &str) -> Result<Vec<String>, String> {
    let so =
        fs::read(data.join("native/libthing_security_algorithm.so")).map_err(|e| e.to_string())?;
    let bmp = zip_read(&data.join("apk/base.apk"), "assets/t_s.bmp")?;
    let keys = emu::decode(&so, appkey, &bmp)?;
    write_private(
        &data.join("embedded-keys.private.json"),
        json::list(&keys).as_bytes(),
    )
    .map_err(|e| e.to_string())?;
    Ok(keys)
}

/// `tuya_mobile.parameters()` for a fresh data directory.
fn derive_signing(
    data: &Path,
    params: &[(&str, Option<&str>)],
    keys: &[String],
) -> Result<(), PrepareError> {
    let get = |k: &str| params.iter().find(|(n, _)| *n == k).and_then(|(_, v)| *v);
    let embedded = keys
        .first()
        .and_then(|k| from_hex_utf8(k))
        .ok_or(PrepareError::SigningData)?;
    let field = |k: &str| get(k).ok_or(PrepareError::SigningData);
    let signing_key = [
        field("package")?,
        field("certificateHash")?,
        &embedded,
        field("THING_SMART_SECRET")?,
    ]
    .join("_");
    let device_id = uuid::Uuid::new_v4().simple().to_string();
    let result = json::object(&[
        ("appKey", get("THING_SMART_APPKEY")),
        ("signingKey", Some(&signing_key)),
        ("deviceId", Some(&device_id)),
        ("appVersion", get("appVersion")),
        ("appVersionCode", get("appVersionCode")),
    ]);
    write_private(&data.join("signing.private.json"), result.as_bytes())
        .map_err(|_| PrepareError::SigningData)
}

/// `prepare_apk.py base arm` run with `MOMCOZY_DATA_DIR=data`: validates both
/// APKs, writes `apk/base.apk`, `native/libthing_security_algorithm.so`,
/// `apk-parameters.private.json`, decodes `embedded-keys.private.json` with
/// the emulated ARM64 decoder and derives `signing.private.json`.
pub fn prepare(data: &Path, base: &Path, arm: &Path) -> Result<(), PrepareError> {
    private_dir(data, true).map_err(other)?;
    #[cfg(unix)]
    fs::set_permissions(data, std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .map_err(other)?;
    let data = &fs::canonicalize(data).map_err(other)?;

    let apk = Apk::open(base).map_err(|_| PrepareError::InvalidApk)?;
    if !apk.analysed {
        return Err(other("KeyError: 'Name'"));
    }
    let package = apk.package.clone();
    let app_version = apk.version_name.clone();
    let app_version_code = apk.version_code.clone();
    if package.as_deref() != Some("com.lute.momcozy")
        || app_version.as_deref().unwrap_or_default().is_empty()
    {
        return Err(PrepareError::NotMomcozy);
    }
    let certificates = apk.certificates_checked().map_err(|e| other(e.0))?.to_vec();
    let mut metadata: Vec<(&str, Option<&str>)> = Vec::new();
    for (name, value) in apk.meta_data() {
        match metadata.iter_mut().find(|(n, _)| n == name) {
            Some(slot) => slot.1 = value.as_deref(),
            None => metadata.push((name, value.as_deref())),
        }
    }
    let meta = |k: &str| metadata.iter().find(|(n, _)| *n == k).and_then(|(_, v)| *v);
    if !NAMES
        .iter()
        .all(|n| meta(n).is_some_and(|v| !v.is_empty() && !v.starts_with('@')))
    {
        return Err(PrepareError::ManifestValues);
    }
    let (appkey, secret) = (
        meta(NAMES[0]).map(str::to_string),
        meta(NAMES[1]).map(str::to_string),
    );
    drop(metadata);
    drop(apk);

    let arm_apk = Apk::open(arm).map_err(|_| PrepareError::InvalidApk)?;
    // Without a manifest androguard's package is "", which never matches.
    if !arm_apk.analysed || arm_apk.package != package || arm_apk.version_code != app_version_code {
        return Err(PrepareError::BuildMismatch);
    }
    if certificates.is_empty() {
        return Err(PrepareError::CertificateMismatch);
    }
    let arm_certificates = arm_apk.certificates_checked().map_err(|e| other(e.0))?;
    let same = certificates.len() == arm_certificates.len()
        && certificates.iter().all(|c| arm_certificates.contains(c));
    if !same {
        return Err(PrepareError::CertificateMismatch);
    }
    // shortcut: Python takes next(iter(set)), an arbitrary member when several
    // certificates exist; this takes the first in androguard's order.
    let digest = <sha2::Sha256 as sha2::Digest>::digest(&certificates[0]);
    let certificate_hash = digest
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":");
    let params: [(&str, Option<&str>); 6] = [
        (NAMES[0], appkey.as_deref()),
        (NAMES[1], secret.as_deref()),
        ("package", Some("com.lute.momcozy")),
        ("certificateHash", Some(&certificate_hash)),
        ("appVersion", app_version.as_deref()),
        ("appVersionCode", app_version_code.as_deref()),
    ];
    drop(arm_apk);

    private_dir(&data.join("apk"), false).map_err(other)?;
    private_dir(&data.join("native"), false).map_err(other)?;
    let target = data.join("apk/base.apk");
    if fs::canonicalize(base).map_err(other)? != target {
        let mut source = fs::File::open(base).map_err(other)?;
        io::copy(&mut source, &mut private_file(&target).map_err(other)?).map_err(other)?;
    }
    let native = read_native(arm)?;
    write_private(&data.join("native/libthing_security_algorithm.so"), &native).map_err(other)?;
    write_private(
        &data.join("apk-parameters.private.json"),
        json::object(&params).as_bytes(),
    )
    .map_err(other)?;
    let keys = decode_keys(data, appkey.as_deref().unwrap_or_default())
        .map_err(|_| PrepareError::KeyDecode)?;
    if data.join("signing.private.json").exists() {
        return Err(PrepareError::SigningExists);
    }
    derive_signing(data, &params, &keys)
}

/// The helper's `selfTest`: run `mov x0,#42; nop` in the ARM64 emulator,
/// stopping through a code hook, and check that x0 is 42.
pub fn emulator_self_test() -> bool {
    emu::self_test()
}
