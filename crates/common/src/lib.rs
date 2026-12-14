//! Types shared by the setup helper crates.
use std::fmt;

/// Public error code and message of the private setup helper JSON protocol
/// (port of `client/setup_errors.py`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupError {
    pub code: String,
    pub message: String,
}

impl SetupError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for SetupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SetupError {}
