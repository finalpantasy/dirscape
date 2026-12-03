//! The UI controller: state, input, backend traffic, animation. Drawing lives in `draw`.
//! Nothing here touches winit or wgpu, so it runs (and is tested) headless.

pub mod colors;
mod disks;
mod draw;
pub mod field;
mod input;
mod panels;
pub mod preview;
pub mod theme;
#[cfg(test)]
mod tests;

use crate::engine::{Backend, BackendOptions, Cmd, Msg, SearchTarget, SourceInfo};
use crate::layout::{SunburstLayout, TreemapLayout};
use crate::model::{Arena, key_of, parent_of};
use crate::scene::Rect;
use colors::ColorMode;
use dirscape_proto::{
    NodeDto, SearchRequest, SizeBasis, StatusResponse, TopKind, TopRequest, TreeRequest, VolumeState,
};
use field::TextField;
use preview::{PreviewData, PreviewResult, PreviewWorker};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use theme::Theme;

pub use disks::DiskPanel;
pub use input::{Btn, Input, Key, Mods};

/// What the main window shows: the file explorer or the read-only disk panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Explore,
    Disks,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WinKind {
    Main,
    Popup,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewMode {
    Treemap,
    Sunburst,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    Canvas,
    Field,
    List,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SideTab {
    Files,
    Folders,
}

/// What the app shell has to do after an input or a tick.
#[derive(Clone, Debug, PartialEq)]
pub enum UiOut {
    ShowMain,
    HidePopup,
    Reveal(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Noop,
    Back,
    Up,
    Navigate(String),
    Basis(SizeBasis),
    View(ViewMode),
    Color(ColorMode),
    SinceCycle,
    Tab(SideTab),
    Top(usize),
    Result(WinKind, usize),
    FocusField,
    ClearQuery,
    ClosePreview(WinKind),
    Rescan,
    OpenInMain(WinKind),
    /// Switch between the explorer and the Disks panel.
    Mode(Mode),
    /// Select a disk in the Disks panel (read-only: this never changes a disk).
    DiskSelect(usize),
    DiskRefresh,
}

#[derive(Clone, Debug)]
pub struct Hit {
    pub rect: Rect,
    pub action: Action,
}

pub struct PreviewState {
    pub open: bool,
    pub target: Option<NodeDto>,
    pub data: PreviewData,
    pub seq: u64,
    pub scroll: f32,
}

impl Default for PreviewState {
    fn default() -> Self {
        PreviewState { open: false, target: None, data: PreviewData::None, seq: 0, scroll: 0.0 }
    }
}

#[derive(Default)]
pub struct SearchState {
    pub field: TextField,
    pub results: Vec<NodeDto>,
    pub total: u64,
    pub elapsed_us: u64,
    pub loading: bool,
    pub error: Option<String>,
    pub sel: usize,
    pub scroll: f32,
    pub seq: u64,
    pub sel_seen: Option<usize>,
    pub preview: PreviewState,
}

impl SearchState {
    pub fn query(&self) -> &str {
        self.field.text.trim()
    }
    pub fn active(&self) -> bool {
        !self.query().is_empty()
    }
}

pub struct PopupState {
    pub visible: bool,
    pub search: SearchState,
    pub list_focus: bool,
    pub hits: Vec<Hit>,
    pub mouse: (f32, f32),
    pub size: (f32, f32),
    pub scale: f32,
}

/// Interpolation source for one node while a zoom is animating.
#[derive(Clone, Copy)]
pub struct From4 {
    pub rect: [f32; 4],
    pub cush: [f32; 4],
}

pub struct Transition {
    pub start: f32,
    pub dur: f32,
    pub tiles: HashMap<u64, From4>,
    pub arcs: HashMap<u64, [f32; 4]>,
    /// Old tiles that are not in the new tree: they fade out where they were.
    pub ghosts: Vec<(From4, [f32; 3])>,
}

pub struct UiOptions {
    pub path: Option<PathBuf>,
    pub force_local: bool,
    pub persist: bool,
}

pub struct Ui {
    pub backend: Backend,
    pw: PreviewWorker,
    pub theme: Theme,
    pub os_glass: bool,
    pub t: f32,
    pub now_micros: i64,
    pub scale: f32,
    pub size: (f32, f32),
    pub mods: Mods,

    pub source: Option<SourceInfo>,
    pub status: Option<StatusResponse>,
    status_due: f32,
    status_sig: u64,
    was_scanning: bool,

    // Data for the treemap / sunburst.
    pub cur: Option<String>,
    pub home_root: Option<String>,
    pub arena: Arena,
    pub arena_gen: u64,
    pub basis: SizeBasis,
    pub view: ViewMode,
    pub color_mode: ColorMode,
    pub since_idx: usize,
    pub history: Vec<Option<String>>,
    tree_gen: u64,
    pub tree_loading: bool,
    pub tree_err: Option<String>,
    pub top: Vec<NodeDto>,
    top_gen: u64,
    pub side_tab: SideTab,
    pub side_scroll: f32,
    pub tree_elapsed_us: u64,

    // Cached layouts.
    pub(crate) layout: Option<TreemapLayout>,
    pub(crate) layout_sig: (u64, i32, i32, i32, i32),
    pub(crate) sun: Option<SunburstLayout>,
    pub(crate) sun_sig: (u64, i32, i32, i32, i32),
    pub trans: Option<Transition>,
    pub color_anim_start: f32,
    pub color_anim_from: ColorMode,

    // Interaction.
    pub mouse: (f32, f32),
    pub mouse_inside: bool,
    pub hover: Option<u32>,
    pub hover_row: Option<usize>,
    pub hover_result: Option<usize>,
    pub selected: Option<u64>,
    pub pending_select: Option<String>,
    pub focus: Focus,
    pub search: SearchState,
    pub popup: PopupState,
    pub hits: Vec<Hit>,
    pub(crate) wheel_cooldown: f32,
    pub(crate) canvas_rect: Rect,
    pub(crate) side_rect: Rect,
    pub(crate) preview_rect: Rect,
    gen_counter: u64,
    out: Vec<UiOut>,
    wake: Arc<dyn Fn() + Send + Sync>,
    pub mode: Mode,
    pub disks: DiskPanel,
}

impl Ui {
    pub fn new(opts: UiOptions, wake: Arc<dyn Fn() + Send + Sync>, dark: bool) -> Ui {
        let backend = Backend::start(
            BackendOptions { path: opts.path, force_local: opts.force_local, persist: opts.persist },
            wake.clone(),
        );
        let pw = PreviewWorker::start(wake.clone());
        Ui {
            backend,
            pw,
            theme: Theme::new(dark, None),
            os_glass: false,
            t: 0.0,
            now_micros: now_micros(),
            scale: 1.0,
            size: (1280.0, 800.0),
            mods: Mods::default(),
            source: None,
            status: None,
            status_due: 0.0,
            status_sig: 0,
            was_scanning: false,
            cur: None,
            home_root: None,
            arena: Arena::default(),
            arena_gen: 0,
            basis: SizeBasis::Allocated,
            view: ViewMode::Treemap,
            color_mode: ColorMode::Type,
            since_idx: 1,
            history: Vec::new(),
            tree_gen: 0,
            tree_loading: false,
            tree_err: None,
            top: Vec::new(),
            top_gen: 0,
            side_tab: SideTab::Files,
            side_scroll: 0.0,
            tree_elapsed_us: 0,
            layout: None,
            layout_sig: (0, 0, 0, 0, 0),
            sun: None,
            sun_sig: (0, 0, 0, 0, 0),
            trans: None,
            color_anim_start: -10.0,
            color_anim_from: ColorMode::Type,
            mouse: (-1.0, -1.0),
            mouse_inside: false,
            hover: None,
            hover_row: None,
            hover_result: None,
            selected: None,
            pending_select: None,
            focus: Focus::Canvas,
            search: SearchState::default(),
            popup: PopupState {
                visible: false,
                search: SearchState::default(),
                list_focus: false,
                hits: Vec::new(),
                mouse: (-1.0, -1.0),
                size: (640.0, 120.0),
                scale: 1.0,
            },
            hits: Vec::new(),
            wheel_cooldown: 0.0,
            canvas_rect: Rect::new(0.0, 0.0, 1.0, 1.0),
            side_rect: Rect::new(0.0, 0.0, 0.0, 0.0),
            preview_rect: Rect::new(0.0, 0.0, 0.0, 0.0),
            gen_counter: 1,
            out: Vec::new(),
            wake,
            mode: Mode::Explore,
            disks: DiskPanel::new(crate::diskdata::system_reader()),
        }
    }

    pub fn take_out(&mut self) -> Vec<UiOut> {
        std::mem::take(&mut self.out)
    }

    pub fn set_theme(&mut self, dark: bool, accent: Option<crate::scene::Rgba>) {
        self.theme = Theme::new(dark, accent);
    }

    pub fn set_time(&mut self, t: f32) {
        self.t = t;
        self.now_micros = now_micros();
    }

    fn next_gen(&mut self) -> u64 {
        self.gen_counter += 1;
        self.gen_counter
    }

    // ---- derived state -------------------------------------------------------------------

    pub fn scanning(&self) -> bool {
        self.status.as_ref().is_some_and(|s| {
            s.volumes.iter().any(|v| matches!(v.state, VolumeState::Scanning { .. } | VolumeState::CatchingUp))
        })
    }

    /// (entries, bytes) while a scan is running.
    pub fn scan_progress(&self) -> Option<(u64, u64)> {
        let s = self.status.as_ref()?;
        s.volumes.iter().find_map(|v| match v.state {
            VolumeState::Scanning { entries, bytes } => Some((entries, bytes)),
            _ => None,
        })
    }

    pub fn can_up(&self) -> bool {
        match (&self.cur, &self.home_root) {
            (Some(c), Some(h)) => c != h && parent_of(c).is_some(),
            _ => false,
        }
    }

    pub fn can_back(&self) -> bool {
        !self.history.is_empty()
    }

    pub fn since_days(&self) -> i64 {
        colors::SINCE_DAYS[self.since_idx % colors::SINCE_DAYS.len()]
    }

    /// True while something on screen is moving and frames should keep coming.
    pub fn animating(&self) -> bool {
        let tr = self.trans.as_ref().is_some_and(|t| self.t - t.start < t.dur + 0.05);
        let col = self.t - self.color_anim_start < 0.3;
        if self.mode == Mode::Disks {
            return self.disks.loading;
        }
        tr || col || self.tree_loading || self.scanning() || self.arena.is_empty()
    }

    /// True when the caret should blink (a field has focus).
    pub fn caret_active(&self) -> bool {
        self.focus != Focus::Canvas || self.popup.visible
    }

    pub fn main_resize(&mut self, w: f32, h: f32, scale: f32) {
        self.size = (w, h);
        self.scale = scale;
    }

    pub fn popup_resize(&mut self, w: f32, h: f32, scale: f32) {
        self.popup.size = (w, h);
        self.popup.scale = scale;
    }

    // ---- backend requests ----------------------------------------------------------------

    pub fn request_tree(&mut self) {
        let seq = self.next_gen();
        self.tree_gen = seq;
        self.tree_loading = true;
        self.backend.send(Cmd::Tree {
            seq,
            req: TreeRequest { path: self.cur.clone(), depth: 5, max_children: 40, by: self.basis, min_bytes: 0 },
        });
        self.request_top();
    }

    pub fn request_top(&mut self) {
        let seq = self.next_gen();
        self.top_gen = seq;
        let kind = if self.side_tab == SideTab::Files { TopKind::Files } else { TopKind::Dirs };
        self.backend.send(Cmd::Top {
            seq,
            req: TopRequest { path: self.cur.clone(), count: 60, by: self.basis, kind },
        });
    }

    /// Change the shown folder. `record` pushes the current one on the back stack.
    pub fn navigate(&mut self, path: Option<String>, record: bool) {
        if record && self.cur != path {
            self.history.push(self.cur.clone());
            if self.history.len() > 64 {
                self.history.remove(0);
            }
        }
        self.cur = path;
        self.hover = None;
        self.side_scroll = 0.0;
        self.request_tree();
    }

    pub fn go_up(&mut self) {
        if !self.can_up() {
            return;
        }
        if let Some(p) = self.cur.as_deref().and_then(parent_of) {
            // Keep the folder we came from selected so the zoom-out reads as a zoom-out.
            self.pending_select = self.cur.clone();
            self.navigate(Some(p), true);
        }
    }

    pub fn go_back(&mut self) {
        if let Some(prev) = self.history.pop() {
            self.navigate(prev, false);
        }
    }

    pub fn set_basis(&mut self, b: SizeBasis) {
        if self.basis != b {
            self.basis = b;
            self.request_tree();
        }
    }

    pub fn set_color_mode(&mut self, m: ColorMode) {
        if self.color_mode != m {
            self.color_anim_from = self.color_mode;
            self.color_anim_start = self.t;
            self.color_mode = m;
        }
    }

    pub fn rescan(&mut self) {
        self.backend.send(Cmd::Rescan);
        self.status_due = 0.0;
    }

    pub fn set_root(&mut self, root: PathBuf) {
        self.arena = Arena::default();
        self.layout = None;
        self.sun = None;
        self.cur = None;
        self.home_root = None;
        self.history.clear();
        self.status = None;
        self.backend.send(Cmd::SetRoot(root));
    }

    // ---- search --------------------------------------------------------------------------

    pub(crate) fn search_state(&mut self, w: WinKind) -> &mut SearchState {
        match w {
            WinKind::Main => &mut self.search,
            WinKind::Popup => &mut self.popup.search,
        }
    }

    /// The query text changed: ask the backend (or clear instantly when empty).
    pub(crate) fn query_changed(&mut self, w: WinKind) {
        let seq = self.next_gen();
        let target = if w == WinKind::Main { SearchTarget::Main } else { SearchTarget::Popup };
        let limit = if w == WinKind::Main { 120 } else { 40 };
        let q = self.search_state(w).query().to_string();
        let st = self.search_state(w);
        st.seq = seq;
        st.sel = 0;
        st.scroll = 0.0;
        st.error = None;
        if q.is_empty() {
            st.results.clear();
            st.total = 0;
            st.loading = false;
            st.preview.open = false;
            return;
        }
        st.loading = true;
        self.backend.send(Cmd::Search { seq, target, req: SearchRequest { limit, ..SearchRequest::new(q) } });
    }

    /// Point the preview at the selected result (when open).
    pub(crate) fn sync_preview_to_selection(&mut self, w: WinKind) {
        let st = self.search_state(w);
        if !st.preview.open {
            return;
        }
        if let Some(n) = st.results.get(st.sel).cloned() {
            self.load_preview(w, n);
        }
    }

    pub(crate) fn load_preview(&mut self, w: WinKind, node: NodeDto) {
        let seq = self.next_gen();
        let is_dir = node.is_dir;
        let path = node.path.clone();
        {
            let st = self.search_state(w);
            if st.preview.target.as_ref().map(|t| &t.path) == Some(&path) && !matches!(st.preview.data, PreviewData::Error(_)) {
                st.preview.open = true;
                return;
            }
            st.preview.open = true;
            st.preview.seq = seq;
            st.preview.target = Some(node);
            st.preview.scroll = 0.0;
            st.preview.data = PreviewData::Loading;
        }
        if is_dir {
            self.backend.send(Cmd::Folder { seq, path });
        } else {
            self.pw.request(seq, path);
        }
    }

    // ---- backend replies -----------------------------------------------------------------

    /// Drain backend and preview replies. True when anything changed.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        while let Ok(m) = self.backend.rx.try_recv() {
            changed = true;
            self.on_msg(m);
        }
        while let Ok(r) = self.pw.rx.try_recv() {
            changed = true;
            self.on_preview(r);
        }
        changed |= self.poll_disks();
        changed
    }

    /// Periodic work: refresh status (faster while scanning). Returns true if a request went out.
    pub fn tick(&mut self) -> bool {
        self.tick_disks();
        if self.t >= self.status_due && self.source.is_some() {
            let busy = self.scanning() || self.arena.is_empty();
            self.status_due = self.t + if busy { 0.35 } else { 2.5 };
            self.backend.send(Cmd::Status);
            return true;
        }
        false
    }

    fn on_msg(&mut self, m: Msg) {
        match m {
            Msg::Source(info) => {
                self.source = Some(info);
                self.status_due = 0.0;
                self.request_tree();
            }
            Msg::Status(Ok(s)) => {
                let sig = s.volumes.iter().fold(0u64, |a, v| {
                    a.wrapping_mul(31).wrapping_add(v.entries ^ v.allocated.rotate_left(7) ^ (v.last_change_at as u64))
                });
                self.status = Some(s);
                let scanning = self.scanning();
                let finished = self.was_scanning && !scanning;
                self.was_scanning = scanning;
                if !scanning && !self.tree_loading && (self.arena.is_empty() || finished || sig != self.status_sig) {
                    if sig != self.status_sig || finished || self.arena.is_empty() {
                        self.status_sig = sig;
                        self.request_tree();
                    }
                }
                if scanning {
                    self.status_sig = sig;
                }
            }
            Msg::Status(Err(_)) => {}
            Msg::Tree { seq, result } => {
                if seq != self.tree_gen {
                    return;
                }
                self.tree_loading = false;
                match result {
                    Ok(t) => {
                        self.tree_elapsed_us = t.elapsed_us;
                        self.install_tree(&t.root);
                    }
                    Err(e) => {
                        self.tree_err = Some(e);
                    }
                }
            }
            Msg::Top { seq, result } => {
                if seq == self.top_gen {
                    if let Ok(t) = result {
                        self.top = t.items;
                    }
                }
            }
            Msg::Search { seq, target, result } => {
                let w = if target == SearchTarget::Main { WinKind::Main } else { WinKind::Popup };
                let first_of_new = {
                    let st = self.search_state(w);
                    if seq != st.seq {
                        return;
                    }
                    st.loading = false;
                    match result {
                        Ok(r) => {
                            st.results = r.hits;
                            st.total = r.total_matches;
                            st.elapsed_us = r.elapsed_us;
                            st.error = None;
                        }
                        Err(e) => {
                            st.results.clear();
                            st.total = 0;
                            st.error = Some(e);
                        }
                    }
                    st.sel = st.sel.min(st.results.len().saturating_sub(1));
                    st.preview.open
                };
                if first_of_new {
                    self.sync_preview_to_selection(w);
                }
            }
            Msg::Folder { seq, path: _, result } => {
                for w in [WinKind::Main, WinKind::Popup] {
                    let st = self.search_state(w);
                    if st.preview.seq == seq {
                        st.preview.data = match &result {
                            Ok(t) => PreviewData::Folder { tree: Box::new(t.clone()) },
                            Err(e) => PreviewData::Error(e.clone()),
                        };
                    }
                }
            }
        }
    }

    fn on_preview(&mut self, r: PreviewResult) {
        for w in [WinKind::Main, WinKind::Popup] {
            let st = self.search_state(w);
            if st.preview.seq == r.seq {
                st.preview.data = r.data.clone();
            }
        }
    }

    /// Swap in a new arena and set up the zoom transition from the previous layout.
    fn install_tree(&mut self, root: &dirscape_proto::TreeNode) {
        let new_arena = Arena::from_tree(root, self.basis);
        let mut tiles = HashMap::new();
        let mut arcs = HashMap::new();
        let mut ghosts = Vec::new();
        if let Some(l) = &self.layout {
            let new_keys: std::collections::HashSet<u64> = new_arena.nodes.iter().map(|n| n.key).collect();
            for (i, r) in l.rects.iter().enumerate() {
                if r.placed {
                    tiles.insert(self.arena.nodes[i].key, From4 { rect: r.rect, cush: r.cush });
                }
            }
            for &i in &l.leaves {
                let n = &self.arena.nodes[i as usize];
                if !new_keys.contains(&n.key) {
                    let r = &l.rects[i as usize];
                    let c = colors::node_color(n, self.color_mode, self.now_micros, self.since_days(), self.theme.accent);
                    ghosts.push((From4 { rect: r.rect, cush: r.cush }, c.rgb()));
                }
            }
        }
        if let Some(s) = &self.sun {
            for a in &s.arcs {
                arcs.insert(self.arena.nodes[a.node as usize].key, [a.a0, a.a1, a.r0, a.r1]);
            }
        }
        let had_old = !tiles.is_empty() || !arcs.is_empty();
        self.trans = if had_old { Some(Transition { start: self.t, dur: 0.46, tiles, arcs, ghosts }) } else { None };

        self.cur = Some(new_arena.root().path.clone());
        if self.home_root.is_none() {
            self.home_root = self.cur.clone();
        }
        self.arena = new_arena;
        self.arena_gen += 1;
        self.layout = None;
        self.sun = None;
        self.tree_err = None;
        self.hover = None;
        if let Some(p) = self.pending_select.take() {
            self.selected = Some(key_of(&p));
        }
    }

    /// Jump to a search result or list entry: folders open, files open their folder and get selected.
    pub fn goto_node(&mut self, n: &NodeDto) {
        if n.is_dir {
            self.pending_select = None;
            self.navigate(Some(n.path.clone()), true);
        } else if let Some(p) = parent_of(&n.path) {
            self.pending_select = Some(n.path.clone());
            if self.cur.as_deref() == Some(p.as_str()) {
                self.selected = Some(key_of(&n.path));
            } else {
                self.navigate(Some(p), true);
            }
        }
    }

    /// Desired popup size in logical pixels.
    pub fn popup_logical_size(&self) -> (f32, f32) {
        let st = &self.popup.search;
        let rows = st.results.len().min(7) as f32;
        let mut h = 60.0;
        if st.active() {
            h += if st.results.is_empty() { 56.0 } else { rows * 46.0 + 8.0 };
        } else {
            h += 8.0;
        }
        h += 34.0;
        let mut w = 640.0;
        if st.preview.open {
            w += 420.0;
            h = h.max(400.0);
        }
        (w, h)
    }

    pub fn popup_show(&mut self) {
        self.popup.visible = true;
        self.popup.search = SearchState::default();
        self.popup.list_focus = false;
    }

    pub fn popup_hide(&mut self) {
        self.popup.visible = false;
    }
}

pub fn now_micros() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0)
}
