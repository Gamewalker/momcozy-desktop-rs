//! APK reading, SDK parameter extraction and the emulated native key decoder.
//! Port of `client/prepare_apk.py`, `client/decode_tuya_key.py` and the
//! signing-data derivation of `client/tuya_mobile.py::parameters`.
use std::path::Path;

/// A parsed APK: manifest values and signing certificates (DER).
pub struct Apk {}

/// Why reading an APK failed. The message is never shown to users.
#[derive(Debug)]
pub struct ApkError(pub String);

impl Apk {
    /// Open and parse an APK (zip + binary AndroidManifest.xml + signatures).
    pub fn open(_path: &Path) -> Result<Apk, ApkError> {
        todo!("apk agent")
    }
    /// `manifest/@package`.
    pub fn package(&self) -> &str {
        todo!("apk agent")
    }
    /// `android:versionName`, if present.
    pub fn version_name(&self) -> Option<&str> {
        todo!("apk agent")
    }
    /// `android:versionCode` as a decimal string, if present.
    pub fn version_code(&self) -> Option<&str> {
        todo!("apk agent")
    }
    /// All `<meta-data android:name android:value>` pairs, in document order.
    pub fn meta_data(&self) -> &[(String, Option<String>)] {
        todo!("apk agent")
    }
    /// DER signing certificates (v1, v2 and v3 schemes, de-duplicated), like
    /// androguard's `APK.get_certificates()` + `cert.dump()`.
    pub fn certificates(&self) -> &[Vec<u8>] {
        todo!("apk agent")
    }
}

/// Whether the zip at `path` has an entry named exactly `name`.
pub fn has_entry(_path: &Path, _name: &str) -> Result<bool, ApkError> {
    todo!("apk agent")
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
    fn fmt(&self, _f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        todo!("apk agent")
    }
}

impl std::error::Error for PrepareError {}

/// `prepare_apk.py base arm` run with `MOMCOZY_DATA_DIR=data`: validates both
/// APKs, writes `apk/base.apk`, `native/libthing_security_algorithm.so`,
/// `apk-parameters.private.json`, decodes `embedded-keys.private.json` with
/// the emulated ARM64 decoder and derives `signing.private.json`.
pub fn prepare(_data: &Path, _base: &Path, _arm: &Path) -> Result<(), PrepareError> {
    todo!("apk agent")
}

/// The helper's `selfTest`: run `mov x0,#42; nop` in the ARM64 emulator,
/// stopping through a code hook, and check that x0 is 42.
pub fn emulator_self_test() -> bool {
    todo!("apk agent")
}
