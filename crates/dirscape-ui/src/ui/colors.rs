//! Colour modes for the treemap and sunburst: by type, by age, by changed-since.

use crate::model::{ANode, Kind};
use crate::scene::Rgba;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorMode {
    Type,
    Age,
    Changed,
}

/// "Changed since" cut-offs the chip cycles through, in days.
pub const SINCE_DAYS: [i64; 4] = [1, 7, 30, 365];

pub fn since_label(days: i64) -> String {
    match days {
        1 => "24 h".into(),
        365 => "1 y".into(),
        d => format!("{d} d"),
    }
}

const AGE_STOPS: [(f64, u32); 6] = [
    (0.0, 0xff6b4a),     // today
    (7.0, 0xffb347),     // this week
    (30.0, 0x7fd36b),    // this month
    (180.0, 0x35b8c9),   // half a year
    (730.0, 0x5b7fe0),   // two years
    (2500.0, 0x6a4fa8),  // older
];

fn age_color(modified: i64, now: i64) -> Rgba {
    if modified <= 0 {
        return Rgba::hex(0x59606f);
    }
    let days = ((now - modified).max(0) as f64) / 86_400_000_000.0;
    for w in AGE_STOPS.windows(2) {
        let (d0, c0) = w[0];
        let (d1, c1) = w[1];
        if days <= d1 {
            let t = ((days - d0) / (d1 - d0)).clamp(0.0, 1.0) as f32;
            return Rgba::hex(c0).mix(Rgba::hex(c1), t);
        }
    }
    Rgba::hex(AGE_STOPS[AGE_STOPS.len() - 1].1)
}

/// Base colour of one node (before cushion shading).
pub fn node_color(n: &ANode, mode: ColorMode, now: i64, since_days: i64, accent: Rgba) -> Rgba {
    if n.other {
        return Rgba::hex(Kind::Smaller.color());
    }
    match mode {
        ColorMode::Type => Rgba::hex(n.kind.color()),
        ColorMode::Age => age_color(n.modified, now),
        ColorMode::Changed => {
            let cutoff = now - since_days * 86_400_000_000;
            if n.modified >= cutoff && n.modified > 0 {
                // Fresher is brighter and closer to the accent.
                let f = 1.0 - ((now - n.modified).max(0) as f32 / (since_days as f32 * 86_400_000_000.0)).clamp(0.0, 1.0);
                Rgba::hex(0xffb347).mix(accent.mix(Rgba::hex(0xff6b4a), 0.5), f * 0.7)
            } else {
                Rgba::hex(0x4a5163)
            }
        }
    }
}

/// Legend entries for the current mode: (label, colour).
pub fn legend(mode: ColorMode, since_days: i64) -> Vec<(String, Rgba)> {
    match mode {
        ColorMode::Type => [Kind::Image, Kind::Video, Kind::Audio, Kind::Archive, Kind::Document, Kind::Code, Kind::Executable, Kind::Data, Kind::Other]
            .iter()
            .map(|k| (k.label().to_string(), Rgba::hex(k.color())))
            .collect(),
        ColorMode::Age => vec![
            ("Today".into(), Rgba::hex(AGE_STOPS[0].1)),
            ("This week".into(), Rgba::hex(AGE_STOPS[1].1)),
            ("This month".into(), Rgba::hex(AGE_STOPS[2].1)),
            ("6 months".into(), Rgba::hex(AGE_STOPS[3].1)),
            ("2 years".into(), Rgba::hex(AGE_STOPS[4].1)),
            ("Older".into(), Rgba::hex(AGE_STOPS[5].1)),
        ],
        ColorMode::Changed => vec![
            (format!("Changed in the last {}", since_label(since_days)), Rgba::hex(0xffb347)),
            ("Unchanged".into(), Rgba::hex(0x4a5163)),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn age_ramp_is_monotone_ends() {
        let now = 1_800_000_000_000_000i64;
        let fresh = age_color(now - 1000, now);
        let old = age_color(now - 4000 * 86_400_000_000, now);
        assert_eq!(fresh.to_u8()[..3], Rgba::hex(0xff6b4a).to_u8()[..3]);
        assert_eq!(old.to_u8()[..3], Rgba::hex(0x6a4fa8).to_u8()[..3]);
        assert_eq!(age_color(0, now).to_u8()[..3], Rgba::hex(0x59606f).to_u8()[..3]);
    }
}
