//! `ds diff` without history: an estimate from modification times in the live index.
//!
//! Snapshots are taken daily, so a fresh install (or a request older than the first snapshot)
//! has nothing to compare against. The live index still knows every file's mtime and birth
//! time, so each directory can report how many bytes in it were written since `since`. That is
//! an upper bound on growth: a rewritten file counts in full, and deletions are invisible. The
//! response says so with `estimated: true`, and the renderers print that note.

use dirscape_core::{EntryId, Index, Micros};
use dirscape_proto::{DiffEntry, DiffKind, DiffRequest, DiffResponse, SnapshotRef};
use std::path::Path;

#[derive(Clone, Copy, Default)]
struct Recent {
    logical: u64,
    allocated: u64,
    files: u64,
}

/// Directory-level "written since" estimate for `req` over `indexes`. Only meaningful when the
/// end of the range is now; the caller checks that.
pub fn diff_from_mtimes(indexes: &[&Index], req: &DiffRequest, now: Micros) -> DiffResponse {
    let since = crate::store::HistoryStore::resolve_time(&req.since, now);
    let scope = req.path.as_deref().map(Path::new);
    let mut entries = Vec::new();
    let (mut net_l, mut net_a) = (0u128, 0u128);

    for index in indexes {
        // Where in this index the request is scoped to; skip indexes that do not hold it.
        let top = match scope {
            None => EntryId::ROOT,
            Some(p) => match index.lookup(p) {
                Some(id) => id,
                None => continue,
            },
        };
        let mut recent = vec![Recent::default(); index.slot_count()];
        for id in index.iter_ids() {
            let Some(e) = index.entry(id) else { continue };
            if e.is_dir() || !index.is_counted(id) {
                continue;
            }
            let touched = e.modified.max(e.created);
            if touched == 0 || touched < since {
                continue;
            }
            // Credit the file to every ancestor directory up to the root.
            let mut p = index.parent(id);
            while let Some(d) = p {
                let r = &mut recent[d.idx()];
                r.logical += e.logical;
                r.allocated += e.allocated;
                r.files += 1;
                p = index.parent(d);
            }
        }
        let totals = index.all_totals();
        // Walk the scope's subtree (directories only) and report every directory that changed.
        let mut stack = vec![top];
        while let Some(d) = stack.pop() {
            let r = recent[d.idx()];
            if r.files == 0 {
                continue; // nothing new below here
            }
            for c in index.children(d) {
                if index.entry(c).is_some_and(|e| e.is_dir()) {
                    stack.push(c);
                }
            }
            let t = totals[d.idx()];
            let created = index.entry(d).map_or(0, |e| e.created);
            let new_dir = created != 0 && created >= since && d != EntryId::ROOT;
            entries.push(DiffEntry {
                path: index.path(d).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
                kind: if new_dir { DiffKind::Added } else { DiffKind::Grew },
                before_logical: if new_dir { 0 } else { t.logical.saturating_sub(r.logical) },
                after_logical: t.logical,
                before_allocated: if new_dir { 0 } else { t.allocated.saturating_sub(r.allocated) },
                after_allocated: t.allocated,
                before_files: if new_dir { 0 } else { t.files.saturating_sub(r.files) },
                after_files: t.files,
            });
        }
        let r = recent[top.idx()];
        net_l += u128::from(r.logical);
        net_a += u128::from(r.allocated);
    }

    entries.sort_by(|x, y| {
        y.delta(req.by)
            .unsigned_abs()
            .cmp(&x.delta(req.by).unsigned_abs())
            .then_with(|| x.path.cmp(&y.path))
    });
    let truncated = entries.len() > req.limit;
    entries.truncate(req.limit);
    DiffResponse {
        from: SnapshotRef { id: "mtime".into(), at: since },
        to: crate::live_ref(now),
        entries,
        net_logical: net_l.min(i64::MAX as u128) as i64,
        net_allocated: net_a.min(i64::MAX as u128) as i64,
        truncated,
        estimated: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::root_path;
    use dirscape_core::{Entry, IndexBuilder, VolumeId, VolumeInfo};
    use dirscape_proto::{SizeBasis, TimePoint};

    const DAY: i64 = 86_400 * 1_000_000;

    fn file(bytes: u64, modified: Micros) -> Entry {
        Entry { modified, ..Entry::file(bytes, bytes) }
    }

    /// /t/old (one 4 MiB file from day 1), /t/work (day-1 1 MiB file + day-9 2 MiB file),
    /// /t/new (created day 9, one 3 MiB file).
    fn index() -> Index {
        let mut info = VolumeInfo::simple(VolumeId(1), "t", root_path());
        info.case_sensitive = true;
        let mut b = IndexBuilder::new(info);
        let old = b.add(EntryId::ROOT, "old", Entry::dir());
        b.add(old, "a", file(4 << 20, DAY));
        let work = b.add(EntryId::ROOT, "work", Entry::dir());
        b.add(work, "b", file(1 << 20, DAY));
        b.add(work, "c", file(2 << 20, 9 * DAY));
        let new = b.add(EntryId::ROOT, "new", Entry { created: 9 * DAY, ..Entry::dir() });
        b.add(new, "d", file(3 << 20, 9 * DAY));
        b.finish().unwrap()
    }

    fn req(path: Option<String>) -> DiffRequest {
        DiffRequest {
            since: TimePoint::At { micros: 5 * DAY },
            until: TimePoint::Now,
            path,
            limit: 100,
            by: SizeBasis::Logical,
        }
    }

    #[test]
    fn files_written_since_count_toward_their_folders() {
        let idx = index();
        let r = diff_from_mtimes(&[&idx], &req(None), 10 * DAY);
        assert!(r.estimated);
        assert_eq!(r.net_logical, 5 << 20);
        let names: Vec<(String, DiffKind, i128)> = r
            .entries
            .iter()
            .map(|e| {
                let rel = e.path.trim_start_matches(root_path()).trim_start_matches(['/', std::path::MAIN_SEPARATOR]).to_string();
                (rel, e.kind, e.delta(SizeBasis::Logical))
            })
            .collect();
        // Root first (biggest), then the new folder, then work; old/ did not change.
        assert_eq!(
            names,
            vec![
                (String::new(), DiffKind::Grew, 5 << 20),
                ("new".into(), DiffKind::Added, 3 << 20),
                ("work".into(), DiffKind::Grew, 2 << 20),
            ]
        );
        let work = &r.entries[2];
        assert_eq!((work.before_logical, work.after_logical), (1 << 20, 3 << 20));
        assert_eq!((work.before_files, work.after_files), (1, 2));
    }

    #[test]
    fn scope_and_limit_apply() {
        let idx = index();
        let work = format!("{}{}work", root_path(), std::path::MAIN_SEPARATOR);
        let r = diff_from_mtimes(&[&idx], &req(Some(work)), 10 * DAY);
        assert_eq!(r.entries.len(), 1);
        assert_eq!(r.net_logical, 2 << 20);
        let mut q = req(None);
        q.limit = 1;
        let r = diff_from_mtimes(&[&idx], &q, 10 * DAY);
        assert!(r.truncated);
        assert_eq!(r.entries.len(), 1);
        // A path no index holds gives an empty answer, not an error.
        let r = diff_from_mtimes(&[&idx], &req(Some("/elsewhere".into())), 10 * DAY);
        assert!(r.entries.is_empty());
    }
}
