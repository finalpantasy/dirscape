//! Scanner contract: how a full scan fills an `IndexBuilder`.

use crate::change::{ChangeCursor, FeedKind};
use crate::entry::FsKind;
use crate::index::IndexBuilder;
use crate::util::CancelToken;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Which implementation produced a scan (stored in `IndexMeta`, shown by `ds status`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ScannerKind {
    /// Windows raw `$MFT` read (elevated).
    WindowsMft,
    /// Windows `FSCTL_ENUM_USN_DATA` (elevated).
    WindowsUsnEnum,
    /// Portable parallel directory walk (any OS, any filesystem, no privileges).
    Walk,
    /// macOS `getattrlistbulk` bulk enumeration.
    MacBulk,
    /// Linux `getdents64` + `statx` walk.
    LinuxStatx,
}

#[derive(Clone, Debug)]
#[derive(Default)]
pub struct ScanOptions {
    /// Worker threads. `None` = scanner's choice (`min(available_parallelism, 8)`).
    pub threads: Option<usize>,
    /// Descend into other filesystems mounted below the root. Default false: such directories
    /// are emitted as leaf `MOUNT_POINT` entries and indexed as their own volume.
    pub cross_filesystems: bool,
    /// Absolute paths (and everything below) to skip entirely.
    pub exclude: Vec<PathBuf>,
    /// Stop descending below this depth (root = depth 0). `None` = unlimited.
    pub max_depth: Option<u32>,
}


#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScanPhase {
    Enumerating,
    Resolving,
    Finishing,
}

#[derive(Clone, Debug)]
pub struct ScanProgress {
    pub phase: ScanPhase,
    pub entries: u64,
    pub bytes: u64,
    pub errors: u64,
    /// Directory being read, if cheap to report.
    pub current: Option<PathBuf>,
}

/// Receives throttled progress updates (at most ~10 per second). Implementations must be cheap
/// and non-blocking.
pub trait ProgressSink: Send + Sync {
    fn report(&self, progress: &ScanProgress);
}

/// Discards progress.
pub struct NullProgress;
impl ProgressSink for NullProgress {
    fn report(&self, _progress: &ScanProgress) {}
}

#[derive(Clone)]
pub struct ScanContext {
    pub options: ScanOptions,
    pub cancel: CancelToken,
    pub progress: Arc<dyn ProgressSink>,
}

impl ScanContext {
    pub fn new() -> Self {
        ScanContext {
            options: ScanOptions::default(),
            cancel: CancelToken::new(),
            progress: Arc::new(NullProgress),
        }
    }
}

impl Default for ScanContext {
    fn default() -> Self {
        Self::new()
    }
}

/// One path the scanner could not read. Scans never fail for unreadable entries: they skip,
/// count, and report a bounded sample.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanIssue {
    pub path: PathBuf,
    pub message: String,
}

/// Outcome of a completed scan.
#[derive(Clone, Debug)]
pub struct ScanReport {
    pub scanner: ScannerKind,
    pub entries: u64,
    pub elapsed: Duration,
    /// Entries skipped because of permission or I/O errors.
    pub skipped: u64,
    /// At most 100 samples of skipped paths.
    pub issues: Vec<ScanIssue>,
    /// Journal position captured BEFORE the scan began, for scanners that read a journal
    /// themselves (USN). `None` when the facade opened the feed separately.
    pub start_cursor: Option<ChangeCursor>,
}

/// Fills an `IndexBuilder` with every entry below `root`.
///
/// Contract:
/// * `builder` was created with `IndexBuilder::new(info)`; the scanner sets the root entry's
///   attributes via `builder.set_root_entry` and adds everything else with `add`,
///   `add_unordered` or `graft`.
/// * Cloud placeholders get `allocated = 0` and `CLOUD_ONLY`. Symlinks/junctions/mount points
///   are leaves. Names are converted to UTF-8 (lossy + `LOSSY_NAME`).
/// * Permission or I/O errors on individual entries never fail the scan.
/// * Observe `ctx.cancel` at least once per directory and return `Error::Cancelled`.
/// * May use threads internally; the `&mut IndexBuilder` is only touched from the calling thread.
pub trait Scanner: Send + Sync {
    fn kind(&self) -> ScannerKind;
    fn scan(
        &self,
        root: &Path,
        builder: &mut IndexBuilder,
        ctx: &ScanContext,
    ) -> crate::Result<ScanReport>;
}

/// Result of probing a path: what is it and what could we do with it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Probe {
    pub fs: FsKind,
    /// Mount point / drive root that contains the path.
    pub mount_root: PathBuf,
    /// Whether the process currently has the privileges for the fastest scanner (admin/root).
    pub elevated: bool,
    /// The best scanner available with the current privileges.
    pub best_scanner: ScannerKind,
    /// The best live feed available with the current privileges.
    pub best_feed: FeedKind,
    pub case_sensitive: bool,
    /// Volume label (may be empty).
    pub label: String,
    /// Filesystem-safe key for `VolumeInfo::key` (see `volume_key_from_path`; NTFS drive
    /// letters give `c`, `d`...; volumes without a letter use `vol-<serial>`).
    pub volume_key: String,
    /// Capacity and free bytes of the filesystem (0 if unknown).
    pub total_bytes: u64,
    pub free_bytes: u64,
}

impl Probe {
    /// What every OS crate may fall back to: unprivileged walk, no live feed, OS-default case
    /// rules. `fs` is `Other("")` (unknown).
    pub fn fallback(root: &Path) -> Probe {
        Probe {
            fs: FsKind::Other(String::new()),
            mount_root: root.to_path_buf(),
            elevated: false,
            best_scanner: ScannerKind::Walk,
            best_feed: FeedKind::None,
            case_sensitive: !cfg!(any(windows, target_os = "macos")),
            label: String::new(),
            volume_key: volume_key_from_path(root),
            total_bytes: 0,
            free_bytes: 0,
        }
    }

    /// Build the `VolumeInfo` for an index of `root` from this probe.
    pub fn volume_info(&self, id: crate::ids::VolumeId, root: &Path) -> crate::entry::VolumeInfo {
        crate::entry::VolumeInfo {
            id,
            key: self.volume_key.clone(),
            root_path: root.to_path_buf(),
            label: self.label.clone(),
            fs: self.fs.clone(),
            case_sensitive: self.case_sensitive,
            total_bytes: self.total_bytes,
            free_bytes: self.free_bytes,
        }
    }
}

/// Derive a filesystem-safe volume key from a root path: lowercase ASCII alphanumerics, runs of
/// anything else collapse to `-`, no leading/trailing `-`. `C:\` -> `c`, `A:\dev` -> `a-dev`,
/// `/` -> `root`, `/Volumes/Data` -> `volumes-data`.
pub fn volume_key_from_path(root: &Path) -> String {
    let s = root.to_string_lossy();
    let mut out = String::new();
    let mut dash = false;
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            dash = false;
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() { "root".to_string() } else { out }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        assert_eq!(volume_key_from_path(Path::new("C:\\")), "c");
        assert_eq!(volume_key_from_path(Path::new("A:\\dev")), "a-dev");
        assert_eq!(volume_key_from_path(Path::new("/")), "root");
        assert_eq!(volume_key_from_path(Path::new("/Volumes/My Data")), "volumes-my-data");
    }
}
