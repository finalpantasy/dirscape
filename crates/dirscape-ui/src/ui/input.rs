//! Input events (already translated from winit) and what they do.

use super::*;
use crate::model::kind_of_name;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Escape,
    Enter,
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Home,
    End,
    Backspace,
    Delete,
    Tab,
    Space,
    /// A letter or symbol pressed together with Ctrl or Cmd.
    Char(char),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mods {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub logo: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Btn {
    Left,
    Right,
    Back,
    Other,
}

#[derive(Clone, Debug)]
pub enum Input {
    Move(f32, f32),
    Leave,
    Down(f32, f32, Btn),
    /// Wheel at a point; positive `dy` scrolls up / away from the user.
    Wheel(f32, f32, f32),
    Key(Key, Mods),
    Text(String),
    Mods(Mods),
}

fn node_dto_of(a: &crate::model::ANode) -> NodeDto {
    NodeDto {
        volume: 0,
        path: a.path.clone(),
        name: a.name.clone(),
        is_dir: a.is_dir,
        logical: a.logical,
        allocated: a.allocated,
        files: a.files,
        dirs: a.dirs,
        modified: a.modified,
        created: 0,
        flags: a.flags,
        score: 0,
    }
}

impl Ui {
    /// Handle one input event. Returns true when a redraw is needed.
    pub fn input(&mut self, win: WinKind, ev: Input) -> bool {
        if let Input::Mods(m) = ev {
            self.mods = m;
            return false;
        }
        match win {
            WinKind::Main => self.input_main(ev),
            WinKind::Popup => self.input_popup(ev),
        }
    }

    fn input_main(&mut self, ev: Input) -> bool {
        match ev {
            Input::Move(x, y) => {
                self.mouse = (x, y);
                self.mouse_inside = true;
                true
            }
            Input::Leave => {
                self.mouse_inside = false;
                self.hover = None;
                self.hover_row = None;
                self.hover_result = None;
                true
            }
            Input::Down(x, y, btn) => {
                self.mouse = (x, y);
                self.mouse_inside = true;
                self.click_main(x, y, btn);
                true
            }
            Input::Wheel(x, y, dy) => {
                self.mouse = (x, y);
                self.wheel_main(x, y, dy);
                true
            }
            Input::Key(k, m) => {
                self.key_main(k, m);
                true
            }
            Input::Text(s) => {
                if self.mode == Mode::Disks {
                    return false;
                }
                if self.focus != Focus::Field {
                    if s.trim().is_empty() {
                        return false;
                    }
                    self.focus = Focus::Field;
                }
                if self.search.field.insert(&s) {
                    self.query_changed(WinKind::Main);
                }
                true
            }
            Input::Mods(_) => false,
        }
    }

    // ---- main: mouse ---------------------------------------------------------------------

    fn click_main(&mut self, x: f32, y: f32, btn: Btn) {
        match btn {
            Btn::Back => return self.go_back(),
            Btn::Right => {
                if self.canvas_rect.contains(x, y) {
                    self.go_up();
                }
                return;
            }
            Btn::Other => return,
            Btn::Left => {}
        }
        let hit = self.hits.iter().rev().find(|h| h.rect.contains(x, y)).map(|h| h.action.clone());
        if let Some(a) = hit {
            self.run_action(WinKind::Main, a);
            return;
        }
        if self.canvas_rect.contains(x, y) {
            self.focus = Focus::Canvas;
            self.click_canvas(x, y);
        }
    }

    fn click_canvas(&mut self, x: f32, y: f32) {
        let Some(idx) = self.canvas_node_at(x, y) else { return };
        let chain = self.arena.chain(idx);
        let n = &self.arena.nodes[idx as usize];
        if n.other {
            return;
        }
        // The click target is the top-level tile under the root: folders open, files get selected.
        let target = chain.get(1).copied().unwrap_or(idx);
        let t = &self.arena.nodes[target as usize];
        if t.other {
            return;
        }
        if t.is_dir && !t.children.is_empty() || (t.is_dir && target == idx) {
            let p = t.path.clone();
            self.selected = None;
            self.navigate(Some(p), true);
        } else if t.is_dir {
            // An empty or collapsed folder: select it.
            self.selected = Some(t.key);
        } else {
            let key = t.key;
            if self.selected == Some(key) {
                let p = t.path.clone();
                self.out.push(UiOut::Reveal(p));
            }
            self.selected = Some(key);
        }
    }

    fn wheel_main(&mut self, x: f32, y: f32, dy: f32) {
        if self.mode == Mode::Disks {
            return self.wheel_disks(x, y, dy);
        }
        let step = 54.0 * self.scale;
        if self.search.preview.open && self.preview_rect.contains(x, y) {
            self.search.preview.scroll = (self.search.preview.scroll - dy * step).max(0.0);
        } else if self.side_rect.contains(x, y) {
            if self.search.active() {
                self.search.scroll = (self.search.scroll - dy * step).max(0.0);
            } else {
                self.side_scroll = (self.side_scroll - dy * step).max(0.0);
            }
        } else if self.canvas_rect.contains(x, y) && self.t >= self.wheel_cooldown {
            if dy > 0.0 {
                if let Some(idx) = self.canvas_node_at(x, y) {
                    let chain = self.arena.chain(idx);
                    if let Some(&t) = chain.get(1) {
                        let n = &self.arena.nodes[t as usize];
                        if n.is_dir && !n.other {
                            let p = n.path.clone();
                            self.navigate(Some(p), true);
                            self.wheel_cooldown = self.t + 0.4;
                        }
                    }
                }
            } else if dy < 0.0 && self.can_up() {
                self.go_up();
                self.wheel_cooldown = self.t + 0.4;
            }
        }
    }

    pub(crate) fn run_action(&mut self, _w: WinKind, a: Action) {
        match a {
            Action::Noop => {}
            Action::Back => self.go_back(),
            Action::Up => self.go_up(),
            Action::Navigate(p) => {
                self.selected = None;
                self.navigate(Some(p), true)
            }
            Action::Basis(b) => self.set_basis(b),
            Action::View(v) => {
                if self.view != v {
                    self.view = v;
                    self.trans = None;
                }
            }
            Action::Color(m) => self.set_color_mode(m),
            Action::SinceCycle => {
                self.since_idx = (self.since_idx + 1) % colors::SINCE_DAYS.len();
                self.color_anim_from = self.color_mode;
                self.color_anim_start = self.t;
            }
            Action::Tab(t) => {
                if self.side_tab != t {
                    self.side_tab = t;
                    self.side_scroll = 0.0;
                    self.request_top();
                }
            }
            Action::Top(i) => {
                if let Some(n) = self.top.get(i).cloned() {
                    self.goto_node(&n);
                }
            }
            Action::Result(win, i) => {
                let n = {
                    let st = self.search_state(win);
                    st.sel = i;
                    st.results.get(i).cloned()
                };
                if let Some(n) = n {
                    if win == WinKind::Popup {
                        self.open_in_main(&n);
                    } else {
                        self.goto_node(&n);
                        self.sync_preview_to_selection(win);
                    }
                }
            }
            Action::FocusField => {
                self.focus = Focus::Field;
                self.search.field.select_all = false;
            }
            Action::ClearQuery => {
                self.search.field.clear();
                self.query_changed(WinKind::Main);
                self.focus = Focus::Canvas;
            }
            Action::ClosePreview(win) => self.search_state(win).preview.open = false,
            Action::Rescan => self.rescan(),
            Action::Mode(m) => self.set_mode(m),
            a @ (Action::DiskSelect(_) | Action::DiskRefresh) => self.disk_action(a),
            Action::OpenInMain(win) => {
                let n = {
                    let st = self.search_state(win);
                    st.results.get(st.sel).cloned()
                };
                if let Some(n) = n {
                    self.open_in_main(&n);
                }
            }
        }
    }

    fn open_in_main(&mut self, n: &NodeDto) {
        self.goto_node(n);
        self.out.push(UiOut::ShowMain);
        self.out.push(UiOut::HidePopup);
    }

    // ---- main: keyboard ------------------------------------------------------------------

    fn key_main(&mut self, key: Key, m: Mods) {
        let cmd = m.ctrl || m.logo;
        if self.mode == Mode::Disks {
            return self.key_disks(key, m);
        }
        if let Key::Char(c) = key {
            if cmd {
                match c.to_ascii_lowercase() {
                    'f' | 'k' | 'l' => {
                        self.focus = Focus::Field;
                        self.search.field.select_all = !self.search.field.text.is_empty();
                    }
                    'a' if self.focus == Focus::Field => self.search.field.select_all = true,
                    'r' => self.rescan(),
                    'd' => self.set_mode(Mode::Disks),
                    _ => {}
                }
            }
            return;
        }
        match self.focus {
            Focus::Field | Focus::List => self.key_search(WinKind::Main, key, m),
            Focus::Canvas => self.key_canvas(key, m),
        }
    }

    fn key_canvas(&mut self, key: Key, m: Mods) {
        match key {
            Key::Space => self.toggle_preview(WinKind::Main),
            Key::Backspace => self.go_up(),
            Key::Left if m.alt => self.go_back(),
            Key::Up if m.alt => self.go_up(),
            Key::Escape => {
                if self.search.preview.open {
                    self.search.preview.open = false;
                } else if self.selected.is_some() {
                    self.selected = None;
                } else {
                    self.go_up();
                }
            }
            Key::Enter => {
                let target = self.hover.or_else(|| self.selected.and_then(|k| self.arena.find_key(k)));
                if let Some(i) = target {
                    let n = &self.arena.nodes[i as usize];
                    if !n.other {
                        let p = n.path.clone();
                        if n.is_dir && i != 0 {
                            self.navigate(Some(p), true);
                        } else if !n.is_dir {
                            self.out.push(UiOut::Reveal(p));
                        }
                    }
                }
            }
            Key::Tab => {
                self.focus = Focus::Field;
            }
            _ => {}
        }
    }

    /// Keys while the search field or result list has focus (main and popup share this).
    pub(crate) fn key_search(&mut self, w: WinKind, key: Key, m: Mods) {
        let list_focus = match w {
            WinKind::Main => self.focus == Focus::List,
            WinKind::Popup => self.popup.list_focus,
        };
        let cmd = m.ctrl || m.logo;
        let set_list = |ui: &mut Ui, on: bool| match w {
            WinKind::Main => ui.focus = if on { Focus::List } else { Focus::Field },
            WinKind::Popup => ui.popup.list_focus = on,
        };
        match key {
            Key::Escape => {
                let st = self.search_state(w);
                if st.preview.open {
                    st.preview.open = false;
                } else if list_focus {
                    set_list(self, false);
                } else if st.active() {
                    st.field.clear();
                    self.query_changed(w);
                    if w == WinKind::Main {
                        self.focus = Focus::Canvas;
                    }
                } else if w == WinKind::Popup {
                    self.out.push(UiOut::HidePopup);
                } else {
                    self.focus = Focus::Canvas;
                }
            }
            Key::Enter => {
                let n = {
                    let st = self.search_state(w);
                    st.results.get(st.sel).cloned()
                };
                if let Some(n) = n {
                    if w == WinKind::Popup {
                        self.open_in_main(&n);
                    } else {
                        self.goto_node(&n);
                    }
                }
            }
            Key::Up | Key::Down | Key::PageUp | Key::PageDown => {
                let delta: isize = match key {
                    Key::Up => -1,
                    Key::Down => 1,
                    Key::PageUp => -8,
                    _ => 8,
                };
                let st = self.search_state(w);
                if st.results.is_empty() {
                    return;
                }
                let last = st.results.len() as isize - 1;
                st.sel = (st.sel as isize + delta).clamp(0, last) as usize;
                self.sync_preview_to_selection(w);
            }
            Key::Tab => set_list(self, !list_focus),
            Key::Space => {
                if list_focus || (self.search_state(w).field.text.is_empty() && !cmd) {
                    self.toggle_preview(w);
                } else if self.search_state(w).field.insert(" ") {
                    self.query_changed(w);
                }
            }
            Key::Backspace => {
                if list_focus {
                    set_list(self, false);
                }
                let changed = {
                    let f = &mut self.search_state(w).field;
                    if cmd { f.delete_word() } else { f.backspace() }
                };
                if changed {
                    self.query_changed(w);
                }
            }
            Key::Delete => {
                if self.search_state(w).field.delete() {
                    self.query_changed(w);
                }
            }
            Key::Left => self.search_state(w).field.left(),
            Key::Right => self.search_state(w).field.right(),
            Key::Home => self.search_state(w).field.home(),
            Key::End => self.search_state(w).field.end(),
            Key::Char(_) => {}
        }
    }

    /// Space: open, change or close the preview for the most specific thing in reach.
    pub(crate) fn toggle_preview(&mut self, w: WinKind) {
        if self.search_state(w).preview.open {
            self.search_state(w).preview.open = false;
            return;
        }
        let mut target: Option<NodeDto> = None;
        if w == WinKind::Main {
            if let Some(i) = self.hover_result {
                target = self.search.results.get(i).cloned();
            }
            if target.is_none() && !self.search.active() {
                if let Some(i) = self.hover_row {
                    target = self.top.get(i).cloned();
                }
            }
            if target.is_none() && self.focus == Focus::Canvas {
                let idx = self.hover.or_else(|| self.selected.and_then(|k| self.arena.find_key(k)));
                if let Some(i) = idx {
                    let n = &self.arena.nodes[i as usize];
                    if !n.other {
                        target = Some(node_dto_of(n));
                    }
                }
            }
        }
        if target.is_none() {
            let st = self.search_state(w);
            target = st.results.get(st.sel).cloned();
        }
        if let Some(n) = target {
            let _ = kind_of_name(&n.name, n.is_dir);
            self.load_preview(w, n);
        }
    }

    // ---- popup ---------------------------------------------------------------------------

    fn input_popup(&mut self, ev: Input) -> bool {
        match ev {
            Input::Move(x, y) => {
                self.popup.mouse = (x, y);
                true
            }
            Input::Leave => {
                self.popup.mouse = (-1.0, -1.0);
                true
            }
            Input::Down(x, y, Btn::Left) => {
                self.popup.mouse = (x, y);
                let hit = self.popup.hits.iter().rev().find(|h| h.rect.contains(x, y)).map(|h| h.action.clone());
                if let Some(a) = hit {
                    self.run_action(WinKind::Popup, a);
                }
                true
            }
            Input::Down(..) => false,
            Input::Wheel(_, _, dy) => {
                let step = 46.0 * self.popup.scale;
                if self.popup.search.preview.open && self.popup.mouse.0 > 640.0 * self.popup.scale {
                    let p = &mut self.popup.search.preview;
                    p.scroll = (p.scroll - dy * step).max(0.0);
                } else {
                    let s = &mut self.popup.search;
                    s.scroll = (s.scroll - dy * step).max(0.0);
                }
                true
            }
            Input::Key(k, m) => {
                if let Key::Char(c) = k {
                    if (m.ctrl || m.logo) && c.eq_ignore_ascii_case(&'a') {
                        self.popup.search.field.select_all = true;
                    }
                    return true;
                }
                self.key_search(WinKind::Popup, k, m);
                true
            }
            Input::Text(s) => {
                self.popup.list_focus = false;
                if self.popup.search.field.insert(&s) {
                    self.query_changed(WinKind::Popup);
                }
                true
            }
            Input::Mods(_) => false,
        }
    }
}
