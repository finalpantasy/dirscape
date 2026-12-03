//! The app icon: a blue folder whose frosted front is a capital D, with treemap tiles showing
//! through it (Windows 11 Fluent style), rendered by `tools/icon-gen` into `assets/icon/png`. Used for the tray, the menu bar and the window.
//! Small sizes come from the simplified small-size drawing, large ones from the full one.

use image::imageops::FilterType;

const PNG_32: &[u8] = include_bytes!("../../../../assets/icon/png/dirscape-32.png");
const PNG_48: &[u8] = include_bytes!("../../../../assets/icon/png/dirscape-48.png");
const PNG_64: &[u8] = include_bytes!("../../../../assets/icon/png/dirscape-64.png");
const PNG_256: &[u8] = include_bytes!("../../../../assets/icon/png/dirscape-256.png");

/// RGBA8, `size` x `size`, straight alpha.
pub fn rgba(size: u32) -> Vec<u8> {
    let size = size.max(1);
    let (src, native) = match size {
        0..=32 => (PNG_32, 32),
        33..=48 => (PNG_48, 48),
        49..=64 => (PNG_64, 64),
        _ => (PNG_256, 256),
    };
    let img = image::load_from_memory_with_format(src, image::ImageFormat::Png)
        .expect("embedded icon PNG decodes")
        .to_rgba8();
    if size == native {
        img.into_raw()
    } else {
        image::imageops::resize(&img, size, size, FilterType::Lanczos3).into_raw()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_has_transparent_corners_and_an_opaque_body() {
        for size in [16u32, 32, 44, 64, 128] {
            let px = rgba(size);
            assert_eq!(px.len(), (size * size * 4) as usize);
            assert_eq!(px[3], 0, "top-left corner is transparent at {size}");
            let at = |fx: f64, fy: f64| {
                let (x, y) = ((size as f64 * fx) as u32, (size as f64 * fy) as u32);
                ((y * size + x) * 4) as usize
            };
            // The D's frosted stem: opaque and light.
            let d = at(0.2, 0.6);
            assert!(px[d + 3] > 200, "the D is opaque at {size}");
            assert!(px[d] > 150 && px[d + 2] > 150, "the D is light at {size}");
            // The folder's back panel, right of the tiles and above the D: opaque and blue.
            let b = at(0.86, 0.32);
            assert!(px[b + 3] > 200, "the folder is opaque at {size}");
            assert!(px[b + 2] > px[b] + 60, "the folder is blue at {size}");
        }
    }
}
