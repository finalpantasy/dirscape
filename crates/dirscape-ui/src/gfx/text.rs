//! Text shaping, measuring and a per-frame buffer cache on top of cosmic-text.
//!
//! The controller measures text while laying out the UI, the renderer later draws the same
//! shaped buffers, so both go through one cache.

use crate::scene::{Align, TextItem};
use glyphon::{Attrs, Buffer, Family, FontSystem, Metrics, Shaping, Weight, Wrap};
use std::collections::HashMap;

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct TextKey {
    text: String,
    size_q: u32,
    weight: u16,
    mono: bool,
    max_q: u32,
}

pub struct Shaped {
    pub buffer: Buffer,
    pub width: f32,
    pub height: f32,
    last_used: u64,
}

pub struct TextShaper {
    pub font_system: FontSystem,
    cache: HashMap<TextKey, Shaped>,
    frame: u64,
    sans: Option<String>,
    mono: Option<String>,
}

fn pick_family(fs: &FontSystem, candidates: &[&str]) -> Option<String> {
    for want in candidates {
        let found = fs
            .db()
            .faces()
            .any(|f| f.families.iter().any(|(n, _)| n.eq_ignore_ascii_case(want)));
        if found {
            return Some((*want).to_string());
        }
    }
    None
}

impl TextShaper {
    pub fn new() -> TextShaper {
        let font_system = FontSystem::new();
        let sans = pick_family(
            &font_system,
            &[
                "Segoe UI Variable Text",
                "Segoe UI",
                ".SF NS",
                "SF Pro Text",
                "SF Pro",
                "Helvetica Neue",
                "Inter",
                "Noto Sans",
                "Cantarell",
                "Ubuntu",
                "DejaVu Sans",
                "Liberation Sans",
                "Arial",
            ],
        );
        let mono = pick_family(
            &font_system,
            &[
                "Cascadia Mono",
                "Consolas",
                "SF Mono",
                "Menlo",
                "JetBrains Mono",
                "Noto Sans Mono",
                "DejaVu Sans Mono",
                "Liberation Mono",
                "Courier New",
            ],
        );
        TextShaper { font_system, cache: HashMap::new(), frame: 0, sans, mono }
    }

    pub fn family_names(&self) -> (Option<&str>, Option<&str>) {
        (self.sans.as_deref(), self.mono.as_deref())
    }

    fn make_buffer(&mut self, text: &str, size: f32, weight: u16, mono: bool) -> (Buffer, f32, f32) {
        let metrics = Metrics::new(size, (size * 1.3).round());
        let mut buffer = Buffer::new(&mut self.font_system, metrics);
        buffer.set_wrap(Wrap::None);
        buffer.set_size(None, None);
        let family = if mono {
            self.mono.as_deref().map(Family::Name).unwrap_or(Family::Monospace)
        } else {
            self.sans.as_deref().map(Family::Name).unwrap_or(Family::SansSerif)
        };
        let attrs = Attrs::new().family(family).weight(Weight(weight));
        buffer.set_text(text, &attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut self.font_system, false);
        let mut w: f32 = 0.0;
        let mut h: f32 = 0.0;
        for run in buffer.layout_runs() {
            w = w.max(run.line_w);
            h = h.max(run.line_top + run.line_height);
        }
        (buffer, w, h)
    }

    fn glyph_cut(buffer: &Buffer, allowed: f32) -> usize {
        let mut cut = 0usize;
        for run in buffer.layout_runs() {
            for g in run.glyphs {
                if g.x + g.w <= allowed {
                    cut = g.end;
                } else {
                    return cut;
                }
            }
        }
        cut
    }

    /// Shape (and cache) one text item, applying the ellipsis if it exceeds `max_w`.
    pub fn shape(&mut self, item: &TextItem) -> TextKey {
        let max_q = if item.max_w.is_finite() { (item.max_w * 2.0).max(0.0) as u32 } else { u32::MAX };
        let key = TextKey {
            text: item.text.clone(),
            size_q: (item.size * 4.0) as u32,
            weight: item.weight,
            mono: item.mono,
            max_q,
        };
        if let Some(s) = self.cache.get_mut(&key) {
            s.last_used = self.frame;
            return key;
        }
        let (mut buffer, mut w, mut h) = self.make_buffer(&item.text, item.size, item.weight, item.mono);
        if item.max_w.is_finite() && w > item.max_w + 0.5 {
            let (_, ew, _) = self.make_buffer("\u{2026}", item.size, item.weight, item.mono);
            let allowed = (item.max_w - ew).max(0.0);
            let mut cut = Self::glyph_cut(&buffer, allowed);
            while cut > 0 && !item.text.is_char_boundary(cut) {
                cut -= 1;
            }
            let mut shortened = item.text[..cut].trim_end().to_string();
            shortened.push('\u{2026}');
            let r = self.make_buffer(&shortened, item.size, item.weight, item.mono);
            buffer = r.0;
            w = r.1;
            h = r.2;
        }
        self.cache.insert(key.clone(), Shaped { buffer, width: w, height: h, last_used: self.frame });
        key
    }

    pub fn parts(&mut self) -> (&mut FontSystem, &HashMap<TextKey, Shaped>) {
        (&mut self.font_system, &self.cache)
    }

    pub fn get(&self, key: &TextKey) -> Option<&Shaped> {
        self.cache.get(key)
    }

    /// Width of `text` at the given size, in pixels.
    pub fn measure(&mut self, text: &str, size: f32, weight: u16, mono: bool) -> f32 {
        let item = TextItem::new(text, 0.0, 0.0, size, crate::scene::Rgba::default())
            .weight(weight);
        let item = if mono { item.mono() } else { item };
        let key = self.shape(&item);
        self.cache.get(&key).map(|s| s.width).unwrap_or(0.0)
    }

    /// Left edge of an item given its alignment and shaped width.
    pub fn aligned_x(item: &TextItem, width: f32) -> f32 {
        match item.align {
            Align::Left => item.x,
            Align::Center => item.x - width * 0.5,
            Align::Right => item.x - width,
        }
    }

    pub fn begin_frame(&mut self) {
        self.frame += 1;
    }

    pub fn end_frame(&mut self) {
        if self.cache.len() > 1500 {
            let frame = self.frame;
            self.cache.retain(|_, v| frame.saturating_sub(v.last_used) < 3);
        }
    }
}

impl Default for TextShaper {
    fn default() -> Self {
        Self::new()
    }
}
