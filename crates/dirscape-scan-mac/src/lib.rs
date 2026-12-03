//! macOS scanner and change feed. Owner: scan-unix agent.
//!
//! Same three-function API as every OS crate (`probe`, `best_scanner`, `open_feed`).
//!
//! * [`BulkScanner`]: parallel `getattrlistbulk` enumeration (one call returns name, type,
//!   file id, link count, times, flags and sizes for many entries); dataless files
//!   (`SF_DATALESS`) are `CLOUD_ONLY` with allocated 0; mount points and automount triggers are
//!   leaves.
//! * [`FsEventsFeed`]: FSEvents file-level stream through direct CoreServices FFI, resumable:
//!   the cursor is `[event id, volume UUID hash]`, replayed with `sinceWhen`; a cursor from
//!   another volume or a reset event store gives `FeedStart::Reset`.
//!
//! The buffer decoding and event translation modules are plain Rust and compile (and are unit
//! tested with synthetic data) on every OS; everything that calls the OS is
//! `cfg(target_os = "macos")`.

#![cfg_attr(not(target_os = "macos"), allow(dead_code, unused_imports))]

mod attrbuf;
mod fsev;
#[allow(dead_code)] // shared with the Linux crate; not every method is used here
#[path = "../../dirscape-scan-linux/src/queue.rs"]
mod queue;

#[cfg(target_os = "macos")]
mod fsevents;
#[cfg(target_os = "macos")]
#[path = "../../dirscape-scan-linux/src/parwalk.rs"]
mod parwalk;
#[cfg(target_os = "macos")]
mod scanner;
#[cfg(target_os = "macos")]
mod sys;

#[cfg(target_os = "macos")]
pub use fsevents::FsEventsFeed;
#[cfg(target_os = "macos")]
pub use imp::{best_scanner, open_feed, probe};
#[cfg(target_os = "macos")]
pub use scanner::BulkScanner;

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use crate::attrbuf::fs_kind_from_typename;
    use dirscape_core::{
        ChangeCursor, FeedKind, OpenedFeed, Probe, Result, Scanner, ScannerKind,
        volume_key_from_path,
    };
    use std::path::Path;

    /// Probe `root`: filesystem kind (`statfs`), mount point, volume name, space, case
    /// sensitivity (`pathconf`), best scanner and feed. Never fails: unknown parts keep the
    /// `Probe::fallback` values.
    pub fn probe(root: &Path) -> Probe {
        let mut p = Probe::fallback(root);
        if let Some((ty, mnt, total, free)) = sys::statfs_info(root) {
            p.fs = fs_kind_from_typename(&ty);
            p.label = sys::volume_name(&mnt).unwrap_or_default();
            p.mount_root = mnt;
            p.total_bytes = total;
            p.free_bytes = free;
        }
        if let Some(cs) = sys::case_sensitive(root) {
            p.case_sensitive = cs;
        }
        p.elevated = sys::is_root();
        if std::fs::metadata(root).map(|m| m.is_dir()).unwrap_or(false) {
            p.best_scanner = ScannerKind::MacBulk;
            p.best_feed = FeedKind::FsEvents;
        }
        p.volume_key = volume_key_from_path(root);
        p
    }

    /// The bulk scanner for any readable directory. macOS needs no elevation, so
    /// `allow_privileged` changes nothing (Full Disk Access is granted per app, never prompted).
    pub fn best_scanner(root: &Path, allow_privileged: bool) -> Option<Box<dyn Scanner>> {
        let _ = allow_privileged;
        if std::fs::metadata(root).map(|m| m.is_dir()).unwrap_or(false) {
            Some(Box::new(BulkScanner::new()))
        } else {
            None
        }
    }

    /// Open an FSEvents stream for `root`, resuming after `resume` when the cursor is still
    /// valid (`FeedStart::Resumed`), else `Fresh` (no cursor) or `Reset` (unusable cursor).
    /// `Ok(None)` when `root` is not a directory.
    pub fn open_feed(
        root: &Path,
        resume: Option<&ChangeCursor>,
        allow_privileged: bool,
    ) -> Result<Option<OpenedFeed>> {
        let _ = allow_privileged;
        if !std::fs::metadata(root).map(|m| m.is_dir()).unwrap_or(false) {
            return Ok(None);
        }
        let (feed, start) = FsEventsFeed::open(root, resume)?;
        Ok(Some(OpenedFeed { feed: Box::new(feed), start }))
    }
}
