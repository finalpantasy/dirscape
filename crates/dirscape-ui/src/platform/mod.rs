//! Per-platform window glass, system colours, tray and global hotkey glue.

use crate::scene::Rgba;
use winit::window::{Window, WindowAttributes};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

pub mod icon;
pub mod shell;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlassKind {
    Main,
    Popup,
}

/// What the OS gave us behind the window.
pub struct GlassStatus {
    /// The compositor draws a blurred backdrop for us: render with a transparent clear colour.
    pub os_blur: bool,
    pub name: &'static str,
    /// Objects that must live as long as the window (Wayland blur object, etc.).
    #[allow(dead_code)]
    pub keep: Option<Box<dyn std::any::Any>>,
}

/// Window attributes common to every platform, plus per-platform tweaks.
pub fn window_attributes(mut attrs: WindowAttributes, kind: GlassKind) -> WindowAttributes {
    attrs = attrs.with_transparent(true);
    #[cfg(target_os = "macos")]
    {
        attrs = macos::tweak_attributes(attrs, kind);
    }
    #[cfg(windows)]
    {
        attrs = windows::tweak_attributes(attrs, kind);
    }
    let _ = kind;
    attrs
}

/// Ask the OS for glass behind this window. Safe to call again after a theme change.
pub fn apply_glass(window: &Window, kind: GlassKind, dark: bool) -> GlassStatus {
    #[cfg(windows)]
    {
        return windows::apply(window, kind, dark);
    }
    #[cfg(target_os = "macos")]
    {
        return macos::apply(window, kind, dark);
    }
    #[cfg(target_os = "linux")]
    {
        return linux::apply(window, kind, dark);
    }
    #[allow(unreachable_code)]
    {
        let _ = (window, kind, dark);
        GlassStatus { os_blur: false, name: "none", keep: None }
    }
}

/// Follow the system dark/light switch for the title bar.
pub fn set_dark(window: &Window, dark: bool) {
    #[cfg(windows)]
    windows::set_dark(window, dark);
    let _ = (window, dark);
}

/// The system accent colour, when the OS exposes one.
pub fn system_accent() -> Option<Rgba> {
    #[cfg(windows)]
    {
        return windows::accent();
    }
    #[cfg(target_os = "macos")]
    {
        return macos::accent();
    }
    #[allow(unreachable_code)]
    None
}

/// Show a file or folder in the system file manager.
pub fn reveal(path: &str) {
    use std::process::Command;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = Command::new("explorer").raw_arg(format!("/select,\"{path}\"")).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg("-R").arg(path).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let p = std::path::Path::new(path);
        let dir = if p.is_dir() { p } else { p.parent().unwrap_or(p) };
        let _ = Command::new("xdg-open").arg(dir).spawn();
    }
}
