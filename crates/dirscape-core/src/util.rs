//! Small shared helpers: cancellation, time conversion, path folding.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Cooperative cancellation. Cheap to clone; all clones share one flag.
#[derive(Clone, Debug, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
    /// `Err(Error::Cancelled)` when cancelled; use with `?` inside loops.
    pub fn check(&self) -> crate::Result<()> {
        if self.is_cancelled() { Err(crate::Error::Cancelled) } else { Ok(()) }
    }
}

/// All timestamps in Dirscape are `i64` microseconds since the Unix epoch (UTC).
/// `0` means "unknown". Pre-1970 times are negative.
pub type Micros = i64;

pub const MICROS_PER_SEC: i64 = 1_000_000;

/// Windows FILETIME (100 ns ticks since 1601-01-01) to [`Micros`]. `0` stays `0`.
pub fn filetime_to_micros(filetime: u64) -> Micros {
    if filetime == 0 {
        return 0;
    }
    // 11_644_473_600 seconds between 1601-01-01 and 1970-01-01.
    (filetime / 10) as i64 - 11_644_473_600 * MICROS_PER_SEC
}

/// Inverse of [`filetime_to_micros`] (clamped at 0).
pub fn micros_to_filetime(micros: Micros) -> u64 {
    if micros == 0 {
        return 0;
    }
    ((micros + 11_644_473_600 * MICROS_PER_SEC).max(0) as u64) * 10
}

/// Unix `(seconds, nanoseconds)` to [`Micros`]. A true epoch time of exactly 0 maps to 0 and
/// reads as "unknown"; that is accepted.
pub fn unix_to_micros(secs: i64, nanos: u32) -> Micros {
    secs.saturating_mul(MICROS_PER_SEC).saturating_add((nanos / 1000) as i64)
}

/// `std::time::SystemTime` to [`Micros`].
pub fn system_time_to_micros(t: std::time::SystemTime) -> Micros {
    match t.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_micros() as i64,
        Err(e) => -(e.duration().as_micros() as i64),
    }
}

/// Current time as [`Micros`].
pub fn now_micros() -> Micros {
    system_time_to_micros(std::time::SystemTime::now())
}

/// Case folding used for case-insensitive name comparison and for the search name blob.
/// Simple Unicode lowercase; both sides of a comparison MUST use this function.
pub fn fold_name(s: &str) -> String {
    s.to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filetime_round_trip() {
        // 2020-01-01T00:00:00Z
        let micros = 1_577_836_800 * MICROS_PER_SEC;
        assert_eq!(filetime_to_micros(micros_to_filetime(micros)), micros);
        assert_eq!(filetime_to_micros(0), 0);
        assert_eq!(filetime_to_micros(132_223_104_000_000_000), micros);
    }

    #[test]
    fn cancel_token_shared() {
        let a = CancelToken::new();
        let b = a.clone();
        assert!(!b.is_cancelled());
        a.cancel();
        assert!(b.is_cancelled());
        assert!(b.check().is_err());
    }
}
