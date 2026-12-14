//! Port of pkg/core/log.go: zerolog ConsoleWriter-style lines on stdout,
//! `15:04:05.000 INF message error="..."`, colored only on a terminal.
use std::fmt::Display;
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Level {
    Trace = 0,
    Debug = 1,
    Info = 2,
    Warn = 3,
    Error = 4,
}

static MIN_LEVEL: AtomicU8 = AtomicU8::new(Level::Info as u8);

/// main.go: `core.InitLogger()` followed by `Level(zerolog.InfoLevel)`.
pub(crate) fn init() {
    MIN_LEVEL.store(Level::Info as u8, Ordering::Relaxed);
}

fn needs_quote(s: &str) -> bool {
    s.is_empty()
        || s.chars()
            .any(|c| c <= ' ' || c == '\\' || c == '"' || c == '=' || c > '~')
}

pub(crate) fn write(level: Level, msg: &str, err: Option<&dyn Display>) {
    if (level as u8) < MIN_LEVEL.load(Ordering::Relaxed) {
        return;
    }
    let mut out = std::io::stdout().lock();
    let color = out.is_terminal();
    let (name, code) = match level {
        Level::Trace => ("TRC", "35"),
        Level::Debug => ("DBG", "33"),
        Level::Info => ("INF", "32"),
        Level::Warn => ("WRN", "31"),
        Level::Error => ("ERR", "1;31"),
    };
    let time = chrono::Local::now().format("%H:%M:%S%.3f");
    let mut line = if color {
        format!("\x1b[90m{time}\x1b[0m \x1b[{code}m{name}\x1b[0m {msg}")
    } else {
        format!("{time} {name} {msg}")
    };
    if let Some(err) = err {
        let text = err.to_string();
        let value = if needs_quote(&text) {
            format!("{text:?}")
        } else {
            text
        };
        if color {
            line.push_str(&format!(" \x1b[31merror=\x1b[0m\x1b[31m{value}\x1b[0m"));
        } else {
            line.push_str(&format!(" error={value}"));
        }
    }
    line.push('\n');
    let _ = out.write_all(line.as_bytes());
}

/// `trace!("fmt", args)` or `trace!(err = e; "fmt", args)`, likewise for the
/// other levels, mirroring `Logger.Level().Err(err).Msgf(...)`.
macro_rules! log_at {
    ($lvl:expr, err = $e:expr; $($arg:tt)*) => {
        $crate::log::write($lvl, &format!($($arg)*), Some(&$e))
    };
    ($lvl:expr, $($arg:tt)*) => {
        $crate::log::write($lvl, &format!($($arg)*), None)
    };
}
macro_rules! trace { ($($t:tt)*) => { log_at!($crate::log::Level::Trace, $($t)*) }; }
macro_rules! debug { ($($t:tt)*) => { log_at!($crate::log::Level::Debug, $($t)*) }; }
macro_rules! info { ($($t:tt)*) => { log_at!($crate::log::Level::Info, $($t)*) }; }
macro_rules! warn { ($($t:tt)*) => { log_at!($crate::log::Level::Warn, $($t)*) }; }
macro_rules! error { ($($t:tt)*) => { log_at!($crate::log::Level::Error, $($t)*) }; }
