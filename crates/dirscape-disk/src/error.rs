//! Errors and refusals.
//!
//! A [`Refusal`] is the safety engine saying no. It is never a bug and never retryable by a flag:
//! the user has to change the situation (unmount a volume, pick another disk, type the right
//! confirmation, re-plan).

use std::path::PathBuf;

use crate::traits::ExecutionReport;

pub type Result<T> = std::result::Result<T, DiskError>;

#[derive(Debug, thiserror::Error)]
pub enum DiskError {
    #[error("refused: {0}")]
    Refused(#[from] Refusal),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("not supported on this platform or backend: {0}")]
    Unsupported(String),
    #[error("invalid request: {0}")]
    Invalid(String),
    #[error("command {index} failed: {message}")]
    CommandFailed {
        index: usize,
        message: String,
        report: Box<ExecutionReport>,
    },
    /// Every command reported success, but a fresh inventory does not show the change. The
    /// elevated helper's report is not trusted on its own.
    #[error("the disks do not show the expected result: {detail}")]
    OutcomeUnverified {
        detail: String,
        report: Box<ExecutionReport>,
    },
    #[error("elevation failed: {0}")]
    Elevation(String),
    #[error("action log: {0}")]
    ActionLog(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

/// Why the safety engine refused a plan or an execution.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, serde::Serialize, serde::Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum Refusal {
    #[error("disk {disk} is the system disk")]
    SystemDisk { disk: String },
    #[error("disk {disk} is the boot disk")]
    BootDisk { disk: String },
    #[error("disk {disk} holds the running operating system ({path})")]
    HoldsOs { disk: String, path: PathBuf },
    #[error("disk {disk} holds the Dirscape data directory ({path})")]
    HoldsDataDir { disk: String, path: PathBuf },
    #[error("no known volume contains {path}; the disk list is incomplete, so nothing can change")]
    ProtectedPathUnresolved { path: PathBuf },
    #[error("disk {disk} has an in-use mounted volume {volume}; unmount it first")]
    VolumeInUse { disk: String, volume: String },
    #[error("volume {volume} would be destroyed but is still mounted at {mount}; unmount it first")]
    VolumeMounted { volume: String, mount: String },
    #[error("disk {disk} is not empty; convert the partition style only on an empty disk")]
    DiskNotEmpty { disk: String },
    #[error("confirmation does not match; type {expected_hint}")]
    ConfirmationMismatch { expected_hint: String },
    #[error("disk {disk} reports no serial number, so it cannot be confirmed")]
    NoConfirmationToken { disk: String },
    #[error("disk {disk} reports serial {serial:?}, a placeholder that does not identify one disk")]
    PlaceholderSerial { disk: String, serial: String },
    #[error("disks {disk} and {other} report the same serial {serial:?}, so neither can be told apart")]
    DuplicateSerial {
        disk: String,
        other: String,
        serial: String,
    },
    #[error("disk {disk} could not be read and its partition table is unknown; run as administrator/root")]
    DiskUnreadable { disk: String },
    #[error("the disk inventory is incomplete ({why}), so nothing can change")]
    InventoryDegraded { why: String },
    #[error("the protected path {path} could not be resolved ({detail}), so nothing can change")]
    ProtectedPathUnresolvable { path: PathBuf, detail: String },
    #[error("the plan no longer matches the disks: {detail}; make a new plan")]
    PlanStale { detail: String },
    #[error("the plan is older than {max_age_secs} s; make a new plan")]
    PlanExpired { max_age_secs: u64 },
}
