//! Linux scanner and change feeds. Owner: scan-unix agent.
//!
//! Same three-function API as every OS crate (`probe`, `best_scanner`, `open_feed`).
//!
//! * [`StatxScanner`]: parallel `getdents64` + `statx` walk (rayon work stealing across
//!   directories), `st_blocks * 512` allocated size, `FileId(st_ino, st_dev)`, never crosses
//!   filesystems unless `ScanOptions::cross_filesystems`, never enters `/proc`, `/sys`, `/dev`
//!   or other pseudo filesystems.
//! * [`FanotifyFeed`] (`CAP_SYS_ADMIN` + `CAP_DAC_READ_SEARCH`, `FAN_REPORT_DFID_NAME`
//!   whole-filesystem mark) and [`InotifyFeed`] (unprivileged; recursive watches added in
//!   `attach`, watch-limit fallback to polling with `RescanNeeded`). Neither is resumable
//!   across restarts: the cursor is empty, `open_feed` returns `FeedStart::Fresh` and the
//!   service rescans on launch.
//!
//! The decoding and translation modules are plain Rust and compile (and are unit tested) on
//! every OS; everything that touches the kernel is `cfg(target_os = "linux")`.

#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]

mod fsinfo;
mod kbuf;
mod queue;
mod statconv;
mod translate;

#[cfg(target_os = "linux")]
mod fanotify;
#[cfg(target_os = "linux")]
mod inotify;
#[cfg(target_os = "linux")]
mod newtree;
#[cfg(target_os = "linux")]
mod parwalk;
#[cfg(target_os = "linux")]
mod reader;
#[cfg(target_os = "linux")]
mod scanner;
#[cfg(target_os = "linux")]
mod sys;

#[cfg(target_os = "linux")]
pub use fanotify::FanotifyFeed;
#[cfg(target_os = "linux")]
pub use inotify::InotifyFeed;
#[cfg(target_os = "linux")]
pub use scanner::StatxScanner;

#[cfg(target_os = "linux")]
pub use imp::{best_scanner, open_feed, probe};

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use crate::fsinfo::{
        CAP_DAC_READ_SEARCH, CAP_SYS_ADMIN, cap_eff_has, case_sensitive_for, fs_kind_from_magic,
        fs_kind_from_name, mount_for, parse_mountinfo,
    };
    use dirscape_core::{
        ChangeCursor, FeedKind, FeedStart, FsKind, OpenedFeed, Probe, Result, Scanner, ScannerKind,
        volume_key_from_path,
    };
    use std::path::{Path, PathBuf};

    fn caps() -> (bool, bool) {
        let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        (cap_eff_has(&s, CAP_SYS_ADMIN), cap_eff_has(&s, CAP_DAC_READ_SEARCH))
    }

    /// Label of a block device from `/dev/disk/by-label` (empty when none).
    fn label_for(source: &str) -> String {
        if !source.starts_with("/dev/") {
            return String::new();
        }
        let Ok(dev) = std::fs::canonicalize(source) else { return String::new() };
        let Ok(rd) = std::fs::read_dir("/dev/disk/by-label") else { return String::new() };
        for e in rd.flatten() {
            if std::fs::canonicalize(e.path()).ok().as_deref() == Some(dev.as_path()) {
                // udev escapes spaces and other bytes as \xNN.
                let raw = e.file_name().to_string_lossy().into_owned();
                return unescape_udev(&raw);
            }
        }
        String::new()
    }

    fn unescape_udev(s: &str) -> String {
        let b = s.as_bytes();
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'\\'
                && i + 4 <= b.len()
                && b[i + 1] == b'x'
                && let Ok(v) = u8::from_str_radix(&s[i + 2..i + 4], 16)
            {
                out.push(v);
                i += 4;
                continue;
            }
            out.push(b[i]);
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    /// Probe `root`: filesystem kind (statfs magic, mountinfo name for FUSE and the like),
    /// mount root, label, space, privileges, best scanner and feed. Never fails: unknown parts
    /// keep the `Probe::fallback` values.
    pub fn probe(root: &Path) -> Probe {
        let mut p = Probe::fallback(root);
        let real: PathBuf = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let mounts = std::fs::read_to_string("/proc/self/mountinfo")
            .map(|t| parse_mountinfo(&t))
            .unwrap_or_default();
        let mount = mount_for(&real, &mounts);
        if let Some(m) = mount {
            p.mount_root = m.mount_point.clone();
            p.label = label_for(&m.source);
        }
        let magic = sys::statfs_magic(&real).ok();
        if let Some(magic) = magic {
            p.fs = fs_kind_from_magic(magic);
            p.case_sensitive = case_sensitive_for(magic);
        }
        if matches!(&p.fs, FsKind::Other(s) if s.is_empty() || s.starts_with("0x") || s == "fuse") {
            if let Some(k) = mount.and_then(|m| fs_kind_from_name(&m.fstype)) {
                p.fs = k;
            } else if let Some(m) = mount {
                p.fs = FsKind::Other(m.fstype.clone());
            }
        }
        if let Ok((total, free)) = sys::space(&real) {
            p.total_bytes = total;
            p.free_bytes = free;
        }
        let (sys_admin, read_search) = caps();
        p.elevated = sys_admin && read_search;
        if real.is_dir() {
            p.best_scanner = ScannerKind::LinuxStatx;
            p.best_feed = if p.elevated { FeedKind::Fanotify } else { FeedKind::Inotify };
        }
        p.volume_key = volume_key_from_path(root);
        p
    }

    /// The statx scanner for any readable directory (`allow_privileged` changes nothing: the
    /// scanner reads what the process can read either way).
    pub fn best_scanner(root: &Path, allow_privileged: bool) -> Option<Box<dyn Scanner>> {
        let _ = allow_privileged;
        if std::fs::metadata(root).map(|m| m.is_dir()).unwrap_or(false) {
            Some(Box::new(StatxScanner::new()))
        } else {
            None
        }
    }

    /// Open fanotify (if privileged and allowed) or inotify for `root`. `resume` is ignored
    /// (these feeds keep no history): the result is always `FeedStart::Fresh`, which tells the
    /// caller to scan before trusting the feed. `Ok(None)` when `root` is not a directory or
    /// inotify itself is unavailable (instance limit reached, kernel without inotify).
    pub fn open_feed(
        root: &Path,
        resume: Option<&ChangeCursor>,
        allow_privileged: bool,
    ) -> Result<Option<OpenedFeed>> {
        let _ = resume;
        if !std::fs::metadata(root).map(|m| m.is_dir()).unwrap_or(false) {
            return Ok(None);
        }
        if allow_privileged
            && fanotify::privileged()
            && let Ok(f) = FanotifyFeed::open(root)
        {
            return Ok(Some(OpenedFeed { feed: Box::new(f), start: FeedStart::Fresh }));
        }
        match InotifyFeed::open(root) {
            Ok(f) => Ok(Some(OpenedFeed { feed: Box::new(f), start: FeedStart::Fresh })),
            Err(_) => Ok(None),
        }
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn udev_unescape() {
            assert_eq!(super::unescape_udev(r"My\x20Disk"), "My Disk");
            assert_eq!(super::unescape_udev(r"bad\x2"), r"bad\x2");
        }
    }
}
