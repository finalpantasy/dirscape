//! File actions and analysis tools. Owner: tools agent.
//!
//! * [`cleanup`]   data-driven detectors for reclaimable data
//! * [`dupes`]     duplicate finder (size -> 64 KB head+tail -> BLAKE3)
//! * [`delete`]    trash delete (default) and confirmed permanent delete
//! * [`relocate`]  move a folder to another drive, optional link, verify by hash
//! * [`compress`]  compression advisor/apply with logging
//! * [`organize`]  batch move/rename with preview and one-step undo (rules or an AI plan)
//! * [`actionlog`] the action log and undo
//!
//! SAFETY RULES (design anti-goals; tests must prove them):
//! * Every function here that touches user files runs in the CALLER's process with the caller's
//!   rights. Nothing here is ever called by the service for file actions.
//! * Every mutating operation writes an `ActionRecord` BEFORE returning success and records
//!   per-file skips; nothing is retried with elevated rights.
//! * Delete goes to the OS trash. Permanent delete needs a `PermanentDeleteToken` obtained from
//!   `delete::preview_delete` for the SAME path set, and is logged as non-undoable.
//! * Never operate on a filesystem root, the user profile root, or paths outside what the
//!   caller listed; reject `..` and symlink-escape.
//! * Index-derived data (sizes, findings) is advisory: re-stat before acting.

use serde::{Deserialize, Serialize};

pub mod actionlog;
pub mod cleanup;
pub mod confirm;
pub mod compress;
pub mod delete;
pub mod dupes;
pub mod ops;
pub mod organize;
pub mod relocate;

mod os;
mod protect;
mod util;

#[cfg(test)]
mod testutil;

pub use ops::{RealSysOps, SysOps};

#[derive(Debug, thiserror::Error)]
pub enum ToolsError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Sys(#[from] dirscape_sys::SysError),
    #[error(transparent)]
    Core(#[from] dirscape_core::Error),
    #[error("refused: {0}")]
    Refused(String),
    #[error("cancelled")]
    Cancelled,
    #[error("action log: {0}")]
    Log(String),
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, ToolsError>;

/// Who asked for the action (shown in the log).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActionSource {
    Cli,
    Ui,
    Mcp,
}
