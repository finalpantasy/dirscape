//! Windows scanners and change feed.
//!
//! Compiled only on Windows; the crate is empty elsewhere so `cargo check --workspace
//! --target <any>` works. The three functions `probe`, `best_scanner` and `open_feed` are the
//! API the facade (`dirscape-scan`) selects with `cfg`; `Lister` is the per-directory listing
//! the facade's portable parallel walk uses on Windows.
//!
//! * `ntfs`: bounds-checked FILE record parser (fixups, attributes, data runs, attribute
//!   lists), testable on synthetic records.
//! * `mft`: raw `$MFT` reader (`MftScanner`, elevated, volume roots), parallel parse.
//! * `usn_enum`: `FSCTL_ENUM_USN_DATA` fallback (`UsnEnumScanner`).
//! * `usn` + `feed`: USN journal parser, change translator and `UsnFeed` with a cursor of
//!   `[journal_id, next_usn]`; works unelevated through `FSCTL_READ_UNPRIVILEGED_USN_JOURNAL`.
//! * `dirlist`: unprivileged listing (`FileIdBothDirectoryInfo`, `FindFirstFileExW` fallback).
#![cfg(windows)]

mod attrs;
mod dirlist;
mod feed;
mod items;
mod mft;
mod ntfs;
mod usn;
mod usn_enum;
mod volume;

pub use dirlist::{ListBuf, Lister, WalkChild};
pub use feed::UsnFeed;
pub use mft::MftScanner;
pub use usn_enum::UsnEnumScanner;

use dirscape_core::{
    ChangeCursor, FeedKind, FeedStart, FsKind, OpenedFeed, Probe, RescanReason, Result, Scanner,
    ScannerKind, volume_key_from_path,
};
use std::path::Path;

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED,
};

fn fs_kind(name: &str, remote: bool) -> FsKind {
    if remote {
        return FsKind::Network;
    }
    match name.to_ascii_uppercase().as_str() {
        "NTFS" => FsKind::Ntfs,
        "REFS" => FsKind::Refs,
        "EXFAT" => FsKind::Exfat,
        "FAT32" | "FAT" => FsKind::Fat32,
        _ => FsKind::Other(name.to_string()),
    }
}

/// `c` for `C:\`; `vol-<serial>` for volumes mounted in a folder.
fn key_for(mount: &Path, serial: u32) -> String {
    let s = mount.to_string_lossy();
    let b = s.as_bytes();
    let letter_root = b.len() <= 3 && b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':';
    if letter_root { volume_key_from_path(mount) } else { format!("vol-{serial:08x}") }
}

/// Probe `root`: filesystem kind, volume serial/label/space, elevation, best scanner and feed.
/// Never fails; unknown things degrade to `Probe::fallback` values.
pub fn probe(root: &Path) -> Probe {
    let mut p = Probe::fallback(root);
    let Some(mount) = volume::volume_path_name(root) else { return p };
    p.elevated = volume::is_elevated();
    if let Some(info) = volume::volume_information(&mount) {
        p.fs = fs_kind(&info.fs_name, info.remote);
        p.label = info.label;
        p.volume_key = key_for(&mount, info.serial);
        p.total_bytes = info.total;
        p.free_bytes = info.free;
    }
    let ntfs = p.fs == FsKind::Ntfs;
    p.best_scanner = if p.elevated && ntfs && mft::is_volume_root(root).is_some() {
        ScannerKind::WindowsMft
    } else {
        ScannerKind::Walk
    };
    p.best_feed = if ntfs { FeedKind::Usn } else { FeedKind::None };
    p.case_sensitive = false;
    p.mount_root = mount;
    p
}

/// The fastest scanner this process may use for `root`, or `None` to use the portable walk.
/// `allow_privileged = false` never returns a scanner that needs admin.
pub fn best_scanner(root: &Path, allow_privileged: bool) -> Option<Box<dyn Scanner>> {
    if !allow_privileged {
        return None;
    }
    let p = probe(root);
    (p.best_scanner == ScannerKind::WindowsMft).then(|| Box::new(MftScanner::new()) as Box<dyn Scanner>)
}

/// Open the change feed for `root`, resuming from `resume` if given. `Ok(None)` = no live feed
/// possible here (not NTFS, journal disabled, or the OS refuses the unprivileged read).
pub fn open_feed(
    root: &Path,
    resume: Option<&ChangeCursor>,
    allow_privileged: bool,
) -> Result<Option<OpenedFeed>> {
    let p = probe(root);
    if p.fs != FsKind::Ntfs {
        return Ok(None);
    }
    let Some(device) = volume::volume_device(&p.mount_root) else { return Ok(None) };
    let subtree = mft::is_volume_root(root).is_none();
    match UsnFeed::open(&device, &p.mount_root, resume, allow_privileged, subtree) {
        Ok(Some((feed, kind))) => Ok(Some(OpenedFeed {
            feed: Box::new(feed),
            start: match kind {
                feed::ResumeKind::Fresh => FeedStart::Fresh,
                feed::ResumeKind::Resumed => FeedStart::Resumed,
                feed::ResumeKind::Reset => FeedStart::Reset(RescanReason::JournalReset),
            },
        })),
        Ok(None) => Ok(None),
        Err(e)
            if matches!(
                e.raw_os_error().map(|c| c as u32),
                Some(ERROR_ACCESS_DENIED | ERROR_INVALID_FUNCTION | ERROR_INVALID_PARAMETER | ERROR_NOT_SUPPORTED)
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fs_names_and_keys() {
        assert_eq!(fs_kind("NTFS", false), FsKind::Ntfs);
        assert_eq!(fs_kind("ReFS", false), FsKind::Refs);
        assert_eq!(fs_kind("NTFS", true), FsKind::Network);
        assert_eq!(fs_kind("exFAT", false), FsKind::Exfat);
        assert_eq!(key_for(Path::new(r"C:\"), 1), "c");
        assert_eq!(key_for(Path::new(r"C:\mnt\data\"), 0xabc), "vol-00000abc");
    }

    #[test]
    fn probe_temp_dir_unelevated() {
        let dir = std::env::temp_dir();
        let p = probe(&dir);
        assert!(!p.volume_key.is_empty());
        assert!(dir.starts_with(&p.mount_root) || p.mount_root == dir);
        if !p.elevated {
            assert_eq!(p.best_scanner, ScannerKind::Walk);
            assert!(best_scanner(&dir, true).is_none());
        }
        assert!(best_scanner(&dir, false).is_none());
    }

    #[test]
    fn feed_opens_or_declines_unelevated() {
        // Must never error just because the process is not elevated.
        let dir = std::env::temp_dir();
        let p = probe(&dir);
        eprintln!("probe: fs={:?} mount={} feed={:?} elevated={}", p.fs, p.mount_root.display(), p.best_feed, p.elevated);
        match open_feed(&dir, None, false) {
            Ok(Some(f)) => {
                eprintln!("unprivileged USN feed opened on {}", p.mount_root.display());
                assert_eq!(f.feed.kind(), FeedKind::Usn);
                assert_eq!(f.start, FeedStart::Fresh);
            }
            Ok(None) => {}
            Err(e) => panic!("open_feed failed: {e}"),
        }
    }
}
