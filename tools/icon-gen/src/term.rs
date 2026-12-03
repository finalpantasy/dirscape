//! Terminal cards for the README: real captured command output drawn in a Windows Terminal style
//! window (dark acrylic, Cascadia Mono), so screenshots of the CLI stay crisp and searchable as
//! text in the repo next to them.
//!
//! Input lines: `$ cmd` is a command, `# text` a dim note, `! text` a dim table header,
//! anything else plain output. Tabs expand to 8-column stops.

use std::fmt::Write as _;

const FONT: f64 = 15.0;
const CHAR_W: f64 = FONT * 0.6; // Cascadia Mono / Consolas advance
const LINE_H: f64 = FONT * 1.55;
const PAD_X: f64 = 26.0;
const PAD_TOP: f64 = 62.0;
const PAD_BOTTOM: f64 = 26.0;
const MARGIN: f64 = 36.0;

fn expand_tabs(s: &str) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        if ch == '\t' {
            let n = 8 - out.chars().count() % 8;
            out.push_str(&" ".repeat(n));
        } else {
            out.push(ch);
        }
    }
    out
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Returns (svg, width, height) in CSS pixels; render it at 2x for the PNG.
pub fn card(title: &str, text: &str) -> (String, f64, f64) {
    let lines: Vec<String> = text.lines().map(expand_tabs).collect();
    let cols = lines.iter().map(|l| l.chars().count()).max().unwrap_or(40).max(60) as f64;
    let win_w = PAD_X * 2.0 + cols * CHAR_W;
    let win_h = PAD_TOP + lines.len() as f64 * LINE_H + PAD_BOTTOM;
    let (w, h) = (win_w + MARGIN * 2.0, win_h + MARGIN * 2.0);

    let mut body = String::new();
    for (i, line) in lines.iter().enumerate() {
        let y = MARGIN + PAD_TOP + i as f64 * LINE_H + FONT;
        let x = MARGIN + PAD_X;
        let t = |cls: &str, s: &str| format!(r#"<tspan class="{cls}">{}</tspan>"#, esc(s));
        let spans = if let Some(cmd) = line.strip_prefix("$ ") {
            let (prog, rest) = cmd.split_once(' ').unwrap_or((cmd, ""));
            format!("{}{}{}", t("p", "❯ "), t("c", prog), t("a", &format!(" {rest}")))
        } else if let Some(note) = line.strip_prefix("# ") {
            t("n", &format!("# {note}"))
        } else if let Some(head) = line.strip_prefix("! ") {
            t("h", head)
        } else {
            t("o", line)
        };
        let _ = write!(body, r#"<text x="{x:.1}" y="{y:.1}" xml:space="preserve">{spans}</text>"#);
    }

    let (wx, wy) = (MARGIN, MARGIN);
    let svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {w:.0} {h:.0}" width="{w:.0}" height="{h:.0}">
<defs>
  <linearGradient id="bg" x1="0" y1="0" x2="1" y2="1">
    <stop offset="0" stop-color="#1d3f8f"/><stop offset="0.55" stop-color="#3a2f7d"/><stop offset="1" stop-color="#7a3d78"/>
  </linearGradient>
  <linearGradient id="win" x1="0" y1="0" x2="0" y2="1">
    <stop offset="0" stop-color="#1e2230" stop-opacity="0.96"/><stop offset="1" stop-color="#141721" stop-opacity="0.97"/>
  </linearGradient>
  <filter id="sh" x="-10%" y="-10%" width="120%" height="130%">
    <feDropShadow dx="0" dy="12" stdDeviation="16" flood-color="#05070f" flood-opacity="0.55"/>
  </filter>
  <style>
    text {{ font-family: 'Cascadia Mono', 'Cascadia Code', Consolas, 'DejaVu Sans Mono', monospace; font-size: {FONT}px; }}
    .p {{ fill: #4fb3ff; }} .c {{ fill: #ffffff; font-weight: 600; }} .a {{ fill: #e6e9ef; }}
    .o {{ fill: #c9ced8; }} .h {{ fill: #7d8799; }} .n {{ fill: #6fbf73; }}
    .title {{ font-family: 'Segoe UI', 'Inter', sans-serif; font-size: 13px; fill: #c9ced8; }}
  </style>
</defs>
<rect width="{w:.0}" height="{h:.0}" fill="url(#bg)"/>
<g filter="url(#sh)"><rect x="{wx}" y="{wy}" width="{win_w:.1}" height="{win_h:.1}" rx="12" fill="url(#win)"/></g>
<rect x="{wx}" y="{wy}" width="{win_w:.1}" height="{win_h:.1}" rx="12" fill="none" stroke="#ffffff" stroke-opacity="0.12"/>
<path d="M {wx} {tb} H {wr:.1}" stroke="#ffffff" stroke-opacity="0.07"/>
<rect x="{tabx}" y="{taby}" width="{tabw:.1}" height="30" rx="7" fill="#ffffff" fill-opacity="0.07"/>
<text class="title" x="{tx}" y="{ty}">{title}</text>
{body}
</svg>
"##,
        tb = wy + 44.0,
        wr = wx + win_w,
        tabx = wx + 10.0,
        taby = wy + 8.0,
        tabw = (title.chars().count() as f64 * 7.2 + 28.0).max(120.0),
        tx = wx + 24.0,
        ty = wy + 28.0,
        title = esc(title),
    );
    (svg, w, h)
}
