//! Append-only action log in `DataDirs::action_log_dir()`, user-owned.
//!
//! Format: `actions.jsonl`, one JSON object per line.
//! * An `ActionRecord` line is written once, when the action finishes, and is never rewritten.
//! * Undo is recorded by appending a marker line `{"undo_of": id, "at": micros, "complete":
//!   bool, "done": [indices]}`; readers fold markers into `ActionRecord::undone_at`. A partial
//!   undo (some trash items restored, some in conflict) is therefore resumable without ever
//!   rewriting history.
//! * Appends are one `write_all` in append mode followed by `sync_all`. A truncated last line (a
//!   crash mid-write) is skipped on read and the next append starts on a fresh line.

use crate::ops::{RealSysOps, SysOps};
use crate::util::skipped;
use crate::{ActionSource, Result, ToolsError};
use dirscape_core::{CancelToken, Micros};
use dirscape_proto::SkippedItem;
use dirscape_sys::compression::CompressionMethod;
use dirscape_sys::link::LinkKind;
use dirscape_sys::trash::TrashReceipt;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const LOG_FILE: &str = "actions.jsonl";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActionKind {
    /// Moved to the OS trash. Undo = restore.
    Trash { receipts: Vec<TrashReceipt> },
    /// Deleted for good. Cannot be undone; logged for the record.
    PermanentDelete { paths: Vec<String> },
    /// Moved to another drive/folder (design: Relocate). Undo = move back + remove link.
    Relocate {
        from: String,
        to: String,
        link: Option<LinkKind>,
        verified_by_hash: bool,
        /// Where the original folder went (OS trash). Present when the source was removed;
        /// undo restores it instead of copying data back. `receipt.original` is the
        /// temporary name the folder carried while it was trashed.
        #[serde(default)]
        source_receipt: Option<TrashReceipt>,
    },
    /// Transparent compression applied. Undo = decompress.
    Compress { dir: String, method: CompressionMethod },
    /// A batch of moves/renames on one volume. Undo = move each back (newest first) and remove
    /// the folders the batch created if they are empty again.
    Organize {
        moves: Vec<crate::organize::MoveDone>,
        #[serde(default)]
        created_dirs: Vec<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionRecord {
    /// Unique, sortable (`<micros>-<seq>`).
    pub id: String,
    pub at: Micros,
    pub source: ActionSource,
    pub kind: ActionKind,
    /// Bytes freed (or moved) according to the pre-action sizes; informational.
    pub bytes: u64,
    pub skipped: Vec<SkippedItem>,
    /// Set when `undo` succeeded.
    pub undone_at: Option<Micros>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoOutcome {
    pub id: String,
    pub restored: u64,
    pub skipped: Vec<SkippedItem>,
}

#[derive(Serialize, Deserialize)]
struct UndoMarker {
    undo_of: String,
    at: Micros,
    complete: bool,
    #[serde(default)]
    done: Vec<usize>,
}

#[derive(Default)]
struct UndoState {
    done: HashSet<usize>,
    completed_at: Option<Micros>,
}

pub struct ActionLog {
    dir: PathBuf,
    file: PathBuf,
    ops: Arc<dyn SysOps>,
    lock: Mutex<()>,
}

static SEQ: AtomicU64 = AtomicU64::new(1);
static LAST_MICROS: AtomicI64 = AtomicI64::new(0);

fn new_id() -> (String, Micros) {
    let now = dirscape_core::util::now_micros();
    // Strictly increasing inside one process even when the clock does not move.
    let prev = LAST_MICROS.fetch_max(now, Ordering::SeqCst);
    let at = if now > prev { now } else { LAST_MICROS.fetch_add(1, Ordering::SeqCst) + 1 };
    let seq = SEQ.fetch_add(1, Ordering::SeqCst);
    (format!("{at:016}-{seq}"), at)
}

impl ActionLog {
    /// Open or create the log in `dir`, using the real OS seams.
    pub fn open(dir: &Path) -> Result<ActionLog> {
        ActionLog::open_with(dir, Arc::new(RealSysOps))
    }

    /// Open with an explicit [`SysOps`] (tests and embedders).
    pub fn open_with(dir: &Path, ops: Arc<dyn SysOps>) -> Result<ActionLog> {
        dirscape_core::private::create_dir_all(dir)
            .map_err(|e| ToolsError::Log(format!("cannot create {}: {e}", dir.display())))?;
        let file = dir.join(LOG_FILE);
        // Fail now, not after a destructive action, if the log cannot be written.
        dirscape_core::private::options()
            .create(true)
            .append(true)
            .open(&file)
            .map_err(|e| ToolsError::Log(format!("cannot write {}: {e}", file.display())))?;
        Ok(ActionLog { dir: dir.to_path_buf(), file, ops, lock: Mutex::new(()) })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The OS seams every action function uses.
    pub fn ops(&self) -> &dyn SysOps {
        self.ops.as_ref()
    }

    fn append_line(&self, line: &str) -> Result<()> {
        let mut text = String::with_capacity(line.len() + 2);
        // A previous crash can leave a partial last line; start ours on a fresh one.
        if let Ok(mut f) = std::fs::File::open(&self.file) {
            let len = f.metadata().map(|m| m.len()).unwrap_or(0);
            if len > 0 {
                let mut last = [0u8; 1];
                if f.seek(SeekFrom::Start(len - 1)).is_ok()
                    && f.read_exact(&mut last).is_ok()
                    && last[0] != b'\n'
                {
                    text.push('\n');
                }
            }
        }
        text.push_str(line);
        text.push('\n');
        let mut f = dirscape_core::private::options()
            .create(true)
            .append(true)
            .open(&self.file)
            .map_err(|e| ToolsError::Log(e.to_string()))?;
        f.write_all(text.as_bytes()).map_err(|e| ToolsError::Log(e.to_string()))?;
        f.sync_all().map_err(|e| ToolsError::Log(e.to_string()))?;
        Ok(())
    }

    /// Append a record (assigns `id` and `at` if empty). Durable (fsync) before returning.
    pub fn append(&self, mut record: ActionRecord) -> Result<ActionRecord> {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        if record.id.is_empty() {
            let (id, at) = new_id();
            record.id = id;
            if record.at == 0 {
                record.at = at;
            }
        } else if record.at == 0 {
            record.at = dirscape_core::util::now_micros();
        }
        let line = serde_json::to_string(&record).map_err(|e| ToolsError::Log(e.to_string()))?;
        self.append_line(&line)?;
        Ok(record)
    }

    fn read_all(&self) -> Result<(Vec<ActionRecord>, HashMap<String, UndoState>)> {
        let mut bytes = Vec::new();
        match std::fs::File::open(&self.file) {
            Ok(mut f) => {
                f.read_to_end(&mut bytes).map_err(|e| ToolsError::Log(e.to_string()))?;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(ToolsError::Log(e.to_string())),
        }
        let text = String::from_utf8_lossy(&bytes);
        let mut records = Vec::new();
        let mut undo: HashMap<String, UndoState> = HashMap::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
            if v.get("undo_of").is_some() {
                if let Ok(m) = serde_json::from_value::<UndoMarker>(v) {
                    let st = undo.entry(m.undo_of).or_default();
                    st.done.extend(m.done);
                    if m.complete {
                        st.completed_at = Some(m.at);
                    }
                }
            } else if let Ok(r) = serde_json::from_value::<ActionRecord>(v) {
                records.push(r);
            }
        }
        for r in &mut records {
            if let Some(st) = undo.get(&r.id) {
                if st.completed_at.is_some() {
                    r.undone_at = st.completed_at;
                }
            }
        }
        Ok((records, undo))
    }

    /// Newest first.
    pub fn list(&self, limit: usize) -> Result<Vec<ActionRecord>> {
        let (mut records, _) = self.read_all()?;
        records.reverse();
        records.truncate(limit);
        Ok(records)
    }

    pub fn get(&self, id: &str) -> Result<Option<ActionRecord>> {
        let (records, _) = self.read_all()?;
        Ok(records.into_iter().rev().find(|r| r.id == id))
    }

    fn write_marker(&self, id: &str, complete: bool, done: &HashSet<usize>) -> Result<()> {
        let mut d: Vec<usize> = done.iter().copied().collect();
        d.sort_unstable();
        let m = UndoMarker {
            undo_of: id.to_string(),
            at: dirscape_core::util::now_micros(),
            complete,
            done: d,
        };
        let line = serde_json::to_string(&m).map_err(|e| ToolsError::Log(e.to_string()))?;
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.append_line(&line)
    }

    /// Undo one action (restore from trash, move back, decompress) and mark it undone.
    /// Refuses permanent deletes and already-undone records; conflicts are reported in
    /// `skipped`, never overwritten.
    pub fn undo(&self, id: &str, cancel: &CancelToken) -> Result<UndoOutcome> {
        let (records, undo) = self.read_all()?;
        let rec = records
            .into_iter()
            .rev()
            .find(|r| r.id == id)
            .ok_or_else(|| ToolsError::Other(format!("no action with id {id}")))?;
        if rec.undone_at.is_some() {
            return Err(ToolsError::Refused(format!("action {id} was already undone")));
        }
        let prior = undo.get(id).map(|s| s.done.clone()).unwrap_or_default();
        match &rec.kind {
            ActionKind::PermanentDelete { .. } => Err(ToolsError::Refused(
                "permanent deletes cannot be undone; they were never moved to the trash".into(),
            )),
            ActionKind::Trash { receipts } => {
                let mut done = prior;
                let mut out = UndoOutcome { id: id.to_string(), restored: 0, skipped: Vec::new() };
                let mut cancelled = false;
                for (i, r) in receipts.iter().enumerate() {
                    if done.contains(&i) {
                        continue;
                    }
                    if cancel.is_cancelled() {
                        cancelled = true;
                        break;
                    }
                    match self.ops.restore(r) {
                        Ok(_) => {
                            done.insert(i);
                            out.restored += 1;
                        }
                        Err(e) => out.skipped.push(skipped(&r.original, e.to_string())),
                    }
                }
                let complete = !cancelled && done.len() == receipts.len();
                self.write_marker(id, complete, &done)?;
                if cancelled { Err(ToolsError::Cancelled) } else { Ok(out) }
            }
            ActionKind::Compress { dir, method } => {
                let mut count = 0u64;
                let r = self.ops.compression_remove(Path::new(dir), *method, cancel, &mut |n| {
                    count = n;
                });
                let outcome = r?;
                let out = UndoOutcome {
                    id: id.to_string(),
                    restored: outcome.files_done.max(count),
                    skipped: outcome
                        .skipped
                        .iter()
                        .map(|(p, why)| skipped(p, why.clone()))
                        .collect(),
                };
                self.write_marker(id, true, &HashSet::new())?;
                Ok(out)
            }
            ActionKind::Organize { moves, created_dirs } => {
                let mut done = prior;
                let mut out = UndoOutcome { id: id.to_string(), restored: 0, skipped: Vec::new() };
                let mut cancelled = false;
                // Newest first, so a later move that reused an earlier name unwinds cleanly.
                for (i, m) in moves.iter().enumerate().rev() {
                    if done.contains(&i) {
                        continue;
                    }
                    if cancel.is_cancelled() {
                        cancelled = true;
                        break;
                    }
                    match crate::organize::undo_one(m) {
                        Ok(()) => {
                            done.insert(i);
                            out.restored += 1;
                        }
                        Err(why) => out.skipped.push(skipped(Path::new(&m.to), why)),
                    }
                }
                let complete = !cancelled && done.len() == moves.len();
                if complete {
                    crate::organize::remove_empty_dirs(created_dirs);
                }
                self.write_marker(id, complete, &done)?;
                if cancelled { Err(ToolsError::Cancelled) } else { Ok(out) }
            }
            ActionKind::Relocate { from, to, link, source_receipt, .. } => {
                let out = self.undo_relocate(id, from, to, *link, source_receipt.as_ref(), cancel)?;
                if out.skipped.is_empty() {
                    self.write_marker(id, true, &HashSet::new())?;
                }
                Ok(out)
            }
        }
    }

    fn undo_relocate(
        &self,
        id: &str,
        from: &str,
        to: &str,
        link: Option<LinkKind>,
        receipt: Option<&TrashReceipt>,
        cancel: &CancelToken,
    ) -> Result<UndoOutcome> {
        let from_p = PathBuf::from(from);
        let to_p = PathBuf::from(to);
        let mut out = UndoOutcome { id: id.to_string(), restored: 0, skipped: Vec::new() };
        if std::fs::symlink_metadata(&to_p).is_err() {
            out.skipped.push(skipped(&to_p, "relocated copy no longer exists; nothing to undo"));
            return Ok(out);
        }
        let mut link_removed = false;
        if link.is_some() {
            match self.ops.read_dir_link(&from_p) {
                Ok(Some(_)) => match self.ops.remove_dir_link(&from_p) {
                    Ok(()) => link_removed = true,
                    Err(e) => {
                        out.skipped.push(skipped(&from_p, format!("cannot remove link: {e}")));
                        return Ok(out);
                    }
                },
                Ok(None) => {
                    out.skipped.push(skipped(
                        &from_p,
                        "no longer a link (something else lives here); left untouched",
                    ));
                    return Ok(out);
                }
                Err(e) => {
                    out.skipped.push(skipped(&from_p, format!("cannot inspect link: {e}")));
                    return Ok(out);
                }
            }
        }
        if cancel.is_cancelled() {
            if link_removed {
                let _ = self.ops.create_dir_link(&from_p, &to_p);
            }
            return Err(ToolsError::Cancelled);
        }
        // Put the original back: from the trash if possible, else copy it back from `to`.
        let mut restored_source = false;
        if let Some(r) = receipt {
            match self.ops.restore(r) {
                Ok(at) => match std::fs::rename(&at, &from_p) {
                    Ok(()) => restored_source = true,
                    Err(e) => {
                        // Leave it where the trash put it rather than lose track of it.
                        out.skipped.push(skipped(
                            &at,
                            format!("restored from trash but could not be renamed to {from}: {e}"),
                        ));
                    }
                },
                Err(e) => {
                    out.skipped.push(skipped(&r.original, format!("trash restore failed: {e}")));
                }
            }
        }
        if !restored_source && receipt.is_some() && out.skipped.is_empty() {
            out.skipped.push(skipped(&from_p, "original could not be restored"));
        }
        if receipt.is_none() {
            // Copy-only relocate: the original never moved.
            restored_source = true;
        }
        if !restored_source {
            if link_removed {
                let _ = self.ops.create_dir_link(&from_p, &to_p);
            }
            return Ok(out);
        }
        // The relocated copy goes to the trash (undoable) rather than being deleted.
        match self.ops.trash(&to_p) {
            Ok(_) => out.restored = 1,
            Err(e) => out.skipped.push(skipped(
                &to_p,
                format!("original is back, but the copy at {to} could not be trashed: {e}"),
            )),
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::fake::FakeSys;

    fn log_with_fake(dir: &Path) -> (ActionLog, Arc<FakeSys>) {
        let fake = Arc::new(FakeSys::new(&dir.join("fake-trash")));
        let log = ActionLog::open_with(&dir.join("log"), fake.clone()).unwrap();
        (log, fake)
    }

    fn rec(kind: ActionKind) -> ActionRecord {
        ActionRecord {
            id: String::new(),
            at: 0,
            source: ActionSource::Cli,
            kind,
            bytes: 5,
            skipped: vec![],
            undone_at: None,
        }
    }

    #[test]
    fn append_assigns_unique_sortable_ids_and_lists_newest_first() {
        let d = tempfile::tempdir().unwrap();
        let (log, _) = log_with_fake(d.path());
        let mut ids = Vec::new();
        for _ in 0..20 {
            let r = log
                .append(rec(ActionKind::PermanentDelete { paths: vec!["x".into()] }))
                .unwrap();
            assert!(r.at > 0);
            ids.push(r.id);
        }
        let mut sorted = ids.clone();
        sorted.sort();
        assert_eq!(ids, sorted, "ids sort in append order");
        sorted.dedup();
        assert_eq!(sorted.len(), 20);
        let listed = log.list(5).unwrap();
        assert_eq!(listed.len(), 5);
        assert_eq!(listed[0].id, ids[19]);
        assert_eq!(log.get(&ids[3]).unwrap().unwrap().id, ids[3]);
        assert!(log.get("nope").unwrap().is_none());
    }

    #[test]
    fn truncated_last_line_is_skipped_and_next_append_recovers() {
        let d = tempfile::tempdir().unwrap();
        let (log, _) = log_with_fake(d.path());
        let a = log.append(rec(ActionKind::PermanentDelete { paths: vec!["a".into()] })).unwrap();
        // Simulate a crash mid-write.
        let mut f = std::fs::OpenOptions::new().append(true).open(&log.file).unwrap();
        f.write_all(b"{\"id\":\"zzz\",\"at\":1,\"sour").unwrap();
        drop(f);
        assert_eq!(log.list(10).unwrap().len(), 1);
        let b = log.append(rec(ActionKind::PermanentDelete { paths: vec!["b".into()] })).unwrap();
        let ids: Vec<String> = log.list(10).unwrap().into_iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![b.id, a.id]);
    }

    #[test]
    fn undo_restores_trash_and_marks_undone_once() {
        let d = tempfile::tempdir().unwrap();
        let (log, fake) = log_with_fake(d.path());
        let f1 = d.path().join("one.txt");
        let f2 = d.path().join("two.txt");
        std::fs::write(&f1, "1").unwrap();
        std::fs::write(&f2, "2").unwrap();
        let receipts = vec![fake.trash(&f1).unwrap(), fake.trash(&f2).unwrap()];
        assert!(!f1.exists());
        let r = log.append(rec(ActionKind::Trash { receipts })).unwrap();
        let out = log.undo(&r.id, &CancelToken::new()).unwrap();
        assert_eq!(out.restored, 2);
        assert!(out.skipped.is_empty());
        assert_eq!(std::fs::read_to_string(&f1).unwrap(), "1");
        assert!(log.get(&r.id).unwrap().unwrap().undone_at.is_some());
        assert!(matches!(
            log.undo(&r.id, &CancelToken::new()),
            Err(ToolsError::Refused(_))
        ));
    }

    #[test]
    fn undo_conflict_is_skipped_never_overwritten_and_retry_finishes() {
        let d = tempfile::tempdir().unwrap();
        let (log, fake) = log_with_fake(d.path());
        let f1 = d.path().join("one.txt");
        let f2 = d.path().join("two.txt");
        std::fs::write(&f1, "old1").unwrap();
        std::fs::write(&f2, "old2").unwrap();
        let receipts = vec![fake.trash(&f1).unwrap(), fake.trash(&f2).unwrap()];
        let r = log.append(rec(ActionKind::Trash { receipts })).unwrap();
        std::fs::write(&f1, "NEW").unwrap(); // user made a new file at the old path
        let out = log.undo(&r.id, &CancelToken::new()).unwrap();
        assert_eq!(out.restored, 1);
        assert_eq!(out.skipped.len(), 1);
        assert_eq!(std::fs::read_to_string(&f1).unwrap(), "NEW", "never overwritten");
        assert!(log.get(&r.id).unwrap().unwrap().undone_at.is_none(), "partial is not undone");
        // Clear the conflict; a retry restores only what is left.
        std::fs::remove_file(&f1).unwrap();
        let out2 = log.undo(&r.id, &CancelToken::new()).unwrap();
        assert_eq!(out2.restored, 1);
        assert!(out2.skipped.is_empty());
        assert_eq!(std::fs::read_to_string(&f1).unwrap(), "old1");
        assert!(log.get(&r.id).unwrap().unwrap().undone_at.is_some());
    }

    #[test]
    fn permanent_delete_cannot_be_undone() {
        let d = tempfile::tempdir().unwrap();
        let (log, _) = log_with_fake(d.path());
        let r = log.append(rec(ActionKind::PermanentDelete { paths: vec!["x".into()] })).unwrap();
        assert!(matches!(log.undo(&r.id, &CancelToken::new()), Err(ToolsError::Refused(_))));
        assert!(log.get(&r.id).unwrap().unwrap().undone_at.is_none());
    }

    #[test]
    fn undo_compress_calls_decompress() {
        let d = tempfile::tempdir().unwrap();
        let (log, fake) = log_with_fake(d.path());
        let r = log
            .append(rec(ActionKind::Compress {
                dir: d.path().display().to_string(),
                method: CompressionMethod::NtfsLzx,
            }))
            .unwrap();
        let out = log.undo(&r.id, &CancelToken::new()).unwrap();
        assert_eq!(out.restored, 1);
        assert_eq!(fake.calls_matching("decompress"), 1);
        assert!(log.get(&r.id).unwrap().unwrap().undone_at.is_some());
    }

    #[test]
    fn unknown_id_is_an_error() {
        let d = tempfile::tempdir().unwrap();
        let (log, _) = log_with_fake(d.path());
        assert!(log.undo("missing", &CancelToken::new()).is_err());
    }
}
