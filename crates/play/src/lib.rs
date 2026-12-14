//! Google Play acquisition of the Momcozy APKs, without an Android device.
//! Port of `client/play_download.py` and the parts of goopdl 1.2.1 it uses
//! (MIT, see NOTICE). Direct Google authentication only: never a token
//! dispenser, token cache or printed account token.
use momcozy_common::SetupError;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

mod browser;
mod download;
mod google;
mod http;
mod proto;
#[cfg(test)]
mod tests;

use download::{Cookie, FileSpec};
use google::{Auth, Delivery, Details};

const PACKAGE: &str = "com.lute.momcozy";
const NATIVE: &str = "lib/arm64-v8a/libthing_security_algorithm.so";

/// The request fields `setup_wizard.acquire_play` forwards.
#[derive(Debug, Clone)]
pub struct PlayRequest {
    /// Only "browser" is supported.
    pub play_auth: String,
    /// 0 means the current Play version.
    pub play_version_code: i64,
}

/// The helper `selfTest` check `get_priority_profiles("arm64")` is non-empty.
pub fn device_profiles_available() -> bool {
    google::priority_profile().is_some()
}

/// Which exception the original raised. Only `Setup` carries user-facing
/// text; the others are mapped exactly where `play_download.py` maps them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Fail {
    Setup(SetupError),
    BrowserOAuth,
    AasToken,
    DirectAuth,
    AuthExpired,
    RateLimited,
    AppNotAvailable,
    /// `VersionUnavailableError` and its subclass `AppNotSupportedError`.
    VersionUnavailable,
    /// Any other exception (`PlayAPIError`, network, decoding, I/O, ...).
    Other,
}

/// The manifest values `play_download` reads through androguard.
pub(crate) struct Manifest {
    package: String,
    version_name: Option<String>,
    version_code: Option<String>,
}

/// Everything `acquire` reaches outside its own logic; a seam for tests.
pub(crate) trait Backend {
    fn capture_oauth_credentials(&mut self) -> Result<(String, String), Fail>;
    fn fetch_aas_token(&mut self, email: &str, oauth: &str) -> Result<String, Fail>;
    fn direct_auth(&mut self, email: &str, aas_token: &str) -> Result<Auth, Fail>;
    fn get_details(&mut self, auth: &Auth) -> Result<Details, Fail>;
    fn purchase(&mut self, version_code: u32, auth: &Auth) -> Result<String, Fail>;
    fn get_delivery(
        &mut self,
        version_code: u32,
        auth: &Auth,
        token: &str,
    ) -> Result<Delivery, Fail>;
    fn download_file(
        &mut self,
        item: &FileSpec,
        destination: &Path,
        cookies: &[Cookie],
    ) -> Result<(), Fail>;
    fn manifest(&mut self, apk: &Path) -> Result<Manifest, Fail>;
    fn has_entry(&mut self, apk: &Path, name: &str) -> Result<bool, Fail>;
}

struct Live(http::Httpx);

impl Backend for Live {
    fn capture_oauth_credentials(&mut self) -> Result<(String, String), Fail> {
        browser::capture_oauth_credentials(Duration::from_secs(240))
    }
    fn fetch_aas_token(&mut self, email: &str, oauth: &str) -> Result<String, Fail> {
        google::fetch_aas_token(&self.0, email, oauth)
    }
    fn direct_auth(&mut self, email: &str, aas_token: &str) -> Result<Auth, Fail> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Fail::Other)?;
        google::direct_auth(&self.0, email, aas_token, now.as_secs())
    }
    fn get_details(&mut self, auth: &Auth) -> Result<Details, Fail> {
        google::get_details(&self.0, PACKAGE, auth)
    }
    fn purchase(&mut self, version_code: u32, auth: &Auth) -> Result<String, Fail> {
        google::purchase(&self.0, PACKAGE, version_code, auth)
    }
    fn get_delivery(
        &mut self,
        version_code: u32,
        auth: &Auth,
        token: &str,
    ) -> Result<Delivery, Fail> {
        google::get_delivery(&self.0, PACKAGE, version_code, auth, token)
    }
    fn download_file(
        &mut self,
        item: &FileSpec,
        destination: &Path,
        cookies: &[Cookie],
    ) -> Result<(), Fail> {
        download::download_file(item, destination, cookies)
    }
    fn manifest(&mut self, apk: &Path) -> Result<Manifest, Fail> {
        let apk = momcozy_apk::Apk::open(apk).map_err(|_| Fail::Other)?;
        Ok(Manifest {
            package: apk.package().to_owned(),
            version_name: apk.version_name().map(str::to_owned),
            version_code: apk.version_code().map(str::to_owned),
        })
    }
    fn has_entry(&mut self, apk: &Path, name: &str) -> Result<bool, Fail> {
        momcozy_apk::has_entry(apk, name).map_err(|_| Fail::Other)
    }
}

fn setup(code: &str, message: &str) -> Fail {
    Fail::Setup(SetupError::new(code, message))
}

const REJECTED: &str = "Google rejected the sign-in or the session expired. Sign in again.";

/// `play_download.authenticate`.
pub(crate) fn authenticate(backend: &mut dyn Backend, request: &PlayRequest) -> Result<Auth, Fail> {
    if request.play_auth != "browser" {
        return Err(setup(
            "invalid_request",
            "Unknown Google Play authentication method.",
        ));
    }
    let (email, oauth) = backend.capture_oauth_credentials().map_err(|fail| match fail {
        Fail::BrowserOAuth => setup(
            "play_browser",
            "Google sign-in did not finish. Install or restart the isolated browser and try again.",
        ),
        other => other,
    })?;
    let token = backend
        .fetch_aas_token(&email, &oauth)
        .map_err(|fail| match fail {
            Fail::AasToken => setup("play_auth", REJECTED),
            other => other,
        })?;
    // The browser has been stopped by capture_oauth_credentials here.
    backend
        .direct_auth(&email, &token)
        .map_err(|fail| match fail {
            Fail::DirectAuth => setup("play_auth", REJECTED),
            other => other,
        })
}

/// Download and validate base and ARM64 APKs into `stage`; returns their paths
/// (both equal the base path when the base APK carries the native library).
pub fn acquire(request: &PlayRequest, stage: &Path) -> Result<(PathBuf, PathBuf), SetupError> {
    let mut backend = Live(http::Httpx::new().map_err(|_| unexpected())?);
    acquire_with(&mut backend, request, stage)
}

/// What `play_download.main` reports for exceptions `acquire` lets escape.
fn unexpected() -> SetupError {
    SetupError::new("play_download", "Google Play setup failed unexpectedly.")
}

pub(crate) fn acquire_with(
    backend: &mut dyn Backend,
    request: &PlayRequest,
    stage: &Path,
) -> Result<(PathBuf, PathBuf), SetupError> {
    let auth = authenticate(backend, request).map_err(|fail| match fail {
        Fail::Setup(error) => error,
        _ => unexpected(),
    })?;
    fetch(backend, request, stage, &auth).map_err(|fail| {
        let (code, message) = match fail {
            Fail::Setup(error) => return error,
            Fail::AuthExpired => ("play_auth", REJECTED),
            Fail::RateLimited => (
                "play_rate_limit",
                "Google Play is rate limiting this request. Try again later.",
            ),
            Fail::AppNotAvailable => (
                "play_unavailable",
                "Momcozy is unavailable for this Google account/device region.",
            ),
            Fail::VersionUnavailable => (
                "play_version",
                "Google Play does not deliver the requested build for this account/device.",
            ),
            _ => (
                "play_download",
                "Google Play download failed. Check connectivity and account availability.",
            ),
        };
        SetupError::new(code, message)
    })
}

/// The `try` body of `play_download.acquire`.
fn fetch(
    backend: &mut dyn Backend,
    request: &PlayRequest,
    stage: &Path,
    auth: &Auth,
) -> Result<(PathBuf, PathBuf), Fail> {
    let details = backend.get_details(auth)?;
    if details.package != PACKAGE {
        return Err(setup(
            "play_version",
            "Google Play returned a different package.",
        ));
    }
    let requested = if request.play_version_code != 0 {
        i128::from(request.play_version_code)
    } else {
        i128::try_from(details.version_code).unwrap_or(i128::MAX)
    };
    let requested = u32::try_from(requested)
        .ok()
        .filter(|v| (1..1 << 31).contains(v))
        .ok_or_else(|| {
            setup(
                "play_version",
                "Google Play did not return a usable version code.",
            )
        })?;
    let delivery_token = backend.purchase(requested, auth)?;
    let delivery = backend.get_delivery(requested, auth, &delivery_token)?;
    // The APK manifest is authoritative. Unofficial delivery protobuf
    // metadata can report a different value for its version field.
    let base = stage.join("play-base.apk");
    backend.download_file(&delivery.base, &base, &delivery.cookies)?;
    let parsed = backend.manifest(&base)?;
    if parsed.package != PACKAGE
        || parsed.version_name.as_deref().unwrap_or("").is_empty()
        || parsed.version_code.as_deref() != Some(requested.to_string().as_str())
    {
        return Err(setup(
            "play_version",
            "The APK manifest does not match the requested Momcozy version.",
        ));
    }
    if backend.has_entry(&base, NATIVE)? {
        return Ok((base.clone(), base));
    }
    let candidates: Vec<&FileSpec> = delivery
        .splits
        .iter()
        .filter(|(name, _)| name.to_lowercase().contains("arm64"))
        .map(|(_, spec)| spec)
        .collect();
    let [split] = candidates[..] else {
        return Err(setup(
            "apk_unsupported",
            "Google Play did not return a unique ARM64 split.",
        ));
    };
    let arm = stage.join("play-arm64.apk");
    // Google's delivery authorization applies to every file in this
    // delivery; some split URLs reject requests without the cookie.
    backend.download_file(split, &arm, &delivery.cookies)?;
    let parsed = backend.manifest(&arm)?;
    if parsed.package != PACKAGE
        || parsed.version_code.as_deref() != Some(requested.to_string().as_str())
    {
        return Err(setup(
            "play_version",
            "The ARM64 split does not match the base APK.",
        ));
    }
    if !backend.has_entry(&arm, NATIVE)? {
        return Err(setup(
            "apk_unsupported",
            "The ARM64 split lacks the required library.",
        ));
    }
    Ok((base, arm))
}
