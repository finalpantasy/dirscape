//! Offscreen rendering to a PNG (`--render-png`): the same renderer as the window, with a
//! simulated blurred desktop behind the glass.

use crate::gfx::text::TextShaper;
use crate::gfx::{Gfx, WindowGfx};
use crate::scene::Scene;

pub struct Offscreen {
    pub gfx: Gfx,
    pub wg: WindowGfx,
    pub shaper: TextShaper,
    texture: wgpu::Texture,
    width: u32,
    height: u32,
}

impl Offscreen {
    pub fn new(width: u32, height: u32) -> Result<Offscreen, String> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let mut gfx = pollster::block_on(Gfx::new(instance, None, Some(wgpu::TextureFormat::Rgba8Unorm)))?;
        let wg = WindowGfx::new(&mut gfx, width, height);
        let texture = gfx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("offscreen"),
            size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        Ok(Offscreen { gfx, wg, shaper: TextShaper::new(), texture, width, height })
    }

    /// Render and read back RGBA8 pixels (row-major, tightly packed).
    pub fn render(&mut self, scene: &Scene) -> Vec<u8> {
        let view = self.texture.create_view(&wgpu::TextureViewDescriptor::default());
        self.gfx.render(&mut self.wg, &mut self.shaper, scene, &view);
        let bpr = (self.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buf = self.gfx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("readback"),
            size: (bpr * self.height) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut enc = self
            .gfx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("readback") });
        enc.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buf,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bpr),
                    rows_per_image: Some(self.height),
                },
            },
            wgpu::Extent3d { width: self.width, height: self.height, depth_or_array_layers: 1 },
        );
        self.gfx.queue.submit(Some(enc.finish()));
        let slice = buf.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        let _ = self.gfx.device.poll(wgpu::PollType::wait_indefinitely());
        let _ = rx.recv();
        let data = slice.get_mapped_range().expect("map");
        let mut out = Vec::with_capacity((self.width * self.height * 4) as usize);
        for y in 0..self.height as usize {
            let row = &data[y * bpr as usize..y * bpr as usize + self.width as usize * 4];
            out.extend_from_slice(row);
        }
        drop(data);
        buf.unmap();
        out
    }
}

pub fn save_png(path: &std::path::Path, w: u32, h: u32, rgba: Vec<u8>) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(dir);
        }
    }
    let img = image::RgbaImage::from_raw(w, h, rgba).ok_or("bad image buffer")?;
    img.save(path).map_err(|e| e.to_string())
}

// ---- `--render-png` --------------------------------------------------------------------------

use crate::scene::Backdrop;
use crate::ui::colors::ColorMode;
use crate::ui::{Input, Key, Mode, Mods, Ui, UiOptions, ViewMode, WinKind};
use dirscape_proto::SizeBasis;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderView {
    Treemap,
    /// The main window with a query typed into its search field and the first result previewed.
    Search,
    /// The hotkey popup at its natural size, with a query and a preview.
    Popup,
    /// The read-only disk panel (`--demo-disks` for a made-up machine, `--select-disk <n>`).
    Disks,
}

pub struct RenderArgs {
    pub out: PathBuf,
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub scale: f32,
    pub view: RenderView,
    pub query: Option<String>,
    pub dark: bool,
    pub sunburst: bool,
    pub color: ColorMode,
    pub basis: SizeBasis,
    /// Hover point as fractions of the window, to show the tooltip.
    pub hover: Option<(f32, f32)>,
    /// Give up waiting for the scan after this long and render what exists.
    pub timeout: Duration,
    pub demo_disks: bool,
    pub select_disk: Option<usize>,
}

/// Step the controller until `done` holds (or the deadline passes). Returns whether it held.
fn pump(ui: &mut Ui, t: &mut f32, started: Instant, limit: Duration, done: impl Fn(&Ui) -> bool) -> bool {
    loop {
        *t = started.elapsed().as_secs_f32();
        ui.set_time(*t);
        ui.poll();
        ui.tick();
        if done(ui) {
            return true;
        }
        if started.elapsed() > limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn settled(ui: &Ui) -> bool {
    ui.source.is_some() && ui.status.is_some() && !ui.scanning() && !ui.tree_loading && !ui.arena.is_empty() && !ui.top.is_empty()
}

pub fn render_png(a: &RenderArgs) -> Result<(), String> {
    let (w, h, scale) = (a.width, a.height, a.scale);
    let mut ui = Ui::new(
        UiOptions { path: Some(a.path.clone()), force_local: true, persist: false },
        Arc::new(|| {}),
        a.dark,
    );
    ui.set_theme(a.dark, None);
    ui.main_resize(w as f32, h as f32, scale);
    let started = Instant::now();
    let mut t = 0.0f32;
    if a.view == RenderView::Disks {
        // The disk panel needs no index: show it as soon as the disks have been read.
        if a.demo_disks {
            ui.set_disk_source(crate::diskdata::demo::factory());
        }
        ui.set_mode(Mode::Disks);
        if !pump(&mut ui, &mut t, started, a.timeout, |u| !u.disks.loading && (u.disks.snap.is_some() || u.disks.error.is_some())) {
            eprintln!("render-png: the disks were not read within {:?}", a.timeout);
        }
        if let Some(i) = a.select_disk {
            ui.select_disk(i);
        }
    } else if !pump(&mut ui, &mut t, started, a.timeout, settled) {
        eprintln!("render-png: the scan did not finish within {:?}; rendering what exists", a.timeout);
    }
    if a.basis != ui.basis {
        ui.set_basis(a.basis);
        pump(&mut ui, &mut t, started, a.timeout, |u| !u.tree_loading && !u.arena.is_empty());
    }
    ui.set_color_mode(a.color);
    if a.sunburst {
        ui.view = ViewMode::Sunburst;
    }

    let win = if a.view == RenderView::Popup { WinKind::Popup } else { WinKind::Main };
    if let (Some(q), true) = (a.query.as_deref(), a.view != RenderView::Treemap) {
        if win == WinKind::Popup {
            ui.popup_show();
        }
        ui.input(win, Input::Text(q.to_string()));
        let ok = pump(&mut ui, &mut t, started, a.timeout, |u| {
            let st = if win == WinKind::Popup { &u.popup.search } else { &u.search };
            !st.loading && st.seq > 0 && (!st.results.is_empty() || st.error.is_some())
        });
        if !ok {
            eprintln!("render-png: search returned nothing in time");
        }
        // Tab into the list and press Space: the same keys a person would use for the preview.
        ui.input(win, Input::Key(Key::Tab, Mods::default()));
        ui.input(win, Input::Key(Key::Space, Mods::default()));
        pump(&mut ui, &mut t, started, a.timeout, |u| {
            let st = if win == WinKind::Popup { &u.popup.search } else { &u.search };
            !st.preview.open || !matches!(st.preview.data, crate::ui::preview::PreviewData::Loading)
        });
    }

    // Let every transition finish before the picture is taken.
    t += 3.0;
    ui.set_time(t);

    let (pw, ph, mut off);
    if win == WinKind::Popup {
        let (lw, lh) = ui.popup_logical_size();
        // A margin of simulated desktop around the popup shows the glass.
        pw = ((lw + 120.0) * scale).round() as u32;
        ph = ((lh + 120.0) * scale).round() as u32;
        off = Offscreen::new(pw, ph)?;
    } else {
        pw = w;
        ph = h;
        off = Offscreen::new(w, h)?;
    }

    let scene = if win == WinKind::Popup {
        // The popup draws edge to edge, so render it at its own size and place it on the backdrop.
        let (lw, lh) = ui.popup_logical_size();
        let (cw, ch) = ((lw * scale).round() as u32, (lh * scale).round() as u32);
        let mut pop = Offscreen::new(cw, ch)?;
        let _ = ui.build_popup(&mut pop.shaper, cw, ch, scale, Backdrop::Simulated);
        let s = ui.build_popup(&mut pop.shaper, cw, ch, scale, Backdrop::Simulated);
        let px = pop.render(&s);
        return save_framed(&a.out, pw, ph, cw, ch, px, &mut off, a.dark, scale);
    } else {
        if let Some((fx, fy)) = a.hover {
            ui.input(WinKind::Main, Input::Move(fx * w as f32, fy * h as f32));
        }
        let _ = ui.build_main(&mut off.shaper, pw, ph, scale, Backdrop::Simulated);
        ui.set_time(t + 0.1);
        ui.build_main(&mut off.shaper, pw, ph, scale, Backdrop::Simulated)
    };
    let px = off.render(&scene);
    save_png(&a.out, pw, ph, px)
}

/// Place a rendered popup in the middle of a plain simulated-desktop frame (no glass behind it
/// beyond what the popup already drew).
fn save_framed(
    out: &std::path::Path,
    fw: u32,
    fh: u32,
    cw: u32,
    ch: u32,
    popup: Vec<u8>,
    off: &mut Offscreen,
    dark: bool,
    scale: f32,
) -> Result<(), String> {
    let mut s = Scene::new(fw, fh, scale, dark);
    s.backdrop = Backdrop::Simulated;
    let mut frame = off.render(&s);
    let (ox, oy) = ((fw - cw) / 2, (fh - ch) / 2);
    for y in 0..ch {
        let src = (y * cw * 4) as usize;
        let dst = (((y + oy) * fw + ox) * 4) as usize;
        frame[dst..dst + (cw * 4) as usize].copy_from_slice(&popup[src..src + (cw * 4) as usize]);
    }
    save_png(out, fw, fh, frame)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::*;

    fn px(buf: &[u8], w: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * w + x) * 4) as usize;
        [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
    }

    /// Glass on the top layer must tint what is under it, just like glass on the panel layer.
    #[test]
    fn glass_draws_on_both_layers() {
        let Ok(mut off) = Offscreen::new(320, 200) else { return };
        for layer in 0..2 {
            let mut s = Scene::new(320, 200, 1.0, true);
            s.backdrop = Backdrop::Flat(Rgba::new(0.9, 0.9, 0.9, 1.0));
            // Something on the panel layer too, so both layers have shapes in the shared buffer.
            s.layers[0].shapes.push(Shape::solid(Rect::new(280.0, 170.0, 20.0, 20.0), 4.0, Rgba::new(0.0, 0.0, 0.0, 1.0)));
            s.layers[0].shapes.push(Shape::solid(Rect::new(250.0, 170.0, 20.0, 20.0), 4.0, Rgba::new(0.0, 0.0, 0.0, 1.0)));
            // Text on the panel layer leaves glyphon's vertex buffer bound before the top layer draws.
            s.layers[0].texts.push(crate::scene::TextItem::new("x", 10.0, 10.0, 12.0, Rgba::new(0.0, 0.0, 0.0, 1.0)));
            // Enough shapes that the shared instance buffer has to grow.
            for i in 0..60 {
                s.layers[0].shapes.push(Shape::solid(Rect::new(4.0 + i as f32 * 2.0, 180.0, 1.5, 10.0), 0.0, Rgba::new(0.0, 0.0, 0.0, 1.0)));
            }
            s.layers[layer].shapes.push(Shape::glass(
                Rect::new(60.0, 40.0, 200.0, 120.0),
                10.0,
                Rgba::new(0.05, 0.05, 0.08, 0.7),
                Rgba::new(1.0, 1.0, 1.0, 0.0),
                Rgba::new(1.0, 1.0, 1.0, 0.2),
                1.0,
            ));
            let out = off.render(&s);
            let inside = px(&out, 320, 160, 100);
            let outside = px(&out, 320, 10, 10);
            assert!((inside[0] as i32) < outside[0] as i32 - 60, "layer {layer}: glass should darken the light backdrop, got {inside:?} vs {outside:?}");
        }
    }
}
