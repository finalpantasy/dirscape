//! Compression advisor and logged apply. Estimation is read-only; applying runs in the caller's
//! process, is logged, and is undoable (decompress). All OS work is in `dirscape-sys`.

use crate::actionlog::{ActionKind, ActionLog, ActionRecord};
use crate::util::{self, skipped};
use crate::{ActionSource, Result, ToolsError};
use dirscape_core::CancelToken;
use dirscape_sys::compression::{
    AdviseOptions, CompressionAdvice, CompressionMethod, CompressionOutcome,
};
use std::path::{Path, PathBuf};

/// Per-folder advice for `root` and its immediate subfolders (or `root` alone when it has no
/// subfolders), ranked by estimated saving. Folders where nothing applies, that are already
/// compressed, or that would save nothing are left out. Read-only.
pub fn advise_folders(
    root: &Path,
    options: &AdviseOptions,
    max_folders: usize,
    cancel: &CancelToken,
) -> Result<Vec<(PathBuf, CompressionAdvice)>> {
    advise_folders_with(&crate::ops::RealSysOps, root, options, max_folders, cancel)
}

pub(crate) fn advise_folders_with(
    ops: &dyn crate::ops::SysOps,
    root: &Path,
    options: &AdviseOptions,
    max_folders: usize,
    cancel: &CancelToken,
) -> Result<Vec<(PathBuf, CompressionAdvice)>> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let Ok(entry) = entry else { continue };
        let Ok(md) = entry.metadata() else { continue };
        if md.is_dir() && !crate::os::is_link_like(&md) {
            dirs.push(entry.path());
        }
    }
    if dirs.is_empty() {
        dirs.push(root.to_path_buf());
    }
    dirs.sort();
    let mut out = Vec::new();
    for d in dirs {
        if cancel.is_cancelled() {
            return Err(ToolsError::Cancelled);
        }
        match ops.compression_advise(&d, options, cancel) {
            Ok(a) if a.supported && !a.already_compressed && a.estimated_saved_bytes > 0 => {
                out.push((d, a))
            }
            Ok(_) => {}
            Err(ToolsError::Cancelled) => return Err(ToolsError::Cancelled),
            // One unreadable folder must not hide the rest.
            Err(_) => {}
        }
    }
    out.sort_by(|a, b| b.1.estimated_saved_bytes.cmp(&a.1.estimated_saved_bytes).then(a.0.cmp(&b.0)));
    out.truncate(max_folders);
    Ok(out)
}

/// Apply compression and log it (undoable).
pub fn apply_logged(
    dir: &Path,
    method: CompressionMethod,
    log: &ActionLog,
    source: ActionSource,
    cancel: &CancelToken,
    progress: &mut dyn FnMut(u64),
) -> Result<(String, CompressionOutcome)> {
    util::validate_action_path(dir).map_err(|w| ToolsError::Refused(format!("{}: {w}", dir.display())))?;
    let md = std::fs::symlink_metadata(dir)?;
    if !md.is_dir() || crate::os::is_link_like(&md) {
        return Err(ToolsError::Refused(format!("{} is not a plain folder", dir.display())));
    }
    let outcome = log.ops().compression_apply(dir, method, cancel, progress)?;
    let rec = log
        .append(ActionRecord {
            id: String::new(),
            at: 0,
            source,
            kind: ActionKind::Compress { dir: dir.display().to_string(), method },
            bytes: outcome.bytes_before.saturating_sub(outcome.bytes_after),
            skipped: outcome.skipped.iter().map(|(p, why)| skipped(p, why.clone())).collect(),
            undone_at: None,
        })
        .map_err(|e| {
            ToolsError::Log(format!(
                "{} was compressed but the action log could not be written ({e}); undo by decompressing it ({method:?})",
                dir.display()
            ))
        })?;
    Ok((rec.id, outcome))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::fake::FakeSys;
    use std::sync::Arc;

    fn advice(saved: u64) -> CompressionAdvice {
        CompressionAdvice {
            method: Some(CompressionMethod::NtfsLzx),
            supported: true,
            apply_supported: true,
            note: String::new(),
            sampled_files: 3,
            sampled_bytes: 3000,
            ratio: 0.5,
            estimated_saved_bytes: saved,
            already_compressed: false,
        }
    }

    #[test]
    fn advise_ranks_subfolders_and_drops_useless_ones() {
        let d = tempfile::tempdir().unwrap();
        for n in ["small", "big", "none"] {
            std::fs::create_dir(d.path().join(n)).unwrap();
        }
        std::fs::write(d.path().join("loose.txt"), "x").unwrap();
        let t2 = tempfile::tempdir().unwrap();
        let fake = FakeSys::new(t2.path());
        // Canned advice is per call, so drive it by folder name via a tiny wrapper.
        struct ByName(FakeSys);
        impl crate::ops::SysOps for ByName {
            fn trash(&self, p: &Path) -> Result<dirscape_sys::trash::TrashReceipt> { self.0.trash(p) }
            fn restore(&self, r: &dirscape_sys::trash::TrashReceipt) -> Result<PathBuf> { self.0.restore(r) }
            fn create_dir_link(&self, l: &Path, t: &Path) -> Result<dirscape_sys::link::LinkKind> { self.0.create_dir_link(l, t) }
            fn read_dir_link(&self, p: &Path) -> Result<Option<(dirscape_sys::link::LinkKind, PathBuf)>> { self.0.read_dir_link(p) }
            fn remove_dir_link(&self, p: &Path) -> Result<()> { self.0.remove_dir_link(p) }
            fn compression_advise(&self, dir: &Path, _o: &AdviseOptions, _c: &CancelToken) -> Result<CompressionAdvice> {
                Ok(match dir.file_name().unwrap().to_str().unwrap() {
                    "big" => advice(9000),
                    "small" => advice(100),
                    _ => advice(0),
                })
            }
            fn compression_apply(&self, d: &Path, m: CompressionMethod, c: &CancelToken, p: &mut dyn FnMut(u64)) -> Result<CompressionOutcome> { self.0.compression_apply(d, m, c, p) }
            fn compression_remove(&self, d: &Path, m: CompressionMethod, c: &CancelToken, p: &mut dyn FnMut(u64)) -> Result<CompressionOutcome> { self.0.compression_remove(d, m, c, p) }
        }
        let ops = ByName(fake);
        let got = advise_folders_with(&ops, d.path(), &AdviseOptions::default(), 10, &CancelToken::new()).unwrap();
        let names: Vec<_> = got.iter().map(|(p, _)| p.file_name().unwrap().to_str().unwrap().to_string()).collect();
        assert_eq!(names, vec!["big", "small"]);
        let top1 = advise_folders_with(&ops, d.path(), &AdviseOptions::default(), 1, &CancelToken::new()).unwrap();
        assert_eq!(top1.len(), 1);
    }

    #[test]
    fn apply_is_logged_and_undo_decompresses() {
        let d = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeSys::new(&d.path().join("fake-trash")));
        let log = ActionLog::open_with(&d.path().join("log"), fake.clone()).unwrap();
        let target = d.path().join("data");
        std::fs::create_dir(&target).unwrap();
        let mut seen = 0;
        let (id, out) = apply_logged(&target, CompressionMethod::NtfsLzx, &log, ActionSource::Ui, &CancelToken::new(), &mut |n| seen = n).unwrap();
        assert_eq!(seen, 1);
        assert_eq!(out.bytes_before, 1000);
        let rec = log.get(&id).unwrap().unwrap();
        assert_eq!(rec.bytes, 600);
        assert!(matches!(rec.kind, ActionKind::Compress { method: CompressionMethod::NtfsLzx, .. }));
        log.undo(&id, &CancelToken::new()).unwrap();
        assert_eq!(fake.calls_matching("decompress"), 1);
        assert!(log.get(&id).unwrap().unwrap().undone_at.is_some());
    }

    #[test]
    fn apply_refuses_roots_and_files() {
        let d = tempfile::tempdir().unwrap();
        let fake = Arc::new(FakeSys::new(&d.path().join("fake-trash")));
        let log = ActionLog::open_with(&d.path().join("log"), fake.clone()).unwrap();
        let root = if cfg!(windows) { PathBuf::from("C:\\") } else { PathBuf::from("/") };
        let c = CancelToken::new();
        assert!(matches!(apply_logged(&root, CompressionMethod::NtfsLzx, &log, ActionSource::Cli, &c, &mut |_| {}), Err(ToolsError::Refused(_))));
        let f = d.path().join("f.txt");
        std::fs::write(&f, "x").unwrap();
        assert!(matches!(apply_logged(&f, CompressionMethod::NtfsLzx, &log, ActionSource::Cli, &c, &mut |_| {}), Err(ToolsError::Refused(_))));
        assert_eq!(fake.calls_matching("compress"), 0);
        assert!(log.list(5).unwrap().is_empty());
    }
}
