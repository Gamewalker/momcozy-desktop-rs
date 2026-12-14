//! A string error like Go's `error`: wrapped with context via `errorf!`.
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Error(String);

impl Error {
    pub(crate) fn new(msg: impl Into<String>) -> Self {
        Error(msg.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

macro_rules! errorf {
    ($($arg:tt)*) => { $crate::error::Error::new(format!($($arg)*)) };
}

macro_rules! from_error {
    ($($t:ty),*) => {$(
        impl From<$t> for Error {
            fn from(e: $t) -> Self { Error(e.to_string()) }
        }
    )*};
}

from_error!(
    std::io::Error,
    serde_json::Error,
    reqwest::Error,
    webrtc::Error,
    webrtc::util::Error,
    rumqttc::ClientError,
    rumqttc::ConnectionError
);

pub(crate) type Result<T> = std::result::Result<T, Error>;
