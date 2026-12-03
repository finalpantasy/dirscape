//! Tiny process-wide logger: lines go to a file (size-rotated), to stderr, both, or nowhere.
//! The library default is "nowhere" so embedding the engine (CLI fallback) stays quiet.

use dirscape_core::util::now_micros;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Error,
    Warn,
    Info,
    Debug,
}

impl Level {
    fn tag(self) -> &'static str {
        match self {
            Level::Error => "ERROR",
            Level::Warn => "WARN ",
            Level::Info => "INFO ",
            Level::Debug => "DEBUG",
        }
    }
}

struct Sink {
    level: Level,
    stderr: bool,
    file: Option<(PathBuf, File, u64)>,
}

static SINK: OnceLock<Mutex<Sink>> = OnceLock::new();

const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

/// Configure logging once. Later calls are ignored.
pub fn init(level: Level, stderr: bool, file: Option<&Path>) {
    let file = file.and_then(|p| {
        if let Some(dir) = p.parent() {
            let _ = dirscape_core::private::create_dir_all(dir);
        }
        let len = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        dirscape_core::private::options().create(true).append(true).open(p).ok().map(|f| (p.to_path_buf(), f, len))
    });
    let _ = SINK.set(Mutex::new(Sink { level, stderr, file }));
}

fn civil(micros: i64) -> String {
    let secs = micros.div_euclid(1_000_000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// Days since 1970-01-01 to (year, month, day), proleptic Gregorian (Hinnant's algorithm).
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub fn log(level: Level, msg: &str) {
    let Some(sink) = SINK.get() else { return };
    let mut s = match sink.lock() {
        Ok(s) => s,
        Err(p) => p.into_inner(),
    };
    if level > s.level {
        return;
    }
    let line = format!("{} {} {}\n", civil(now_micros()), level.tag(), msg);
    if s.stderr {
        let _ = std::io::stderr().write_all(line.as_bytes());
    }
    if let Some((path, file, len)) = s.file.as_mut() {
        if *len > MAX_LOG_BYTES {
            let mut old = path.as_os_str().to_owned();
            old.push(".old");
            let _ = std::fs::rename(&*path, PathBuf::from(old));
            if let Ok(f) = dirscape_core::private::options().create(true).append(true).open(&*path) {
                *file = f;
                *len = 0;
            }
        }
        if file.write_all(line.as_bytes()).is_ok() {
            *len += line.len() as u64;
        }
    }
}

#[macro_export]
macro_rules! log_error { ($($t:tt)*) => { $crate::log::log($crate::log::Level::Error, &format!($($t)*)) } }
#[macro_export]
macro_rules! log_warn { ($($t:tt)*) => { $crate::log::log($crate::log::Level::Warn, &format!($($t)*)) } }
#[macro_export]
macro_rules! log_info { ($($t:tt)*) => { $crate::log::log($crate::log::Level::Info, &format!($($t)*)) } }
#[macro_export]
macro_rules! log_debug { ($($t:tt)*) => { $crate::log::log($crate::log::Level::Debug, &format!($($t)*)) } }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
        assert_eq!(civil(1_577_836_800 * 1_000_000), "2020-01-01T00:00:00Z");
    }
}
