//! Action log: one JSON object per line, appended and synced before the call returns.
//!
//! The caller injects the path (normally `<data dir>/disk-actions.jsonl`). Each execute writes:
//!
//! - `{"event":"begin", ...}` with the plan and the layout before, synced to disk before any
//!   command runs, so a crash mid-run still leaves a record;
//! - then `{"event":"end", ...}` with the command results, success flag and the layout after;
//! - or a single `{"event":"refused", ...}` with the reason and the layout at that moment.
//!
//! If the `begin` record cannot be written, nothing runs.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::error::{DiskError, Refusal, Result};
use crate::model::Layout;
use crate::plan::Plan;
use crate::runner::CommandResult;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum LogRecord {
    Begin {
        unix_ms: u64,
        plan: Box<Plan>,
        before: Box<Layout>,
    },
    End {
        unix_ms: u64,
        plan_id: String,
        succeeded: bool,
        results: Vec<CommandResult>,
        /// `None` when the inventory could not be read after the run.
        after: Option<Box<Layout>>,
        error: Option<String>,
    },
    Refused {
        unix_ms: u64,
        plan_id: String,
        summary: String,
        refusal: Refusal,
        layout: Option<Box<Layout>>,
    },
}

/// Append-only JSON-lines log.
#[derive(Debug, Clone)]
pub struct ActionLog {
    path: PathBuf,
}

impl ActionLog {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn append(&self, record: &LogRecord) -> Result<()> {
        let line = serde_json::to_string(record)?;
        let write = || -> std::io::Result<()> {
            if let Some(dir) = self.path.parent()
                && !dir.as_os_str().is_empty()
            {
                std::fs::create_dir_all(dir)?;
            }
            let mut f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)?;
            f.write_all(line.as_bytes())?;
            f.write_all(b"\n")?;
            f.sync_data()
        };
        write().map_err(|e| DiskError::ActionLog(format!("{}: {e}", self.path.display())))
    }

    /// Every record, oldest first. Lines that do not parse are skipped.
    pub fn read_all(&self) -> Result<Vec<LogRecord>> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(e.into()),
        };
        Ok(text
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect())
    }
}

pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
