//! The windowed app: winit event loop, wgpu surfaces, the tray and hotkey glue. All behavior
//! lives in `ui::Ui`; this file only moves pixels and events between the OS and the controller.

use crate::gfx::text::TextShaper;
use crate::gfx::{Gfx, WindowGfx, pick_surface_format};
use crate::platform::shell::{Shell, ShellEvent, ShellOptions};
use crate::platform::{self, GlassKind, GlassStatus};
use crate::scene::{Backdrop, Rgba};
use crate::ui::{Btn, Input, Key, Mods, Ui, UiOptions, UiOut, WinKind};
use std::sync::Arc;
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, KeyEvent, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key as WKey, NamedKey};
use winit::window::{Icon, Theme, Window, WindowId, WindowLevel};

pub struct AppOptions {
    pub ui: UiOptions,
    /// Render this many frames per window, print a summary and exit (a windowing smoke test).
    pub smoke_frames: Option<u32>,
    pub tray: bool,
    pub hotkey: bool,
}

pub enum UserEvent {
    /// A background thread has something for the UI.
    Wake,
    Shell(ShellEvent),
}

struct Win {
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    configured: (u32, u32),
    wg: WindowGfx,
    glass: GlassStatus,
    /// The swapchain composites with alpha (so the desktop can show through).
    transparent: bool,
    alpha_name: &'static str,
    cursor: (f32, f32),
    visible: bool,
    frames: u32,
}

struct App {
    opts: AppOptions,
    proxy: EventLoopProxy<UserEvent>,
    ui: Option<Ui>,
    gfx: Option<Gfx>,
    shaper: TextShaper,
    main: Option<Win>,
    popup: Option<Win>,
    shell: Option<Shell>,
    start: Instant,
    dark: bool,
    mods: Mods,
    dirty: bool,
    last_caret: f32,
    /// The popup only hides on focus loss after it has had focus once since it was shown.
    popup_focused: bool,
    popup_center_x: f64,
    smoke_deadline: Option<Instant>,
    smoke_reported: bool,
    exit_code: i32,
    init_error: Option<String>,
}

pub fn run(opts: AppOptions) -> i32 {
    let el = match EventLoop::<UserEvent>::with_user_event().build() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("dirscape-ui: cannot create the event loop: {e}");
            return 1;
        }
    };
    el.set_control_flow(ControlFlow::Wait);
    let smoke = opts.smoke_frames.is_some();
    let mut app = App {
        opts,
        proxy: el.create_proxy(),
        ui: None,
        gfx: None,
        shaper: TextShaper::new(),
        main: None,
        popup: None,
        shell: None,
        start: Instant::now(),
        dark: true,
        mods: Mods::default(),
        dirty: true,
        last_caret: 0.0,
        popup_focused: false,
        popup_center_x: 0.0,
        smoke_deadline: smoke.then(|| Instant::now() + Duration::from_secs(40)),
        smoke_reported: false,
        exit_code: 0,
        init_error: None,
    };
    if let Err(e) = el.run_app(&mut app) {
        eprintln!("dirscape-ui: event loop error: {e}");
        return 1;
    }
    if let Some(e) = app.init_error {
        eprintln!("dirscape-ui: {e}");
        return 1;
    }
    app.exit_code
}

fn flat_backdrop(dark: bool, transparent: bool) -> Backdrop {
    let a = if transparent { 0.90 } else { 1.0 };
    Backdrop::Flat(if dark { Rgba::new(0.055, 0.062, 0.082, a) } else { Rgba::new(0.93, 0.94, 0.96, a) })
}

impl App {
    fn init(&mut self, el: &ActiveEventLoop) -> Result<(), String> {
        let icon = Icon::from_rgba(platform::icon::rgba(64), 64, 64).ok();

        // Main window.
        let attrs = platform::window_attributes(
            Window::default_attributes()
                .with_title("Dirscape")
                .with_inner_size(LogicalSize::new(1280.0, 800.0))
                .with_min_inner_size(LogicalSize::new(760.0, 480.0))
                .with_visible(false)
                .with_window_icon(icon.clone()),
            GlassKind::Main,
        );
        let main_window = Arc::new(el.create_window(attrs).map_err(|e| format!("cannot create the window: {e}"))?);
        self.dark = !matches!(main_window.theme(), Some(Theme::Light));

        // wgpu. On Windows the swapchain is a DirectComposition visual so the window can be
        // transparent; that only exists on DX12 (Vulkan on Windows offers opaque swapchains),
        // so try DX12 first and fall back to whatever backend works.
        let mut tries = vec![wgpu::Backends::all()];
        if cfg!(windows) {
            tries.insert(0, wgpu::Backends::DX12);
        }
        let mut made = None;
        let mut last_err = String::new();
        for backends in tries {
            let mut desc = wgpu::InstanceDescriptor::new_with_display_handle(Box::new(el.owned_display_handle()));
            desc.backends = backends;
            desc.backend_options.dx12.presentation_system = wgpu::Dx12SwapchainKind::DxgiFromVisual;
            let instance = wgpu::Instance::new(desc);
            let surface = match instance.create_surface(main_window.clone()) {
                Ok(s) => s,
                Err(e) => {
                    last_err = format!("cannot create the surface: {e}");
                    continue;
                }
            };
            match pollster::block_on(Gfx::new(instance.clone(), Some(&surface), None)) {
                Ok(g) => {
                    made = Some((instance, surface, g));
                    break;
                }
                Err(e) => last_err = e,
            }
        }
        let Some((instance, surface, mut gfx)) = made else { return Err(last_err) };
        let main = build_win(&mut gfx, main_window.clone(), surface, GlassKind::Main, self.dark);

        // Popup: created hidden, shown by the hotkey.
        let popup_attrs = platform::window_attributes(
            Window::default_attributes()
                .with_title("Dirscape Search")
                .with_inner_size(LogicalSize::new(640.0, 110.0))
                .with_decorations(false)
                .with_resizable(false)
                .with_visible(false)
                .with_window_level(WindowLevel::AlwaysOnTop)
                .with_window_icon(icon),
            GlassKind::Popup,
        );
        let popup = match el.create_window(popup_attrs) {
            Ok(w) => {
                let w = Arc::new(w);
                match instance.create_surface(w.clone()) {
                    Ok(s) => Some(build_win(&mut gfx, w, s, GlassKind::Popup, self.dark)),
                    Err(e) => {
                        eprintln!("dirscape-ui: no popup surface: {e}");
                        None
                    }
                }
            }
            Err(e) => {
                eprintln!("dirscape-ui: no popup window: {e}");
                None
            }
        };

        let proxy = self.proxy.clone();
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = proxy.send_event(UserEvent::Wake);
        });
        let mut ui = Ui::new(
            UiOptions { path: self.opts.ui.path.clone(), force_local: self.opts.ui.force_local, persist: self.opts.ui.persist },
            wake,
            self.dark,
        );
        ui.set_theme(self.dark, platform::system_accent());
        ui.os_glass = main.glass.os_blur;

        if !self.opts.tray && !self.opts.hotkey {
            // Nothing else can reopen the window, so closing it quits.
        } else {
            let proxy = self.proxy.clone();
            let emit: crate::platform::shell::Emit = Arc::new(move |ev| {
                let _ = proxy.send_event(UserEvent::Shell(ev));
            });
            let shell = Shell::new(emit, ShellOptions { tray: self.opts.tray, hotkey: self.opts.hotkey });
            for n in &shell.notes {
                eprintln!("dirscape-ui: {n}");
            }
            self.shell = Some(shell);
        }

        main.window.set_visible(true);
        main.window.focus_window();
        self.main = Some(Win { visible: true, ..main });
        self.popup = popup;
        self.gfx = Some(gfx);
        self.ui = Some(ui);
        if self.opts.smoke_frames.is_some() {
            self.show_popup();
        }
        Ok(())
    }

    // ---- popup ---------------------------------------------------------------------------

    fn show_popup(&mut self) {
        let (Some(ui), Some(p)) = (self.ui.as_mut(), self.popup.as_mut()) else { return };
        ui.popup_show();
        let (lw, lh) = ui.popup_logical_size();
        let _ = p.window.request_inner_size(LogicalSize::new(lw as f64, lh as f64));
        let monitor = p.window.primary_monitor().or_else(|| p.window.current_monitor());
        if let Some(m) = monitor {
            let sc = m.scale_factor();
            let (mw, mh) = (m.size().width as f64, m.size().height as f64);
            let x = m.position().x as f64 + (mw - lw as f64 * sc) / 2.0;
            let y = m.position().y as f64 + mh * 0.2;
            self.popup_center_x = m.position().x as f64 + mw / 2.0;
            p.window.set_outer_position(PhysicalPosition::new(x, y));
        }
        p.visible = true;
        p.window.set_visible(true);
        p.window.focus_window();
        self.popup_focused = false;
        self.dirty = true;
    }

    fn hide_popup(&mut self) {
        if let Some(ui) = self.ui.as_mut() {
            ui.popup_hide();
        }
        if let Some(p) = self.popup.as_mut() {
            p.visible = false;
            p.window.set_visible(false);
        }
    }

    fn popup_visible(&self) -> bool {
        self.popup.as_ref().is_some_and(|p| p.visible)
    }

    fn show_main(&mut self) {
        if let Some(m) = self.main.as_mut() {
            m.visible = true;
            m.window.set_visible(true);
            m.window.set_minimized(false);
            m.window.focus_window();
        }
        self.dirty = true;
    }

    fn handle_outs(&mut self, el: &ActiveEventLoop) {
        let _ = el;
        let outs = match self.ui.as_mut() {
            Some(ui) => ui.take_out(),
            None => return,
        };
        for o in outs {
            match o {
                UiOut::ShowMain => self.show_main(),
                UiOut::HidePopup => self.hide_popup(),
                UiOut::Reveal(p) => platform::reveal(&p),
            }
        }
    }

    // ---- input ---------------------------------------------------------------------------

    fn input(&mut self, el: &ActiveEventLoop, kind: WinKind, ev: Input) {
        if let Some(ui) = self.ui.as_mut() {
            if ui.input(kind, ev) {
                self.dirty = true;
            }
        }
        self.handle_outs(el);
    }

    fn key_event(&mut self, el: &ActiveEventLoop, kind: WinKind, ev: &KeyEvent) {
        if ev.state != ElementState::Pressed {
            return;
        }
        let m = self.mods;
        let cmd = (m.ctrl && !m.alt) || m.logo;
        let named = match &ev.logical_key {
            WKey::Named(n) => match n {
                NamedKey::Escape => Some(Key::Escape),
                NamedKey::Enter => Some(Key::Enter),
                NamedKey::ArrowUp => Some(Key::Up),
                NamedKey::ArrowDown => Some(Key::Down),
                NamedKey::ArrowLeft => Some(Key::Left),
                NamedKey::ArrowRight => Some(Key::Right),
                NamedKey::PageUp => Some(Key::PageUp),
                NamedKey::PageDown => Some(Key::PageDown),
                NamedKey::Home => Some(Key::Home),
                NamedKey::End => Some(Key::End),
                NamedKey::Backspace => Some(Key::Backspace),
                NamedKey::Delete => Some(Key::Delete),
                NamedKey::Tab => Some(Key::Tab),
                NamedKey::Space => Some(Key::Space),
                _ => None,
            },
            WKey::Character(c) if cmd => c.chars().next().map(|c| Key::Char(c.to_ascii_lowercase())),
            _ => None,
        };
        if let Some(k) = named {
            self.input(el, kind, Input::Key(k, m));
            return;
        }
        if cmd {
            return;
        }
        if let Some(t) = &ev.text {
            let s: String = t.chars().filter(|c| !c.is_control()).collect();
            if !s.is_empty() {
                self.input(el, kind, Input::Text(s));
            }
        }
    }

    fn kind_of(&self, id: WindowId) -> Option<WinKind> {
        if self.main.as_ref().is_some_and(|w| w.window.id() == id) {
            Some(WinKind::Main)
        } else if self.popup.as_ref().is_some_and(|w| w.window.id() == id) {
            Some(WinKind::Popup)
        } else {
            None
        }
    }

    fn win_mut(&mut self, kind: WinKind) -> Option<&mut Win> {
        match kind {
            WinKind::Main => self.main.as_mut(),
            WinKind::Popup => self.popup.as_mut(),
        }
    }

    // ---- drawing -------------------------------------------------------------------------

    fn redraw(&mut self, kind: WinKind) {
        let t = self.start.elapsed().as_secs_f32();
        let dark = self.dark;
        let App { gfx, ui, shaper, main, popup, .. } = self;
        let (Some(gfx), Some(ui)) = (gfx.as_mut(), ui.as_mut()) else { return };
        let win = match kind {
            WinKind::Main => main.as_mut(),
            WinKind::Popup => popup.as_mut(),
        };
        let Some(win) = win else { return };
        if !win.visible {
            return;
        }
        let size = win.window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        if (size.width, size.height) != win.configured {
            win.config.width = size.width;
            win.config.height = size.height;
            win.surface.configure(&gfx.device, &win.config);
            win.configured = (size.width, size.height);
        }
        let scale = win.window.scale_factor() as f32;
        ui.set_time(t);
        let backdrop = if win.transparent && win.glass.os_blur { Backdrop::Transparent } else { flat_backdrop(dark, win.transparent) };
        // The popup follows its content: grow or shrink the window, keeping it centered.
        if kind == WinKind::Popup {
            let (lw, lh) = ui.popup_logical_size();
            let cur = (size.width as f32 / scale, size.height as f32 / scale);
            if (cur.0 - lw).abs() > 0.5 || (cur.1 - lh).abs() > 0.5 {
                let _ = win.window.request_inner_size(LogicalSize::new(lw as f64, lh as f64));
                if let Ok(pos) = win.window.outer_position() {
                    let x = self.popup_center_x - lw as f64 * scale as f64 / 2.0;
                    win.window.set_outer_position(PhysicalPosition::new(x, pos.y as f64));
                }
            }
        }
        let scene = match kind {
            WinKind::Main => ui.build_main(shaper, size.width, size.height, scale, backdrop),
            WinKind::Popup => ui.build_popup(shaper, size.width, size.height, scale, backdrop),
        };
        match win.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(tex) | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => {
                let view = tex.texture.create_view(&wgpu::TextureViewDescriptor::default());
                gfx.render(&mut win.wg, shaper, &scene, &view);
                win.window.pre_present_notify();
                gfx.queue.present(tex);
                win.frames += 1;
            }
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                win.surface.configure(&gfx.device, &win.config);
                win.window.request_redraw();
            }
            wgpu::CurrentSurfaceTexture::Timeout
            | wgpu::CurrentSurfaceTexture::Occluded
            | wgpu::CurrentSurfaceTexture::Validation => {}
        }
    }

    fn smoke_done(&self) -> bool {
        let Some(n) = self.opts.smoke_frames else { return false };
        let m = self.main.as_ref().map_or(0, |w| w.frames);
        let p = self.popup.as_ref().map_or(n, |w| w.frames);
        m >= n && p >= n
    }

    fn smoke_report(&mut self) {
        if std::mem::replace(&mut self.smoke_reported, true) {
            return;
        }
        let g = self.gfx.as_ref();
        let line = |name: &str, w: &Win| {
            let sz = w.window.inner_size();
            eprintln!(
                "smoke {name}: {} frames, {}x{} @{:.2}x, alpha {} (transparent {}), glass {} (os blur {})",
                w.frames,
                sz.width,
                sz.height,
                w.window.scale_factor(),
                w.alpha_name,
                w.transparent,
                w.glass.name,
                w.glass.os_blur
            );
        };
        if let Some(g) = g {
            eprintln!("smoke gpu: {} via {:?} ({:?})", g.adapter_name, g.adapter.get_info().backend, g.format);
        }
        if let Some(w) = &self.main {
            line("main", w);
        }
        if let Some(w) = &self.popup {
            line("popup", w);
        }
    }
}

fn build_win(gfx: &mut Gfx, window: Arc<Window>, surface: wgpu::Surface<'static>, kind: GlassKind, dark: bool) -> Win {
    let caps = surface.get_capabilities(&gfx.adapter);
    let format = {
        let f = pick_surface_format(&caps);
        if caps.formats.contains(&gfx.format) { gfx.format } else { f }
    };
    let (alpha, alpha_name) = [
        (wgpu::CompositeAlphaMode::PreMultiplied, "premultiplied"),
        (wgpu::CompositeAlphaMode::PostMultiplied, "postmultiplied"),
    ]
    .into_iter()
    .find(|(m, _)| caps.alpha_modes.contains(m))
    .unwrap_or((
        caps.alpha_modes.first().copied().unwrap_or(wgpu::CompositeAlphaMode::Opaque),
        "opaque",
    ));
    let transparent = matches!(alpha, wgpu::CompositeAlphaMode::PreMultiplied | wgpu::CompositeAlphaMode::PostMultiplied);
    let size = window.inner_size();
    let (w, h) = (size.width.max(1), size.height.max(1));
    let config = wgpu::SurfaceConfiguration {
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        format,
        color_space: Default::default(),
        width: w,
        height: h,
        present_mode: wgpu::PresentMode::AutoVsync,
        desired_maximum_frame_latency: 2,
        alpha_mode: alpha,
        view_formats: vec![],
    };
    surface.configure(&gfx.device, &config);
    let glass = platform::apply_glass(&window, kind, dark);
    let wg = WindowGfx::new(gfx, w, h);
    Win {
        window,
        surface,
        config,
        configured: (w, h),
        wg,
        glass,
        transparent,
        alpha_name,
        cursor: (0.0, 0.0),
        visible: false,
        frames: 0,
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.main.is_some() || self.init_error.is_some() {
            return;
        }
        if let Err(e) = self.init(el) {
            self.init_error = Some(e);
            el.exit();
        }
    }

    fn user_event(&mut self, el: &ActiveEventLoop, ev: UserEvent) {
        match ev {
            UserEvent::Wake => {
                if let Some(ui) = self.ui.as_mut() {
                    if ui.poll() {
                        self.dirty = true;
                    }
                }
                self.handle_outs(el);
            }
            UserEvent::Shell(s) => match s {
                ShellEvent::Hotkey => {
                    if self.popup_visible() {
                        self.hide_popup();
                    } else {
                        self.show_popup();
                    }
                }
                ShellEvent::Open => self.show_main(),
                ShellEvent::Search => self.show_popup(),
                ShellEvent::Rescan => {
                    if let Some(ui) = self.ui.as_mut() {
                        ui.rescan();
                    }
                }
                ShellEvent::Quit => el.exit(),
            },
        }
    }

    fn window_event(&mut self, el: &ActiveEventLoop, id: WindowId, ev: WindowEvent) {
        let Some(kind) = self.kind_of(id) else { return };
        match ev {
            WindowEvent::CloseRequested => {
                if kind == WinKind::Popup {
                    self.hide_popup();
                } else if self.shell.as_ref().is_some_and(|s| s.tray.is_some()) {
                    if let Some(m) = self.main.as_mut() {
                        m.visible = false;
                        m.window.set_visible(false);
                    }
                } else {
                    el.exit();
                }
            }
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                if let Some(w) = self.win_mut(kind) {
                    w.window.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => self.redraw(kind),
            WindowEvent::Focused(f) => {
                if kind == WinKind::Popup {
                    if f {
                        self.popup_focused = true;
                    } else if self.popup_focused && self.popup_visible() && self.opts.smoke_frames.is_none() {
                        self.hide_popup();
                    }
                }
            }
            WindowEvent::ThemeChanged(theme) => {
                self.dark = !matches!(theme, Theme::Light);
                let dark = self.dark;
                if let Some(ui) = self.ui.as_mut() {
                    ui.set_theme(dark, platform::system_accent());
                }
                for k in [WinKind::Main, WinKind::Popup] {
                    if let Some(w) = self.win_mut(k) {
                        platform::set_dark(&w.window, dark);
                    }
                }
                self.dirty = true;
            }
            WindowEvent::ModifiersChanged(m) => {
                let s = m.state();
                self.mods = Mods { ctrl: s.control_key(), shift: s.shift_key(), alt: s.alt_key(), logo: s.super_key() };
                let mods = self.mods;
                self.input(el, kind, Input::Mods(mods));
            }
            WindowEvent::CursorMoved { position, .. } => {
                let p = (position.x as f32, position.y as f32);
                if let Some(w) = self.win_mut(kind) {
                    w.cursor = p;
                }
                if kind == WinKind::Popup {
                    if let Some(ui) = self.ui.as_mut() {
                        ui.popup.mouse = p;
                    }
                }
                self.input(el, kind, Input::Move(p.0, p.1));
            }
            WindowEvent::CursorLeft { .. } => self.input(el, kind, Input::Leave),
            WindowEvent::MouseInput { state: ElementState::Pressed, button, .. } => {
                let (x, y) = self.win_mut(kind).map(|w| w.cursor).unwrap_or((0.0, 0.0));
                let b = match button {
                    MouseButton::Left => Btn::Left,
                    MouseButton::Right => Btn::Right,
                    MouseButton::Back => Btn::Back,
                    _ => Btn::Other,
                };
                self.input(el, kind, Input::Down(x, y, b));
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (x, y) = self.win_mut(kind).map(|w| w.cursor).unwrap_or((0.0, 0.0));
                let dy = match delta {
                    MouseScrollDelta::LineDelta(_, y) => y,
                    MouseScrollDelta::PixelDelta(p) => p.y as f32 / 54.0,
                };
                self.input(el, kind, Input::Wheel(x, y, dy));
            }
            WindowEvent::KeyboardInput { event, .. } => self.key_event(el, kind, &event),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        if self.init_error.is_some() {
            return;
        }
        let Some(ui) = self.ui.as_mut() else { return };
        let t = self.start.elapsed().as_secs_f32();
        ui.set_time(t);
        if ui.poll() {
            self.dirty = true;
        }
        ui.tick();
        let animating = ui.animating();
        let caret = ui.caret_active();
        let mut redraw = self.dirty || animating;
        if caret && t - self.last_caret >= 0.25 {
            self.last_caret = t;
            redraw = true;
        }
        self.dirty = false;
        self.handle_outs(el);
        if redraw {
            if let Some(w) = self.main.as_ref().filter(|w| w.visible) {
                w.window.request_redraw();
            }
            if let Some(w) = self.popup.as_ref().filter(|w| w.visible) {
                w.window.request_redraw();
            }
        }
        if self.smoke_done() {
            self.smoke_report();
            el.exit();
            return;
        }
        if let Some(d) = self.smoke_deadline {
            if Instant::now() > d {
                eprintln!("smoke: timed out before the frame target");
                self.smoke_report();
                self.exit_code = 2;
                el.exit();
                return;
            }
        }
        let wait = if animating { 16 } else { 120 };
        el.set_control_flow(ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(wait)));
    }
}
