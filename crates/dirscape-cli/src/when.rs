//! Point-in-time arguments: `7d`, `12h`, `2w`, `3mo`, `1y`, `2025-01-31`, `2025-01-31T10:00`,
//! `today`, `yesterday`, `now`. All calendar dates are UTC.

use crate::fmt::days_from_civil;
use dirscape_core::util::{MICROS_PER_SEC, now_micros};
use dirscape_proto::TimePoint;

pub fn parse_when(s: &str) -> Result<TimePoint, String> {
    parse_when_at(s, now_micros())
}

pub fn parse_when_at(s: &str, now: i64) -> Result<TimePoint, String> {
    let t = s.trim().to_ascii_lowercase();
    match t.as_str() {
        "now" => return Ok(TimePoint::Now),
        "today" => return Ok(TimePoint::At { micros: midnight(now) }),
        "yesterday" => return Ok(TimePoint::At { micros: midnight(now) - 86_400 * MICROS_PER_SEC }),
        _ => {}
    }
    if let Some(secs) = parse_duration_secs(&t) {
        return Ok(TimePoint::Ago { seconds: secs });
    }
    if let Some(micros) = parse_date(&t) {
        return Ok(TimePoint::At { micros });
    }
    Err(format!(
        "cannot read '{s}' as a time: use 7d, 12h, 2w, 3mo, 1y, 2025-01-31, 2025-01-31T10:00, today or yesterday"
    ))
}

fn midnight(now: i64) -> i64 {
    now.div_euclid(86_400 * MICROS_PER_SEC) * 86_400 * MICROS_PER_SEC
}

/// `90s`, `15m`, `12h`, `7d`, `2w`, `3mo`, `1y`.
pub fn parse_duration_secs(t: &str) -> Option<u64> {
    let split = t.find(|c: char| !c.is_ascii_digit())?;
    if split == 0 {
        return None;
    }
    let n: u64 = t[..split].parse().ok()?;
    let mult: u64 = match &t[split..] {
        "s" | "sec" | "secs" => 1,
        "m" | "min" | "mins" => 60,
        "h" | "hr" | "hrs" => 3600,
        "d" | "day" | "days" => 86_400,
        "w" | "wk" | "wks" => 7 * 86_400,
        "mo" | "month" | "months" => 30 * 86_400,
        "y" | "yr" | "yrs" => 365 * 86_400,
        _ => return None,
    };
    n.checked_mul(mult)
}

fn parse_date(t: &str) -> Option<i64> {
    let (date, time) = match t.split_once(['t', ' ']) {
        Some((d, tm)) => (d, Some(tm.trim_end_matches('z'))),
        None => (t, None),
    };
    let mut p = date.split('-');
    let y: i64 = p.next()?.parse().ok()?;
    let m: u32 = p.next()?.parse().ok()?;
    let d: u32 = p.next()?.parse().ok()?;
    if p.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let mut secs = days_from_civil(y, m, d) * 86_400;
    if let Some(tm) = time {
        let mut q = tm.split(':');
        let h: i64 = q.next()?.parse().ok()?;
        let mi: i64 = q.next().map(|x| x.parse().ok()).unwrap_or(Some(0))?;
        let s: i64 = q.next().map(|x| x.parse().ok()).unwrap_or(Some(0))?;
        if h > 23 || mi > 59 || s > 59 {
            return None;
        }
        secs += h * 3600 + mi * 60 + s;
    }
    Some(secs * MICROS_PER_SEC)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_and_absolute() {
        assert_eq!(parse_when_at("7d", 0).unwrap(), TimePoint::Ago { seconds: 604_800 });
        assert_eq!(parse_when_at("2w", 0).unwrap(), TimePoint::Ago { seconds: 1_209_600 });
        assert_eq!(parse_when_at("3mo", 0).unwrap(), TimePoint::Ago { seconds: 7_776_000 });
        assert_eq!(parse_when_at("now", 0).unwrap(), TimePoint::Now);
        assert_eq!(
            parse_when_at("2020-01-01", 0).unwrap(),
            TimePoint::At { micros: 1_577_836_800 * MICROS_PER_SEC }
        );
        assert_eq!(
            parse_when_at("2020-01-01T10:30", 0).unwrap(),
            TimePoint::At { micros: (1_577_836_800 + 37_800) * MICROS_PER_SEC }
        );
        let now = (1_577_836_800 + 5000) * MICROS_PER_SEC;
        assert_eq!(
            parse_when_at("today", now).unwrap(),
            TimePoint::At { micros: 1_577_836_800 * MICROS_PER_SEC }
        );
        assert!(parse_when_at("soon", 0).is_err());
        assert!(parse_when_at("2020-13-01", 0).is_err());
        assert!(parse_when_at("5", 0).is_err());
    }
}
