//! JSON shapes that are the CLI's own (everything else printed by `--json` is a protocol DTO
//! from `dirscape-proto`). Additive changes only; documented in docs/cli.md.

use dirscape_proto::{CleanupFinding, StatusResponse};
use dirscape_sys::compression::CompressionMethod;
use dirscape_tools::actionlog::ActionRecord;
use dirscape_tools::delete::DeleteOutcome;
use dirscape_tools::organize::OrganizePlan;
use dirscape_tools::relocate::{RelocateOutcome, RelocatePlan};
use serde::{Deserialize, Serialize};

/// `ds status --json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StatusOutput {
    /// `service`, `in-process`, or `none` (no service and no engine started).
    pub mode: String,
    #[serde(default)]
    pub endpoint: Option<String>,
    /// Why there is no service, when `mode` is `none` or `in-process`.
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub status: Option<StatusResponse>,
}

/// `ds clean --delete --json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CleanOutput {
    /// What was selected for deletion.
    pub findings: Vec<CleanupFinding>,
    pub total_allocated: u64,
    /// Absent when nothing was deleted (declined, nothing selected).
    #[serde(default)]
    pub outcome: Option<DeleteOutcome>,
}

/// `ds relocate --json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RelocateOutput {
    pub plan: RelocatePlan,
    pub dry_run: bool,
    #[serde(default)]
    pub outcome: Option<RelocateOutcome>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CompressAdviceItem {
    pub path: String,
    pub method: Option<CompressionMethod>,
    pub estimated_saved_bytes: u64,
    /// Compressed size / original size over the sample.
    pub ratio: f32,
    pub apply_supported: bool,
    pub note: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CompressApplied {
    pub path: String,
    pub action_id: String,
    pub files_done: u64,
    pub files_skipped: u64,
    pub bytes_before: u64,
    pub bytes_after: u64,
}

/// `ds compress --json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CompressOutput {
    pub advice: Vec<CompressAdviceItem>,
    #[serde(default)]
    pub applied: Vec<CompressApplied>,
}

/// `ds undo --json` without an id.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActionList {
    pub actions: Vec<ActionRecord>,
}

/// `ds rescan --json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RescanOutput {
    /// `service` or `in-process`.
    pub mode: String,
    #[serde(default)]
    pub job: Option<u64>,
    pub finished: bool,
}

/// `ds disk bench --json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BenchOutput {
    /// The folder the test file was written in.
    pub directory: String,
    pub result: dirscape_disk::bench::BenchResult,
}

/// `ds disk <change> --json`: the plan, and the result when `--confirm` ran it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DiskActionOutput {
    pub plan: dirscape_disk::Plan,
    /// The command as typed; add `--confirm` to run the plan.
    pub command: String,
    /// What `--confirm` must be, in words (never the value itself).
    pub confirm_hint: String,
    pub executed: bool,
    #[serde(default)]
    pub report: Option<dirscape_disk::ExecutionReport>,
}

/// `ds organize --json`: the checked plan, and the logged action once applied.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OrganizeOutput {
    pub plan: OrganizePlan,
    pub applied: bool,
    /// The action id to pass to `ds undo`.
    #[serde(default)]
    pub action_id: Option<String>,
    #[serde(default)]
    pub moved: usize,
}
