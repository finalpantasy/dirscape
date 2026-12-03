//! Formatting helpers: sizes, times, relative paths, and a small column table.

use dirscape_core::util::MICROS_PER_SEC;
use std::path::{Component, Path, PathBuf};

const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];

/// `1536` -> `1.5 KB` (base 1024, matching the query language). `compact` is the agent form
/// (`1.5K`), formatted by `dirscape-agent` so every agent surface agrees.
pub fn size(bytes: u64, compact: bool) -> String {
    if compact {
        return dirscape_agent::format::human_size(bytes);
    }
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    let num = if u == 0 {
        format!("{bytes}")
    } else if v >= 100.0 {
        format!("{v:.0}")
    } else {
        format!("{v:.1}")
    };
    format!("{num} {}", UNITS[u])
}

pub fn signed_size(delta: i128, compact: bool) -> String {
    let mag = delta.unsigned_abs().min(u64::MAX as u128) as u64;
    let s = size(mag, compact);
    if delta < 0 { format!("-{s}") } else { format!("+{s}") }
}

/// Parse `10mb`, `1.5GB`, `1024`, `2 gib`.
pub fn parse_size(s: &str) -> Result<u64, String> {
    let t = s.trim().to_ascii_lowercase();
    let split = t.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let n: f64 = num.parse().map_err(|_| format!("not a size: {s}"))?;
    let mult: f64 = match unit.trim() {
        "" | "b" => 1.0,
        "k" | "kb" | "kib" => 1024.0,
        "m" | "mb" | "mib" => 1024.0 * 1024.0,
        "g" | "gb" | "gib" => 1024.0 * 1024.0 * 1024.0,
        "t" | "tb" | "tib" => 1024.0_f64.powi(4),
        other => return Err(format!("unknown size unit '{other}' in {s}")),
    };
    Ok((n * mult).round() as u64)
}

/// Days since the epoch to civil date (Hinnant).
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    dirscape_svc::log::civil_from_days(days)
}

pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `2026-12-03 14:22` in the local time zone (people read these); `-` for unknown (0).
pub fn time(micros: i64) -> String {
    if micros == 0 {
        return "-".to_string();
    }
    let secs = micros.div_euclid(MICROS_PER_SEC);
    time_at_offset(micros, local_offset_secs(secs))
}

/// `time` with an explicit UTC offset in seconds.
pub fn time_at_offset(micros: i64, offset_secs: i64) -> String {
    let secs = micros.div_euclid(MICROS_PER_SEC) + offset_secs;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}", rem / 3600, rem % 3600 / 60)
}

/// The local zone's UTC offset at `utc_secs` (DST applies per date). 0 when the OS can't say.
#[cfg(unix)]
fn local_offset_secs(utc_secs: i64) -> i64 {
    let t = utc_secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: localtime_r writes only into `tm`; `t` lives for the call.
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return 0;
    }
    tm.tm_gmtoff as i64
}

#[cfg(windows)]
fn local_offset_secs(utc_secs: i64) -> i64 {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    // FILETIME counts 100 ns ticks since 1601-01-01.
    let ticks = (utc_secs + 11_644_473_600).max(0) as u64 * 10_000_000;
    let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let mut utc: SYSTEMTIME = unsafe { std::mem::zeroed() };
    let mut local: SYSTEMTIME = unsafe { std::mem::zeroed() };
    // SAFETY: plain out-parameter calls on stack values; a null zone means the current zone.
    unsafe {
        if FileTimeToSystemTime(&ft, &mut utc) == 0
            || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) == 0
        {
            return 0;
        }
    }
    let secs_of = |s: &SYSTEMTIME| {
        days_from_civil(s.wYear as i64, s.wMonth as u32, s.wDay as u32) * 86_400
            + s.wHour as i64 * 3600
            + s.wMinute as i64 * 60
            + s.wSecond as i64
    };
    secs_of(&local) - secs_of(&utc)
}

#[cfg(not(any(unix, windows)))]
fn local_offset_secs(_utc_secs: i64) -> i64 {
    0
}

/// ISO 8601 UTC with seconds, for agent output and logs.
pub fn time_iso(micros: i64) -> String {
    if micros == 0 {
        return "-".to_string();
    }
    let secs = micros.div_euclid(MICROS_PER_SEC);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// `path` relative to `base` when it is inside it, else unchanged. Compares components with the
/// OS's usual case rules (case-insensitive on Windows and macOS).
pub fn relative_to(path: &str, base: Option<&Path>) -> String {
    let Some(base) = base else { return path.to_string() };
    let p = Path::new(path);
    let fold = |c: Component<'_>| -> String {
        let s = c.as_os_str().to_string_lossy().into_owned();
        if cfg!(any(windows, target_os = "macos")) { s.to_lowercase() } else { s }
    };
    let mut pc = p.components();
    for bc in base.components() {
        match pc.next() {
            Some(c) if fold(c) == fold(bc) => {}
            _ => return path.to_string(),
        }
    }
    let rest: PathBuf = pc.collect();
    if rest.as_os_str().is_empty() { ".".to_string() } else { rest.to_string_lossy().into_owned() }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Right,
}

/// Plain text table: header, rows, columns padded to their widest cell. The last column is
/// never padded (no trailing spaces).
pub fn table(headers: &[&str], aligns: &[Align], rows: &[Vec<String>]) -> String {
    let n = headers.len();
    let mut width: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for r in rows {
        for (i, c) in r.iter().enumerate().take(n) {
            width[i] = width[i].max(c.chars().count());
        }
    }
    let mut out = String::new();
    let line = |cells: Vec<&str>, out: &mut String| {
        for (i, c) in cells.iter().enumerate() {
            let pad = width[i].saturating_sub(c.chars().count());
            let last = i + 1 == n;
            if aligns.get(i) == Some(&Align::Right) {
                out.push_str(&" ".repeat(pad));
                out.push_str(c);
            } else {
                out.push_str(c);
                if !last {
                    out.push_str(&" ".repeat(pad));
                }
            }
            if !last {
                out.push_str("  ");
            }
        }
        out.push('\n');
    };
    line(headers.to_vec(), &mut out);
    for r in rows {
        line(r.iter().map(String::as_str).collect(), &mut out);
    }
    out
}

/// Escape a field for TSV-like agent output (tabs and newlines would break the columns).
pub fn tsv(s: &str) -> String {
    if s.contains(['\t', '\n', '\r']) {
        s.replace('\t', " ").replace(['\n', '\r'], " ")
    } else {
        s.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(size(0, false), "0 B");
        assert_eq!(size(1536, false), "1.5 KB");
        assert_eq!(size(1536, true), "1.5K");
        assert_eq!(size(1024 * 1024, true), "1M");
        assert_eq!(size(10 * 1024 * 1024 * 1024, false), "10.0 GB");
        assert_eq!(size(500 * 1024 * 1024, true), "500M");
        assert_eq!(signed_size(-2048, true), "-2K");
        assert_eq!(parse_size("10mb").unwrap(), 10 * 1024 * 1024);
        assert_eq!(parse_size("1.5GB").unwrap(), 1_610_612_736);
        assert_eq!(parse_size("1024").unwrap(), 1024);
        assert!(parse_size("1xb").is_err());
    }

    #[test]
    fn times() {
        assert_eq!(time(0), "-");
        assert_eq!(time_at_offset(1_577_836_800 * 1_000_000, 0), "2020-01-01 00:00");
        assert_eq!(time_at_offset(1_577_836_800 * 1_000_000, -5 * 3600), "2019-12-31 19:00");
        // Whatever the zone, the local offset is a whole number of minutes within a day.
        let off = local_offset_secs(1_577_836_800);
        assert!(off % 60 == 0 && off.abs() < 86_400, "{off}");
        assert_eq!(time_iso(1_577_836_861 * 1_000_000), "2020-01-01T00:01:01Z");
        assert_eq!(days_from_civil(2020, 1, 1), 18_262);
        assert_eq!(civil_from_days(18_262), (2020, 1, 1));
    }

    #[test]
    fn relative() {
        let (base, inner, outer) = if cfg!(windows) {
            (r"C:\work", r"C:\work\a\b.txt", r"D:\x")
        } else {
            ("/work", "/work/a/b.txt", "/x")
        };
        let rel = relative_to(inner, Some(Path::new(base)));
        assert_eq!(rel, if cfg!(windows) { r"a\b.txt" } else { "a/b.txt" });
        assert_eq!(relative_to(outer, Some(Path::new(base))), outer);
        assert_eq!(relative_to(base, Some(Path::new(base))), ".");
        assert_eq!(relative_to(inner, None), inner);
    }

    #[test]
    fn tables_align_without_trailing_space() {
        let t = table(
            &["name", "size"],
            &[Align::Left, Align::Right],
            &[vec!["a".into(), "10".into()], vec!["longer".into(), "5".into()]],
        );
        assert_eq!(t, "name    size\na         10\nlonger     5\n");
        let t2 = table(&["x", "y"], &[Align::Right, Align::Left], &[vec!["1".into(), "z".into()]]);
        assert!(t2.lines().all(|l| !l.ends_with(' ')));
    }
}
