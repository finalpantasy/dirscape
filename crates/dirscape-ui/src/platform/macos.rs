//! macOS: an NSVisualEffectView sits behind winit's content view (which carries the Metal layer).

use super::{GlassKind, GlassStatus};
use crate::scene::Rgba;
use objc2::rc::Retained;
use objc2::MainThreadMarker;
use objc2_app_kit::{
    NSAutoresizingMaskOptions, NSColor, NSView, NSVisualEffectBlendingMode, NSVisualEffectMaterial,
    NSVisualEffectState, NSVisualEffectView, NSWindowOrderingMode,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::platform::macos::WindowAttributesExtMacOS;
use winit::window::{Window, WindowAttributes};

pub fn tweak_attributes(attrs: WindowAttributes, kind: GlassKind) -> WindowAttributes {
    match kind {
        GlassKind::Main => attrs
            .with_titlebar_transparent(true)
            .with_title_hidden(true)
            .with_fullsize_content_view(true),
        GlassKind::Popup => attrs
            .with_titlebar_transparent(true)
            .with_title_hidden(true)
            .with_fullsize_content_view(true)
            .with_titlebar_buttons_hidden(true),
    }
}

pub fn apply(window: &Window, kind: GlassKind, _dark: bool) -> GlassStatus {
    let Some(mtm) = MainThreadMarker::new() else {
        return GlassStatus { os_blur: false, name: "not on the main thread", keep: None };
    };
    let Ok(handle) = window.window_handle() else {
        return GlassStatus { os_blur: false, name: "no window handle", keep: None };
    };
    let RawWindowHandle::AppKit(h) = handle.as_raw() else {
        return GlassStatus { os_blur: false, name: "no AppKit handle", keep: None };
    };
    // SAFETY: winit hands out a live NSView for this window and we are on the main thread.
    let content: &NSView = unsafe { h.ns_view.cast::<NSView>().as_ref() };
    let Some(ns_window) = content.window() else {
        return GlassStatus { os_blur: false, name: "view has no window", keep: None };
    };
    ns_window.setOpaque(false);
    ns_window.setBackgroundColor(Some(&NSColor::clearColor()));
    let Some(parent) = (unsafe { content.superview() }) else {
        return GlassStatus { os_blur: false, name: "content view has no superview", keep: None };
    };
    let effect: Retained<NSVisualEffectView> = NSVisualEffectView::new(mtm);
    effect.setFrame(content.frame());
    effect.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
    effect.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
    effect.setState(NSVisualEffectState::Active);
    effect.setMaterial(match kind {
        GlassKind::Main => NSVisualEffectMaterial::Sidebar,
        GlassKind::Popup => NSVisualEffectMaterial::HUDWindow,
    });
    parent.addSubview_positioned_relativeTo(&effect, NSWindowOrderingMode::Below, Some(content));
    GlassStatus { os_blur: true, name: "NSVisualEffectView", keep: Some(Box::new(effect)) }
}

pub fn accent() -> Option<Rgba> {
    // NSColor.controlAccentColor needs a colour-space conversion; the default accent is used instead.
    None
}
