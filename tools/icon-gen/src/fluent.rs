//! The Dirscape mark in the Windows 11 (Fluent) icon style: a blue folder whose frosted front
//! panel is a capital D. Through the D's counter you see the treemap tiles inside the folder,
//! and the frosted panel lets them show through faintly, the way Fluent icons overlap layers.

use std::fmt::Write as _;

/// Detail level: `full` for 64 px and up, otherwise the simplified small-size drawing.
pub fn mark(full: bool, id: &str) -> String {
    // Back panel with the folder tab (1024 grid).
    let back = "M 176 232 L 392 232 Q 420 232 440 252 L 476 288 L 848 288 \
                Q 912 288 912 352 L 912 808 Q 912 872 848 872 L 176 872 \
                Q 112 872 112 808 L 112 296 Q 112 232 176 232 Z";

    // Outer D (front panel) and its counter.
    let (top, bot, left, stem_r) = (372.0, 904.0, 112.0, 60.0);
    let r = (bot - top) / 2.0;
    let bx = 912.0 - r; // start of the bowl
    let outer = format!(
        "M {l2} {top} L {bx} {top} A {r} {r} 0 0 1 {bx} {bot} L {l2} {bot} Q {left} {bot} {left} {b2} \
         L {left} {t2} Q {left} {top} {l2} {top} Z",
        l2 = left + stem_r,
        b2 = bot - stem_r,
        t2 = top + stem_r,
    );
    let (th_stem, th) = if full { (150.0, 118.0) } else { (190.0, 150.0) };
    let (ct, cb, cl) = (top + th, bot - th, left + th_stem);
    let cr = (cb - ct) / 2.0;
    let cbx = bx; // keep the bowl concentric
    let crr = r - th; // counter bowl radius
    let counter = format!(
        "M {cl2} {ct} L {cbx} {ct} A {crr} {crr} 0 0 1 {cbx} {cb} L {cl2} {cb} Q {cl} {cb} {cl} {cb2} \
         L {cl} {ct2} Q {cl} {ct} {cl2} {ct} Z",
        cl2 = cl + 28.0,
        cb2 = cb - 28.0,
        ct2 = ct + 28.0,
    );
    let _ = cr;
    let rec_end = ct + 70.0;

    // Treemap tiles inside the folder: they rise above the front panel and fill the counter.
    let tiles: &[(f64, f64, f64, f64, &str, &str)] = if full {
        &[
            (196.0, 318.0, 300.0, 520.0, "#ffc83d", "#f7a21b"),
            (512.0, 330.0, 300.0, 250.0, "#ff8a3d", "#e8590c"),
            (512.0, 596.0, 160.0, 230.0, "#4fd1e8", "#1ba3c6"),
            (688.0, 596.0, 128.0, 230.0, "#b18cf0", "#7a52cc"),
        ]
    } else {
        &[
            (196.0, 318.0, 300.0, 520.0, "#ffc83d", "#f7a21b"),
            (512.0, 330.0, 300.0, 500.0, "#ff8a3d", "#e8590c"),
        ]
    };
    let mut defs = String::new();
    let mut tiles_svg = String::new();
    for (i, (x, y, w, h, c0, c1)) in tiles.iter().enumerate() {
        let _ = write!(
            defs,
            r#"<linearGradient id="{id}-t{i}" x1="0" y1="0" x2="0.4" y2="1"><stop offset="0" stop-color="{c0}"/><stop offset="1" stop-color="{c1}"/></linearGradient>"#
        );
        let _ = write!(
            tiles_svg,
            r#"<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="34" fill="url(#{id}-t{i})"/>"#
        );
    }

    format!(
        r##"<defs>
  <linearGradient id="{id}-back" x1="0" y1="0" x2="0" y2="1">
    <stop offset="0" stop-color="#3d9bf0"/><stop offset="1" stop-color="#0f5fc0"/>
  </linearGradient>
  <linearGradient id="{id}-front" x1="0" y1="0" x2="0.6" y2="1">
    <stop offset="0" stop-color="#ffffff"/><stop offset="1" stop-color="#cfe3fa"/>
  </linearGradient>
  <linearGradient id="{id}-edge" x1="0" y1="0" x2="0" y2="1">
    <stop offset="0" stop-color="#ffffff" stop-opacity="0.9"/><stop offset="1" stop-color="#ffffff" stop-opacity="0"/>
  </linearGradient>
  <clipPath id="{id}-hole"><path d="{counter}"/></clipPath>
  <linearGradient id="{id}-recess" x1="0" x2="0" gradientUnits="userSpaceOnUse" y1="{ct}" y2="{rec_end}"><stop offset="0" stop-color="#062a5c" stop-opacity="0.38"/><stop offset="1" stop-color="#062a5c" stop-opacity="0"/></linearGradient>
  <clipPath id="{id}-inside"><path d="{back}"/></clipPath>
  <filter id="{id}-lift" x="-10%" y="-10%" width="120%" height="130%">
    <feDropShadow dx="0" dy="14" stdDeviation="18" flood-color="#06214d" flood-opacity="0.35"/>
  </filter>
  {defs}
</defs>
<path d="{back}" fill="url(#{id}-back)"/>
<g clip-path="url(#{id}-inside)">{tiles_svg}</g>
<g filter="url(#{id}-lift)">
  <path d="{outer} {counter}" fill-rule="evenodd" fill="url(#{id}-front)" fill-opacity="0.93"/>
</g>
<g clip-path="url(#{id}-hole)"><rect x="0" y="0" width="1024" height="1024" fill="url(#{id}-recess)"/></g>
<path d="{outer} {counter}" fill-rule="evenodd" fill="none" stroke="url(#{id}-edge)" stroke-width="6"/>"##
    )
}
