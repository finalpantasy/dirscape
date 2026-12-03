//! Dirscape icon generator.
//!
//! The mark (see `fluent.rs`) is a blue folder whose frosted front panel is a capital D, drawn in
//! the Windows 11 Fluent icon style. Treemap tiles show through the D, the way Dirscape draws a
//! disk. Sizes of 48 px and below use a simpler drawing with two tiles and a thicker D.
//!
//! Usage: `cargo run --release -- <out-dir>` writes
//!   icon/dirscape.svg, icon/dirscape-small.svg, icon/png/dirscape-<n>.png, icon/dirscape.ico,
//!   social-preview.png (1280x640, GitHub's size) and banner.svg.
//! `cargo run --release -- --preview <png>` writes a review sheet: light, dark and small sizes.

mod fluent;
mod term;

use resvg::{tiny_skia, usvg};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

const S: f64 = 1024.0;

#[derive(Clone, Copy, Debug)]
struct Rect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

/// Golden-ratio treemap spiral: cut a 1/phi^2 slice off one side, turn, repeat.
fn spiral(mut r: Rect, n: usize, order: [u8; 4]) -> Vec<Rect> {
    let f = 0.381_966; // 1/phi^2
    let mut out = Vec::new();
    for i in 0..n {
        match order[i % 4] {
            0 => {
                let cw = r.w * f;
                out.push(Rect { w: cw, ..r });
                r.x += cw;
                r.w -= cw;
            }
            1 => {
                let ch = r.h * f;
                out.push(Rect { h: ch, ..r });
                r.y += ch;
                r.h -= ch;
            }
            2 => {
                let cw = r.w * f;
                out.push(Rect { x: r.x + r.w - cw, w: cw, ..r });
                r.w -= cw;
            }
            _ => {
                let ch = r.h * f;
                out.push(Rect { y: r.y + r.h - ch, h: ch, ..r });
                r.h -= ch;
            }
        }
    }
    out.push(r);
    out
}

/// Slice-and-dice a cell into weighted children along its long side.
fn inset(r: Rect, g: f64) -> Rect {
    Rect { x: r.x + g, y: r.y + g, w: (r.w - 2.0 * g).max(0.0), h: (r.h - 2.0 * g).max(0.0) }
}


fn icon_svg(full: bool) -> String {
    format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {S} {S}" width="{S}" height="{S}">
<title>Dirscape</title>
{}
</svg>
"#,
        fluent::mark(full, "m")
    )
}

fn banner_svg() -> String {
    // 1280x640: GitHub's social preview size. Icon on the left, name and promise on the right.
    let (w, h) = (1280.0, 640.0);
    // Faint treemap texture across the background, same spiral, much larger.
    let mut bg = String::new();
    for (i, c) in spiral(Rect { x: -40.0, y: -40.0, w: w + 80.0, h: h + 80.0 }, 11, [2, 3, 0, 1]).iter().enumerate() {
        let c2 = inset(*c, 3.0);
        let _ = write!(
            bg,
            r##"<rect x="{:.1}" y="{:.1}" width="{:.1}" height="{:.1}" rx="10" fill="#5aa2ff" fill-opacity="{:.3}"/>"##,
            c2.x,
            c2.y,
            c2.w,
            c2.h,
            0.018 + 0.006 * i as f64
        );
    }
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {w} {h}" width="{w}" height="{h}">
<defs>
  <linearGradient id="bgg" x1="0" y1="0" x2="1" y2="1">
    <stop offset="0" stop-color="#0b1330"/><stop offset="1" stop-color="#050916"/>
  </linearGradient>
  <radialGradient id="glow" cx="0.28" cy="0.5" r="0.5">
    <stop offset="0" stop-color="#3d8bff" stop-opacity="0.35"/><stop offset="1" stop-color="#3d8bff" stop-opacity="0"/>
  </radialGradient>
</defs>
<rect width="{w}" height="{h}" fill="url(#bgg)"/>
{bg}
<rect width="{w}" height="{h}" fill="url(#glow)"/>
<g transform="translate(70 100) scale(0.43)">{mark}</g>
<g font-family="Segoe UI, Inter, Helvetica, Arial, sans-serif" fill="#f4f6fa">
  <text x="560" y="270" font-size="112" font-weight="700" letter-spacing="-2">Dirscape</text>
  <text x="564" y="340" font-size="34" fill="#b9c0cd">See where your disk space went.</text>
  <text x="564" y="386" font-size="34" fill="#b9c0cd">Find any file in milliseconds.</text>
  <text x="564" y="470" font-size="24" fill="#7fb6ff" letter-spacing="1">WINDOWS  ·  MACOS  ·  LINUX  ·  CLI  ·  MCP</text>
</g>
</svg>
"##,
        mark = fluent::mark(true, "b")
    )
}

fn render(svg: &str, w: u32, h: u32) -> tiny_skia::Pixmap {
    let mut opt = usvg::Options::default();
    opt.fontdb_mut().load_system_fonts();
    let tree = usvg::Tree::from_str(svg, &opt).expect("valid svg");
    let mut pm = tiny_skia::Pixmap::new(w, h).expect("pixmap");
    let sx = w as f32 / tree.size().width();
    let sy = h as f32 / tree.size().height();
    resvg::render(&tree, tiny_skia::Transform::from_scale(sx, sy), &mut pm.as_mut());
    pm
}

fn write(path: &Path, bytes: &[u8]) {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p).expect("mkdir");
    }
    std::fs::write(path, bytes).expect("write");
    println!("wrote {}", path.display());
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--term") {
        // --term <title> <in.txt> <out.png>
        let text = std::fs::read_to_string(&args[3]).expect("read card text");
        let (svg, w, h) = term::card(&args[2], &text);
        let png = render(&svg, (w * 2.0) as u32, (h * 2.0) as u32).encode_png().expect("png");
        write(Path::new(&args[4]), &png);
        return;
    }
    if std::env::args().nth(1).as_deref() == Some("--preview") {
        preview(Path::new(&std::env::args().nth(2).expect("out png")));
        return;
    }
    let out = PathBuf::from(std::env::args().nth(1).unwrap_or_else(|| "assets".into()));
    let full = icon_svg(true);
    let small = icon_svg(false);
    write(&out.join("icon/dirscape.svg"), full.as_bytes());
    write(&out.join("icon/dirscape-small.svg"), small.as_bytes());

    let mut ico = ico::IconDir::new(ico::ResourceType::Icon);
    for size in [16u32, 24, 32, 48, 64, 128, 256, 512, 1024] {
        let src = if size <= 48 { &small } else { &full };
        let png = render(src, size, size).encode_png().expect("png");
        write(&out.join(format!("icon/png/dirscape-{size}.png")), &png);
        if size <= 256 {
            let img = ico::IconImage::read_png(png.as_slice()).expect("ico image");
            ico.add_entry(ico::IconDirEntry::encode(&img).expect("ico entry"));
        }
    }
    let mut buf = Vec::new();
    ico.write(&mut buf).expect("ico");
    write(&out.join("icon/dirscape.ico"), &buf);

    let banner = banner_svg();
    write(&out.join("banner.svg"), banner.as_bytes());
    write(&out.join("social-preview.png"), &render(&banner, 1280, 640).encode_png().expect("png"));
}

/// `--preview <png>`: the mark large on light and dark, plus 64/32/24/16 px renders blown up
/// 4x with nearest-neighbour (and at true size below) so the small sizes can be judged.
fn preview(out: &Path) {
    let svg = |full: bool| {
        format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1024 1024" width="1024" height="1024">{}</svg>"#,
            fluent::mark(full, "p")
        )
    };
    let (w, h) = (1600u32, 900u32);
    let id = tiny_skia::Transform::identity();
    let plain = tiny_skia::PixmapPaint::default();
    let mut sheet = tiny_skia::Pixmap::new(w, h).unwrap();
    sheet.fill(tiny_skia::Color::from_rgba8(243, 243, 243, 255));
    let mut dark = tiny_skia::Pixmap::new(w / 2, h).unwrap();
    dark.fill(tiny_skia::Color::from_rgba8(32, 32, 32, 255));
    sheet.draw_pixmap((w / 2) as i32, 0, dark.as_ref(), &plain, id, None);
    let big = render(&svg(true), 420, 420);
    for x in [40, 840] {
        sheet.draw_pixmap(x, 30, big.as_ref(), &plain, id, None);
    }
    let mut x0 = 40.0f32;
    for (size, full) in [(64u32, true), (32, false), (24, false), (16, false)] {
        let px = render(&svg(full), size, size);
        let near = tiny_skia::PixmapPaint { quality: tiny_skia::FilterQuality::Nearest, ..Default::default() };
        let k = 4.0f32;
        for off in [0.0f32, 800.0] {
            sheet.draw_pixmap(0, 0, px.as_ref(), &near, tiny_skia::Transform::from_row(k, 0.0, 0.0, k, x0 + off, 480.0), None);
            sheet.draw_pixmap((x0 + off) as i32, 800, px.as_ref(), &plain, id, None);
        }
        x0 += size as f32 * k + 24.0;
    }
    write(out, &sheet.encode_png().unwrap());
}
