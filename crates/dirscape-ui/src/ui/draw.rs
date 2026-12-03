//! Scene building for the main window: toolbar, treemap / sunburst canvas, tooltip, status line.

use super::colors::{self, ColorMode};
use super::*;
use crate::gfx::text::TextShaper;
use crate::layout::{self, TreemapParams};
use crate::model::{ANode, Kind, NO_NODE, human_count, human_percent, human_size};
use crate::scene::*;

/// Which draw list a primitive goes to.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum L {
    /// Inside the scene texture (blurred behind glass).
    Scene,
    Panels,
    Top,
}

/// Painting helper: everything is in physical pixels.
pub(crate) struct P<'a> {
    pub scene: &'a mut Scene,
    pub shaper: &'a mut TextShaper,
    pub th: Theme,
    pub s: f32,
    pub mouse: (f32, f32),
    pub hits: Vec<Hit>,
    pub t: f32,
}

pub(crate) fn text_top(cy: f32, size: f32) -> f32 {
    cy - (size * 1.3).round() * 0.5
}

pub(crate) fn ease_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

impl<'a> P<'a> {
    pub fn hovered(&self, r: Rect) -> bool {
        r.contains(self.mouse.0, self.mouse.1)
    }

    pub fn shape(&mut self, l: L, sh: Shape) {
        match l {
            L::Scene => self.scene.scene_shapes.push(sh),
            L::Panels => self.scene.layers[0].shapes.push(sh),
            L::Top => self.scene.layers[1].shapes.push(sh),
        }
    }

    pub fn push_text(&mut self, l: L, t: TextItem) {
        match l {
            L::Scene => self.scene.scene_texts.push(t),
            L::Panels => self.scene.layers[0].texts.push(t),
            L::Top => self.scene.layers[1].texts.push(t),
        }
    }

    /// Text vertically centred on `cy`; returns its width. `size` in physical px.
    #[allow(clippy::too_many_arguments)]
    pub fn text_full(
        &mut self,
        l: L,
        text: &str,
        x: f32,
        cy: f32,
        size: f32,
        color: Rgba,
        weight: u16,
        max_w: f32,
        align: Align,
        clip: Option<Rect>,
    ) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        let mut item = TextItem::new(text, x, text_top(cy, size), size, color).weight(weight).align(align);
        if max_w.is_finite() {
            item = item.max_w(max_w.max(1.0));
        }
        if let Some(c) = clip {
            item = item.clip(c);
        }
        let w = self.shaper.measure(text, size, weight, false).min(max_w);
        self.push_text(l, item);
        w
    }

    pub fn text(&mut self, l: L, text: &str, x: f32, cy: f32, size: f32, color: Rgba, weight: u16) -> f32 {
        self.text_full(l, text, x, cy, size, color, weight, f32::INFINITY, Align::Left, None)
    }

    pub fn mono_full(&mut self, l: L, text: &str, x: f32, cy: f32, size: f32, color: Rgba, max_w: f32, align: Align, clip: Option<Rect>) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        let mut item = TextItem::new(text, x, text_top(cy, size), size, color).mono().align(align);
        if max_w.is_finite() {
            item = item.max_w(max_w.max(1.0));
        }
        if let Some(c) = clip {
            item = item.clip(c);
        }
        let w = self.shaper.measure(text, size, 400, true).min(max_w);
        self.push_text(l, item);
        w
    }

    pub fn measure(&mut self, text: &str, size: f32, weight: u16) -> f32 {
        self.shaper.measure(text, size, weight, false)
    }

    /// Frosted panel with a soft shadow.
    pub fn glass(&mut self, l: L, r: Rect, radius: f32, dense: bool) {
        let s = self.s;
        self.shape(l, Shape::shadow(r, radius, self.th.shadow, 18.0 * s));
        let tint = if dense { self.th.glass_tint_dense } else { self.th.glass_tint };
        self.shape(l, Shape::glass(r, radius, tint, self.th.glass_sheen, self.th.glass_border, 1.0));
    }

    /// Segmented control; returns the total width. Draws at (x, cy).
    pub fn segmented(&mut self, x: f32, cy: f32, items: &[(&str, Action, bool)]) -> f32 {
        let s = self.s;
        let h = 28.0 * s;
        let pad = 11.0 * s;
        let widths: Vec<f32> = items.iter().map(|(t, _, _)| self.measure(t, 12.5 * s, 600) + pad * 2.0).collect();
        let total: f32 = widths.iter().sum::<f32>() + 6.0 * s;
        let bg = Rect::new(x, cy - h * 0.5, total, h);
        self.shape(L::Panels, Shape::solid(bg, 8.0 * s, self.th.chip).border(self.th.hairline, 1.0));
        let mut cx = x + 3.0 * s;
        for ((label, action, active), w) in items.iter().zip(widths) {
            let r = Rect::new(cx, cy - h * 0.5 + 3.0 * s, w, h - 6.0 * s);
            let hov = self.hovered(r);
            if *active {
                self.shape(L::Panels, Shape::solid(r, 6.0 * s, self.th.accent));
            } else if hov {
                self.shape(L::Panels, Shape::solid(r, 6.0 * s, self.th.chip_hover));
            }
            let col = if *active { self.th.on_accent() } else { self.th.text };
            self.text_full(L::Panels, label, r.x + w * 0.5, cy, 12.5 * s, col, 600, f32::INFINITY, Align::Center, None);
            self.hits.push(Hit { rect: r, action: action.clone() });
            cx += w;
        }
        total
    }

    /// Small icon button with a glyph; returns the rect.
    pub fn icon_button(&mut self, x: f32, cy: f32, glyph: &str, enabled: bool, action: Action) -> Rect {
        let s = self.s;
        let r = Rect::new(x, cy - 15.0 * s, 30.0 * s, 30.0 * s);
        let hov = enabled && self.hovered(r);
        if hov {
            self.shape(L::Panels, Shape::solid(r, 8.0 * s, self.th.chip_hover));
        }
        let col = if enabled { self.th.text } else { self.th.text_faint.mul_a(0.6) };
        self.text_full(L::Panels, glyph, r.x + r.w * 0.5, cy, 16.0 * s, col, 500, f32::INFINITY, Align::Center, None);
        if enabled {
            self.hits.push(Hit { rect: r, action });
        }
        r
    }
}

/// Shorten a path from the left so its tail fits `max_w`.
pub(crate) fn fit_path_tail(p: &mut P, path: &str, size: f32, weight: u16, max_w: f32) -> String {
    if p.measure(path, size, weight) <= max_w {
        return path.to_string();
    }
    let parts: Vec<&str> = path.split(['/', '\\']).filter(|x| !x.is_empty()).collect();
    let sep = if path.contains('\\') { "\\" } else { "/" };
    for skip in 1..parts.len() {
        let cand = format!("\u{2026}{sep}{}", parts[skip..].join(sep));
        if p.measure(&cand, size, weight) <= max_w {
            return cand;
        }
    }
    parts.last().map(|s| s.to_string()).unwrap_or_default()
}

fn lerp4(a: [f32; 4], b: [f32; 4], t: f32) -> [f32; 4] {
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t, a[3] + (b[3] - a[3]) * t]
}

fn luminance(c: [f32; 3]) -> f32 {
    0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]
}

pub const LEFT_INSET: f32 = if cfg!(target_os = "macos") { 74.0 } else { 0.0 };
pub const HEADER_H: f32 = 48.0;
pub const SIDE_W: f32 = 316.0;
pub const MARGIN: f32 = 12.0;
pub const GAP: f32 = 10.0;
pub const STATUS_H: f32 = 26.0;

impl Ui {
    /// Node under a canvas point (treemap leaf or sunburst arc).
    pub fn canvas_node_at(&self, x: f32, y: f32) -> Option<u32> {
        match self.view {
            ViewMode::Treemap => self.layout.as_ref().and_then(|l| layout::hit_leaf(l, x, y)),
            ViewMode::Sunburst => self.sun.as_ref().and_then(|l| layout::hit_arc(l, x, y)),
        }
    }

    fn node_base_color(&self, n: &ANode) -> Rgba {
        let to = colors::node_color(n, self.color_mode, self.now_micros, self.since_days(), self.theme.accent);
        let dt = self.t - self.color_anim_start;
        if dt < 0.3 {
            let from = colors::node_color(n, self.color_anim_from, self.now_micros, self.since_days(), self.theme.accent);
            from.mix(to, ease_out(dt / 0.3))
        } else {
            to
        }
    }

    /// Build the whole frame for the main window.
    pub fn build_main(&mut self, shaper: &mut TextShaper, w: u32, h: u32, scale: f32, backdrop: Backdrop) -> Scene {
        self.size = (w as f32, h as f32);
        self.scale = scale;
        let mut scene = Scene::new(w, h, scale, self.theme.dark);
        scene.time = self.t;
        scene.backdrop = backdrop;
        let th = self.theme;
        let s = scale;
        let (wf, hf) = (w as f32, h as f32);

        // Frame geometry.
        let hdr = Rect::new(MARGIN * s, 8.0 * s, wf - 2.0 * MARGIN * s, HEADER_H * s);
        let body_y = hdr.bottom() + GAP * s;
        let body_h = hf - body_y - STATUS_H * s - 4.0 * s;
        let side = Rect::new(wf - (MARGIN + SIDE_W) * s, body_y, SIDE_W * s, body_h);
        let canvas = Rect::new(MARGIN * s, body_y, side.x - GAP * s - MARGIN * s, body_h);
        self.canvas_rect = canvas;
        self.side_rect = side;

        let mut hits = std::mem::take(&mut self.hits);
        hits.clear();
        let mouse = if self.mouse_inside { self.mouse } else { (-1.0, -1.0) };
        let mut p = P { scene: &mut scene, shaper, th, s, mouse, hits, t: self.t };

        if self.mode == Mode::Disks {
            // The disk panel replaces the canvas and the side list; none of their hit areas live.
            let none = Rect::new(0.0, 0.0, 0.0, 0.0);
            self.canvas_rect = none;
            self.side_rect = none;
            self.preview_rect = none;
            self.hover = None;
            self.hover_row = None;
            self.hover_result = None;
            let body = Rect::new(MARGIN * s, body_y, wf - 2.0 * MARGIN * s, body_h);
            self.draw_header(&mut p, hdr);
            self.draw_disks(&mut p, body);
            self.draw_disks_status(&mut p, wf, hf);
            let hits = std::mem::take(&mut p.hits);
            self.hits = hits;
            return scene;
        }

        // Canvas background and content.
        p.scene.canvas_clip = Some((canvas.inset(1.0 * s), 7.0 * s));
        p.shape(L::Scene, Shape::solid(canvas, 8.0 * s, th.canvas).border(th.canvas_border, 1.0));
        let area = canvas.inset(3.0 * s);
        self.update_layouts(area, s);
        self.update_hover(mouse, canvas);
        self.draw_canvas(&mut p, canvas, area);

        // Panels.
        self.draw_header(&mut p, hdr);
        self.draw_side(&mut p, side);
        self.draw_status(&mut p, wf, hf);

        // Overlays.
        if self.search.preview.open {
            let pw = (canvas.w * 0.82).min(780.0 * s);
            let ph = (canvas.h * 0.88).min(580.0 * s);
            let r = Rect::new(canvas.x + (canvas.w - pw) * 0.5, canvas.y + (canvas.h - ph) * 0.5, pw, ph);
            self.preview_rect = r;
            p.glass(L::Top, r, 12.0 * s, true);
            p.hits.push(Hit { rect: r, action: Action::Noop });
            super::panels::draw_preview(&mut p, L::Top, r, &self.search.preview, WinKind::Main, self.now_micros);
        } else {
            self.preview_rect = Rect::new(0.0, 0.0, 0.0, 0.0);
            self.draw_tooltip(&mut p, wf, hf);
        }

        let hits = std::mem::take(&mut p.hits);
        self.hits = hits;
        scene
    }

    fn update_layouts(&mut self, area: Rect, s: f32) {
        let sig = (self.arena_gen, area.w as i32, area.h as i32, area.x as i32, area.y as i32);
        match self.view {
            ViewMode::Treemap => {
                if self.layout.is_none() || self.layout_sig != sig {
                    let params = TreemapParams::for_scale(s);
                    self.layout = Some(layout::layout_treemap(&self.arena, area, &params));
                    self.layout_sig = sig;
                }
            }
            ViewMode::Sunburst => {
                if self.sun.is_none() || self.sun_sig != sig {
                    self.sun = Some(layout::layout_sunburst(&self.arena, area, 4));
                    self.sun_sig = sig;
                }
            }
        }
    }

    fn update_hover(&mut self, mouse: (f32, f32), canvas: Rect) {
        self.hover = None;
        if canvas.contains(mouse.0, mouse.1) && !self.search.preview.open {
            self.hover = self.canvas_node_at(mouse.0, mouse.1);
        }
    }

    /// Arena index highlighted by the list row or result under the pointer.
    fn linked_node(&self) -> Option<u32> {
        let path = if let Some(i) = self.hover_result {
            self.search.results.get(i).map(|n| n.path.clone())
        } else if let Some(i) = self.hover_row {
            self.top.get(i).map(|n| n.path.clone())
        } else {
            None
        }?;
        self.arena.find_key(key_of(&path))
    }

    fn draw_canvas(&mut self, p: &mut P, canvas: Rect, area: Rect) {
        let s = p.s;
        if self.arena.is_empty() {
            self.draw_empty(p, canvas);
            return;
        }
        match self.view {
            ViewMode::Treemap => self.draw_treemap(p, area),
            ViewMode::Sunburst => self.draw_sunburst(p, area),
        }
        // Rings: hover target (the top-level tile a click would open) and selection.
        let accent = p.th.accent;
        if let Some(h) = self.hover {
            let chain = self.arena.chain(h);
            if let Some(&t) = chain.get(1) {
                if self.view == ViewMode::Treemap {
                    if let Some(r) = self.node_rect(t) {
                        let bright = if p.th.dark { Rgba::new(1.0, 1.0, 1.0, 0.55) } else { Rgba::new(0.0, 0.0, 0.0, 0.45) };
                        p.shape(L::Panels, Shape::solid(r, 3.0 * s, Rgba::TRANSPARENT).border(bright, 1.5 * s));
                    }
                }
            }
        }
        if self.view == ViewMode::Treemap {
            if let Some(key) = self.selected {
                if let Some(i) = self.arena.find_key(key) {
                    if let Some(r) = self.node_rect(i) {
                        p.shape(L::Panels, Shape::solid(r.inset(-1.0 * s), 3.0 * s, Rgba::TRANSPARENT).border(accent, 2.0 * s));
                    }
                }
            }
            if let Some(i) = self.linked_node() {
                if let Some(r) = self.node_rect(i) {
                    p.shape(L::Panels, Shape::solid(r.inset(-1.0 * s), 3.0 * s, accent.a(0.18)).border(accent, 2.0 * s));
                }
            }
        }
    }

    fn node_rect(&self, i: u32) -> Option<Rect> {
        let r = self.layout.as_ref()?.rects.get(i as usize)?;
        if !r.placed {
            return None;
        }
        Some(Rect::new(r.rect[0], r.rect[1], r.rect[2] - r.rect[0], r.rect[3] - r.rect[1]))
    }

    fn draw_empty(&mut self, p: &mut P, canvas: Rect) {
        let s = p.s;
        let (cx, cy) = canvas.center();
        let th = p.th;
        let root = self.source.as_ref().map(|s| s.detail.clone()).unwrap_or_else(|| "Starting".into());
        let (title, sub) = if let Some(e) = self.tree_err.as_ref().filter(|e| !e.contains("still being built")) {
            ("Nothing to show".to_string(), e.clone())
        } else if let Some((entries, bytes)) = self.scan_progress() {
            ("Indexing".to_string(), format!("{} items found, {} so far", human_count(entries), human_size(bytes)))
        } else {
            ("Loading".to_string(), root)
        };
        p.text_full(L::Scene, &title, cx, cy - 18.0 * s, 20.0 * s, th.text, 650, f32::INFINITY, Align::Center, None);
        p.text_full(L::Scene, &sub, cx, cy + 10.0 * s, 13.0 * s, th.text_dim, 400, canvas.w - 40.0 * s, Align::Center, None);
        // Indeterminate bar.
        let bw = 220.0 * s;
        let bar = Rect::new(cx - bw * 0.5, cy + 34.0 * s, bw, 4.0 * s);
        p.shape(L::Scene, Shape::solid(bar, 2.0 * s, th.chip_hover));
        let ph = (p.t * 0.9).fract();
        let seg = bw * 0.28;
        let x = bar.x + (bw + seg) * ph - seg;
        let r = Rect::new(x.max(bar.x), bar.y, (x + seg).min(bar.right()) - x.max(bar.x), bar.h);
        if r.w > 0.0 {
            p.shape(L::Scene, Shape::solid(r, 2.0 * s, th.accent));
        }
    }

    fn draw_treemap(&mut self, p: &mut P, _area: Rect) {
        let s = p.s;
        let Some(lay) = self.layout.as_ref() else { return };
        let (tr_t, trans) = match &self.trans {
            Some(tr) => (ease_out((self.t - tr.start) / tr.dur), Some(tr)),
            None => (1.0, None),
        };
        let animating = trans.is_some() && tr_t < 1.0;

        let linked = self.linked_node();
        let hover_leaf = self.hover;
        let dim_others = linked.is_some();

        // Ghosts of the previous view fade out underneath.
        if animating {
            if let Some(tr) = trans {
                for (g, c) in &tr.ghosts {
                    p.scene.cushions.push(CushionItem {
                        rect: g.rect,
                        cush: g.cush,
                        color: *c,
                        alpha: (1.0 - tr_t).powi(2),
                        highlight: 0.0,
                        dim: 0.0,
                    });
                }
            }
        }

        struct Label {
            idx: u32,
            rect: [f32; 4],
            area: f32,
            lum: f32,
        }
        let mut labels: Vec<Label> = Vec::new();
        let mut headers: Vec<(u32, [f32; 4])> = Vec::new();

        for &i in &lay.leaves {
            let node = &self.arena.nodes[i as usize];
            let lr = &lay.rects[i as usize];
            let (mut rect, mut cush, mut alpha) = (lr.rect, lr.cush, 1.0f32);
            if animating {
                let tr = trans.unwrap();
                if let Some(f) = tr.tiles.get(&node.key) {
                    rect = lerp4(f.rect, lr.rect, tr_t);
                    cush = lerp4(f.cush, lr.cush, tr_t);
                } else {
                    let mut cur = node.parent;
                    let mut found = false;
                    while cur != NO_NODE {
                        if let Some(f) = tr.tiles.get(&self.arena.nodes[cur as usize].key) {
                            rect = lerp4(f.rect, lr.rect, tr_t);
                            cush = lerp4(f.cush, lr.cush, tr_t);
                            alpha = tr_t;
                            found = true;
                            break;
                        }
                        cur = self.arena.nodes[cur as usize].parent;
                    }
                    if !found {
                        alpha = tr_t;
                    }
                }
            }
            let base = self.node_base_color(node);
            if node.other {
                // "N smaller items" is a summary, not a thing: flatter and see-through, so it
                // reads as the part of the folder that is not drawn.
                alpha *= 0.6;
                cush = [cush[0] * 0.35, cush[1] * 0.35, cush[2] * 0.35, cush[3] * 0.35];
            }
            let mut highlight = 0.0;
            let mut dim = 0.0;
            if Some(i) == hover_leaf {
                highlight = 0.32;
            }
            if dim_others {
                if Some(i) == linked {
                    highlight = 0.4;
                } else {
                    dim = 0.45;
                }
            }
            p.scene.cushions.push(CushionItem {
                rect,
                cush,
                color: base.rgb(),
                alpha: alpha * base.0[3],
                highlight,
                dim,
            });
            let (w, h) = (rect[2] - rect[0], rect[3] - rect[1]);
            if !animating && w > 52.0 * s && h > 17.0 * s {
                labels.push(Label { idx: i, rect, area: w * h, lum: luminance(base.rgb()) });
            }
        }

        // Folder header strips (flat dark bars with the folder name).
        for (i, r) in lay.rects.iter().enumerate() {
            if r.placed && !r.leaf && r.header[2] > 0.0 {
                let mut hr = r.header;
                let mut a = 1.0;
                if animating {
                    let tr = trans.unwrap();
                    let key = self.arena.nodes[i].key;
                    if let Some(f) = tr.tiles.get(&key) {
                        // Follow the folder's own tile while it moves.
                        let to = r.rect;
                        let from = f.rect;
                        let map = |v: f32, k: usize| {
                            let rel = (v - to[k]) / (to[2 + k] - to[k]).max(1.0);
                            from[k] + rel * (from[2 + k] - from[k])
                        };
                        let from_h = [map(hr[0], 0), map(hr[1], 1), map(hr[2], 0), map(hr[3], 1)];
                        hr = lerp4(from_h, hr, tr_t);
                    } else {
                        a = tr_t;
                    }
                }
                headers.push((i as u32, hr));
                p.scene.cushions.push(CushionItem {
                    rect: hr,
                    cush: [0.0; 4],
                    color: [0.035, 0.04, 0.055],
                    alpha: 0.66 * a,
                    highlight: 0.0,
                    dim: 0.0,
                });
            }
        }

        if animating {
            return;
        }

        // Header text.
        for (i, hr) in &headers {
            let n = &self.arena.nodes[*i as usize];
            let (x0, y0, x1, y1) = (hr[0], hr[1], hr[2], hr[3]);
            let cy = (y0 + y1) * 0.5;
            let size_txt = human_size(n.size);
            let sw = p.measure(&size_txt, 11.5 * s, 500);
            let name_w = (x1 - x0 - sw - 22.0 * s).max(10.0 * s);
            p.text_full(L::Scene, &n.name, x0 + 7.0 * s, cy, 12.5 * s, Rgba::hex(0xf4f6fa), 650, name_w, Align::Left, None);
            if x1 - x0 > 120.0 * s {
                p.text_full(L::Scene, &size_txt, x1 - 7.0 * s, cy, 11.5 * s, Rgba::hex(0xc4cad6), 500, f32::INFINITY, Align::Right, None);
            }
        }

        // Tile labels: biggest tiles first, capped.
        labels.sort_by(|a, b| b.area.partial_cmp(&a.area).unwrap_or(std::cmp::Ordering::Equal));
        let root_size = self.arena.root().size.max(1) as f64;
        for lb in labels.iter().take(260) {
            let n = &self.arena.nodes[lb.idx as usize];
            let (x0, y0, x1, y1) = (lb.rect[0], lb.rect[1], lb.rect[2], lb.rect[3]);
            let (w, h) = (x1 - x0, y1 - y0);
            let big = w > 200.0 * s && h > 110.0 * s;
            let fs = if big { 14.5 * s } else { 12.0 * s };
            let light_bg = lb.lum > 0.62;
            let col = if light_bg { Rgba::hex(0x0d1016) } else { Rgba::hex(0xffffff) };
            let shadow = Rgba::new(0.0, 0.0, 0.0, 0.5);
            let tx = x0 + 6.0 * s;
            let cy = y0 + 4.0 * s + fs * 0.65;
            let maxw = w - 10.0 * s;
            if !light_bg {
                p.text_full(L::Scene, &n.name, tx + 1.0, cy + 1.0, fs, shadow, 650, maxw, Align::Left, None);
            }
            p.text_full(L::Scene, &n.name, tx, cy, fs, col, 650, maxw, Align::Left, None);
            if h > fs * 3.2 && w > 60.0 * s {
                let sub = if n.other {
                    human_size(n.size)
                } else {
                    format!("{}  {}", human_size(n.size), human_percent(n.size as f64 / root_size))
                };
                let sc = cy + fs * 1.25;
                let sfs = fs * 0.88;
                let sc_col = if light_bg { Rgba::hex(0x1b2029) } else { Rgba::hex(0xf0f3f8) };
                if !light_bg {
                    p.text_full(L::Scene, &sub, tx + 1.0, sc + 1.0, sfs, shadow, 500, maxw, Align::Left, None);
                }
                p.text_full(L::Scene, &sub, tx, sc, sfs, sc_col, 500, maxw, Align::Left, None);
            }
        }
    }

    fn draw_sunburst(&mut self, p: &mut P, _area: Rect) {
        let s = p.s;
        let Some(sun) = self.sun.as_ref() else { return };
        let (tr_t, trans) = match &self.trans {
            Some(tr) => (ease_out((self.t - tr.start) / tr.dur), Some(tr)),
            None => (1.0, None),
        };
        let animating = trans.is_some() && tr_t < 1.0;
        let hover = self.hover;
        let hover_top = hover.and_then(|h| self.arena.chain(h).get(1).copied());
        let linked = self.linked_node();
        let (cx, cy) = sun.center;
        let mut verts: Vec<ArcVertex> = Vec::new();
        let mut idx: Vec<u32> = Vec::new();

        for a in &sun.arcs {
            let node = &self.arena.nodes[a.node as usize];
            let (mut a0, mut a1, mut r0, mut r1) = (a.a0, a.a1, a.r0, a.r1);
            let mut alpha = 1.0;
            if animating {
                let tr = trans.unwrap();
                match tr.arcs.get(&node.key) {
                    Some(f) => {
                        let g = lerp4(*f, [a0, a1, r0, r1], tr_t);
                        a0 = g[0];
                        a1 = g[1];
                        r0 = g[2];
                        r1 = g[3];
                    }
                    None => alpha = tr_t,
                }
            }
            if a1 - a0 < 1e-4 || r1 - r0 < 1.0 {
                continue;
            }
            let base = self.node_base_color(node);
            let mut highlight = 0.0;
            let mut dim = 0.0;
            if Some(a.node) == hover {
                highlight = 0.34;
            } else if let Some(t) = hover_top {
                if layout::is_under(&self.arena, a.node, t) {
                    highlight = 0.12;
                }
            }
            if let Some(l) = linked {
                if layout::is_under(&self.arena, a.node, l) || layout::is_under(&self.arena, l, a.node) {
                    highlight = 0.35;
                } else {
                    dim = 0.45;
                }
            }
            let gap_a = 0.9 * s / ((r0 + r1) * 0.5).max(1.0);
            let (ga0, ga1) = if a1 - a0 > gap_a * 3.0 { (a0 + gap_a, a1 - gap_a) } else { (a0, a1) };
            let (gr0, gr1) = (r0 + 0.8 * s, r1 - 0.8 * s);
            let n_seg = (((ga1 - ga0) / 0.045).ceil() as usize).clamp(1, 120);
            let col = [base.0[0], base.0[1], base.0[2], alpha * base.0[3]];
            let base_i = verts.len() as u32;
            for k in 0..=n_seg {
                let u = k as f32 / n_seg as f32;
                let ang = ga0 + (ga1 - ga0) * u;
                let (sn, cs) = ang.sin_cos();
                for (v, r) in [(0.0f32, gr0), (1.0, gr1)] {
                    verts.push(ArcVertex { pos: [cx + r * sn, cy - r * cs], color: col, uv: [u, v], params: [highlight, dim] });
                }
            }
            for k in 0..n_seg as u32 {
                let b = base_i + k * 2;
                idx.extend_from_slice(&[b, b + 1, b + 2, b + 1, b + 3, b + 2]);
            }
        }
        p.scene.arc_vertices = verts;
        p.scene.arc_indices = idx;

        // Centre: current folder.
        let root = self.arena.root();
        let th = p.th;
        let name_max = sun.hole * 1.7;
        p.text_full(L::Scene, &root.name, cx, cy - 12.0 * s, 14.0 * s, th.text, 650, name_max, Align::Center, None);
        p.text_full(L::Scene, &human_size(root.size), cx, cy + 8.0 * s, 13.0 * s, th.text_dim, 500, name_max, Align::Center, None);
        p.text_full(
            L::Scene,
            &format!("{} items", human_count(root.files + root.dirs)),
            cx,
            cy + 26.0 * s,
            11.5 * s,
            th.text_faint,
            400,
            name_max,
            Align::Center,
            None,
        );
        // Labels on wide arcs.
        if !animating {
            for a in &sun.arcs {
                let node = &self.arena.nodes[a.node as usize];
                let rm = (a.r0 + a.r1) * 0.5;
                let arc_len = (a.a1 - a.a0) * rm;
                if a.depth > 2 || arc_len < 64.0 * s || (a.r1 - a.r0) < 24.0 * s {
                    continue;
                }
                let ang = (a.a0 + a.a1) * 0.5;
                let (px, py) = (cx + rm * ang.sin(), cy - rm * ang.cos());
                let ring_w = (a.r1 - a.r0) * 2.2;
                let max_w = ring_w.min(arc_len - 8.0 * s);
                p.text_full(L::Scene, &node.name, px + 1.0, py + 1.0, 11.5 * s, Rgba::new(0.0, 0.0, 0.0, 0.5), 600, max_w, Align::Center, None);
                p.text_full(L::Scene, &node.name, px, py, 11.5 * s, Rgba::hex(0xffffff), 600, max_w, Align::Center, None);
            }
        }
    }

    fn draw_header(&mut self, p: &mut P, hdr: Rect) {
        let s = p.s;
        let th = p.th;
        p.glass(L::Panels, hdr, 8.0 * s, false);
        let cy = hdr.y + hdr.h * 0.5;
        let right = hdr.right() - 10.0 * s;

        // The mode switch sits at the left edge in both modes.
        let mode_items = [
            ("Explore", Action::Mode(Mode::Explore), self.mode == Mode::Explore),
            ("Disks", Action::Mode(Mode::Disks), self.mode == Mode::Disks),
        ];
        let mode_x = hdr.x + (8.0 + LEFT_INSET) * s;
        let mode_w = p.segmented(mode_x, cy, &mode_items);
        if self.mode == Mode::Disks {
            self.draw_disks_header(p, hdr, mode_x + mode_w + 16.0 * s);
            return;
        }

        // Right side first: search field, then the segmented controls to its left.
        let remaining = hdr.w - (LEFT_INSET + 160.0) * s;
        let search_w = (hdr.w * 0.2).clamp(190.0 * s, 300.0 * s).min(remaining * 0.4).max(150.0 * s);
        let sf = Rect::new(right - search_w, cy - 15.0 * s, search_w, 30.0 * s);
        self.draw_search_field(p, sf);

        let mut x = sf.x - 12.0 * s;
        let color_items = [
            ("Type", Action::Color(ColorMode::Type), self.color_mode == ColorMode::Type),
            ("Age", Action::Color(ColorMode::Age), self.color_mode == ColorMode::Age),
            ("Changed", Action::Color(ColorMode::Changed), self.color_mode == ColorMode::Changed),
        ];
        let widths = |p: &mut P, items: &[(&str, Action, bool)]| -> f32 {
            items.iter().map(|(t, _, _)| p.measure(t, 12.5 * s, 600) + 22.0 * s).sum::<f32>() + 6.0 * s
        };
        let mut since_w = 0.0;
        let since_txt = format!("since {}", colors::since_label(self.since_days()));
        if self.color_mode == ColorMode::Changed {
            since_w = p.measure(&since_txt, 12.0 * s, 600) + 20.0 * s + 8.0 * s;
        }
        let cw = widths(p, &color_items);
        x -= cw + since_w;
        p.segmented(x, cy, &color_items);
        if self.color_mode == ColorMode::Changed {
            let r = Rect::new(x + cw + 8.0 * s, cy - 12.0 * s, since_w - 8.0 * s, 24.0 * s);
            let hov = p.hovered(r);
            p.shape(L::Panels, Shape::solid(r, 8.0 * s, if hov { th.chip_hover } else { th.chip }).border(th.accent, 1.0));
            p.text_full(L::Panels, &since_txt, r.x + r.w * 0.5, cy, 12.0 * s, th.text, 600, f32::INFINITY, Align::Center, None);
            p.hits.push(Hit { rect: r, action: Action::SinceCycle });
        }
        let view_items = [
            ("Treemap", Action::View(ViewMode::Treemap), self.view == ViewMode::Treemap),
            ("Sunburst", Action::View(ViewMode::Sunburst), self.view == ViewMode::Sunburst),
        ];
        let vw = widths(p, &view_items);
        x -= vw + 10.0 * s;
        p.segmented(x, cy, &view_items);
        let size_items = [
            ("Logical", Action::Basis(SizeBasis::Logical), self.basis == SizeBasis::Logical),
            ("On disk", Action::Basis(SizeBasis::Allocated), self.basis == SizeBasis::Allocated),
        ];
        let sw = widths(p, &size_items);
        x -= sw + 10.0 * s;
        p.segmented(x, cy, &size_items);
        let ctrl_left = x - 14.0 * s;

        // Left: back / up buttons, breadcrumb.
        let mut bx = mode_x + mode_w + 14.0 * s;
        p.icon_button(bx, cy, "\u{2190}", self.can_back(), Action::Back);
        bx += 32.0 * s;
        p.icon_button(bx, cy, "\u{2191}", self.can_up(), Action::Up);
        bx += 38.0 * s;
        self.draw_breadcrumb(p, bx, cy, ctrl_left - bx);
    }

    fn draw_breadcrumb(&mut self, p: &mut P, x: f32, cy: f32, avail: f32) {
        let s = p.s;
        let th = p.th;
        let Some(cur) = self.cur.clone() else {
            p.text(L::Panels, "Dirscape", x, cy, 14.0 * s, th.text, 650);
            return;
        };
        let path = std::path::Path::new(&cur);
        let mut segs: Vec<(String, String)> = Vec::new();
        let mut anc: Vec<&std::path::Path> = path.ancestors().collect();
        anc.reverse();
        for a in anc {
            let label = a
                .file_name()
                .map(|f| f.to_string_lossy().to_string())
                .unwrap_or_else(|| a.to_string_lossy().trim_end_matches(['\\', '/']).to_string());
            if label.is_empty() && a.as_os_str().is_empty() {
                continue;
            }
            let label = if label.is_empty() { "/".to_string() } else { label };
            segs.push((label, a.to_string_lossy().to_string()));
        }
        if segs.is_empty() {
            return;
        }
        let home = self.home_root.clone().unwrap_or_default();
        let sep_w = 18.0 * s;
        let pad = 6.0 * s;
        let size = 13.5 * s;
        let n = segs.len();
        let widths: Vec<f32> = segs
            .iter()
            .enumerate()
            .map(|(i, (l, _))| p.measure(l, size, if i + 1 == n { 650 } else { 500 }) + pad * 2.0)
            .collect();
        let total = |first: usize| -> f32 {
            widths[first..].iter().sum::<f32>() + sep_w * (n - first - 1) as f32 + if first > 0 { 28.0 * s } else { 0.0 }
        };
        let mut first = 0;
        while first + 1 < n && total(first) > avail {
            first += 1;
        }
        let mut cx = x;
        if first > 0 {
            p.text(L::Panels, "\u{2026}", cx + pad, cy, size, th.text_faint, 500);
            cx += 28.0 * s;
        }
        for i in first..n {
            let (label, full) = &segs[i];
            let last = i + 1 == n;
            let w = widths[i].min((avail - (cx - x)).max(24.0 * s));
            let r = Rect::new(cx, cy - 13.0 * s, w, 26.0 * s);
            let reachable = full.len() >= home.len() && !last;
            if reachable && p.hovered(r) {
                p.shape(L::Panels, Shape::solid(r, 6.0 * s, th.chip_hover));
            }
            let col = if last {
                th.text
            } else if reachable {
                th.text_dim
            } else {
                th.text_faint
            };
            p.text_full(L::Panels, label, cx + pad, cy, size, col, if last { 650 } else { 500 }, w - pad * 2.0, Align::Left, None);
            if reachable {
                p.hits.push(Hit { rect: r, action: Action::Navigate(full.clone()) });
            }
            cx += w;
            if !last {
                p.text_full(L::Panels, "\u{203A}", cx + sep_w * 0.5, cy, 15.0 * s, th.text_faint, 400, f32::INFINITY, Align::Center, None);
                cx += sep_w;
            }
        }
    }

    pub(crate) fn draw_search_field(&mut self, p: &mut P, r: Rect) {
        let s = p.s;
        let th = p.th;
        let focused = self.focus == Focus::Field;
        let hov = p.hovered(r);
        let fill = if focused {
            th.chip_hover
        } else if hov {
            th.chip_hover.mul_a(0.7)
        } else {
            th.chip
        };
        let border = if focused { th.accent } else { th.hairline };
        p.shape(L::Panels, Shape::solid(r, 8.0 * s, fill).border(border, if focused { 1.5 * s } else { 1.0 }));
        // Magnifier: ring + handle.
        let (ix, iy) = (r.x + 15.0 * s, r.y + r.h * 0.5 - 1.0 * s);
        let ring = Rect::new(ix - 5.5 * s, iy - 5.5 * s, 11.0 * s, 11.0 * s);
        p.shape(L::Panels, Shape::solid(ring, 5.5 * s, Rgba::TRANSPARENT).border(th.text_dim, 1.6 * s));
        p.shape(L::Panels, Shape::solid(Rect::new(ix + 4.0 * s, iy + 5.0 * s, 4.5 * s, 1.8 * s), 0.9 * s, th.text_dim));
        let tx = r.x + 30.0 * s;
        let clear_w = if self.search.active() { 24.0 * s } else { 0.0 };
        let maxw = r.w - 38.0 * s - clear_w;
        let st = &self.search;
        let blink = (p.t * 1.9).fract() < 0.6;
        if st.field.text.is_empty() {
            p.text_full(L::Panels, "Search files and folders", tx, r.y + r.h * 0.5, 13.0 * s, th.text_faint, 400, maxw, Align::Left, None);
            if focused && blink {
                p.shape(L::Panels, Shape::solid(Rect::new(tx, r.y + 7.0 * s, 1.5 * s, r.h - 14.0 * s), 0.7 * s, th.text));
            }
        } else {
            let pre = p.measure(&st.field.text[..st.field.cursor], 13.5 * s, 400);
            let off = (pre - maxw + 4.0 * s).max(0.0);
            if st.field.select_all && focused {
                let tw = p.measure(&st.field.text, 13.5 * s, 400).min(maxw);
                p.shape(L::Panels, Shape::solid(Rect::new(tx - 1.0, r.y + 6.0 * s, tw + 2.0, r.h - 12.0 * s), 3.0 * s, th.accent.a(0.35)));
            }
            let clip = Rect::new(tx, r.y, maxw, r.h);
            p.text_full(L::Panels, &st.field.text, tx - off, r.y + r.h * 0.5, 13.5 * s, th.text, 400, f32::INFINITY, Align::Left, Some(clip));
            if focused && blink && !st.field.select_all {
                let cx = tx + pre - off;
                p.shape(L::Panels, Shape::solid(Rect::new(cx, r.y + 7.0 * s, 1.5 * s, r.h - 14.0 * s), 0.7 * s, th.text));
            }
        }
        if self.search.active() {
            let cr = Rect::new(r.right() - 26.0 * s, r.y + 4.0 * s, 22.0 * s, r.h - 8.0 * s);
            if p.hovered(cr) {
                p.shape(L::Panels, Shape::solid(cr, 6.0 * s, th.chip_hover));
            }
            p.text_full(L::Panels, "\u{00D7}", cr.x + cr.w * 0.5, r.y + r.h * 0.5, 16.0 * s, th.text_dim, 500, f32::INFINITY, Align::Center, None);
            p.hits.push(Hit { rect: cr, action: Action::ClearQuery });
        }
        p.hits.push(Hit { rect: r, action: Action::FocusField });
    }

    fn draw_status(&mut self, p: &mut P, wf: f32, hf: f32) {
        let s = p.s;
        let th = p.th;
        let cy = hf - STATUS_H * s * 0.5 - 2.0 * s;
        let x = (MARGIN + 6.0) * s;
        let mut left = String::new();
        if let Some(src) = &self.source {
            left.push_str(&src.detail);
        }
        if let Some((entries, _)) = self.scan_progress() {
            left.push_str(&format!("  \u{00B7}  indexing, {} items", human_count(entries)));
        } else if let Some(st) = &self.status {
            if let Some(v) = st.volumes.first() {
                let state = match &v.state {
                    VolumeState::Live => "live",
                    VolumeState::Static => "up to date",
                    VolumeState::CatchingUp => "catching up",
                    VolumeState::Error { .. } => "error",
                    VolumeState::Scanning { .. } => "indexing",
                };
                left.push_str(&format!("  \u{00B7}  {} items, {}", human_count(v.entries), state));
            }
        }
        let lw = p.text_full(L::Panels, &left, x, cy, 12.0 * s, th.text_dim, 400, wf * 0.45, Align::Left, None);
        let right_txt = if !self.arena.is_empty() {
            let r = self.arena.root();
            format!(
                "{} {}  \u{00B7}  {} files, {} folders",
                human_size(r.size),
                if self.basis == SizeBasis::Allocated { "on disk" } else { "logical" },
                human_count(r.files),
                human_count(r.dirs)
            )
        } else {
            String::new()
        };
        let rw = p.measure(&right_txt, 12.0 * s, 400);
        p.text_full(L::Panels, &right_txt, wf - (MARGIN + 6.0) * s, cy, 12.0 * s, th.text_dim, 400, f32::INFINITY, Align::Right, None);
        if let Some(h) = self.hover {
            let n = &self.arena.nodes[h as usize];
            let avail = wf - x - lw - rw - 60.0 * s;
            if avail > 120.0 * s {
                let path = if n.other { n.name.clone() } else { n.path.clone() };
                let txt = fit_path_tail(p, &path, 12.0 * s, 400, avail);
                p.text_full(L::Panels, &txt, x + lw + 24.0 * s, cy, 12.0 * s, th.text, 400, avail, Align::Left, None);
            }
        }
    }

    fn draw_tooltip(&mut self, p: &mut P, wf: f32, hf: f32) {
        let Some(h) = self.hover else { return };
        if !self.mouse_inside {
            return;
        }
        let s = p.s;
        let th = p.th;
        let n = self.arena.nodes[h as usize].clone();
        let root_size = self.arena.root().size.max(1) as f64;
        let (parent_size, parent_name) = if n.parent != NO_NODE {
            let pn = &self.arena.nodes[n.parent as usize];
            (pn.size.max(1) as f64, pn.name.clone())
        } else {
            (root_size, "total".to_string())
        };
        let mut lines: Vec<(String, f32, u16, Rgba)> = Vec::new();
        lines.push((n.name.clone(), 13.5 * s, 650, th.text));
        lines.push((
            format!("{}  \u{00B7}  {} of {}", human_size(n.size), human_percent(n.size as f64 / parent_size), parent_name),
            12.0 * s,
            500,
            th.text,
        ));
        if n.other {
            lines.push((format!("{} items not drawn", human_count(n.files)), 12.0 * s, 400, th.text_dim));
        } else if n.is_dir {
            lines.push((format!("{} files, {} folders", human_count(n.files), human_count(n.dirs)), 12.0 * s, 400, th.text_dim));
        } else {
            let k: Kind = n.kind;
            lines.push((k.label().to_string(), 12.0 * s, 400, th.text_dim));
        }
        if n.modified > 0 {
            lines.push((
                format!("Modified {} ({})", crate::model::ago_string(n.modified, self.now_micros), crate::model::date_string(n.modified)),
                12.0 * s,
                400,
                th.text_dim,
            ));
        }
        if !n.other {
            lines.push((n.path.clone(), 11.0 * s, 400, th.text_faint));
        }
        let maxw = 380.0 * s;
        let mut w = 0.0f32;
        for (t, sz, wt, _) in &lines {
            w = w.max(p.measure(t, *sz, *wt));
        }
        let w = w.min(maxw) + 24.0 * s;
        let lh = 19.0 * s;
        let hh = lines.len() as f32 * lh + 18.0 * s;
        let (mx, my) = self.mouse;
        let mut x = mx + 16.0 * s;
        let mut y = my + 18.0 * s;
        if x + w > wf - 8.0 * s {
            x = mx - w - 12.0 * s;
        }
        if y + hh > hf - 8.0 * s {
            y = my - hh - 12.0 * s;
        }
        let r = Rect::new(x.max(8.0 * s), y.max(8.0 * s), w, hh);
        p.glass(L::Top, r, 8.0 * s, true);
        let mut cy = r.y + 9.0 * s + lh * 0.5;
        for (t, sz, wt, c) in &lines {
            p.text_full(L::Top, t, r.x + 12.0 * s, cy, *sz, *c, *wt, w - 24.0 * s, Align::Left, None);
            cy += lh;
        }
    }
}
