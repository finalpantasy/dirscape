//! Spacebar preview: images (decoded and downscaled), text (first 200 lines) and folder
//! summaries. File work runs on its own thread; only the newest request is served.

use crossbeam_channel::{Receiver, Sender, unbounded};
use dirscape_proto::TreeResponse;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

pub const MAX_TEXT_LINES: usize = 200;
const MAX_TEXT_BYTES: u64 = 256 * 1024;
const MAX_IMAGE_BYTES: u64 = 96 * 1024 * 1024;
const MAX_IMAGE_SIDE: u32 = 1280;

#[derive(Clone)]
pub enum PreviewData {
    None,
    Loading,
    Image { id: u64, width: u32, height: u32, rgba: Arc<Vec<u8>>, info: String },
    Text { lines: Vec<String>, truncated: bool, info: String },
    Folder { tree: Box<TreeResponse> },
    Meta { info: String },
    Error(String),
}

pub struct PreviewResult {
    pub seq: u64,
    pub path: String,
    pub data: PreviewData,
}

pub struct PreviewWorker {
    tx: Sender<(u64, String)>,
    pub rx: Receiver<PreviewResult>,
}

impl PreviewWorker {
    pub fn start(wake: Arc<dyn Fn() + Send + Sync>) -> PreviewWorker {
        let (tx, crx) = unbounded::<(u64, String)>();
        let (rtx, rx) = unbounded::<PreviewResult>();
        let _ = std::thread::Builder::new().name("dirscape-preview".into()).spawn(move || {
            while let Ok(mut req) = crx.recv() {
                while let Ok(newer) = crx.try_recv() {
                    req = newer;
                }
                let data = load(Path::new(&req.1), req.0);
                if rtx.send(PreviewResult { seq: req.0, path: req.1, data }).is_err() {
                    break;
                }
                wake();
            }
        });
        PreviewWorker { tx, rx }
    }

    pub fn request(&self, seq: u64, path: String) {
        let _ = self.tx.send((seq, path));
    }
}

fn is_image_ext(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref(),
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp")
    )
}

fn load(path: &Path, seq: u64) -> PreviewData {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) => return PreviewData::Error(format!("Cannot read this item: {e}")),
    };
    let size = meta.len();
    if meta.is_dir() {
        return PreviewData::None;
    }
    let size_s = crate::model::human_size(size);
    if is_image_ext(path) {
        if size > MAX_IMAGE_BYTES {
            return PreviewData::Meta { info: format!("Image too large to preview ({size_s})") };
        }
        let reader = match image::ImageReader::open(path).and_then(|r| r.with_guessed_format()) {
            Ok(r) => r,
            Err(e) => return PreviewData::Error(e.to_string()),
        };
        let fmt = reader.format().map(|f| format!("{f:?}").to_uppercase()).unwrap_or_default();
        return match reader.decode() {
            Ok(img) => {
                let (w, h) = (img.width(), img.height());
                let small = if w.max(h) > MAX_IMAGE_SIDE { img.thumbnail(MAX_IMAGE_SIDE, MAX_IMAGE_SIDE) } else { img };
                let rgba = small.to_rgba8();
                PreviewData::Image {
                    id: 0x7000_0000_0000_0000 | seq,
                    width: rgba.width(),
                    height: rgba.height(),
                    rgba: Arc::new(rgba.into_raw()),
                    info: format!("{w} x {h} {fmt} - {size_s}"),
                }
            }
            Err(e) => PreviewData::Error(format!("Cannot decode this image: {e}")),
        };
    }
    // Text sniff: read the head, reject NULs and invalid UTF-8 runs.
    let mut buf = Vec::new();
    match std::fs::File::open(path).and_then(|f| f.take(MAX_TEXT_BYTES).read_to_end(&mut buf)) {
        Ok(_) => {}
        Err(e) => return PreviewData::Error(format!("Cannot read this file: {e}")),
    }
    if buf.is_empty() {
        return PreviewData::Meta { info: "Empty file".into() };
    }
    let probe = &buf[..buf.len().min(8192)];
    if probe.contains(&0) {
        return PreviewData::Meta { info: format!("Binary file - {size_s}") };
    }
    let text = String::from_utf8_lossy(&buf);
    let bad = text.chars().take(8192).filter(|c| *c == '\u{fffd}').count();
    if bad > 8 {
        return PreviewData::Meta { info: format!("Binary file - {size_s}") };
    }
    let mut lines: Vec<String> = Vec::new();
    let mut truncated = size > buf.len() as u64;
    for l in text.lines() {
        if lines.len() >= MAX_TEXT_LINES {
            truncated = true;
            break;
        }
        let mut s = l.replace('\t', "    ");
        if s.chars().count() > 400 {
            s = s.chars().take(400).collect::<String>() + "...";
        }
        lines.push(s);
    }
    PreviewData::Text { lines, truncated, info: size_s }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_head_is_capped() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.txt");
        let body: String = (0..500).map(|i| format!("line {i}\n")).collect();
        std::fs::write(&p, body).unwrap();
        match load(&p, 1) {
            PreviewData::Text { lines, truncated, .. } => {
                assert_eq!(lines.len(), MAX_TEXT_LINES);
                assert!(truncated);
                assert_eq!(lines[0], "line 0");
            }
            _ => panic!("expected text"),
        }
    }

    #[test]
    fn binary_is_not_text() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.bin");
        std::fs::write(&p, [1u8, 2, 0, 3, 4]).unwrap();
        assert!(matches!(load(&p, 1), PreviewData::Meta { .. }));
    }

    #[test]
    fn image_decodes_and_reports_size() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.png");
        image::RgbaImage::from_pixel(8, 4, image::Rgba([10, 20, 30, 255])).save(&p).unwrap();
        match load(&p, 7) {
            PreviewData::Image { width, height, info, .. } => {
                assert_eq!((width, height), (8, 4));
                assert!(info.starts_with("8 x 4"));
            }
            _ => panic!("expected image"),
        }
    }
}
