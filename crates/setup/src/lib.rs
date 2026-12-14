//! The private JSON stdin/stdout setup helper. Port of `client/setup_wizard.py`
//! and the scripts it runs (login, device discovery, bridge configuration).
//! Every former subprocess is an in-process function that gets the stage path
//! instead of `MOMCOZY_DATA_DIR=<stage>`.
use momcozy_apk::{ApkError, PrepareError};
use momcozy_common::SetupError;
use momcozy_play::PlayRequest;
use serde_json::{Map, Value, json};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

pub mod app_cache;
pub mod cloud;
mod util;
mod wizard;

pub use cloud::HttpRequest;
pub use wizard::{handle, prepare_error};

/// A failed step: a public [`SetupError`], or any other failure that the
/// helper reports only with its generic message (Python's `except Exception`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Setup(SetupError),
    Internal,
}

impl From<SetupError> for Error {
    fn from(error: SetupError) -> Self {
        Error::Setup(error)
    }
}

impl From<std::io::Error> for Error {
    fn from(_: std::io::Error) -> Self {
        Error::Internal
    }
}

impl From<serde_json::Error> for Error {
    fn from(_: serde_json::Error) -> Self {
        Error::Internal
    }
}

/// The JSON request object.
pub type Request = Map<String, Value>;

pub type AcquireFn<'a> = dyn Fn(&PlayRequest, &Path) -> Result<(PathBuf, PathBuf), SetupError> + 'a;
pub type AdbFn<'a> = dyn Fn(&Request, &[&OsStr]) -> Result<String, Error> + 'a;
pub type ScriptFn<'a> = dyn Fn(&str, &Path, &[OsString]) -> Result<(), Error> + 'a;

/// Everything with side effects outside the data directories. [`Hooks::real`]
/// wires the real implementations; tests replace single fields.
pub struct Hooks<'a> {
    /// `prepare_apk.py`.
    pub prepare: &'a dyn Fn(&Path, &Path, &Path) -> Result<(), PrepareError>,
    /// `play_download.py` (formerly a child process).
    pub acquire: &'a AcquireFn<'a>,
    /// The ARM64 emulator check of `selfTest`.
    pub self_test: &'a dyn Fn() -> bool,
    /// Whether a zip has an entry (used to find the ARM64 split APK).
    pub has_entry: &'a dyn Fn(&Path, &str) -> Result<bool, ApkError>,
    /// Run adb with these arguments and return its stdout.
    pub adb: &'a AdbFn<'a>,
    /// One HTTPS request; returns the body of a 2xx response.
    pub http: &'a dyn Fn(&HttpRequest) -> Result<Vec<u8>, Error>,
    /// Fill with OS randomness (`os.urandom`).
    pub random: &'a dyn Fn(&mut [u8]) -> Result<(), Error>,
    /// `int(time.time())`.
    pub now: &'a dyn Fn() -> u64,
    /// Replaces `run_script` entirely (tests patch it like the Python tests).
    pub script: Option<&'a ScriptFn<'a>>,
}

impl Hooks<'static> {
    pub fn real() -> Self {
        Hooks {
            prepare: &momcozy_apk::prepare,
            // Linking momcozy_play here is what the old googlePlayRuntime check verified.
            acquire: &momcozy_play::acquire,
            self_test: &momcozy_apk::emulator_self_test,
            has_entry: &momcozy_apk::has_entry,
            adb: &wizard::run_adb,
            http: &cloud::http,
            random: &util::os_random,
            now: &util::unix_time,
            script: None,
        }
    }
}

/// Handle one helper request (the JSON object read from stdin) and return the
/// JSON response object, exactly like `setup_wizard.main()` prints it.
pub fn handle_json(request: serde_json::Value) -> serde_json::Value {
    handle_json_with(request, &Hooks::real())
}

/// [`handle_json`] with injected side effects.
pub fn handle_json_with(request: Value, hooks: &Hooks) -> Value {
    // Python caught every exception here; a panic in a sibling crate is one too.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match &request {
        Value::Object(request) => handle(request, hooks),
        _ => Err(Error::Internal),
    }));
    match result {
        Ok(Ok(value)) => value,
        Ok(Err(Error::Setup(error))) => {
            json!({"ok": false, "error": error.code, "message": error.message})
        }
        _ => json!({"ok": false, "error": "setup_failed",
                     "message": "Setup could not complete. Check the supplied files and USB connection."}),
    }
}

/// Python's `json.dumps(value)`: `", "`/`": "` separators, ASCII only.
pub fn dumps(value: &Value) -> String {
    util::dumps(value, false)
}
