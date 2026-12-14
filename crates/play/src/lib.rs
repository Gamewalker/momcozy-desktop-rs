//! Google Play acquisition of the Momcozy APKs, without an Android device.
//! Port of `client/play_download.py` and the parts of goopdl 1.2.1 it uses.
use momcozy_common::SetupError;
use std::path::{Path, PathBuf};

/// The request fields `setup_wizard.acquire_play` forwards.
#[derive(Debug, Clone)]
pub struct PlayRequest {
    /// Only "browser" is supported.
    pub play_auth: String,
    /// 0 means the current Play version.
    pub play_version_code: i64,
}

/// Download and validate base and ARM64 APKs into `stage`; returns their paths
/// (both equal the base path when the base APK carries the native library).
pub fn acquire(_request: &PlayRequest, _stage: &Path) -> Result<(PathBuf, PathBuf), SetupError> {
    todo!("play agent")
}
