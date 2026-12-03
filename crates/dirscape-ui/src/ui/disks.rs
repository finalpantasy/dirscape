//! The Disks panel: inventory, health badges and RAID status, read-only.
//!
//! Nothing in this file changes a disk. For the selected disk it shows the `ds disk ...` commands
//! a person would run in a terminal (from `dirscape_disk::hints`), with the real ids filled in;
//! the UI has no button that formats, partitions, mounts or erases, and the only actions here are
//! "select a disk", "refresh" and "switch mode".

use super::draw::{L, P};
use super::*;
use crate::diskdata::{DiskWorker, ReaderFactory, Snapshot};
use crate::model::human_size;
use crate::scene::*;
use dirscape_disk::hints;
use dirscape_disk::{Disk, HealthReport, HealthStatus, MemberState, RaidSet, Volume};

/// Height of one disk card, in logical pixels.
const CARD_H: f32 = 96.0;
const CARD_GAP: f32 = 6.0;
/// Re-read the disks this often while the panel is open (seconds).
const REFRESH_EVERY: f32 = 30.0;

pub struct DiskPanel {
    factory: ReaderFactory,
    worker: Option<DiskWorker>,
    pub snap: Option<Snapshot>,
    pub loading: bool,
    pub error: Option<String>,
    pub sel: usize,
    sel_id: Option<String>,
    /// First card shown in the list.
    pub first: usize,
    /// Cards that fit, set by the last frame.
    visible: usize,
    wheel_acc: f32,
    last_read: f32,
    pub hover: Option<usize>,
    pub list_rect: Rect,
}

impl DiskPanel {
    pub fn new(factory: ReaderFactory) -> DiskPanel {
        DiskPanel {
            factory,
            worker: None,
            snap: None,
            loading: false,
            error: None,
            sel: 0,
            sel_id: None,
            first: 0,
            visible: 1,
            wheel_acc: 0.0,
            last_read: -1000.0,
            hover: None,
            list_rect: Rect::new(0.0, 0.0, 0.0, 0.0),
        }
    }

    pub fn disks(&self) -> &[Disk] {
        self.snap.as_ref().map(|s| s.layout.disks.as_slice()).unwrap_or(&[])
    }

    pub fn selected(&self) -> Option<&Disk> {
        self.disks().get(self.sel)
    }

    fn select(&mut self, i: usize) {
        let n = self.disks().len();
        if n == 0 {
            return;
        }
        self.sel = i.min(n - 1);
        self.sel_id = self.disks().get(self.sel).map(|d| d.id.clone());
        let vis = self.visible.max(1);
        if self.sel < self.first {
            self.first = self.sel;
        } else if self.sel >= self.first + vis {
            self.first = self.sel + 1 - vis;
        }
    }
}

fn status_color(th: &Theme, st: HealthStatus) -> Rgba {
    match st {
        HealthStatus::Good => Rgba::hex(0x4cc38a),
        HealthStatus::Warning => Rgba::hex(0xe3b341),
        HealthStatus::Failing => Rgba::hex(0xf85149),
        HealthStatus::Unknown => th.text_faint,
    }
}

fn status_label(st: HealthStatus) -> &'static str {
    match st {
        HealthStatus::Good => "Good",
        HealthStatus::Warning => "Warning",
        HealthStatus::Failing => "Failing",
        HealthStatus::Unknown => "Unknown",
    }
}

/// Verdict for a disk's health entry: an error or a missing report is "unknown".
pub fn status_of(h: Option<&Result<HealthReport, String>>) -> HealthStatus {
    match h {
        Some(Ok(r)) => r.status(),
        _ => HealthStatus::Unknown,
    }
}

fn bus_text(d: &Disk) -> String {
    use dirscape_disk::{Bus, MediaKind};
    let bus = match &d.bus {
        Bus::Sata => "SATA".to_string(),
        Bus::Sas => "SAS".into(),
        Bus::Scsi => "SCSI".into(),
        Bus::Nvme => "NVMe".into(),
        Bus::Usb => "USB".into(),
        Bus::Thunderbolt => "Thunderbolt".into(),
        Bus::Sd => "SD".into(),
        Bus::Virtual => "Virtual".into(),
        Bus::Other(s) => s.clone(),
        Bus::Unknown => "Unknown bus".into(),
    };
    let media = match d.media {
        MediaKind::Rotational => "hard disk",
        MediaKind::Ssd => "SSD",
        MediaKind::Nvme => "",
        MediaKind::Unknown => "",
    };
    if media.is_empty() { bus } else { format!("{bus} {media}") }
}

fn style_text(d: &Disk) -> &'static str {
    use dirscape_disk::PartitionStyle::*;
    match d.partition_style {
        Gpt => "GPT",
        Mbr => "MBR",
        Apm => "APM",
        Raw => "No table",
        Unknown => "Unknown",
    }
}

fn role_text(d: &Disk) -> String {
    let mut v = Vec::new();
    if d.is_system {
        v.push("system");
    }
    if d.is_boot {
        v.push("boot");
    }
    if d.removable {
        v.push("removable");
    }
    if v.is_empty() { "data disk".into() } else { v.join(", ") }
}

/// A short name for a volume on a card.
fn volume_name(v: &Volume) -> String {
    if let Some(l) = v.drive_letter {
        return format!("{l}:");
    }
    if let Some(m) = v.mount_points.first() {
        return m.clone();
    }
    if !v.label.is_empty() {
        return v.label.clone();
    }
    "volume".into()
}

fn member_state(s: MemberState) -> (&'static str, Option<HealthStatus>) {
    match s {
        MemberState::Active => ("active", Some(HealthStatus::Good)),
        MemberState::Spare => ("spare", Some(HealthStatus::Good)),
        MemberState::Rebuilding => ("rebuilding", Some(HealthStatus::Warning)),
        MemberState::Faulty => ("faulty", Some(HealthStatus::Failing)),
        MemberState::Missing => ("missing", Some(HealthStatus::Failing)),
        MemberState::Removed => ("removed", Some(HealthStatus::Failing)),
        MemberState::Unknown => ("unknown", None),
    }
}

fn raid_level_text(s: &RaidSet) -> String {
    format!("{:?}", s.level).to_lowercase()
}

fn raid_kind_text(s: &RaidSet) -> &'static str {
    use dirscape_disk::RaidKind::*;
    match s.kind {
        StorageSpaces => "Storage Spaces",
        AppleRaid => "Apple RAID",
        ApfsContainer => "APFS container",
        Mdadm => "mdadm",
        Lvm => "LVM",
        Btrfs => "btrfs",
        Zfs => "ZFS",
    }
}

/// Text cut with an ellipsis so it fits `max_w`.
fn fit(p: &mut P, text: &str, size: f32, weight: u16, max_w: f32) -> String {
    if p.measure(text, size, weight) <= max_w {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let (mut lo, mut hi) = (0usize, chars.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let cand: String = chars[..mid].iter().collect::<String>() + "\u{2026}";
        if p.measure(&cand, size, weight) <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    chars[..lo].iter().collect::<String>() + "\u{2026}"
}

/// Pill with a dot and a word; returns its rect. Right edge at `right`.
fn pill(p: &mut P, l: L, right: f32, cy: f32, text: &str, col: Rgba) -> Rect {
    let s = p.s;
    let tw = p.measure(text, 11.5 * s, 650);
    let w = tw + 28.0 * s;
    let h = 20.0 * s;
    let r = Rect::new(right - w, cy - h * 0.5, w, h);
    p.shape(l, Shape::solid(r, h * 0.5, col.a(0.16)).border(col.a(0.55), 1.0));
    p.shape(l, Shape::solid(Rect::new(r.x + 9.0 * s, cy - 3.0 * s, 6.0 * s, 6.0 * s), 3.0 * s, col));
    p.text_full(l, text, r.x + 19.0 * s, cy, 11.5 * s, p.th.text, 650, f32::INFINITY, Align::Left, None);
    r
}

fn bar(p: &mut P, l: L, r: Rect, frac: f32, col: Rgba) {
    let s = p.s;
    p.shape(l, Shape::solid(r, r.h * 0.5, p.th.chip));
    let w = (r.w * frac.clamp(0.0, 1.0)).max(if frac > 0.0 { r.h } else { 0.0 });
    if w > 0.0 {
        p.shape(l, Shape::solid(Rect::new(r.x, r.y, w.min(r.w), r.h), r.h * 0.5, col));
    }
    let _ = s;
}

fn hours_text(h: u64) -> String {
    if h >= 24 * 365 {
        format!("{} h ({:.1} years)", group(h), h as f64 / (24.0 * 365.0))
    } else {
        format!("{} h", group(h))
    }
}

fn group(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

impl Ui {
    // ---- data ----------------------------------------------------------------------------

    /// Swap the data source (tests and the docs screenshot use a made-up machine). Call before the
    /// panel is first opened.
    pub fn set_disk_source(&mut self, factory: ReaderFactory) {
        self.disks = DiskPanel::new(factory);
    }

    pub fn set_mode(&mut self, m: Mode) {
        if self.mode == m {
            return;
        }
        self.mode = m;
        self.hover = None;
        self.hover_row = None;
        self.hover_result = None;
        if m == Mode::Disks {
            self.refresh_disks();
        }
    }

    /// Select a disk by position (the headless render uses this).
    pub fn select_disk(&mut self, i: usize) {
        self.disks.select(i);
    }

    pub fn refresh_disks(&mut self) {
        let wake = self.wake.clone();
        let d = &mut self.disks;
        let w = d.worker.get_or_insert_with(|| DiskWorker::start(d.factory.clone(), wake));
        w.request();
        d.loading = true;
        d.last_read = self.t;
    }

    pub(super) fn poll_disks(&mut self) -> bool {
        let mut changed = false;
        loop {
            let Some(w) = self.disks.worker.as_ref() else { break };
            let Ok(msg) = w.rx.try_recv() else { break };
            changed = true;
            let d = &mut self.disks;
            d.loading = false;
            match msg {
                Ok(snap) => {
                    d.error = None;
                    let keep = d.sel_id.as_ref().and_then(|id| snap.layout.disks.iter().position(|x| &x.id == id));
                    d.snap = Some(snap);
                    d.sel = keep.unwrap_or(0).min(d.disks().len().saturating_sub(1));
                    d.sel_id = d.disks().get(d.sel).map(|x| x.id.clone());
                    d.first = d.first.min(d.disks().len().saturating_sub(1));
                }
                Err(e) => d.error = Some(e),
            }
        }
        changed
    }

    /// Periodic re-read while the panel is open.
    pub(super) fn tick_disks(&mut self) {
        if self.mode == Mode::Disks && !self.disks.loading && self.t - self.disks.last_read > REFRESH_EVERY {
            self.refresh_disks();
        }
    }

    // ---- input ---------------------------------------------------------------------------

    pub(super) fn key_disks(&mut self, key: Key, m: Mods) {
        let cmd = m.ctrl || m.logo;
        let n = self.disks.disks().len();
        let sel = self.disks.sel;
        match key {
            Key::Char(c) if cmd => match c.to_ascii_lowercase() {
                'r' => self.refresh_disks(),
                'd' => self.set_mode(Mode::Explore),
                _ => {}
            },
            Key::Escape => self.set_mode(Mode::Explore),
            Key::Up => self.disks.select(sel.saturating_sub(1)),
            Key::Down => self.disks.select(sel + 1),
            Key::PageUp => self.disks.select(sel.saturating_sub(self.disks.visible.max(1))),
            Key::PageDown => self.disks.select(sel + self.disks.visible.max(1)),
            Key::Home => self.disks.select(0),
            Key::End => self.disks.select(n.saturating_sub(1)),
            _ => {}
        }
    }

    pub(super) fn wheel_disks(&mut self, x: f32, y: f32, dy: f32) {
        if !self.disks.list_rect.contains(x, y) {
            return;
        }
        let d = &mut self.disks;
        d.wheel_acc += dy;
        while d.wheel_acc >= 1.0 {
            d.first = d.first.saturating_sub(1);
            d.wheel_acc -= 1.0;
        }
        while d.wheel_acc <= -1.0 {
            let max_first = d.disks().len().saturating_sub(d.visible.max(1));
            d.first = (d.first + 1).min(max_first);
            d.wheel_acc += 1.0;
        }
    }

    pub(super) fn disk_action(&mut self, a: Action) {
        match a {
            Action::DiskSelect(i) => self.disks.select(i),
            Action::DiskRefresh => self.refresh_disks(),
            _ => {}
        }
    }

    // ---- drawing -------------------------------------------------------------------------

    /// Header strip for the Disks mode (the mode switch is drawn by the caller).
    pub(super) fn draw_disks_header(&mut self, p: &mut P, hdr: Rect, x: f32) {
        let s = p.s;
        let th = p.th;
        let cy = hdr.y + hdr.h * 0.5;
        let n = self.disks.disks().len();
        let title = if n == 1 { "1 disk".to_string() } else { format!("{n} disks") };
        let tw = p.text_full(L::Panels, &title, x, cy, 14.0 * s, th.text, 650, f32::INFINITY, Align::Left, None);
        let sub = "inventory, health and RAID status. Read-only.";
        p.text_full(L::Panels, sub, x + tw + 12.0 * s, cy, 12.5 * s, th.text_dim, 400, f32::INFINITY, Align::Left, None);

        let label = if self.disks.loading { "Reading..." } else { "Refresh" };
        let w = p.measure(label, 12.5 * s, 600) + 26.0 * s;
        let r = Rect::new(hdr.right() - 12.0 * s - w, cy - 14.0 * s, w, 28.0 * s);
        let hov = p.hovered(r) && !self.disks.loading;
        p.shape(L::Panels, Shape::solid(r, 8.0 * s, if hov { th.chip_hover } else { th.chip }).border(th.hairline, 1.0));
        let col = if self.disks.loading { th.text_dim } else { th.text };
        p.text_full(L::Panels, label, r.x + r.w * 0.5, cy, 12.5 * s, col, 600, f32::INFINITY, Align::Center, None);
        if !self.disks.loading {
            p.hits.push(Hit { rect: r, action: Action::DiskRefresh });
        }
    }

    pub(super) fn draw_disks_status(&mut self, p: &mut P, wf: f32, hf: f32) {
        let s = p.s;
        let th = p.th;
        let cy = hf - draw::STATUS_H * s * 0.5 - 2.0 * s;
        let x = (draw::MARGIN + 6.0) * s;
        let left = "Read-only. To change a disk, run ds disk in a terminal; it prints a plan first.";
        p.text_full(L::Panels, left, x, cy, 12.0 * s, th.text_dim, 400, wf * 0.7, Align::Left, None);
        if let Some(snap) = &self.disks.snap {
            let took = if snap.elapsed_ms < 1000 {
                format!("{} ms", snap.elapsed_ms)
            } else {
                format!("{:.1} s", snap.elapsed_ms as f32 / 1000.0)
            };
            let right = format!(
                "{} disks  \u{00B7}  {} volumes  \u{00B7}  read in {took}",
                snap.layout.disks.len(),
                snap.layout.volumes.len()
            );
            p.text_full(L::Panels, &right, wf - (draw::MARGIN + 6.0) * s, cy, 12.0 * s, th.text_dim, 400, f32::INFINITY, Align::Right, None);
        }
    }

    /// The whole body of the window in Disks mode.
    pub(super) fn draw_disks(&mut self, p: &mut P, body: Rect) {
        let s = p.s;
        let th = p.th;
        let gap = draw::GAP * s;
        let right_w = (body.w * 0.42).clamp(400.0 * s, 620.0 * s).min(body.w * 0.6);
        let left = Rect::new(body.x, body.y, body.w - right_w - gap, body.h);
        let right = Rect::new(left.right() + gap, body.y, right_w, body.h);
        self.disks.list_rect = left;
        p.glass(L::Panels, left, 8.0 * s, false);
        p.glass(L::Panels, right, 8.0 * s, false);
        p.hits.push(Hit { rect: left, action: Action::Noop });
        p.hits.push(Hit { rect: right, action: Action::Noop });

        let Some(snap) = self.disks.snap.clone() else {
            let msg = match (&self.disks.error, self.disks.loading) {
                (Some(e), _) => format!("Could not read the disks: {e}"),
                (None, true) => "Reading disks...".to_string(),
                (None, false) => "No disk data yet".to_string(),
            };
            p.text_full(L::Panels, &msg, left.x + left.w * 0.5, left.y + 60.0 * s, 13.5 * s, th.text_dim, 400, left.w - 40.0 * s, Align::Center, None);
            return;
        };
        if snap.layout.disks.is_empty() {
            p.text_full(L::Panels, "No disks found", left.x + left.w * 0.5, left.y + 60.0 * s, 13.5 * s, th.text_dim, 400, left.w - 40.0 * s, Align::Center, None);
            return;
        }

        // Cards: whole cards only, so nothing needs clipping.
        let ch = CARD_H * s;
        let step = ch + CARD_GAP * s;
        let top = left.y + 8.0 * s;
        let visible = (((left.h - 16.0 * s) + CARD_GAP * s) / step).floor().max(1.0) as usize;
        self.disks.visible = visible;
        let n = snap.layout.disks.len();
        self.disks.first = self.disks.first.min(n.saturating_sub(visible));
        let mouse = p.mouse;
        self.disks.hover = None;
        for k in 0..visible {
            let i = self.disks.first + k;
            if i >= n {
                break;
            }
            let r = Rect::new(left.x + 8.0 * s, top + k as f32 * step, left.w - 16.0 * s, ch);
            let hov = r.contains(mouse.0, mouse.1);
            if hov {
                self.disks.hover = Some(i);
            }
            draw_card(p, r, i, &snap, i == self.disks.sel, hov);
            p.hits.push(Hit { rect: r, action: Action::DiskSelect(i) });
        }
        if n > visible {
            let track = Rect::new(left.right() - 6.0 * s, top, 3.0 * s, visible as f32 * step - CARD_GAP * s);
            p.shape(L::Panels, Shape::solid(track, 1.5 * s, th.chip));
            let th_h = track.h * visible as f32 / n as f32;
            let th_y = track.y + track.h * self.disks.first as f32 / n as f32;
            p.shape(L::Panels, Shape::solid(Rect::new(track.x, th_y, track.w, th_h), 1.5 * s, th.text_faint));
        }

        if let Some(d) = snap.layout.disks.get(self.disks.sel) {
            draw_detail(p, right, d, self.disks.sel, &snap);
        }
    }
}

fn draw_card(p: &mut P, r: Rect, i: usize, snap: &Snapshot, selected: bool, hover: bool) {
    let s = p.s;
    let th = p.th;
    let d = &snap.layout.disks[i];
    if selected {
        p.shape(L::Panels, Shape::solid(r, 9.0 * s, th.accent.a(0.20)).border(th.accent.a(0.65), 1.0));
        p.shape(L::Panels, Shape::solid(Rect::new(r.x + 1.0 * s, r.y + 12.0 * s, 3.0 * s, r.h - 24.0 * s), 1.5 * s, th.accent));
    } else if hover {
        p.shape(L::Panels, Shape::solid(r, 9.0 * s, th.row_hover));
    } else {
        p.shape(L::Panels, Shape::solid(r, 9.0 * s, th.chip).border(th.hairline, 1.0));
    }
    let x = r.x + 16.0 * s;
    let inner_w = r.w - 32.0 * s;
    let st = status_of(snap.health_of(i));
    let col = status_color(&th, st);

    // Row 1: model and health badge.
    let y1 = r.y + 20.0 * s;
    let badge = pill(p, L::Panels, r.right() - 14.0 * s, y1, status_label(st), col);
    let model = fit(p, &d.model, 14.5 * s, 650, badge.x - x - 12.0 * s);
    p.text(L::Panels, &model, x, y1, 14.5 * s, th.text, 650);

    // Row 2: id, size, bus, role; right side: temperature and wear when known.
    let y2 = r.y + 41.0 * s;
    let mut line = format!("{}  \u{00B7}  {}  \u{00B7}  {}  \u{00B7}  {}", d.id, human_size(d.size_bytes), bus_text(d), style_text(d));
    if d.is_system || d.is_boot {
        line.push_str(&format!("  \u{00B7}  {}", role_text(d)));
    }
    let metrics = match snap.health_of(i) {
        Some(Ok(h)) => {
            let mut v = Vec::new();
            if let Some(t) = h.temperature_c {
                v.push(format!("{t:.0}\u{00B0}C"));
            }
            if let Some(w) = h.wear_percent {
                v.push(format!("{w}% worn"));
            }
            v.join("  \u{00B7}  ")
        }
        _ => String::new(),
    };
    let mw = if metrics.is_empty() { 0.0 } else { p.measure(&metrics, 12.0 * s, 400) + 14.0 * s };
    let line = fit(p, &line, 12.0 * s, 400, inner_w - mw);
    p.text(L::Panels, &line, x, y2, 12.0 * s, th.text_dim, 400);
    if !metrics.is_empty() {
        p.text_full(L::Panels, &metrics, r.right() - 14.0 * s, y2, 12.0 * s, th.text_dim, 400, f32::INFINITY, Align::Right, None);
    }

    // Rows 3 and 4: volumes with a usage bar each.
    let vols: Vec<&Volume> = snap.layout.volumes_on_disk(&d.id).collect();
    if vols.is_empty() {
        p.text(L::Panels, "No volumes", x, r.y + 68.0 * s, 12.0 * s, th.text_faint, 400);
        return;
    }
    let shown = vols.len().min(4);
    let cgap = 14.0 * s;
    let cw = (inner_w - cgap * (shown as f32 - 1.0)) / shown as f32;
    for (k, v) in vols.iter().take(shown).enumerate() {
        let cx = x + k as f32 * (cw + cgap);
        let name = volume_name(v);
        let free = v.free_bytes.map(|f| format!("{} free", human_size(f))).unwrap_or_else(|| human_size(v.size_bytes));
        let extra = if k == shown - 1 && vols.len() > shown { format!("  +{}", vols.len() - shown) } else { String::new() };
        let txt = fit(p, &format!("{name}  {free}{extra}"), 11.5 * s, 400, cw);
        p.text(L::Panels, &txt, cx, r.y + 62.0 * s, 11.5 * s, th.text, 400);
        let used = v.used_bytes().map(|u| u as f32 / v.size_bytes.max(1) as f32).unwrap_or(0.0);
        let bc = if used > 0.97 {
            Rgba::hex(0xf85149)
        } else if used > 0.90 {
            Rgba::hex(0xe3b341)
        } else {
            th.accent
        };
        bar(p, L::Panels, Rect::new(cx, r.y + 74.0 * s, cw, 5.0 * s), used, bc);
    }
}

/// Two-column key/value block; returns the y after it.
fn kv_grid(p: &mut P, x: f32, y: f32, w: f32, items: &[(&str, String)]) -> f32 {
    let s = p.s;
    let th = p.th;
    let col_w = w / 2.0;
    let lh = 21.0 * s;
    let label_w = 76.0 * s;
    for (k, (label, value)) in items.iter().enumerate() {
        let (c, row) = (k % 2, k / 2);
        let cx = x + c as f32 * col_w;
        let cy = y + row as f32 * lh + lh * 0.5;
        p.text(L::Panels, label, cx, cy, 12.0 * s, th.text_faint, 400);
        let v = fit(p, value, 12.5 * s, 500, col_w - label_w - 10.0 * s);
        p.text(L::Panels, &v, cx + label_w, cy, 12.5 * s, th.text, 500);
    }
    y + items.len().div_ceil(2) as f32 * lh
}

fn section(p: &mut P, x: f32, y: f32, w: f32, title: &str) -> f32 {
    let s = p.s;
    let th = p.th;
    p.shape(L::Panels, Shape::solid(Rect::new(x, y, w, 1.0), 0.0, th.hairline));
    p.text(L::Panels, title, x, y + 17.0 * s, 12.5 * s, th.text_dim, 650);
    y + 32.0 * s
}

fn draw_detail(p: &mut P, r: Rect, d: &Disk, idx: usize, snap: &Snapshot) {
    let s = p.s;
    let th = p.th;
    let x = r.x + 18.0 * s;
    let w = r.w - 36.0 * s;
    let st = status_of(snap.health_of(idx));
    let lh = 21.0 * s;

    // The commands card is anchored to the bottom; everything above stops where it begins.
    let mut cmds: Vec<(String, String)> = Vec::new();
    let blocked = hints::blocked_reason(d);
    if blocked.is_none() {
        for h in hints::disk_hints(&snap.layout, d).into_iter().take(4) {
            cmds.push((h.what, h.command));
        }
        if let Some(set) = snap.raid_sets().iter().find(|set| set.members.iter().any(|m| m.disk_id.as_deref() == Some(d.id.as_str()))) {
            for h in hints::raid_hints(set).into_iter().filter(|h| !h.command.contains("raid-add")).take(2) {
                cmds.push((h.what, h.command));
            }
        }
    }
    let cmd_h = (64.0 + cmds.len() as f32 * 36.0 + if blocked.is_some() { 24.0 } else { 40.0 }) * s;
    let cmd_top = r.bottom() - cmd_h - 12.0 * s;

    // Title.
    let mut y = r.y + 16.0 * s;
    let badge = pill(p, L::Panels, r.right() - 18.0 * s, y + 11.0 * s, status_label(st), status_color(&th, st));
    let model = fit(p, &d.model, 17.0 * s, 650, badge.x - x - 12.0 * s);
    p.text(L::Panels, &model, x, y + 11.0 * s, 17.0 * s, th.text, 650);
    let sub = fit(p, &format!("{}  \u{00B7}  {}", d.id, d.device_path), 12.0 * s, 400, w);
    p.text(L::Panels, &sub, x, y + 34.0 * s, 12.0 * s, th.text_dim, 400);
    y += 50.0 * s;

    let sectors = format!("{} B / {} B", d.logical_sector_size, d.physical_sector_size);
    let items: Vec<(&str, String)> = vec![
        ("Size", human_size(d.size_bytes)),
        ("Style", style_text(d).to_string()),
        ("Type", bus_text(d)),
        ("Role", role_text(d)),
        ("Serial", if d.serial.trim().is_empty() { "none".into() } else { d.serial.clone() }),
        ("Firmware", d.firmware.clone().unwrap_or_else(|| "unknown".into())),
        ("Sectors", sectors),
    ];
    y = kv_grid(p, x, y, w, &items) + 8.0 * s;

    // Health.
    if y + 120.0 * s < cmd_top {
        y = section(p, x, y, w, "Health");
        match snap.health_of(idx) {
            Some(Ok(h)) => {
                let mut m: Vec<(&str, String)> = Vec::new();
                if let Some(t) = h.temperature_c {
                    m.push(("Temperature", format!("{t:.0}\u{00B0}C")));
                }
                if let Some(wr) = h.wear_percent {
                    m.push(("Wear", format!("{wr}% used")));
                }
                if let Some(o) = h.power_on_hours {
                    m.push(("Power on", hours_text(o)));
                }
                if let Some(e) = h.media_errors {
                    m.push(("Media errors", group(e)));
                }
                if let Some(a) = h.reallocated_sectors {
                    m.push(("Reallocated", group(a)));
                }
                if let Some(a) = h.pending_sectors {
                    m.push(("Pending", group(a)));
                }
                if m.is_empty() {
                    p.text(L::Panels, "No counters available", x, y + lh * 0.5, 12.5 * s, th.text_dim, 400);
                    y += lh;
                } else {
                    y = kv_grid(p, x, y, w, &m);
                }
                if h.predicted_failure == Some(true) {
                    p.text(L::Panels, "The drive predicts its own failure. Back up now.", x, y + lh * 0.5, 12.5 * s, status_color(&th, HealthStatus::Failing), 650);
                    y += lh;
                }
                let src = fit(p, &format!("via {}", h.source), 11.5 * s, 400, w);
                p.text(L::Panels, &src, x, y + lh * 0.5, 11.5 * s, th.text_faint, 400);
                y += lh + 8.0 * s;
            }
            Some(Err(e)) => {
                let t = fit(p, e, 12.0 * s, 400, w);
                p.text(L::Panels, &t, x, y + lh * 0.5, 12.0 * s, th.text_dim, 400);
                y += lh + 8.0 * s;
            }
            None => {}
        }
    }

    // Partitions.
    if y + 90.0 * s < cmd_top {
        y = section(p, x, y, w, &format!("Partitions ({})", d.partitions.len()));
        if d.partitions.is_empty() {
            p.text(L::Panels, "No partitions", x, y + lh * 0.5, 12.5 * s, th.text_dim, 400);
            y += lh;
        }
        let room = (((cmd_top - y) / lh) as usize).saturating_sub(4).clamp(1, 5);
        for part in d.partitions.iter().take(room) {
            let cy = y + lh * 0.5;
            p.text(L::Panels, &format!("#{}", part.number), x, cy, 12.0 * s, th.text_faint, 400);
            p.text(L::Panels, &human_size(part.size_bytes), x + 30.0 * s, cy, 12.5 * s, th.text, 500);
            let kind = part.type_name.clone().unwrap_or_else(|| "partition".into());
            let vol = part
                .volume_id
                .as_ref()
                .and_then(|id| snap.layout.volume(id))
                .map(|v| format!("{}{}", volume_name(v), if v.label.is_empty() || v.drive_letter.is_none() { String::new() } else { format!("  {}", v.label) }))
                .unwrap_or_default();
            let kt = fit(p, &kind, 12.0 * s, 400, w * 0.45);
            p.text(L::Panels, &kt, x + 110.0 * s, cy, 12.0 * s, th.text_dim, 400);
            if !vol.is_empty() {
                let vt = fit(p, &vol, 12.0 * s, 500, w * 0.30);
                p.text_full(L::Panels, &vt, x + w, cy, 12.0 * s, th.text, 500, f32::INFINITY, Align::Right, None);
            }
            y += lh;
        }
        if d.partitions.len() > room {
            p.text(L::Panels, &format!("+{} more", d.partitions.len() - room), x, y + lh * 0.5, 11.5 * s, th.text_faint, 400);
            y += lh;
        }
        y += 8.0 * s;
    }

    // RAID and pools.
    if y + 56.0 * s < cmd_top {
        y = section(p, x, y, w, "RAID and pools");
        let sets = snap.raid_sets();
        if sets.is_empty() {
            let msg = match &snap.raid {
                Err(e) => format!("Not available: {e}"),
                Ok(_) => "No RAID sets or storage pools".to_string(),
            };
            let m = fit(p, &msg, 12.5 * s, 400, w);
            p.text(L::Panels, &m, x, y + lh * 0.5, 12.5 * s, th.text_dim, 400);
        }
        for set in sets.iter().take(2) {
            if y + 2.0 * lh + 8.0 * s > cmd_top {
                break;
            }
            let mine = set.members.iter().any(|m| m.disk_id.as_deref() == Some(d.id.as_str()));
            let cy = y + lh * 0.5;
            if mine {
                p.shape(L::Panels, Shape::solid(Rect::new(x - 10.0 * s, cy - 4.0 * s, 6.0 * s, 8.0 * s), 2.0 * s, th.accent));
            }
            let (word, col) = if set.needs_attention() {
                (if set.degraded { "Degraded" } else { "Attention" }, status_color(&th, HealthStatus::Warning))
            } else {
                ("Healthy", status_color(&th, HealthStatus::Good))
            };
            let b = pill(p, L::Panels, x + w, cy, word, col);
            let title = format!("{}  \u{00B7}  {} {}  \u{00B7}  {}", set.name, raid_kind_text(set), raid_level_text(set), human_size(set.size_bytes));
            let t = fit(p, &title, 12.5 * s, 600, b.x - x - 10.0 * s);
            p.text(L::Panels, &t, x, cy, 12.5 * s, th.text, 600);
            y += lh + 2.0 * s;
            // Members as small coloured words.
            let mut mx = x;
            for m in &set.members {
                let (word, sc) = member_state(m.state);
                let c = sc.map(|s| status_color(&th, s)).unwrap_or(th.text_faint);
                let name = m.disk_id.clone().unwrap_or_else(|| m.device.clone());
                let label = format!("{name} {word}");
                let lw = p.measure(&label, 11.5 * s, 500);
                if mx + lw + 18.0 * s > x + w {
                    break;
                }
                p.shape(L::Panels, Shape::solid(Rect::new(mx, y + lh * 0.5 - 3.0 * s, 6.0 * s, 6.0 * s), 3.0 * s, c));
                p.text(L::Panels, &label, mx + 11.0 * s, y + lh * 0.5, 11.5 * s, th.text_dim, 500);
                mx += lw + 28.0 * s;
            }
            y += lh;
            let prog = set.rebuild_progress.map(|v| ("Rebuilding", v)).or_else(|| set.scrub_progress.map(|v| ("Checking", v)));
            if let Some((what, pct)) = prog {
                let label = format!("{what} {pct:.0}%");
                let lw = p.measure(&label, 11.5 * s, 500);
                p.text(L::Panels, &label, x, y + lh * 0.5, 11.5 * s, th.text_dim, 500);
                bar(p, L::Panels, Rect::new(x + lw + 12.0 * s, y + lh * 0.5 - 2.5 * s, w - lw - 12.0 * s, 5.0 * s), pct / 100.0, status_color(&th, HealthStatus::Warning));
                y += lh;
            }
            y += 6.0 * s;
        }
    }

    // Commands card.
    let card = Rect::new(r.x + 12.0 * s, cmd_top, r.w - 24.0 * s, cmd_h);
    p.shape(L::Panels, Shape::solid(card, 9.0 * s, th.chip).border(th.hairline, 1.0));
    let cx = card.x + 14.0 * s;
    let cw = card.w - 28.0 * s;
    p.text(L::Panels, "Change this disk in a terminal", cx, card.y + 18.0 * s, 13.0 * s, th.text, 650);
    let lead = fit(p, "Each command prints its plan and changes nothing until you add --confirm.", 11.5 * s, 400, cw);
    p.text(L::Panels, &lead, cx, card.y + 38.0 * s, 11.5 * s, th.text_dim, 400);
    let mut cy = card.y + 64.0 * s;
    if let Some(why) = blocked {
        p.text(L::Panels, why, cx, cy + 4.0 * s, 12.0 * s, status_color(&th, HealthStatus::Warning), 500);
        return;
    }
    for (what, cmd) in &cmds {
        let wt = fit(p, what, 11.0 * s, 400, cw);
        p.text(L::Panels, &wt, cx, cy, 11.0 * s, th.text_faint, 400);
        let ct = fit_mono(p, cmd, 12.0 * s, cw);
        p.mono_full(L::Panels, &ct, cx, cy + 16.0 * s, 12.0 * s, th.text, cw, Align::Left, None);
        cy += 36.0 * s;
    }
    p.text(L::Panels, "To run one, add:", cx, cy + 6.0 * s, 11.5 * s, th.text_dim, 400);
    let lw = p.measure("To run one, add:", 11.5 * s, 400);
    p.mono_full(L::Panels, hints::CONFIRM_HINT, cx + lw + 8.0 * s, cy + 6.0 * s, 12.0 * s, th.accent, cw - lw - 8.0 * s, Align::Left, None);
}

fn fit_mono(p: &mut P, text: &str, size: f32, max_w: f32) -> String {
    let char_w = p.shaper.measure("0", size, 400, true).max(1.0);
    let max_chars = (max_w / char_w) as usize;
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        text.chars().take(max_chars.saturating_sub(1)).collect::<String>() + "\u{2026}"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digits_group_in_threes() {
        assert_eq!(group(0), "0");
        assert_eq!(group(999), "999");
        assert_eq!(group(44_336), "44,336");
        assert_eq!(group(1_234_567), "1,234,567");
    }

    #[test]
    fn no_report_or_an_error_is_unknown() {
        assert_eq!(status_of(None), HealthStatus::Unknown);
        assert_eq!(status_of(Some(&Err("x".into()))), HealthStatus::Unknown);
    }
}
