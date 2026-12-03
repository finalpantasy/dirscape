//! Windows: Mica Alt (main window), acrylic (popup), immersive dark mode, rounded corners.

use super::{GlassKind, GlassStatus};
use crate::scene::Rgba;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Graphics::Dwm::*;
use windows_sys::Win32::UI::Controls::MARGINS;
use winit::platform::windows::{WindowAttributesExtWindows, CornerPreference};
use winit::window::{Window, WindowAttributes};

pub fn tweak_attributes(attrs: WindowAttributes, kind: GlassKind) -> WindowAttributes {
    // The swapchain is a DirectComposition visual, so the window needs no redirection bitmap
    // for its transparent pixels to reach the DWM backdrop.
    let attrs = attrs.with_no_redirection_bitmap(true);
    match kind {
        GlassKind::Main => attrs,
        GlassKind::Popup => attrs.with_skip_taskbar(true).with_corner_preference(CornerPreference::Round),
    }
}

fn hwnd_of(window: &Window) -> Option<HWND> {
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get() as HWND),
        _ => None,
    }
}

unsafe fn set_attr(hwnd: HWND, attr: i32, value: i32) -> i32 {
    // SAFETY: `value` outlives the call and the size matches the 4-byte attributes used here.
    unsafe { DwmSetWindowAttribute(hwnd, attr as _, &value as *const i32 as *const _, 4) }
}

pub fn set_dark(window: &Window, dark: bool) {
    if let Some(h) = hwnd_of(window) {
        unsafe {
            let _ = set_attr(h, DWMWA_USE_IMMERSIVE_DARK_MODE as i32, dark as i32);
        }
    }
}

pub fn apply(window: &Window, kind: GlassKind, dark: bool) -> GlassStatus {
    let Some(h) = hwnd_of(window) else {
        return GlassStatus { os_blur: false, name: "no window handle", keep: None };
    };
    unsafe {
        let _ = set_attr(h, DWMWA_USE_IMMERSIVE_DARK_MODE as i32, dark as i32);
        // Round corners (Windows 11; ignored earlier).
        let _ = set_attr(h, DWMWA_WINDOW_CORNER_PREFERENCE as i32, 2);
        // Let the backdrop reach under the whole client area.
        let m = MARGINS { cxLeftWidth: -1, cxRightWidth: -1, cyTopHeight: -1, cyBottomHeight: -1 };
        let _ = DwmExtendFrameIntoClientArea(h, &m);
        let (ty, name) = match kind {
            GlassKind::Main => (4, "Mica Alt"),
            GlassKind::Popup => (3, "Acrylic"),
        };
        let hr = set_attr(h, DWMWA_SYSTEMBACKDROP_TYPE as i32, ty);
        if hr >= 0 {
            return GlassStatus { os_blur: true, name, keep: None };
        }
        // Windows 11 21H2 only knows the older Mica switch.
        if kind == GlassKind::Main && set_attr(h, 1029, 1) >= 0 {
            return GlassStatus { os_blur: true, name: "Mica", keep: None };
        }
    }
    GlassStatus { os_blur: false, name: "tinted fallback (no DWM backdrop)", keep: None }
}

/// `HKCU\Software\Microsoft\Windows\DWM\AccentColor` is 0xAABBGGRR.
pub fn accent() -> Option<Rgba> {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
    let sub: Vec<u16> = "Software\\Microsoft\\Windows\\DWM\0".encode_utf16().collect();
    let val: Vec<u16> = "AccentColor\0".encode_utf16().collect();
    let mut data: u32 = 0;
    let mut size: u32 = 4;
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            sub.as_ptr(),
            val.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            &mut data as *mut u32 as *mut _,
            &mut size,
        )
    };
    if rc != 0 {
        return None;
    }
    let (r, g, b) = ((data & 0xff) as u8, ((data >> 8) & 0xff) as u8, ((data >> 16) & 0xff) as u8);
    Some(Rgba::hex(((r as u32) << 16) | ((g as u32) << 8) | b as u32))
}
