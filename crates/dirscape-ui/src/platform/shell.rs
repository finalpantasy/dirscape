//! Tray / menu-bar icon and the global hotkey. Both report through one callback so the app can
//! turn them into winit user events.

use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellEvent {
    /// The global hotkey: toggle the search popup.
    Hotkey,
    /// Show the main window.
    Open,
    /// Show the search popup.
    Search,
    Rescan,
    Quit,
}

pub type Emit = Arc<dyn Fn(ShellEvent) + Send + Sync>;

/// Owns the tray icon and hotkey registration for the life of the app.
pub struct Shell {
    /// What was actually set up, for the status line and the log.
    pub tray: Option<String>,
    pub hotkey: Option<String>,
    pub notes: Vec<String>,
    #[cfg(any(windows, target_os = "macos"))]
    _tray: Option<tray_icon::TrayIcon>,
    _hotkey: Option<global_hotkey::GlobalHotKeyManager>,
    #[cfg(target_os = "linux")]
    _sni: Option<ksni::blocking::Handle<linux_tray::SniTray>>,
}

pub struct ShellOptions {
    pub tray: bool,
    pub hotkey: bool,
}

impl Shell {
    /// Must run on the main thread, after the event loop has started (macOS and Windows need that).
    pub fn new(emit: Emit, opts: ShellOptions) -> Shell {
        let mut sh = Shell {
            tray: None,
            hotkey: None,
            notes: Vec::new(),
            #[cfg(any(windows, target_os = "macos"))]
            _tray: None,
            _hotkey: None,
            #[cfg(target_os = "linux")]
            _sni: None,
        };
        if opts.hotkey {
            sh.setup_hotkey(emit.clone());
        }
        if opts.tray {
            sh.setup_tray(emit);
        }
        sh
    }

    // ---- global hotkey -------------------------------------------------------------------

    fn setup_hotkey(&mut self, emit: Emit) {
        use global_hotkey::hotkey::{Code, HotKey, Modifiers};
        use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};

        #[cfg(target_os = "linux")]
        if std::env::var("XDG_SESSION_TYPE").map(|v| v.eq_ignore_ascii_case("wayland")).unwrap_or(false) {
            self.notes.push("Wayland does not allow global hotkeys: use the tray icon to open search".into());
            return;
        }

        let candidates: Vec<(Modifiers, &str)> = if cfg!(target_os = "macos") {
            vec![
                (Modifiers::ALT, "Option+Space"),
                (Modifiers::META | Modifiers::SHIFT, "Cmd+Shift+Space"),
                (Modifiers::CONTROL | Modifiers::ALT, "Ctrl+Option+Space"),
            ]
        } else if cfg!(windows) {
            vec![
                (Modifiers::ALT, "Alt+Space"),
                (Modifiers::CONTROL | Modifiers::ALT, "Ctrl+Alt+Space"),
                (Modifiers::CONTROL | Modifiers::SHIFT, "Ctrl+Shift+Space"),
            ]
        } else {
            vec![
                (Modifiers::META, "Super+Space"),
                (Modifiers::CONTROL | Modifiers::ALT, "Ctrl+Alt+Space"),
                (Modifiers::CONTROL | Modifiers::SHIFT, "Ctrl+Shift+Space"),
            ]
        };

        let manager = match GlobalHotKeyManager::new() {
            Ok(m) => m,
            Err(e) => {
                self.notes.push(format!("global hotkey unavailable: {e}"));
                return;
            }
        };
        for (i, (mods, label)) in candidates.iter().enumerate() {
            let hk = HotKey::new(Some(*mods), Code::Space);
            match manager.register(hk) {
                Ok(()) => {
                    let id = hk.id();
                    GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
                        if e.id == id && e.state == HotKeyState::Pressed {
                            emit(ShellEvent::Hotkey);
                        }
                    }));
                    if i > 0 {
                        self.notes.push(format!("{} was taken; using {label}", candidates[0].1));
                    }
                    self.hotkey = Some((*label).to_string());
                    self._hotkey = Some(manager);
                    return;
                }
                Err(e) => self.notes.push(format!("{label} not available: {e}")),
            }
        }
    }

    // ---- tray ----------------------------------------------------------------------------

    #[cfg(any(windows, target_os = "macos"))]
    fn setup_tray(&mut self, emit: Emit) {
        use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
        use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

        let size = if cfg!(target_os = "macos") { 44 } else { 32 };
        let Ok(icon) = Icon::from_rgba(super::icon::rgba(size), size, size) else {
            self.notes.push("tray icon image rejected".into());
            return;
        };
        let search_label = match self.hotkey.as_deref() {
            Some(h) => format!("Search\t{h}"),
            None => "Search".to_string(),
        };
        let menu = Menu::new();
        let open = MenuItem::with_id("open", "Open Dirscape", true, None);
        let search = MenuItem::with_id("search", search_label, true, None);
        let rescan = MenuItem::with_id("rescan", "Rescan", true, None);
        let quit = MenuItem::with_id("quit", "Quit Dirscape", true, None);
        let _ = menu.append_items(&[&open, &search, &rescan, &PredefinedMenuItem::separator(), &quit]);

        let e1 = emit.clone();
        MenuEvent::set_event_handler(Some(Arc::new(move |e: MenuEvent| {
            let ev = match e.id.0.as_str() {
                "open" => ShellEvent::Open,
                "search" => ShellEvent::Search,
                "rescan" => ShellEvent::Rescan,
                "quit" => ShellEvent::Quit,
                _ => return,
            };
            e1(ev);
        })));
        TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                emit(ShellEvent::Open);
            }
        }));

        let built = TrayIconBuilder::new()
            .with_icon(icon)
            .with_tooltip("Dirscape")
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .build();
        match built {
            Ok(t) => {
                self.tray = Some(if cfg!(target_os = "macos") { "menu bar icon" } else { "tray icon" }.to_string());
                self._tray = Some(t);
            }
            Err(e) => self.notes.push(format!("tray icon failed: {e}")),
        }
    }

    #[cfg(target_os = "linux")]
    fn setup_tray(&mut self, emit: Emit) {
        use ksni::blocking::TrayMethods;
        let tray = linux_tray::SniTray { emit, search_label: self.hotkey.clone() };
        match tray.spawn() {
            Ok(h) => {
                self.tray = Some("status notifier icon".into());
                self._sni = Some(h);
            }
            Err(e) => self.notes.push(format!("no status notifier host for the tray icon: {e}")),
        }
    }
}

#[cfg(target_os = "linux")]
mod linux_tray {
    use super::{Emit, ShellEvent};
    use ksni::menu::{MenuItem, StandardItem};

    pub struct SniTray {
        pub emit: Emit,
        pub search_label: Option<String>,
    }

    impl ksni::Tray for SniTray {
        fn id(&self) -> String {
            "dirscape-ui".into()
        }
        fn title(&self) -> String {
            "Dirscape".into()
        }
        fn icon_pixmap(&self) -> Vec<ksni::Icon> {
            let size = 32u32;
            let rgba = crate::platform::icon::rgba(size);
            // StatusNotifierItem wants ARGB32 in network byte order.
            let mut data = Vec::with_capacity(rgba.len());
            for px in rgba.chunks_exact(4) {
                data.extend_from_slice(&[px[3], px[0], px[1], px[2]]);
            }
            vec![ksni::Icon { width: size as i32, height: size as i32, data }]
        }
        fn activate(&mut self, _x: i32, _y: i32) {
            (self.emit)(ShellEvent::Open);
        }
        fn menu(&self) -> Vec<MenuItem<Self>> {
            let item = |label: String, ev: ShellEvent| {
                StandardItem {
                    label,
                    activate: Box::new(move |t: &mut SniTray| (t.emit)(ev)),
                    ..Default::default()
                }
                .into()
            };
            let search = match &self.search_label {
                Some(h) => format!("Search ({h})"),
                None => "Search".to_string(),
            };
            vec![
                item("Open Dirscape".into(), ShellEvent::Open),
                item(search, ShellEvent::Search),
                item("Rescan".into(), ShellEvent::Rescan),
                MenuItem::Separator,
                item("Quit Dirscape".into(), ShellEvent::Quit),
            ]
        }
    }
}
