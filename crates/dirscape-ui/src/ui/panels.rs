//! Side list, search rows, the preview panel and the popup window.

use super::draw::{L, P, fit_path_tail};
use super::preview::{PreviewData, MAX_TEXT_LINES};
use super::*;
use crate::gfx::text::TextShaper;
use crate::model::{Kind, human_count, human_percent, human_size, kind_of_name, parent_of};
use crate::scene::*;

pub(crate) const ROW_H: f32 = 46.0;

pub(crate) struct RowStyle {
    pub hover: bool,
    pub selected: bool,
    pub list_focus: bool,
    pub query: Option<String>,
    /// Relative size bar (0..1), or negative for none.
    pub frac: f32,
}

/// First plain search term, lowercased (operators like `ext:` and `!neg` are skipped).
fn first_term(q: &str) -> Option<String> {
    q.split_whitespace()
        .find(|t| !t.contains(':') && !t.starts_with('!') && !t.starts_with('-') && t.chars().count() > 0)
        .map(|t| t.trim_matches('"').to_lowercase())
        .filter(|t| !t.is_empty())
}

/// One list row: kind dot, name (match highlighted), parent path, size, optional size bar.
pub(crate) fn draw_row(p: &mut P, l: L, r: Rect, clip: Rect, n: &NodeDto, st: &RowStyle, size_basis: SizeBasis) {
    let s = p.s;
    let th = p.th;
    let vis = r.intersect(&clip);
    if vis.w <= 0.0 || vis.h <= 0.0 {
        return;
    }
    let full_inside = r.y >= clip.y - 0.5 && r.bottom() <= clip.bottom() + 0.5;
    let row = vis.inset(0.0);
    let rr = Rect::new(row.x + 6.0 * s, row.y + 1.0 * s, row.w - 12.0 * s, row.h - 2.0 * s);
    if st.selected {
        p.shape(l, Shape::solid(rr, 7.0 * s, th.accent.a(if st.list_focus { 0.30 } else { 0.22 })));
        if full_inside {
            p.shape(l, Shape::solid(Rect::new(rr.x + 1.0 * s, rr.y + 9.0 * s, 3.0 * s, rr.h - 18.0 * s), 1.5 * s, th.accent));
        }
    } else if st.hover {
        p.shape(l, Shape::solid(rr, 7.0 * s, th.row_hover));
    }
    let kind: Kind = kind_of_name(&n.name, n.is_dir);
    let kc = Rgba::hex(kind.color());
    let name_y = r.y + 16.0 * s;
    let path_y = r.y + 33.0 * s;
    if full_inside {
        let dot = Rect::new(r.x + 17.0 * s, name_y - 4.5 * s, 9.0 * s, 9.0 * s);
        p.shape(l, Shape::solid(dot, 3.0 * s, kc));
    }
    let size_val = match size_basis {
        SizeBasis::Logical => n.logical,
        SizeBasis::Allocated => n.allocated,
    };
    let size_txt = human_size(size_val);
    let size_w = p.measure(&size_txt, 12.5 * s, 600);
    let tx = r.x + 35.0 * s;
    let name_max = (r.w - 35.0 * s - size_w - 26.0 * s).max(20.0 * s);
    // Name with the first matching term highlighted.
    let mut drawn = false;
    if let Some(term) = st.query.as_deref().and_then(first_term) {
        let lower = n.name.to_lowercase();
        if lower.len() == n.name.len() {
            if let Some(pos) = lower.find(&term) {
                let end = pos + term.len();
                if n.name.is_char_boundary(pos) && n.name.is_char_boundary(end) {
                    let (a, b, c) = (&n.name[..pos], &n.name[pos..end], &n.name[end..]);
                    let wa = p.measure(a, 13.5 * s, 600);
                    let wb = p.measure(b, 13.5 * s, 700);
                    if wa + wb < name_max {
                        let mut x = tx;
                        p.text_full(l, a, x, name_y, 13.5 * s, th.text, 600, f32::INFINITY, Align::Left, Some(clip));
                        x += wa;
                        p.text_full(l, b, x, name_y, 13.5 * s, th.accent, 700, f32::INFINITY, Align::Left, Some(clip));
                        x += wb;
                        p.text_full(l, c, x, name_y, 13.5 * s, th.text, 600, (name_max - wa - wb).max(4.0), Align::Left, Some(clip));
                        drawn = true;
                    }
                }
            }
        }
    }
    if !drawn {
        p.text_full(l, &n.name, tx, name_y, 13.5 * s, th.text, 600, name_max, Align::Left, Some(clip));
    }
    p.text_full(l, &size_txt, r.right() - 16.0 * s, name_y, 12.5 * s, th.text, 600, f32::INFINITY, Align::Right, Some(clip));
    let parent = parent_of(&n.path).unwrap_or_default();
    let path_txt = fit_path_tail(p, &parent, 11.0 * s, 400, r.w - 35.0 * s - 20.0 * s);
    p.text_full(l, &path_txt, tx, path_y, 11.0 * s, th.text_faint, 400, r.w - 35.0 * s - 20.0 * s, Align::Left, Some(clip));
    if st.frac >= 0.0 && full_inside {
        let bw = (r.w - 35.0 * s - 18.0 * s) * st.frac.clamp(0.0, 1.0);
        if bw > 1.0 {
            p.shape(l, Shape::solid(Rect::new(tx, r.bottom() - 5.0 * s, bw, 2.0 * s), 1.0 * s, kc.a(0.8)));
        }
    }
}

impl Ui {
    /// The right-hand panel: largest items, or search results while a query is active.
    pub(crate) fn draw_side(&mut self, p: &mut P, r: Rect) {
        let s = p.s;
        let th = p.th;
        p.glass(L::Panels, r, 8.0 * s, false);
        p.hits.push(Hit { rect: r, action: Action::Noop });
        self.hover_row = None;
        self.hover_result = None;

        // Header.
        let head_h = 46.0 * s;
        let cy = r.y + head_h * 0.5;
        let searching = self.search.active();
        if searching {
            p.text(L::Panels, "Results", r.x + 16.0 * s, cy, 14.0 * s, th.text, 650);
            let info = if self.search.loading && self.search.results.is_empty() {
                "searching".to_string()
            } else {
                let ms = self.search.elapsed_us as f32 / 1000.0;
                format!("{} found  \u{00B7}  {:.1} ms", human_count(self.search.total), ms)
            };
            p.text_full(L::Panels, &info, r.right() - 16.0 * s, cy, 12.0 * s, th.text_dim, 400, f32::INFINITY, Align::Right, None);
        } else {
            let items = [
                ("Largest files", Action::Tab(SideTab::Files), self.side_tab == SideTab::Files),
                ("Largest folders", Action::Tab(SideTab::Folders), self.side_tab == SideTab::Folders),
            ];
            p.segmented(r.x + 12.0 * s, cy, &items);
        }
        p.shape(L::Panels, Shape::solid(Rect::new(r.x + 12.0 * s, r.y + head_h - 0.5, r.w - 24.0 * s, 1.0), 0.0, th.hairline));

        // Legend footer.
        let legend = super::colors::legend(self.color_mode, self.since_days());
        let rows = legend.len().div_ceil(2);
        let foot_h = rows as f32 * 19.0 * s + 22.0 * s;
        let foot = Rect::new(r.x, r.bottom() - foot_h, r.w, foot_h);
        p.shape(L::Panels, Shape::solid(Rect::new(r.x + 12.0 * s, foot.y, r.w - 24.0 * s, 1.0), 0.0, th.hairline));
        for (i, (label, col)) in legend.iter().enumerate() {
            let (c, rw) = (i % 2, i / 2);
            let x = foot.x + 16.0 * s + c as f32 * (r.w - 24.0 * s) * 0.5;
            let y = foot.y + 18.0 * s + rw as f32 * 19.0 * s;
            p.shape(L::Panels, Shape::solid(Rect::new(x, y - 4.5 * s, 9.0 * s, 9.0 * s), 3.0 * s, *col));
            p.text_full(L::Panels, label, x + 15.0 * s, y, 11.5 * s, th.text_dim, 400, (r.w - 24.0 * s) * 0.5 - 22.0 * s, Align::Left, None);
        }

        // List.
        let list = Rect::new(r.x, r.y + head_h + 2.0 * s, r.w, r.h - head_h - foot_h - 2.0 * s);
        let row_h = ROW_H * s;
        let mouse = p.mouse;
        if searching {
            let n = self.search.results.len();
            if n == 0 {
                let msg = if let Some(e) = &self.search.error {
                    e.clone()
                } else if self.search.loading {
                    "Searching...".to_string()
                } else {
                    format!("No matches for \u{201C}{}\u{201D}", self.search.query())
                };
                p.text_full(L::Panels, &msg, list.x + list.w * 0.5, list.y + 40.0 * s, 13.0 * s, th.text_dim, 400, list.w - 32.0 * s, Align::Center, None);
                return;
            }
            let content = n as f32 * row_h;
            let max_scroll = (content - list.h).max(0.0);
            if self.search.sel_seen != Some(self.search.sel) {
                let top = self.search.sel as f32 * row_h;
                if top < self.search.scroll {
                    self.search.scroll = top;
                } else if top + row_h > self.search.scroll + list.h {
                    self.search.scroll = top + row_h - list.h;
                }
                self.search.sel_seen = Some(self.search.sel);
            }
            self.search.scroll = self.search.scroll.clamp(0.0, max_scroll);
            let query = Some(self.search.query().to_string());
            let first = (self.search.scroll / row_h).floor() as usize;
            let list_focus = self.focus == Focus::List;
            for i in first..n {
                let y = list.y + i as f32 * row_h - self.search.scroll;
                if y >= list.bottom() {
                    break;
                }
                let rr = Rect::new(list.x, y, list.w, row_h);
                let vis = rr.intersect(&list);
                let hov = vis.w > 0.0 && vis.contains(mouse.0, mouse.1);
                if hov {
                    self.hover_result = Some(i);
                }
                let node = &self.search.results[i];
                let style = RowStyle { hover: hov, selected: i == self.search.sel, list_focus, query: query.clone(), frac: -1.0 };
                draw_row(p, L::Panels, rr, list, node, &style, self.basis);
                if vis.h > 4.0 {
                    p.hits.push(Hit { rect: vis, action: Action::Result(WinKind::Main, i) });
                }
            }
        } else {
            let n = self.top.len();
            if n == 0 {
                let msg = if self.arena.is_empty() { "Waiting for the index" } else { "Nothing here" };
                p.text_full(L::Panels, msg, list.x + list.w * 0.5, list.y + 40.0 * s, 13.0 * s, th.text_dim, 400, list.w - 32.0 * s, Align::Center, None);
                return;
            }
            let content = n as f32 * row_h;
            let max_scroll = (content - list.h).max(0.0);
            self.side_scroll = self.side_scroll.clamp(0.0, max_scroll);
            let first = (self.side_scroll / row_h).floor() as usize;
            let biggest = self.top.first().map(|n| if self.basis == SizeBasis::Logical { n.logical } else { n.allocated }).unwrap_or(1).max(1) as f32;
            for i in first..n {
                let y = list.y + i as f32 * row_h - self.side_scroll;
                if y >= list.bottom() {
                    break;
                }
                let rr = Rect::new(list.x, y, list.w, row_h);
                let vis = rr.intersect(&list);
                let hov = vis.w > 0.0 && vis.contains(mouse.0, mouse.1);
                if hov {
                    self.hover_row = Some(i);
                }
                let node = &self.top[i];
                let size = if self.basis == SizeBasis::Logical { node.logical } else { node.allocated };
                let style = RowStyle { hover: hov, selected: false, list_focus: false, query: None, frac: size as f32 / biggest };
                draw_row(p, L::Panels, rr, list, node, &style, self.basis);
                if vis.h > 4.0 {
                    p.hits.push(Hit { rect: vis, action: Action::Top(i) });
                }
            }
        }
    }

    /// The Alt+Space / Option+Space popup: a search field with results and an optional preview.
    pub fn build_popup(&mut self, shaper: &mut TextShaper, w: u32, h: u32, scale: f32, backdrop: Backdrop) -> Scene {
        self.popup.size = (w as f32, h as f32);
        self.popup.scale = scale;
        let mut scene = Scene::new(w, h, scale, self.theme.dark);
        scene.time = self.t;
        scene.backdrop = backdrop;
        let th = self.theme;
        let s = scale;
        let (wf, hf) = (w as f32, h as f32);
        let mut hits = std::mem::take(&mut self.popup.hits);
        hits.clear();
        let mut p = P { scene: &mut scene, shaper, th, s, mouse: self.popup.mouse, hits, t: self.t };

        let full = Rect::new(0.0, 0.0, wf, hf);
        p.shape(L::Panels, Shape::solid(full.inset(0.5), 9.0 * s, th.glass_tint_dense).border(th.glass_border, 1.0));

        let list_w = if self.popup.search.preview.open { 640.0 * s } else { wf };
        // Field row.
        let field_h = 60.0 * s;
        let cy = field_h * 0.5;
        {
            let (ix, iy) = (28.0 * s, cy - 1.5 * s);
            let ring = Rect::new(ix - 8.0 * s, iy - 8.0 * s, 16.0 * s, 16.0 * s);
            p.shape(L::Panels, Shape::solid(ring, 8.0 * s, Rgba::TRANSPARENT).border(th.text_dim, 2.0 * s));
            p.shape(L::Panels, Shape::solid(Rect::new(ix + 6.0 * s, iy + 7.5 * s, 7.0 * s, 2.4 * s), 1.2 * s, th.text_dim));
        }
        let tx = 52.0 * s;
        let maxw = list_w - tx - 24.0 * s;
        let st = &self.popup.search;
        let blink = (self.t * 1.9).fract() < 0.6 && !self.popup.list_focus;
        if st.field.text.is_empty() {
            p.text_full(L::Panels, "Search files and folders", tx, cy, 19.0 * s, th.text_faint, 400, maxw, Align::Left, None);
            if blink {
                p.shape(L::Panels, Shape::solid(Rect::new(tx, cy - 12.0 * s, 1.8 * s, 24.0 * s), 0.9 * s, th.accent));
            }
        } else {
            let pre = p.measure(&st.field.text[..st.field.cursor], 19.0 * s, 400);
            let off = (pre - maxw + 6.0 * s).max(0.0);
            let clip = Rect::new(tx, 0.0, maxw, field_h);
            if st.field.select_all {
                let tw = p.measure(&st.field.text, 19.0 * s, 400).min(maxw);
                p.shape(L::Panels, Shape::solid(Rect::new(tx - 2.0, cy - 14.0 * s, tw + 4.0, 28.0 * s), 4.0 * s, th.accent.a(0.35)));
            }
            p.text_full(L::Panels, &st.field.text, tx - off, cy, 19.0 * s, th.text, 400, f32::INFINITY, Align::Left, Some(clip));
            if blink && !st.field.select_all {
                p.shape(L::Panels, Shape::solid(Rect::new(tx + pre - off, cy - 12.0 * s, 1.8 * s, 24.0 * s), 0.9 * s, th.accent));
            }
        }

        // Results.
        let foot_h = 34.0 * s;
        let list = Rect::new(0.0, field_h, list_w, hf - field_h - foot_h);
        if st.active() {
            p.shape(L::Panels, Shape::solid(Rect::new(14.0 * s, field_h - 0.5, list_w - 28.0 * s, 1.0), 0.0, th.hairline));
        }
        let row_h = ROW_H * s;
        let mouse = self.popup.mouse;
        let n = self.popup.search.results.len();
        if self.popup.search.active() && n == 0 {
            let msg = if let Some(e) = &self.popup.search.error {
                e.clone()
            } else if self.popup.search.loading {
                "Searching...".to_string()
            } else {
                format!("No matches for \u{201C}{}\u{201D}", self.popup.search.query())
            };
            p.text_full(L::Panels, &msg, list.x + list.w * 0.5, list.y + 28.0 * s, 13.0 * s, th.text_dim, 400, list.w - 32.0 * s, Align::Center, None);
        }
        let max_scroll = (n as f32 * row_h - list.h).max(0.0);
        {
            let stm = &mut self.popup.search;
            if stm.sel_seen != Some(stm.sel) {
                let top = stm.sel as f32 * row_h;
                if top < stm.scroll {
                    stm.scroll = top;
                } else if top + row_h > stm.scroll + list.h {
                    stm.scroll = top + row_h - list.h;
                }
                stm.sel_seen = Some(stm.sel);
            }
            stm.scroll = stm.scroll.clamp(0.0, max_scroll);
        }
        let scroll = self.popup.search.scroll;
        let query = Some(self.popup.search.query().to_string());
        let first = (scroll / row_h).floor() as usize;
        let list_focus = self.popup.list_focus;
        for i in first..n {
            let y = list.y + i as f32 * row_h - scroll;
            if y >= list.bottom() {
                break;
            }
            let rr = Rect::new(list.x, y, list.w, row_h);
            let vis = rr.intersect(&list);
            let hov = vis.w > 0.0 && vis.contains(mouse.0, mouse.1);
            let node = &self.popup.search.results[i];
            let style = RowStyle { hover: hov, selected: i == self.popup.search.sel, list_focus, query: query.clone(), frac: -1.0 };
            draw_row(&mut p, L::Panels, rr, list, node, &style, self.basis);
            if vis.h > 4.0 {
                p.hits.push(Hit { rect: vis, action: Action::Result(WinKind::Popup, i) });
            }
        }

        // Footer.
        let fy = hf - foot_h * 0.5;
        p.shape(L::Panels, Shape::solid(Rect::new(14.0 * s, hf - foot_h, list_w - 28.0 * s, 1.0), 0.0, th.hairline));
        let hint = if self.popup.search.active() && n > 0 {
            "\u{2191}\u{2193} move    Tab browse    Space preview    Enter open    Esc close"
        } else {
            "Type to search every indexed file and folder    Esc close"
        };
        p.text_full(L::Panels, hint, 20.0 * s, fy, 11.5 * s, th.text_faint, 400, list_w - 200.0 * s, Align::Left, None);
        if n > 0 {
            let info = format!("{} found", human_count(self.popup.search.total));
            p.text_full(L::Panels, &info, list_w - 20.0 * s, fy, 11.5 * s, th.text_dim, 400, f32::INFINITY, Align::Right, None);
        }

        // Preview pane.
        if self.popup.search.preview.open {
            p.shape(L::Panels, Shape::solid(Rect::new(list_w, 14.0 * s, 1.0, hf - 28.0 * s), 0.0, th.hairline));
            let pr = Rect::new(list_w, 0.0, wf - list_w, hf);
            draw_preview(&mut p, L::Panels, pr, &self.popup.search.preview, WinKind::Popup, self.now_micros);
        }

        let hits = std::mem::take(&mut p.hits);
        self.popup.hits = hits;
        scene
    }
}

fn centered_msg(p: &mut P, l: L, r: Rect, msg: &str) {
    let s = p.s;
    let th = p.th;
    p.text_full(l, msg, r.x + r.w * 0.5, r.y + r.h * 0.5, 13.0 * s, th.text_dim, 400, r.w - 24.0 * s, Align::Center, None);
}

/// Preview content for a file or folder inside `r` (header, body, footer).
pub(crate) fn draw_preview(p: &mut P, l: L, r: Rect, st: &PreviewState, w: WinKind, now: i64) {
    let s = p.s;
    let th = p.th;
    let Some(target) = st.target.as_ref() else {
        centered_msg(p, l, r, "Nothing selected");
        return;
    };
    // Header.
    let pad = 18.0 * s;
    let kind = kind_of_name(&target.name, target.is_dir);
    let kc = Rgba::hex(kind.color());
    p.shape(l, Shape::solid(Rect::new(r.x + pad, r.y + 22.0 * s, 10.0 * s, 10.0 * s), 3.5 * s, kc));
    let close_w = 30.0 * s;
    let name_max = r.w - pad * 2.0 - 24.0 * s - close_w;
    p.text_full(l, &target.name, r.x + pad + 20.0 * s, r.y + 27.0 * s, 15.5 * s, th.text, 650, name_max, Align::Left, None);
    let parent = parent_of(&target.path).unwrap_or_default();
    let path_txt = fit_path_tail(p, &parent, 11.5 * s, 400, name_max + 20.0 * s);
    p.text_full(l, &path_txt, r.x + pad + 20.0 * s, r.y + 47.0 * s, 11.5 * s, th.text_faint, 400, name_max + 20.0 * s, Align::Left, None);
    let cb = Rect::new(r.right() - pad - close_w + 6.0 * s, r.y + 12.0 * s, 26.0 * s, 26.0 * s);
    if p.hovered(cb) {
        p.shape(l, Shape::solid(cb, 7.0 * s, th.chip_hover));
    }
    p.text_full(l, "\u{00D7}", cb.x + cb.w * 0.5, cb.y + cb.h * 0.5, 18.0 * s, th.text_dim, 500, f32::INFINITY, Align::Center, None);
    p.hits.push(Hit { rect: cb, action: Action::ClosePreview(w) });

    let head_h = 64.0 * s;
    let foot_h = 38.0 * s;
    let body = Rect::new(r.x + pad, r.y + head_h, r.w - pad * 2.0, r.h - head_h - foot_h);
    p.shape(l, Shape::solid(Rect::new(r.x + pad, r.y + head_h - 4.0 * s, r.w - pad * 2.0, 1.0), 0.0, th.hairline));

    // Footer line.
    let mut foot = format!("{} {}", human_size(target.allocated.max(target.logical)), if target.is_dir { "in folder" } else { "" });
    if !target.is_dir {
        foot = human_size(target.logical);
    }
    if target.modified > 0 {
        foot.push_str(&format!("  \u{00B7}  modified {}", crate::model::ago_string(target.modified, now)));
    }
    let foot_y = r.bottom() - foot_h * 0.5;
    p.shape(l, Shape::solid(Rect::new(r.x + pad, r.bottom() - foot_h, r.w - pad * 2.0, 1.0), 0.0, th.hairline));
    p.text_full(l, &foot, r.x + pad, foot_y, 12.0 * s, th.text_dim, 400, r.w * 0.5, Align::Left, None);
    // Narrow previews (the popup) drop the hint: the popup footer already lists the keys.
    let hint = if r.w >= 520.0 * s { "Space to close" } else { "" };
    let hint_w = if hint.is_empty() { 0.0 } else { p.measure(hint, 11.5 * s, 400) + 18.0 * s };
    if !hint.is_empty() {
        p.text_full(l, hint, r.right() - pad, foot_y, 11.5 * s, th.text_faint, 400, f32::INFINITY, Align::Right, None);
    }

    match &st.data {
        PreviewData::None => centered_msg(p, l, body, "No preview"),
        PreviewData::Loading => centered_msg(p, l, body, "Loading preview..."),
        PreviewData::Error(e) => centered_msg(p, l, body, e),
        PreviewData::Meta { info } => centered_msg(p, l, body, info),
        PreviewData::Image { id, width, height, rgba, info } => {
            let (iw, ih) = (*width as f32, *height as f32);
            let avail = Rect::new(body.x, body.y + 6.0 * s, body.w, body.h - 28.0 * s);
            let k = (avail.w / iw).min(avail.h / ih).min(1.5 * s.max(1.0));
            let (dw, dh) = (iw * k, ih * k);
            let ir = Rect::new(avail.x + (avail.w - dw) * 0.5, avail.y + (avail.h - dh) * 0.5, dw, dh);
            p.scene.images.push(crate::gfx::image_data(*id, *width, *height, rgba.clone()));
            let checker = if th.dark { Rgba::new(1.0, 1.0, 1.0, 0.06) } else { Rgba::new(0.0, 0.0, 0.0, 0.06) };
            p.shape(l, Shape::image(ir, 6.0 * s, *id, checker));
            p.text_full(l, info, body.x + body.w * 0.5, body.bottom() - 8.0 * s, 11.5 * s, th.text_dim, 400, body.w, Align::Center, None);
        }
        PreviewData::Text { lines, truncated, info } => {
            let lh = 17.0 * s;
            let gutter = 40.0 * s;
            let rows_visible = (body.h / lh).floor().max(1.0) as usize;
            let max_scroll = (lines.len().saturating_sub(rows_visible)) as f32 * lh;
            let scroll = st.scroll.clamp(0.0, max_scroll);
            let first = (scroll / lh).floor() as usize;
            let code_bg = if th.dark { Rgba::new(0.0, 0.0, 0.0, 0.22) } else { Rgba::new(1.0, 1.0, 1.0, 0.45) };
            p.shape(l, Shape::solid(body.inset(0.0), 6.0 * s, code_bg));
            let clip = body;
            for (k, line) in lines.iter().enumerate().skip(first).take(rows_visible + 1) {
                let y = body.y + 8.0 * s + k as f32 * lh - scroll + lh * 0.5;
                if y > body.bottom() {
                    break;
                }
                p.mono_full(l, &(k + 1).to_string(), body.x + gutter - 8.0 * s, y, 11.0 * s, th.text_faint, gutter, Align::Right, Some(clip));
                p.mono_full(l, line, body.x + gutter + 6.0 * s, y, 12.0 * s, th.text, body.w - gutter - 14.0 * s, Align::Left, Some(clip));
            }
            // The size is already in the footer on the left.
            let _ = info;
            let note = if *truncated {
                format!("first {} lines", lines.len().min(MAX_TEXT_LINES))
            } else {
                format!("{} lines", lines.len())
            };
            p.text_full(l, &note, r.right() - pad - hint_w, foot_y, 11.5 * s, th.text_dim, 400, 220.0 * s, Align::Right, None);
        }
        PreviewData::Folder { tree } => {
            let root = &tree.root;
            let total = root.node.allocated.max(1) as f64;
            let mut y = body.y + 24.0 * s;
            p.text_full(l, &human_size(root.node.allocated), body.x, y, 26.0 * s, th.text, 650, body.w, Align::Left, None);
            y += 28.0 * s;
            p.text_full(
                l,
                &format!("{} files  \u{00B7}  {} folders  \u{00B7}  {} logical", human_count(root.node.files), human_count(root.node.dirs), human_size(root.node.logical)),
                body.x,
                y,
                12.5 * s,
                th.text_dim,
                400,
                body.w,
                Align::Left,
                None,
            );
            y += 30.0 * s;
            p.text_full(l, "Largest inside", body.x, y, 11.5 * s, th.text_faint, 600, body.w, Align::Left, None);
            y += 20.0 * s;
            for c in root.children.iter().take(8) {
                if y + 30.0 * s > body.bottom() {
                    break;
                }
                let k = kind_of_name(&c.node.name, c.node.is_dir);
                let col = Rgba::hex(k.color());
                let frac = (c.node.allocated as f64 / total).clamp(0.0, 1.0) as f32;
                let sz = human_size(c.node.allocated);
                let pct = human_percent(c.node.allocated as f64 / total);
                p.text_full(l, &c.node.name, body.x, y, 13.0 * s, th.text, 600, body.w - 150.0 * s, Align::Left, None);
                p.text_full(l, &format!("{sz}  {pct}"), body.right(), y, 12.0 * s, th.text_dim, 500, f32::INFINITY, Align::Right, None);
                let bar = Rect::new(body.x, y + 11.0 * s, body.w, 5.0 * s);
                p.shape(l, Shape::solid(bar, 2.5 * s, th.chip_hover));
                p.shape(l, Shape::solid(Rect::new(bar.x, bar.y, (bar.w * frac).max(3.0 * s), bar.h), 2.5 * s, col));
                y += 38.0 * s;
            }
            if root.children.is_empty() {
                centered_msg(p, l, Rect::new(body.x, y, body.w, 60.0 * s), "Empty folder");
            }
        }
    }
}
