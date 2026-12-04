//! Data-transfer types shared by the wire protocol, `dirscape-history`, `dirscape-tools`, the
//! CLI (`--json` output IS these types), the MCP server and the UI.
//!
//! Rules (stable schema; additive changes only, always `#[serde(default)]` on new fields):
//! * Paths are UTF-8 `String`s, absolute, in the OS's native form (`C:\dev\x`, `/home/u/x`).
//!   Entries whose real name is not valid Unicode carry `EntryFlags::LOSSY_NAME` in `flags`.
//! * `EntryId`s never appear here; they are only valid inside one index in one process.
//! * Sizes are bytes (`u64`); times are microseconds since the Unix epoch (`i64`, 0 = unknown).
//!   JSON consumers that parse numbers as doubles lose precision above 2^53; that is accepted.
//! * Enums serialize as lowercase snake_case strings.

use serde::{Deserialize, Serialize};

/// Which size to rank and total by.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SizeBasis {
    /// Apparent size.
    Logical,
    /// Bytes on disk (cluster/block allocated; 0 for cloud placeholders). Default.
    #[default]
    Allocated,
}

/// One file or directory in a result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeDto {
    pub volume: u32,
    pub path: String,
    pub name: String,
    pub is_dir: bool,
    pub logical: u64,
    pub allocated: u64,
    /// For directories: files in the subtree. 0 for files.
    #[serde(default)]
    pub files: u64,
    /// For directories: subdirectories in the subtree (excluding itself). 0 for files.
    #[serde(default)]
    pub dirs: u64,
    #[serde(default)]
    pub modified: i64,
    #[serde(default)]
    pub created: i64,
    /// `dirscape_core::EntryFlags` bits.
    #[serde(default)]
    pub flags: u32,
    /// Search relevance (higher is better); 0 outside search.
    #[serde(default)]
    pub score: u32,
}

/// A directory tree trimmed for display.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeNode {
    pub node: NodeDto,
    /// Largest children first (by the requested `SizeBasis`), at most `max_children`.
    pub children: Vec<TreeNode>,
    /// Children that were left out (smaller than the kept ones).
    #[serde(default)]
    pub omitted_children: u64,
    /// Total bytes (requested basis) of the omitted children.
    #[serde(default)]
    pub omitted_bytes: u64,
}

// ---------------------------------------------------------------------------------------------
// Search / Top / Tree
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortDto {
    #[default]
    Relevance,
    Name,
    Path,
    Size,
    Allocated,
    Modified,
    Created,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchRequest {
    /// Query language text (see `dirscape_core::query`).
    pub query: String,
    #[serde(default = "default_search_limit")]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
    #[serde(default)]
    pub sort: SortDto,
    /// Flip the default direction of `sort`.
    #[serde(default)]
    pub reverse: bool,
    /// Restrict to these volumes (`None` = all).
    #[serde(default)]
    pub volumes: Option<Vec<u32>>,
    #[serde(default = "default_true")]
    pub include_dirs: bool,
}

fn default_search_limit() -> usize {
    100
}
fn default_true() -> bool {
    true
}

impl SearchRequest {
    pub fn new(query: impl Into<String>) -> Self {
        SearchRequest {
            query: query.into(),
            limit: default_search_limit(),
            offset: 0,
            sort: SortDto::Relevance,
            reverse: false,
            volumes: None,
            include_dirs: true,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResponse {
    pub hits: Vec<NodeDto>,
    pub total_matches: u64,
    pub elapsed_us: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TopKind {
    Files,
    Dirs,
    #[default]
    Both,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopRequest {
    /// Scope. `None` = every volume's root.
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default = "default_top_count")]
    pub count: usize,
    #[serde(default)]
    pub by: SizeBasis,
    #[serde(default)]
    pub kind: TopKind,
}

fn default_top_count() -> usize {
    20
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopResponse {
    /// The scope itself with its totals (None if the scope was "all volumes").
    #[serde(default)]
    pub scope: Option<NodeDto>,
    pub items: Vec<NodeDto>,
    pub elapsed_us: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeRequest {
    #[serde(default)]
    pub path: Option<String>,
    /// Levels below `path`. 0 = just the node.
    #[serde(default = "default_tree_depth")]
    pub depth: u32,
    #[serde(default = "default_max_children")]
    pub max_children: usize,
    #[serde(default)]
    pub by: SizeBasis,
    /// Drop children smaller than this many bytes (counted into `omitted_*`).
    #[serde(default)]
    pub min_bytes: u64,
}

fn default_tree_depth() -> u32 {
    2
}
fn default_max_children() -> usize {
    50
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeResponse {
    pub root: TreeNode,
    pub elapsed_us: u64,
}

// ---------------------------------------------------------------------------------------------
// History: Diff / Timeline
// ---------------------------------------------------------------------------------------------

/// A point in time given by the user: `7d`, `2025-01-31`, or absolute microseconds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TimePoint {
    /// This long ago, in seconds.
    Ago {
        seconds: u64,
    },
    At {
        micros: i64,
    },
    /// The live index right now (only valid as an upper bound).
    Now,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffRequest {
    pub since: TimePoint,
    #[serde(default = "default_now")]
    pub until: TimePoint,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default = "default_diff_limit")]
    pub limit: usize,
    #[serde(default)]
    pub by: SizeBasis,
}

fn default_now() -> TimePoint {
    TimePoint::Now
}
fn default_diff_limit() -> usize {
    100
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffKind {
    Added,
    Removed,
    Grew,
    Shrank,
}

/// Directory-level change between two snapshots (snapshots store directory totals only).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffEntry {
    pub path: String,
    pub kind: DiffKind,
    pub before_logical: u64,
    pub after_logical: u64,
    pub before_allocated: u64,
    pub after_allocated: u64,
    #[serde(default)]
    pub before_files: u64,
    #[serde(default)]
    pub after_files: u64,
}

impl DiffEntry {
    pub fn delta(&self, by: SizeBasis) -> i128 {
        match by {
            SizeBasis::Logical => self.after_logical as i128 - self.before_logical as i128,
            SizeBasis::Allocated => self.after_allocated as i128 - self.before_allocated as i128,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotRef {
    /// Stable id (the snapshot's timestamp in micros as decimal, or `live`).
    pub id: String,
    pub at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffResponse {
    pub from: SnapshotRef,
    pub to: SnapshotRef,
    /// Sorted by absolute growth (requested basis), biggest first, at most `limit`.
    pub entries: Vec<DiffEntry>,
    pub net_logical: i64,
    pub net_allocated: i64,
    /// More changed directories existed than `limit`.
    #[serde(default)]
    pub truncated: bool,
    /// No snapshot reached back to `since`, so this is an estimate from modification times in
    /// the live index: bytes written since then, per directory. Deletions are not seen.
    #[serde(default)]
    pub estimated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineRequest {
    /// Directory. `None` = whole index.
    #[serde(default)]
    pub path: Option<String>,
    pub from: TimePoint,
    #[serde(default = "default_now")]
    pub to: TimePoint,
    #[serde(default = "default_timeline_points")]
    pub max_points: usize,
}

fn default_timeline_points() -> usize {
    200
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelinePoint {
    pub at: i64,
    pub logical: u64,
    pub allocated: u64,
    pub files: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineResponse {
    pub path: String,
    pub points: Vec<TimelinePoint>,
}

// ---------------------------------------------------------------------------------------------
// Tools: Dupes / Cleanup
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "rule", rename_all = "snake_case")]
pub enum KeepRule {
    Newest,
    Oldest,
    ShortestPath,
    /// Keep the copy inside this folder.
    InFolder {
        path: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DupesRequest {
    /// Scopes to search. Empty = all volumes.
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default = "default_min_dupe_size")]
    pub min_size: u64,
    #[serde(default = "default_dupe_groups")]
    pub max_groups: usize,
    /// If set, each group gets `suggested_keep`.
    #[serde(default)]
    pub keep: Option<KeepRule>,
}

fn default_min_dupe_size() -> u64 {
    1 << 20
}
fn default_dupe_groups() -> usize {
    200
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DupeFile {
    pub volume: u32,
    pub path: String,
    pub modified: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DupeGroup {
    pub size: u64,
    /// BLAKE3 of the full content, lowercase hex.
    pub hash: String,
    pub files: Vec<DupeFile>,
    /// `size * (files.len() - 1)`.
    pub wasted_bytes: u64,
    /// Index into `files` of the copy `keep` says to keep.
    #[serde(default)]
    pub suggested_keep: Option<usize>,
}

/// Something that was skipped (unreadable file, vanished mid-run).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedItem {
    pub path: String,
    pub reason: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DupesResponse {
    /// Biggest wasted bytes first.
    pub groups: Vec<DupeGroup>,
    pub total_wasted_bytes: u64,
    pub files_examined: u64,
    pub files_hashed: u64,
    #[serde(default)]
    pub skipped: Vec<SkippedItem>,
    /// False if `max_groups` cut the list or the run was cancelled.
    pub complete: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Safety {
    /// Safe to delete; nothing depends on it.
    Safe,
    /// Deleting is fine but the app/tool rebuilds it (costs time, not data).
    Rebuildable,
    /// A human should look first.
    Review,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupFinding {
    /// Detector id, e.g. `rust-target`, `node-modules`, `xcode-derived-data`.
    pub detector: String,
    /// Short title for lists: "Rust build output".
    pub title: String,
    pub volume: u32,
    pub path: String,
    pub logical: u64,
    pub allocated: u64,
    pub files: u64,
    pub safety: Safety,
    /// What deleting costs, in plain words: "rebuilds on next cargo build".
    pub cost: String,
    /// Detector says: show, never delete (Docker/WSL disks, journald, package caches).
    #[serde(default)]
    pub report_only: bool,
    /// Last time anything under it changed (micros), for "untouched for N days".
    #[serde(default)]
    pub last_modified: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupRequest {
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub min_bytes: u64,
    /// Only findings at least this safe (`Safe` < `Rebuildable` < `Review`). `None` = all.
    #[serde(default)]
    pub max_safety: Option<Safety>,
    /// Restrict to these detector ids. Empty = all.
    #[serde(default)]
    pub detectors: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupResponse {
    /// Biggest allocated first.
    pub findings: Vec<CleanupFinding>,
    pub total_allocated: u64,
}

// ---------------------------------------------------------------------------------------------
// Live write feed
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteKind {
    Created,
    Written,
    Deleted,
    Renamed,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WriteEventDto {
    pub at: i64,
    pub kind: WriteKind,
    pub path: String,
    /// Bytes written in this event or aggregation window (0 if unknown).
    #[serde(default)]
    pub bytes: u64,
    /// Recent rate for this file; 0 if unknown.
    #[serde(default)]
    pub bytes_per_sec: f64,
    /// Present only when the platform can attribute writes (Windows ETW, Linux fanotify).
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub process: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveFilter {
    /// Only paths under this directory.
    #[serde(default)]
    pub path_prefix: Option<String>,
    /// Drop events slower than this rate.
    #[serde(default)]
    pub min_bytes_per_sec: u64,
}

// ---------------------------------------------------------------------------------------------
// Status
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum VolumeState {
    /// Full scan in progress.
    Scanning {
        entries: u64,
        bytes: u64,
    },
    /// Index is current and a change feed is running.
    Live,
    /// Index is current as of `last_scan_at` but no change feed runs (rescan on schedule).
    Static,
    /// Replaying changes after a restart.
    CatchingUp,
    Error {
        message: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeStatus {
    pub id: u32,
    pub key: String,
    pub root: String,
    pub label: String,
    pub fs: String,
    pub state: VolumeState,
    pub entries: u64,
    pub logical: u64,
    pub allocated: u64,
    /// Filesystem capacity and free bytes (0 if unknown).
    pub total_bytes: u64,
    pub free_bytes: u64,
    /// `ScannerKind` debug name of the last scan, e.g. `WindowsMft`, `Walk`.
    pub scanner: String,
    /// `FeedKind` debug name, e.g. `Usn`, `FsEvents`, `None`.
    pub feed: String,
    pub last_scan_at: i64,
    pub last_change_at: i64,
    /// Skipped (unreadable) entries in the last scan.
    #[serde(default)]
    pub skipped: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobStatus {
    pub id: u64,
    pub kind: String,
    pub message: String,
    #[serde(default)]
    pub done: u64,
    #[serde(default)]
    pub total: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusResponse {
    pub version: String,
    pub proto: u32,
    pub pid: u32,
    pub uptime_secs: u64,
    /// Running with admin/root rights.
    pub elevated: bool,
    pub volumes: Vec<VolumeStatus>,
    #[serde(default)]
    pub jobs: Vec<JobStatus>,
    /// Resident memory of the service process, bytes (0 if unknown).
    #[serde(default)]
    pub memory_bytes: u64,
    /// How live writes are attributed: `"process (etw)"`, `"process (fanotify)"`, or
    /// `"file-level: <why no process names>"`. Empty when unknown.
    #[serde(default)]
    pub write_attribution: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RescanRequest {
    /// Directory to rescan (inside an indexed volume). `None` with no `volume` = everything.
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub volume: Option<u32>,
}

/// Progress of a long request, sent as `Event::Progress` before the terminal response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgressDto {
    pub stage: String,
    pub done: u64,
    #[serde(default)]
    pub total: Option<u64>,
    #[serde(default)]
    pub message: String,
}
