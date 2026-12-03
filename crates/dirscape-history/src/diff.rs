//! Comparing two directory tables, and thinning a time series for the UI scrubber.

use crate::table::DirTable;
use dirscape_proto::{DiffEntry, DiffKind, SizeBasis, TimelinePoint};
use std::collections::HashMap;

pub struct DiffOutcome {
    /// Every changed directory, sorted by absolute growth in the requested basis, biggest first.
    pub entries: Vec<DiffEntry>,
    pub net_logical: i64,
    pub net_allocated: i64,
}

fn clamp_i64(v: i128) -> i64 {
    v.clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

fn in_scope(rel: &str, scope: &str) -> bool {
    scope.is_empty()
        || rel == scope
        || (rel.len() > scope.len() && rel.starts_with(scope) && rel.as_bytes()[scope.len()] == b'/')
}

/// Directory-level diff `a` -> `b`. `scope` is a relative path (`""` = whole volume).
///
/// A directory that exists on only one side is `Added`/`Removed`, unless the other side is a
/// snapshot that dropped small directories (`floor`): then a directory smaller than that floor
/// could have been there all along, so it is skipped instead of being reported as new. Unchanged
/// directories (in the requested basis) are omitted.
pub fn diff_tables(a: &DirTable, b: &DirTable, scope: &str, by: SizeBasis) -> DiffOutcome {
    let ci = !(a.case_sensitive && b.case_sensitive);
    let key = |s: &str| if ci { dirscape_core::util::fold_name(s) } else { s.to_string() };
    let scope_key = key(scope);
    let a_rows: HashMap<String, usize> =
        a.rows.iter().enumerate().map(|(i, r)| (key(&r.rel), i)).collect();
    let b_rows: HashMap<String, usize> =
        b.rows.iter().enumerate().map(|(i, r)| (key(&r.rel), i)).collect();

    let mut entries = Vec::new();
    let consider = |entries: &mut Vec<DiffEntry>, rel: &str, ar: Option<usize>, br: Option<usize>| {
        let (before, after) = (ar.map(|i| &a.rows[i]), br.map(|i| &b.rows[i]));
        let kind_hint = match (before, after) {
            (None, Some(n)) => {
                if a.floor > 0 && n.allocated < a.floor {
                    return;
                }
                Some(DiffKind::Added)
            }
            (Some(o), None) => {
                if b.floor > 0 && o.allocated < b.floor {
                    return;
                }
                Some(DiffKind::Removed)
            }
            _ => None,
        };
        let e = DiffEntry {
            path: b.abs_path(rel),
            kind: DiffKind::Grew,
            before_logical: before.map_or(0, |r| r.logical),
            after_logical: after.map_or(0, |r| r.logical),
            before_allocated: before.map_or(0, |r| r.allocated),
            after_allocated: after.map_or(0, |r| r.allocated),
            before_files: before.map_or(0, |r| r.files),
            after_files: after.map_or(0, |r| r.files),
        };
        let d = e.delta(by);
        if d == 0 {
            return;
        }
        let kind = kind_hint.unwrap_or(if d > 0 { DiffKind::Grew } else { DiffKind::Shrank });
        entries.push(DiffEntry { kind, ..e });
    };

    for (k, &bi) in &b_rows {
        let rel = &b.rows[bi].rel;
        if !in_scope(&key(rel), &scope_key) {
            continue;
        }
        consider(&mut entries, rel, a_rows.get(k).copied(), Some(bi));
    }
    for (k, &ai) in &a_rows {
        if b_rows.contains_key(k) {
            continue;
        }
        let rel = &a.rows[ai].rel;
        if !in_scope(&key(rel), &scope_key) {
            continue;
        }
        consider(&mut entries, rel, Some(ai), None);
    }
    entries.sort_by(|x, y| {
        y.delta(by).unsigned_abs().cmp(&x.delta(by).unsigned_abs()).then_with(|| x.path.cmp(&y.path))
    });

    let (sa, sb) = (a.get(scope), b.get(scope));
    let net = |f: fn(&crate::table::DirRow) -> u64| {
        clamp_i64(sb.map_or(0, |r| f(r)) as i128 - sa.map_or(0, |r| f(r)) as i128)
    };
    DiffOutcome { entries, net_logical: net(|r| r.logical), net_allocated: net(|r| r.allocated) }
}

/// Reduce `points` (oldest first) to at most `max` evenly spread points, always keeping the
/// first and last.
pub fn thin(points: Vec<TimelinePoint>, max: usize) -> Vec<TimelinePoint> {
    let max = max.max(2);
    let n = points.len();
    if n <= max {
        return points;
    }
    let mut keep = Vec::with_capacity(max);
    let mut last_idx = usize::MAX;
    for i in 0..max {
        let idx = (i * (n - 1) + (max - 1) / 2) / (max - 1);
        if idx != last_idx {
            keep.push(idx);
            last_idx = idx;
        }
    }
    let mut pts: Vec<Option<TimelinePoint>> = points.into_iter().map(Some).collect();
    keep.into_iter().filter_map(|i| pts[i].take()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::DirRow;
    use std::path::PathBuf;

    fn table(at: i64, floor: u64, rows: &[(&str, u64, u64)]) -> DirTable {
        DirTable::new(
            "k".into(),
            at,
            PathBuf::from("/r"),
            true,
            floor,
            rows.iter()
                .map(|&(rel, l, a)| DirRow { rel: rel.into(), logical: l, allocated: a, files: 1 })
                .collect(),
        )
    }

    #[test]
    fn classifies_and_sorts_by_absolute_growth() {
        let a = table(1, 0, &[("", 100, 100), ("x", 50, 50), ("gone", 30, 30), ("shrink", 90, 90)]);
        let b = table(2, 0, &[("", 400, 400), ("x", 350, 350), ("new", 40, 40), ("shrink", 10, 10)]);
        let d = diff_tables(&a, &b, "", SizeBasis::Allocated);
        let got: Vec<_> = d.entries.iter().map(|e| (std::path::Path::new(&e.path).file_name().unwrap().to_string_lossy().into_owned(), e.kind)).collect();
        // Order: root +300, x +300 (tie by path), shrink -80, new +40, gone -30
        assert_eq!(d.entries[0].delta(SizeBasis::Allocated), 300);
        assert_eq!(got.len(), 5);
        assert_eq!(got[2], ("shrink".into(), DiffKind::Shrank));
        assert_eq!(got[3], ("new".into(), DiffKind::Added));
        assert_eq!(got[4], ("gone".into(), DiffKind::Removed));
        assert_eq!(d.net_allocated, 300);
        assert_eq!(d.net_logical, 300);
    }

    #[test]
    fn scope_limits_entries_and_net() {
        let a = table(1, 0, &[("", 100, 100), ("p", 60, 60), ("p/q", 10, 10), ("pp", 5, 5)]);
        let b = table(2, 0, &[("", 200, 200), ("p", 160, 160), ("p/q", 110, 110), ("pp", 9, 9)]);
        let d = diff_tables(&a, &b, "p", SizeBasis::Logical);
        assert_eq!(d.entries.len(), 2, "pp is a sibling, not under p");
        assert_eq!(d.net_logical, 100);
    }

    #[test]
    fn floor_hides_unknowable_adds() {
        // Snapshot A dropped directories under 1 MiB, so `small` appearing is not "Added".
        let a = table(1, 1 << 20, &[("", 10 << 20, 10 << 20)]);
        let b = table(2, 0, &[("", 11 << 20, 11 << 20), ("small", 500_000, 500_000), ("big", 2 << 20, 2 << 20)]);
        let d = diff_tables(&a, &b, "", SizeBasis::Allocated);
        let names: Vec<_> = d.entries.iter().map(|e| e.path.clone()).collect();
        assert!(names.iter().any(|p| p.ends_with("big")));
        assert!(!names.iter().any(|p| p.ends_with("small")));
    }

    #[test]
    fn thin_keeps_ends() {
        let pts: Vec<_> =
            (0..100).map(|i| TimelinePoint { at: i, logical: 0, allocated: 0, files: 0 }).collect();
        let t = thin(pts.clone(), 10);
        assert_eq!(t.len(), 10);
        assert_eq!(t.first().unwrap().at, 0);
        assert_eq!(t.last().unwrap().at, 99);
        assert_eq!(thin(pts.clone(), 1000).len(), 100);
        assert_eq!(thin(pts, 0).len(), 2);
    }
}
