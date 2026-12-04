//! Disk time machine and live write feed. Owner: history agent.
//!
//! * Snapshots: daily DIRECTORY-LEVEL totals per volume (never per file) so they stay small.
//!   Compact binary: relative paths front-coded, LZ4-compressed, hashed, written atomically
//!   (`table`).
//! * Change log: rolling record of applied `FsChange`s (default retention 30 days, size-capped)
//!   in append-only segment files that tolerate truncation (`changelog`).
//! * Diff / timeline answered from snapshots, with the live index as the "now" end; file-level
//!   drill-down comes from the change log (`store`, `diff`, `records`).
//! * Live write feed: in-memory fan-out of `WriteEvent`s with per-file and per-process rate
//!   aggregation (`live`), fed by per-OS sources (`source`: ETW on Windows, fanotify on Linux,
//!   file-level changes everywhere).
//!
//! Stored under `DataDirs::history_dir(role)`, one subfolder per volume key. Single writer (the
//! service, or the in-process fallback); readers open read-only.
//!
//! This crate returns the `dirscape_proto` DTOs directly so the service handler can forward them
//! unchanged.
//!
//! # Wiring (service side)
//! ```text
//! let recs = HistoryStore::records_before(&index, &batch.changes, now); // BEFORE apply
//! index.apply_all(&batch.changes);
//! store.append_changes(vol, key, &recs)?;
//! live.publish(&batch.writes);                 // process-level events from the feed, if any
//! if batch.writes.is_empty() { live.publish_records(&recs); } // else file-level fallback
//! ```

pub mod changelog;
pub mod diff;
pub mod estimate;
pub mod live;
pub mod records;
pub mod source;
pub mod store;
pub mod table;
pub mod util;

#[cfg(target_os = "linux")]
pub mod fanotify;
#[cfg(windows)]
pub mod etw;

#[cfg(test)]
mod testutil;

use dirscape_core::Micros;
use dirscape_proto::SizeBasis;
use serde::{Deserialize, Serialize};
use std::time::Duration;

pub use diff::{DiffOutcome, diff_tables, thin};
pub use live::{FileRate, LiveConfig, LiveWriteFeed, ProcessRate, Subscription};
pub use records::{FileChange, aggregate_file_changes, records_after, records_before};
pub use source::{
    Attribution, SourceHandle, SourceStatus, Unavailable, start_process_attribution,
    writes_from_records,
};
pub use store::{HistoryStore, StoreConfig};
pub use table::{DirRow, DirTable, SnapHeader};
pub use util::volume_dir_name;

#[derive(Debug, thiserror::Error)]
pub enum HistoryError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("history store is locked by another writer")]
    Locked,
    #[error("history data is corrupt: {0}")]
    Corrupt(String),
    /// No snapshot exists at or before the requested time.
    #[error("no snapshot available for {0}")]
    NoSnapshot(String),
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, HistoryError>;

// ---- policies ------------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SnapshotPolicy {
    /// Do not record a new snapshot of a volume if one exists younger than this. `ZERO` forces
    /// one (use [`SnapshotPolicy::on_demand`]).
    pub min_interval: Duration,
    /// Skip directories whose allocated total is below this (keeps snapshots small).
    pub min_dir_bytes: u64,
    /// Hard cap on directories per snapshot (largest kept).
    pub max_dirs: usize,
}

impl Default for SnapshotPolicy {
    fn default() -> Self {
        SnapshotPolicy {
            min_interval: Duration::from_secs(20 * 3600),
            min_dir_bytes: 1 << 20,
            max_dirs: 200_000,
        }
    }
}

impl SnapshotPolicy {
    /// The default filters, but always record (a snapshot on demand).
    pub fn on_demand() -> Self {
        SnapshotPolicy { min_interval: Duration::ZERO, ..SnapshotPolicy::default() }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RetentionPolicy {
    /// Change-log and snapshot retention. Default 30 days.
    pub max_age: Duration,
    /// Total size cap of the history folder; oldest data is dropped first.
    pub max_bytes: u64,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        RetentionPolicy { max_age: Duration::from_secs(30 * 86_400), max_bytes: 512 << 20 }
    }
}

// ---- records -------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotInfo {
    pub volume_key: String,
    pub at: Micros,
    pub dirs: u64,
    /// Sum of allocated bytes of the volume root at that time.
    pub allocated: u64,
}

/// One applied change, for the rolling change log ("what changed, when").
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeRecord {
    pub at: Micros,
    pub kind: ChangeKind,
    /// Absolute path after the change (for renames: the new path).
    pub path: String,
    /// Previous path for renames.
    pub from_path: Option<String>,
    /// Logical size after the change (0 for deletes). For directories that are renamed or
    /// deleted this is the subtree total.
    pub logical: u64,
    /// Allocated size after the change.
    pub allocated: u64,
    /// Sizes before the change, when known (`HistoryStore::records_before` always knows them).
    pub prev_logical: Option<u64>,
    pub prev_allocated: Option<u64>,
    pub is_dir: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChangeKind {
    Created,
    Deleted,
    Renamed,
    Resized,
    Attrs,
}

/// Convenience used by `Diff` handlers: `SizeBasis` aware sort key of an entry.
pub fn growth(entry: &dirscape_proto::DiffEntry, by: SizeBasis) -> i128 {
    entry.delta(by)
}

/// Reference to "the live index right now" for `SnapshotRef`s in responses.
pub fn live_ref(now: Micros) -> dirscape_proto::SnapshotRef {
    dirscape_proto::SnapshotRef { id: "live".into(), at: now }
}
