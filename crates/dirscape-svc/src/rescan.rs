//! Rescan bookkeeping: which part of a volume a rescan covers, when the change-feed cursor may
//! move past events the index could not apply, and how a rescanned subtree is merged back.
//!
//! # Cursor rule
//!
//! The cursor stored with the index means "every event up to here is reflected in the index". A
//! batch that contains `RescanNeeded` breaks that promise until the rescan finishes, so the
//! cursor is NOT advanced (and therefore never persisted) past such a batch, nor past any later
//! batch, until every pending rescan has completed. A crash or restart in between resumes the
//! feed from the older cursor, replays the lossy batch and asks for the rescan again.

use crate::view::root_match_len;
use dirscape_core::util::fold_name;
use dirscape_core::{ChangeCursor, EntryId, FsChange, Index, Locator};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Whether volume paths compare case-sensitively on this OS (the same rule the engine uses to
/// match request paths to roots).
pub const CASE_SENSITIVE: bool = !cfg!(any(windows, target_os = "macos"));

/// What a rescan covers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RescanScope {
    /// The whole volume (a new feed is opened before it starts).
    Full,
    /// One directory subtree, scanned in place and merged into the live index.
    Subtree(PathBuf),
}

impl RescanScope {
    /// Does completing `self` also settle `other`?
    pub fn covers(&self, other: &RescanScope) -> bool {
        match (self, other) {
            (RescanScope::Full, _) => true,
            (RescanScope::Subtree(_), RescanScope::Full) => false,
            (RescanScope::Subtree(a), RescanScope::Subtree(b)) => {
                root_match_len(a, b, CASE_SENSITIVE).is_some()
            }
        }
    }
}

/// Decides when the index's stored cursor may advance (see the module docs).
#[derive(Debug, Default)]
pub struct CursorHold {
    pending: Vec<RescanScope>,
    withheld: Option<ChangeCursor>,
}

impl CursorHold {
    #[cfg(test)]
    pub fn is_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// A batch was applied. `requested` are the rescans it asked for. Returns the cursor to
    /// store in the index now, or `None` while a rescan is outstanding (the newest cursor is
    /// remembered and returned by [`rescan_done`](Self::rescan_done)).
    pub fn on_batch(&mut self, requested: &[RescanScope], cursor: &ChangeCursor) -> Option<ChangeCursor> {
        for s in requested {
            if !self.pending.iter().any(|p| p.covers(s)) {
                self.pending.retain(|p| !s.covers(p));
                self.pending.push(s.clone());
            }
        }
        if self.pending.is_empty() {
            self.withheld = None;
            Some(cursor.clone())
        } else {
            self.withheld = Some(cursor.clone());
            None
        }
    }

    /// A rescan of `done` finished. Returns the withheld cursor when nothing else is pending.
    pub fn rescan_done(&mut self, done: &RescanScope) -> Option<ChangeCursor> {
        self.pending.retain(|p| !done.covers(p));
        if self.pending.is_empty() { self.withheld.take() } else { None }
    }

    /// A full scan replaced the index and the feed: the old bookkeeping is void.
    pub fn reset(&mut self) {
        self.pending.clear();
        self.withheld = None;
    }

    /// The old feed is gone without a replacement and the index is stale (a failed full scan):
    /// keep the cursor frozen.
    pub fn freeze(&mut self) {
        self.pending = vec![RescanScope::Full];
    }
}

/// Turn the scopes `Index::apply_all` reported (entry ids, `None` = everything) into rescan
/// scopes. A scope that is a file is widened to its directory; an unresolvable scope and the
/// volume root both mean a full rescan. Call BEFORE the index is compacted (ids move).
pub fn scopes_from(index: &Index, rescans: &[Option<EntryId>]) -> Vec<RescanScope> {
    let mut out: Vec<RescanScope> = Vec::new();
    for r in rescans {
        let scope = match r {
            None => RescanScope::Full,
            Some(id) => {
                let mut dir = *id;
                if index.entry(dir).is_some_and(|e| !e.is_dir()) {
                    dir = index.parent(dir).unwrap_or(EntryId::ROOT);
                }
                if dir == index.root() {
                    RescanScope::Full
                } else {
                    match index.path(dir) {
                        Some(p) => RescanScope::Subtree(p),
                        None => RescanScope::Full,
                    }
                }
            }
        };
        if !out.iter().any(|o| o.covers(&scope)) {
            out.retain(|o| !scope.covers(o));
            out.push(scope);
        }
    }
    out
}

/// Apply one feed batch to `index`, moving the stored cursor only as far as `hold` allows.
/// Returns the apply summary and the rescans the batch asked for (as scopes). Ids are resolved
/// before any compaction by the caller.
pub fn apply_with_hold(
    index: &mut Index,
    changes: &[FsChange],
    cursor: &ChangeCursor,
    hold: &mut CursorHold,
) -> (dirscape_core::ApplySummary, Vec<RescanScope>) {
    let summary = index.apply_all(changes);
    let scopes = scopes_from(index, &summary.rescans);
    if let Some(c) = hold.on_batch(&scopes, cursor) {
        index.meta_mut().cursor = c;
    }
    (summary, scopes)
}


/// Add a scoped rescan to a queue of `(path, job)`. Returns the job that is responsible for the
/// path (an existing, covering request wins). Requests nested under the new one are absorbed.
/// The caller finishes the jobs it gets back in `absorbed`.
pub fn queue_subtree(
    queue: &mut Vec<(PathBuf, u64)>,
    path: &Path,
    job: u64,
    absorbed: &mut Vec<u64>,
) -> u64 {
    if let Some((_, owner)) = queue.iter().find(|(p, _)| root_match_len(p, path, CASE_SENSITIVE).is_some()) {
        return *owner;
    }
    queue.retain(|(p, j)| {
        let nested = root_match_len(path, p, CASE_SENSITIVE).is_some();
        if nested {
            absorbed.push(*j);
        }
        !nested
    });
    queue.push((path.to_path_buf(), job));
    job
}

fn is_real_dir(p: &Path) -> bool {
    std::fs::symlink_metadata(p).map(|m| m.is_dir()).unwrap_or(false)
}

/// The directory to actually rescan for `scope`: the deepest of `scope` and its ancestors that
/// is an indexed directory and still a real directory on disk. A scope that vanished or became
/// a file is thereby handled by rescanning its parent. `None` when nothing qualifies.
pub fn effective_scope(index: &Index, scope: &Path) -> Option<PathBuf> {
    let mut cur = scope.to_path_buf();
    loop {
        if let Some(id) = index.lookup(&cur) {
            if index.entry(id).is_some_and(|e| e.is_dir()) && is_real_dir(&cur) {
                return Some(cur);
            }
        }
        if !cur.pop() {
            return None;
        }
    }
}

/// The changes that make the subtree of `old` at `scope` equal to `fresh` (a scan whose root is
/// `scope`). Only differences are emitted, so a rescan of an unchanged tree changes nothing and
/// the work is proportional to what moved. `scope` must resolve in `old`.
pub fn subtree_changes(old: &Index, scope: &Path, fresh: &Index) -> Vec<FsChange> {
    let mut out = Vec::new();
    let Some(old_root) = old.lookup(scope) else { return out };
    let key = |name: &str| if old.info().case_sensitive { name.to_string() } else { fold_name(name) };

    // The scope directory itself.
    if let (Some(oe), Some(fe)) = (old.entry(old_root), fresh.entry(fresh.root())) {
        attr_changes(&Locator::path(scope), &oe, &fe, &mut out);
    }

    let mut stack: Vec<(EntryId, EntryId, PathBuf)> = vec![(old_root, fresh.root(), scope.to_path_buf())];
    while let Some((od, fd, dir_path)) = stack.pop() {
        let mut old_children: HashMap<String, EntryId> =
            old.children(od).filter_map(|c| old.name(c).map(|n| (key(n), c))).collect();
        for fc in fresh.children(fd) {
            let (Some(name), Some(fe)) = (fresh.name(fc), fresh.entry(fc)) else { continue };
            let Some(oc) = old_children.remove(&key(name)) else {
                create_subtree(fresh, fc, &dir_path, &mut out);
                continue;
            };
            let (Some(old_name), Some(oe)) = (old.name(oc), old.entry(oc)) else { continue };
            let child_path = dir_path.join(old_name);
            let replaced = oe.is_dir() != fe.is_dir()
                || (!oe.file_id.is_none() && !fe.file_id.is_none() && oe.file_id != fe.file_id);
            if replaced {
                out.push(FsChange::Deleted { target: Locator::Path(child_path) });
                create_subtree(fresh, fc, &dir_path, &mut out);
                continue;
            }
            attr_changes(&Locator::Path(child_path.clone()), &oe, &fe, &mut out);
            if oe.is_dir() {
                stack.push((oc, fc, child_path));
            }
        }
        for (_, oc) in old_children {
            if let Some(n) = old.name(oc) {
                out.push(FsChange::Deleted { target: Locator::Path(dir_path.join(n)) });
            }
        }
    }
    out
}

fn attr_changes(target: &Locator, old: &dirscape_core::Entry, fresh: &dirscape_core::Entry, out: &mut Vec<FsChange>) {
    if old.logical != fresh.logical || old.allocated != fresh.allocated || old.modified != fresh.modified {
        out.push(FsChange::Resized {
            target: target.clone(),
            logical: fresh.logical,
            allocated: fresh.allocated,
            modified: fresh.modified,
        });
    }
    if old.flags != fresh.flags {
        out.push(FsChange::AttrsChanged { target: target.clone(), flags: fresh.flags, modified: 0 });
    }
}

/// `Created` for `top` and everything below it, parents first.
fn create_subtree(fresh: &Index, top: EntryId, parent_path: &Path, out: &mut Vec<FsChange>) {
    let mut stack = vec![(top, parent_path.to_path_buf())];
    while let Some((id, parent)) = stack.pop() {
        let (Some(name), Some(entry)) = (fresh.name(id), fresh.entry(id)) else { continue };
        out.push(FsChange::Created { parent: Locator::Path(parent.clone()), name: name.to_string(), entry });
        if entry.is_dir() {
            let me = parent.join(name);
            for c in fresh.children(id) {
                stack.push((c, me.clone()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dirscape_core::{Entry, FileId, IndexBuilder, VolumeId, VolumeInfo};

    fn root() -> PathBuf {
        std::env::temp_dir().join("dirscape-rescan-test")
    }

    fn cur(n: u64) -> ChangeCursor {
        ChangeCursor::from_u64s(&[n])
    }

    #[test]
    fn cursor_does_not_pass_a_pending_rescan() {
        let mut h = CursorHold::default();
        assert_eq!(h.on_batch(&[], &cur(1)), Some(cur(1)), "clean batch advances");
        // A batch that lost events must not move the stored cursor...
        assert_eq!(h.on_batch(&[RescanScope::Full], &cur(2)), None);
        // ...and neither may later, clean batches.
        assert_eq!(h.on_batch(&[], &cur(3)), None);
        assert!(h.is_pending());
        // Once the rescan is done the newest cursor is released.
        assert_eq!(h.rescan_done(&RescanScope::Full), Some(cur(3)));
        assert!(!h.is_pending());
        assert_eq!(h.on_batch(&[], &cur(4)), Some(cur(4)));
    }

    #[test]
    fn scoped_rescans_release_only_when_all_are_done() {
        let a = RescanScope::Subtree(root().join("a"));
        let b = RescanScope::Subtree(root().join("b"));
        let mut h = CursorHold::default();
        assert_eq!(h.on_batch(&[a.clone(), b.clone()], &cur(5)), None);
        assert_eq!(h.rescan_done(&a), None, "b is still pending");
        assert_eq!(h.rescan_done(&b), Some(cur(5)));
        // A rescan of a parent settles the child.
        let parent = RescanScope::Subtree(root().join("a"));
        let child = RescanScope::Subtree(root().join("a").join("deep"));
        assert_eq!(h.on_batch(std::slice::from_ref(&child), &cur(6)), None);
        assert_eq!(h.rescan_done(&parent), Some(cur(6)));
        // A subtree rescan never settles a pending full rescan.
        assert_eq!(h.on_batch(&[RescanScope::Full], &cur(7)), None);
        assert_eq!(h.rescan_done(&a), None);
        h.reset();
        assert!(!h.is_pending());
    }

    #[test]
    fn queueing_merges_nested_requests() {
        let mut q = Vec::new();
        let mut absorbed = Vec::new();
        assert_eq!(queue_subtree(&mut q, &root().join("a/b"), 1, &mut absorbed), 1);
        assert_eq!(queue_subtree(&mut q, &root().join("a/b/c"), 2, &mut absorbed), 1, "covered by a/b");
        assert_eq!(queue_subtree(&mut q, &root().join("a"), 3, &mut absorbed), 3, "absorbs a/b");
        assert_eq!(absorbed, vec![1]);
        assert_eq!(q.len(), 1);
        assert_eq!(queue_subtree(&mut q, &root().join("other"), 4, &mut absorbed), 4);
        assert_eq!(q.len(), 2);
    }

    fn build(at: PathBuf, id_base: u64, mtime: i64, files: &[(&str, u64)], dirs: &[&str]) -> Index {
        let mut b = IndexBuilder::new(VolumeInfo::simple(VolumeId(1), "t", at));
        let mut ids: HashMap<String, EntryId> = HashMap::new();
        ids.insert(String::new(), EntryId::ROOT);
        for d in dirs {
            let (parent, name) = d.rsplit_once('/').unwrap_or(("", d));
            let id = b.add(ids[parent], name, Entry::dir());
            ids.insert((*d).to_string(), id);
        }
        for (i, (f, size)) in files.iter().enumerate() {
            let (parent, name) = f.rsplit_once('/').unwrap_or(("", f));
            let e = Entry::file(*size, *size).with_file_id(FileId::new(id_base + i as u64, 0)).with_times(mtime, mtime);
            b.add(ids[parent], name, e);
        }
        b.finish().unwrap()
    }

    fn tree(files: &[(&str, u64)], dirs: &[&str]) -> Index {
        build(root(), 100, 10, files, dirs)
    }

    fn fresh_of(scope: &Path, files: &[(&str, u64)], dirs: &[&str]) -> Index {
        build(scope.to_path_buf(), 500, 20, files, dirs)
    }

    #[test]
    fn subtree_diff_turns_old_into_fresh_and_leaves_siblings_alone() {
        let mut old = tree(
            &[("a/keep.txt", 5), ("a/gone.txt", 7), ("a/sub/old.bin", 9), ("b/other.txt", 11)],
            &["a", "a/sub", "b"],
        );
        let scope = root().join("a");
        // On disk now: keep.txt (renamed identity), gone.txt removed, sub/ replaced by sub2/,
        // a new file with a bigger size.
        let fresh = fresh_of(
            &scope,
            &[("keep.txt", 5), ("new.txt", 100), ("sub2/x.bin", 3)],
            &["sub2"],
        );
        let before_b = old.totals(old.lookup(&root().join("b")).unwrap()).unwrap();
        let changes = subtree_changes(&old, &scope, &fresh);
        let summary = old.apply_all(&changes);
        assert!(summary.rescans.is_empty(), "{summary:?}");
        assert_eq!(summary.unresolved, 0, "{changes:?}");

        let a = old.lookup(&scope).unwrap();
        let got = old.totals(a).unwrap();
        let want = fresh.totals(fresh.root()).unwrap();
        assert_eq!(got, want, "scope totals must equal the fresh scan");
        assert!(old.lookup(&scope.join("gone.txt")).is_none());
        assert!(old.lookup(&scope.join("sub")).is_none());
        assert!(old.lookup(&scope.join("sub2").join("x.bin")).is_some());
        assert_eq!(old.entry(old.lookup(&scope.join("new.txt")).unwrap()).unwrap().logical, 100);
        // The sibling subtree is untouched.
        assert_eq!(old.totals(old.lookup(&root().join("b")).unwrap()).unwrap(), before_b);
        assert!(old.lookup(&root().join("b").join("other.txt")).is_some());
    }

    #[test]
    fn subtree_diff_of_an_unchanged_tree_is_empty() {
        let files = [("a/x.txt", 5), ("a/s/y.txt", 6)];
        let old = tree(&files, &["a", "a/s"]);
        let scope = root().join("a");
        // Same shape, same ids and times as `old`.
        let mut b = IndexBuilder::new(VolumeInfo::simple(VolumeId(1), "t", scope.clone()));
        let s = b.add(EntryId::ROOT, "s", Entry::dir());
        b.add(EntryId::ROOT, "x.txt", Entry::file(5, 5).with_file_id(FileId::new(100, 0)).with_times(10, 10));
        b.add(s, "y.txt", Entry::file(6, 6).with_file_id(FileId::new(101, 0)).with_times(10, 10));
        let fresh = b.finish().unwrap();
        let changes = subtree_changes(&old, &scope, &fresh);
        assert!(changes.is_empty(), "{changes:?}");
    }

    #[test]
    fn scopes_widen_files_and_the_root_to_the_right_rescan() {
        let idx = tree(&[("a/x.txt", 5)], &["a"]);
        let a = idx.lookup(&root().join("a")).unwrap();
        let x = idx.lookup(&root().join("a").join("x.txt")).unwrap();
        assert_eq!(scopes_from(&idx, &[None]), vec![RescanScope::Full]);
        assert_eq!(scopes_from(&idx, &[Some(a)]), vec![RescanScope::Subtree(root().join("a"))]);
        assert_eq!(
            scopes_from(&idx, &[Some(x)]),
            vec![RescanScope::Subtree(root().join("a"))],
            "a file scope rescans its directory"
        );
        assert_eq!(scopes_from(&idx, &[Some(idx.root())]), vec![RescanScope::Full]);
        assert_eq!(scopes_from(&idx, &[Some(a), Some(x), None]), vec![RescanScope::Full]);
    }

    #[test]
    fn stored_cursor_stays_before_a_batch_that_lost_events() {
        let mut idx = tree(&[("a/x.txt", 5)], &["a"]);
        idx.meta_mut().cursor = cur(1);
        let mut hold = CursorHold::default();

        // Batch 2 reports an overflow: the cursor must stay at 1.
        let lost = [FsChange::RescanNeeded { scope: None, reason: dirscape_core::RescanReason::Overflow }];
        let (_, scopes) = apply_with_hold(&mut idx, &lost, &cur(2), &mut hold);
        assert_eq!(scopes, vec![RescanScope::Full]);
        assert_eq!(idx.meta().cursor, cur(1));
        // Batch 3 is clean but the rescan has not happened: still 1.
        apply_with_hold(&mut idx, &[], &cur(3), &mut hold);
        assert_eq!(idx.meta().cursor, cur(1));

        // What a periodic save writes now is the older cursor.
        let dir = tempfile::tempdir().unwrap();
        let store = dirscape_core::IndexStore::acquire(&dirscape_core::IndexStore::index_path(dir.path(), "t")).unwrap();
        store.save(&idx).unwrap();
        assert_eq!(store.load().unwrap().unwrap().meta().cursor, cur(1));

        // After the rescan completes the newest cursor is released.
        let released = hold.rescan_done(&RescanScope::Full).unwrap();
        idx.meta_mut().cursor = released;
        assert_eq!(idx.meta().cursor, cur(3));
    }

    #[test]
    fn a_scoped_loss_is_reported_as_that_subtree() {
        let mut idx = tree(&[("a/x.txt", 5)], &["a"]);
        let mut hold = CursorHold::default();
        let lost = [FsChange::RescanNeeded {
            scope: Some(Locator::path(root().join("a"))),
            reason: dirscape_core::RescanReason::WatchLost,
        }];
        let (_, scopes) = apply_with_hold(&mut idx, &lost, &cur(9), &mut hold);
        assert_eq!(scopes, vec![RescanScope::Subtree(root().join("a"))]);
    }
}
