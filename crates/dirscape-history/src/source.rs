//! Where live write events come from, per platform.
//!
//! | OS      | Process-level (pid, name, bytes)            | Fallback                               |
//! |---------|---------------------------------------------|----------------------------------------|
//! | Windows | ETW `Microsoft-Windows-Kernel-File` (admin) | file-level changes from the USN feed   |
//! | Linux   | fanotify with pid (CAP_SYS_ADMIN)           | file-level changes from inotify/fanotify FID |
//! | macOS   | none (needs the Endpoint Security entitlement) | file-level changes from FSEvents    |
//!
//! File-level events are not produced here: the service already has the applied changes, and
//! [`LiveWriteFeed::publish_records`](crate::LiveWriteFeed::publish_records) turns them into
//! events. This module only starts the optional privileged sources and reports why one is not
//! running, so the UI can say "process names need administrator rights".

use crate::live::LiveWriteFeed;
use crate::{ChangeKind, ChangeRecord};
use dirscape_core::WriteEvent;
use std::path::PathBuf;
use std::thread::JoinHandle;

/// What an event source can tell about a write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Attribution {
    /// pid and process name are known.
    Process,
    /// Only the file (and size change) is known.
    FileLevel,
}

/// Why a process-level source is not running.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unavailable {
    /// The OS refused: run the service elevated (Windows admin, Linux CAP_SYS_ADMIN).
    NeedsPrivilege(String),
    /// This OS has no such source.
    Unsupported(&'static str),
    /// Anything else (kernel too old, session limit reached, ...).
    Failed(String),
}

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unavailable::NeedsPrivilege(s) => write!(f, "needs elevated rights: {s}"),
            Unavailable::Unsupported(s) => write!(f, "not supported: {s}"),
            Unavailable::Failed(s) => write!(f, "failed: {s}"),
        }
    }
}

impl std::error::Error for Unavailable {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceStatus {
    pub attribution: Attribution,
    /// `"etw"`, `"fanotify"`.
    pub source: &'static str,
}

/// A running source. Dropping it stops the source and joins its thread.
pub struct SourceHandle {
    status: SourceStatus,
    stop: Option<Box<dyn FnOnce() + Send>>,
    join: Option<JoinHandle<()>>,
}

impl SourceHandle {
    #[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
    pub(crate) fn new(
        status: SourceStatus,
        stop: Box<dyn FnOnce() + Send>,
        join: JoinHandle<()>,
    ) -> SourceHandle {
        SourceHandle { status, stop: Some(stop), join: Some(join) }
    }

    pub fn status(&self) -> &SourceStatus {
        &self.status
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop();
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for SourceHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Start the best process-attributing source this OS offers and feed it into `feed`. `roots`
/// are the volume roots being indexed (used by fanotify to place its marks; ETW sees every
/// volume). Returns why not when the OS or the current rights do not allow it; the caller then
/// relies on file-level events.
pub fn start_process_attribution(
    feed: &LiveWriteFeed,
    roots: &[PathBuf],
) -> Result<SourceHandle, Unavailable> {
    #[cfg(windows)]
    {
        let _ = roots;
        crate::etw::start(feed.clone())
    }
    #[cfg(target_os = "linux")]
    {
        crate::fanotify::start(feed.clone(), roots)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = (feed, roots);
        Err(Unavailable::Unsupported(
            "process attribution on macOS needs the Endpoint Security entitlement; showing file-level changes",
        ))
    }
}

/// File-level `WriteEvent`s (no pid) from change-log records, for callers that want to push
/// them through [`LiveWriteFeed::publish`](crate::LiveWriteFeed::publish) alongside
/// process-level ones. Creates report their size, resizes the growth when the previous size is
/// known; deletes, renames and attribute changes are not writes and are skipped.
pub fn writes_from_records(records: &[ChangeRecord]) -> Vec<WriteEvent> {
    records
        .iter()
        .filter(|r| !r.is_dir)
        .filter_map(|r| {
            let bytes = match r.kind {
                ChangeKind::Created => r.logical,
                ChangeKind::Resized => r.prev_logical.map_or(0, |p| r.logical.saturating_sub(p)),
                _ => return None,
            };
            Some(WriteEvent { at: r.at, path: PathBuf::from(&r.path), bytes, pid: None, process: None })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_to_writes() {
        let mk = |kind, logical, prev: Option<u64>, is_dir| ChangeRecord {
            at: 5,
            kind,
            path: "/p".into(),
            from_path: None,
            logical,
            allocated: logical,
            prev_logical: prev,
            prev_allocated: prev,
            is_dir,
        };
        let w = writes_from_records(&[
            mk(ChangeKind::Created, 10, None, false),
            mk(ChangeKind::Resized, 30, Some(10), false),
            mk(ChangeKind::Resized, 5, Some(10), false),
            mk(ChangeKind::Deleted, 0, Some(5), false),
            mk(ChangeKind::Created, 0, None, true),
        ]);
        assert_eq!(w.iter().map(|e| e.bytes).collect::<Vec<_>>(), vec![10, 20, 0]);
    }

    #[test]
    fn unprivileged_start_is_graceful() {
        // On CI and dev machines this normally runs without elevated rights: the call must come
        // back with a reason (or, when elevated, a working handle that stops cleanly).
        let feed = LiveWriteFeed::new(8);
        match start_process_attribution(&feed, &[std::env::temp_dir()]) {
            Ok(h) => h.stop(),
            Err(e) => assert!(!e.to_string().is_empty()),
        }
    }
}
