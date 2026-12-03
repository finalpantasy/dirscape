//! Colours for the glass UI: dark first, light mode follows the system, accent from the system.

use crate::scene::Rgba;

#[derive(Clone, Copy, Debug)]
pub struct Theme {
    pub dark: bool,
    pub accent: Rgba,
    /// Primary text, high contrast.
    pub text: Rgba,
    pub text_dim: Rgba,
    pub text_faint: Rgba,
    /// Glass panel tint, sheen and 1px border.
    pub glass_tint: Rgba,
    pub glass_sheen: Rgba,
    pub glass_border: Rgba,
    /// Popup / acrylic panels are a little denser.
    pub glass_tint_dense: Rgba,
    pub canvas: Rgba,
    pub canvas_border: Rgba,
    pub chip: Rgba,
    pub chip_hover: Rgba,
    pub hairline: Rgba,
    pub row_hover: Rgba,
    pub shadow: Rgba,
}

pub const DEFAULT_ACCENT_DARK: u32 = 0x5aa2ff;
pub const DEFAULT_ACCENT_LIGHT: u32 = 0x1f6feb;

impl Theme {
    pub fn new(dark: bool, accent: Option<Rgba>) -> Theme {
        let accent = accent.unwrap_or_else(|| Rgba::hex(if dark { DEFAULT_ACCENT_DARK } else { DEFAULT_ACCENT_LIGHT }));
        if dark {
            Theme {
                dark,
                accent,
                text: Rgba::hex(0xf4f6fa),
                text_dim: Rgba::hex(0xb9c0cd),
                text_faint: Rgba::hex(0x8f97a7),
                glass_tint: Rgba::new(0.075, 0.085, 0.11, 0.50),
                glass_sheen: Rgba::new(1.0, 1.0, 1.0, 0.06),
                glass_border: Rgba::new(1.0, 1.0, 1.0, 0.17),
                glass_tint_dense: Rgba::new(0.07, 0.078, 0.10, 0.66),
                canvas: Rgba::new(0.03, 0.035, 0.05, 0.38),
                canvas_border: Rgba::new(1.0, 1.0, 1.0, 0.10),
                chip: Rgba::new(1.0, 1.0, 1.0, 0.07),
                chip_hover: Rgba::new(1.0, 1.0, 1.0, 0.13),
                hairline: Rgba::new(1.0, 1.0, 1.0, 0.10),
                row_hover: Rgba::new(1.0, 1.0, 1.0, 0.08),
                shadow: Rgba::new(0.0, 0.0, 0.0, 0.42),
            }
        } else {
            Theme {
                dark,
                accent,
                text: Rgba::hex(0x14171c),
                text_dim: Rgba::hex(0x464d5b),
                text_faint: Rgba::hex(0x687083),
                glass_tint: Rgba::new(0.97, 0.975, 0.985, 0.58),
                glass_sheen: Rgba::new(1.0, 1.0, 1.0, 0.35),
                glass_border: Rgba::new(1.0, 1.0, 1.0, 0.80),
                glass_tint_dense: Rgba::new(0.97, 0.975, 0.985, 0.74),
                canvas: Rgba::new(1.0, 1.0, 1.0, 0.32),
                canvas_border: Rgba::new(0.0, 0.0, 0.0, 0.10),
                chip: Rgba::new(0.0, 0.0, 0.0, 0.055),
                chip_hover: Rgba::new(0.0, 0.0, 0.0, 0.10),
                hairline: Rgba::new(0.0, 0.0, 0.0, 0.10),
                row_hover: Rgba::new(0.0, 0.0, 0.0, 0.06),
                shadow: Rgba::new(0.1, 0.12, 0.2, 0.25),
            }
        }
    }

    /// Text colour readable on top of the accent.
    pub fn on_accent(&self) -> Rgba {
        let a = self.accent.0;
        let lum = 0.2126 * a[0] + 0.7152 * a[1] + 0.0722 * a[2];
        if lum > 0.55 { Rgba::hex(0x0b0d12) } else { Rgba::hex(0xffffff) }
    }
}
