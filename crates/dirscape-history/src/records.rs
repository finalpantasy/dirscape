//! Turning applied `FsChange`s into log records, and aggregating log records into the
//! file-level drill-down under a directory.

use crate::util::path_under;
use crate::{ChangeKind, ChangeRecord};
use dirscape_core::util::fold_name;
use dirscape_core::{FsChange, Index, Locator, Micros};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

fn path_of(index: &Index, loc: &Locator) -> Option<PathBuf> {
    match loc {
        Locator::Path(p) => Some(p.clone()),
        Locator::Id(_) => index.resolve(loc).and_then(|id| index.path(id)),
        Locator::Child { parent, name } => Some(path_of(index, parent)?.join(name)),
    }
}

fn s(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// Known state of one path: (is_dir, logical, allocated).
type State = (bool, u64, u64);

/// Paths touched earlier in the same batch. The index has not applied those yet when
/// `records_before` runs, so later changes in the batch must see their effect.
struct Overlay {
    ci: bool,
    map: HashMap<String, Option<State>>,
}

impl Overlay {
    fn key(&self, p: &Path) -> String {
        let k = s(p);
        if self.ci { fold_name(&k) } else { k }
    }
    fn state(&self, index: &Index, p: &Path) -> Option<State> {
        if let Some(v) = self.map.get(&self.key(p)) {
            return *v;
        }
        let id = index.lookup(p)?;
        let e = index.entry(id)?;
        if e.is_dir() {
            let t = index.totals(id)?;
            Some((true, t.logical, t.allocated))
        } else {
            Some((false, e.logical, e.allocated))
        }
    }
    fn set(&mut self, p: &Path, st: Option<State>) {
        let k = self.key(p);
        self.map.insert(k, st);
    }
}

fn rec(at: Micros, kind: ChangeKind, path: &Path, from: Option<&Path>, now: State, prev: Option<State>) -> ChangeRecord {
    ChangeRecord {
        at,
        kind,
        path: s(path),
        from_path: from.map(s),
        logical: now.1,
        allocated: now.2,
        prev_logical: prev.map(|p| p.1),
        prev_allocated: prev.map(|p| p.2),
        is_dir: now.0,
    }
}

/// Log records for `changes` BEFORE they are applied to `index`. This is the preferred entry
/// point: the previous size of every touched path is still known, so the log can say how many
/// bytes a file gained or lost. Changes the index would report `Unresolved` produce no record.
pub fn records_before(index: &Index, changes: &[FsChange], at: Micros) -> Vec<ChangeRecord> {
    let mut ov = Overlay { ci: !index.info().case_sensitive, map: HashMap::new() };
    let mut out = Vec::new();
    for ch in changes {
        match ch {
            FsChange::Created { parent, name, entry } => {
                let Some(pp) = path_of(index, parent) else { continue };
                if !ov.state(index, &pp).is_some_and(|st| st.0) {
                    continue;
                }
                let path = pp.join(name);
                let now = (entry.is_dir(), entry.logical, entry.allocated);
                match ov.state(index, &path) {
                    Some(old) if old.0 == now.0 => {
                        out.push(rec(at, ChangeKind::Resized, &path, None, now, Some(old)));
                    }
                    old => {
                        // New, or a file/dir type change (old one is replaced).
                        if let Some(old) = old {
                            out.push(rec(at, ChangeKind::Deleted, &path, None, (old.0, 0, 0), Some(old)));
                        }
                        out.push(rec(at, ChangeKind::Created, &path, None, now, None));
                    }
                }
                ov.set(&path, Some(now));
            }
            FsChange::Deleted { target } => {
                let Some(path) = path_of(index, target) else { continue };
                let Some(old) = ov.state(index, &path) else { continue };
                out.push(rec(at, ChangeKind::Deleted, &path, None, (old.0, 0, 0), Some(old)));
                ov.set(&path, None);
            }
            FsChange::Renamed { target, new_parent, new_name } => {
                let (Some(from), Some(np)) = (path_of(index, target), path_of(index, new_parent))
                else {
                    continue;
                };
                let Some(old) = ov.state(index, &from) else { continue };
                let to = np.join(new_name);
                out.push(rec(at, ChangeKind::Renamed, &to, Some(&from), old, Some(old)));
                ov.set(&from, None);
                ov.set(&to, Some(old));
            }
            FsChange::Resized { target, logical, allocated, .. } => {
                let Some(path) = path_of(index, target) else { continue };
                let Some(old) = ov.state(index, &path) else { continue };
                let now = (old.0, *logical, *allocated);
                out.push(rec(at, ChangeKind::Resized, &path, None, now, Some(old)));
                ov.set(&path, Some(now));
            }
            FsChange::AttrsChanged { target, .. } => {
                let Some(path) = path_of(index, target) else { continue };
                let Some(old) = ov.state(index, &path) else { continue };
                out.push(rec(at, ChangeKind::Attrs, &path, None, old, Some(old)));
            }
            FsChange::RescanNeeded { .. } => {}
        }
    }
    out
}

/// Log records for `changes` that were ALREADY applied to `index`. Paths are resolved from the
/// locators (and the index for file ids); previous sizes are unknown (`prev_*` is `None`), and a
/// delete addressed by file id alone cannot be resolved and is skipped. Prefer
/// [`records_before`].
pub fn records_after(index: &Index, changes: &[FsChange], at: Micros) -> Vec<ChangeRecord> {
    let size_at = |p: &Path| -> Option<State> {
        let id = index.lookup(p)?;
        let e = index.entry(id)?;
        if e.is_dir() {
            let t = index.totals(id)?;
            Some((true, t.logical, t.allocated))
        } else {
            Some((false, e.logical, e.allocated))
        }
    };
    let mut out = Vec::new();
    for ch in changes {
        match ch {
            FsChange::Created { parent, name, entry } => {
                let Some(pp) = path_of(index, parent) else { continue };
                let path = pp.join(name);
                let now = (entry.is_dir(), entry.logical, entry.allocated);
                out.push(rec(at, ChangeKind::Created, &path, None, now, None));
            }
            FsChange::Deleted { target } => {
                let Some(path) = path_of(index, target) else { continue };
                out.push(rec(at, ChangeKind::Deleted, &path, None, (false, 0, 0), None));
            }
            FsChange::Renamed { target, new_parent, new_name } => {
                let Some(np) = path_of(index, new_parent) else { continue };
                let to = np.join(new_name);
                let from = path_of(index, target);
                let now = size_at(&to).unwrap_or((false, 0, 0));
                out.push(rec(at, ChangeKind::Renamed, &to, from.as_deref(), now, None));
            }
            FsChange::Resized { target, logical, allocated, .. } => {
                let Some(path) = path_of(index, target) else { continue };
                let is_dir = size_at(&path).is_some_and(|st| st.0);
                out.push(rec(at, ChangeKind::Resized, &path, None, (is_dir, *logical, *allocated), None));
            }
            FsChange::AttrsChanged { target, .. } => {
                let Some(path) = path_of(index, target) else { continue };
                let now = size_at(&path).unwrap_or((false, 0, 0));
                out.push(rec(at, ChangeKind::Attrs, &path, None, now, None));
            }
            FsChange::RescanNeeded { .. } => {}
        }
    }
    out
}

// ---- file-level drill-down ---------------------------------------------------------------

/// Net effect of the change log on one path over a time window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    pub path: String,
    pub is_dir: bool,
    /// Bytes gained (logical): creates, growth, rename-in.
    pub added: u64,
    /// Bytes lost (logical): deletes, shrinkage, rename-out.
    pub removed: u64,
    /// Number of log records touching this path.
    pub events: u32,
    pub first_at: Micros,
    pub last_at: Micros,
    pub last_kind: ChangeKind,
}

impl FileChange {
    pub fn net(&self) -> i128 {
        self.added as i128 - self.removed as i128
    }
}

struct Acc {
    fc: FileChange,
    /// Last logical size seen, to size growth when a record has no `prev_logical`.
    last: Option<u64>,
}

/// Aggregate `records` (oldest first) per path. Only paths under `prefix` are reported (for a
/// rename, each side is judged on its own path). Sorted by `added + removed`, biggest first, at
/// most `limit`.
pub fn aggregate_file_changes(
    records: &[ChangeRecord],
    prefix: Option<&Path>,
    limit: usize,
) -> Vec<FileChange> {
    let ci = cfg!(any(windows, target_os = "macos"));
    let key = |p: &str| if ci { fold_name(p) } else { p.to_string() };
    let wanted = |p: &str| prefix.is_none_or(|pre| path_under(Path::new(p), pre));
    let mut map: HashMap<String, Acc> = HashMap::new();

    fn touch<'a>(
        map: &'a mut HashMap<String, Acc>,
        k: String,
        r: &ChangeRecord,
        path: &str,
    ) -> &'a mut Acc {
        let acc = map.entry(k).or_insert_with(|| Acc {
            fc: FileChange {
                path: path.to_string(),
                is_dir: r.is_dir,
                added: 0,
                removed: 0,
                events: 0,
                first_at: r.at,
                last_at: r.at,
                last_kind: r.kind,
            },
            last: None,
        });
        acc.fc.events += 1;
        acc.fc.last_at = acc.fc.last_at.max(r.at);
        acc.fc.last_kind = r.kind;
        acc.fc.is_dir |= r.is_dir;
        acc
    }

    for r in records {
        match r.kind {
            ChangeKind::Created => {
                if wanted(&r.path) {
                    let a = touch(&mut map, key(&r.path), r, &r.path);
                    a.fc.added += r.logical;
                    a.last = Some(r.logical);
                }
            }
            ChangeKind::Deleted => {
                if wanted(&r.path) {
                    let a = touch(&mut map, key(&r.path), r, &r.path);
                    a.fc.removed += r.prev_logical.or(a.last).unwrap_or(0);
                    a.last = Some(0);
                }
            }
            ChangeKind::Resized | ChangeKind::Attrs => {
                if wanted(&r.path) {
                    let a = touch(&mut map, key(&r.path), r, &r.path);
                    if r.kind == ChangeKind::Resized {
                        if let Some(base) = r.prev_logical.or(a.last) {
                            if r.logical >= base {
                                a.fc.added += r.logical - base;
                            } else {
                                a.fc.removed += base - r.logical;
                            }
                        }
                    }
                    a.last = Some(r.logical);
                }
            }
            ChangeKind::Renamed => {
                if let Some(from) = r.from_path.as_deref() {
                    if wanted(from) {
                        let a = touch(&mut map, key(from), r, from);
                        a.fc.removed += r.prev_logical.or(a.last).unwrap_or(r.logical);
                        a.last = Some(0);
                    }
                }
                if wanted(&r.path) {
                    let a = touch(&mut map, key(&r.path), r, &r.path);
                    a.fc.added += r.logical;
                    a.last = Some(r.logical);
                }
            }
        }
    }
    let mut v: Vec<FileChange> = map.into_values().map(|a| a.fc).collect();
    v.sort_by(|a, b| {
        (b.added + b.removed).cmp(&(a.added + a.removed)).then_with(|| a.path.cmp(&b.path))
    });
    v.truncate(limit);
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{root_path, sample_index};
    use dirscape_core::{Entry, FsChange, Locator};

    fn p(rel: &str) -> PathBuf {
        let mut p = PathBuf::from(root_path());
        for part in rel.split('/').filter(|s| !s.is_empty()) {
            p.push(part);
        }
        p
    }

    #[test]
    fn before_apply_records_have_previous_sizes() {
        let mut idx = sample_index();
        let changes = vec![
            FsChange::Resized {
                target: Locator::path(p("a/big/f1.bin")),
                logical: 4 << 20,
                allocated: 4 << 20,
                modified: 5,
            },
            FsChange::Created {
                parent: Locator::path(p("a/small")),
                name: "new.txt".into(),
                entry: Entry::file(100, 4096),
            },
            // Resize of a file created earlier in the same batch.
            FsChange::Resized {
                target: Locator::path(p("a/small/new.txt")),
                logical: 300,
                allocated: 4096,
                modified: 6,
            },
            FsChange::Deleted { target: Locator::path(p("a/big/f2.bin")) },
            FsChange::Deleted { target: Locator::path(p("nope")) },
        ];
        let recs = records_before(&idx, &changes, 77);
        assert_eq!(recs.len(), 4);
        assert_eq!(recs[0].kind, ChangeKind::Resized);
        assert_eq!(recs[0].prev_logical, Some(3 << 20));
        assert_eq!(recs[0].logical, 4 << 20);
        assert_eq!(recs[1].kind, ChangeKind::Created);
        assert_eq!(recs[2].prev_logical, Some(100));
        assert_eq!(recs[3].kind, ChangeKind::Deleted);
        assert_eq!(recs[3].prev_logical, Some(2 << 20));
        assert!(recs.iter().all(|r| r.at == 77));
        idx.apply_all(&changes);

        // After the fact: same paths, no previous sizes.
        let after = records_after(&idx, &changes, 77);
        assert_eq!(after.len(), 5);
        assert!(after.iter().all(|r| r.prev_logical.is_none()));
    }

    #[test]
    fn directory_rename_and_delete_carry_subtree_size() {
        let idx = sample_index();
        let changes = vec![
            FsChange::Renamed {
                target: Locator::path(p("a/big")),
                new_parent: Locator::path(p("")),
                new_name: "moved".into(),
            },
            FsChange::Deleted { target: Locator::path(p("a")) },
        ];
        let recs = records_before(&idx, &changes, 1);
        assert_eq!(recs[0].kind, ChangeKind::Renamed);
        assert_eq!(recs[0].logical, 5 << 20);
        assert!(recs[0].is_dir);
        assert_eq!(recs[0].from_path.as_deref(), Some(p("a/big").to_str().unwrap()));
        assert_eq!(recs[1].prev_logical, Some((5 << 20) + 10));
    }

    #[test]
    fn aggregation_nets_per_path() {
        let mk = |at, kind, path: &str, logical, prev: Option<u64>| ChangeRecord {
            at,
            kind,
            path: path.into(),
            from_path: None,
            logical,
            allocated: logical,
            prev_logical: prev,
            prev_allocated: prev,
            is_dir: false,
        };
        let recs = vec![
            mk(1, ChangeKind::Created, "/d/a.log", 100, None),
            mk(2, ChangeKind::Resized, "/d/a.log", 1100, None), // uses last seen (100)
            mk(3, ChangeKind::Resized, "/d/b.bin", 10, Some(500)),
            mk(4, ChangeKind::Deleted, "/d/c.tmp", 0, Some(70)),
            mk(5, ChangeKind::Created, "/other/z", 999, None),
        ];
        let v = aggregate_file_changes(&recs, Some(Path::new("/d")), 10);
        assert_eq!(v.len(), 3);
        assert_eq!(v[0].path, "/d/a.log");
        assert_eq!((v[0].added, v[0].removed, v[0].events), (1100, 0, 2));
        assert_eq!(v[1].path, "/d/b.bin");
        assert_eq!((v[1].added, v[1].removed), (0, 490));
        assert_eq!(v[2].removed, 70);
        assert_eq!(aggregate_file_changes(&recs, None, 2).len(), 2);
    }
}
