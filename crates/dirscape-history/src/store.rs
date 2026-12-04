//! `HistoryStore`: snapshots, change log, diff, timeline and retention on disk.
//!
//! Layout under the history folder:
//! ```text
//! .history.lock                       writer lock (held while a writer store is open)
//! <volume>/snap-<at>.dssnap           directory-level snapshots (see table.rs)
//! <volume>/log-<seq>-<first_at>.dslog change-log segments (see changelog.rs)
//! ```

use crate::changelog::{self, ActiveSegment};
use crate::diff::{diff_tables, thin};
use crate::records::{self, FileChange, aggregate_file_changes};
use crate::table::{DirTable, SnapHeader, read_header};
use crate::util::{abs_of, rel_of, volume_dir_name};
use crate::{
    ChangeRecord, HistoryError, Result, RetentionPolicy, SnapshotInfo, SnapshotPolicy, live_ref,
};
use dirscape_core::{FsChange, Index, Micros, VolumeId};
use dirscape_proto::{
    DiffRequest, DiffResponse, SnapshotRef, TimePoint, TimelinePoint, TimelineRequest,
    TimelineResponse,
};
use std::collections::HashMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const LOCK_FILE: &str = ".history.lock";

/// Tunables that are not part of the retention policy.
#[derive(Clone, Debug)]
pub struct StoreConfig {
    /// A change-log segment rolls over when it would grow past this.
    pub segment_max_bytes: u64,
}

impl Default for StoreConfig {
    fn default() -> Self {
        StoreConfig { segment_max_bytes: 8 << 20 }
    }
}

/// Opened history folder.
pub struct HistoryStore {
    root: PathBuf,
    writer: bool,
    _lock: Option<File>,
    cfg: StoreConfig,
    active: Mutex<HashMap<String, ActiveSegment>>,
}

fn snap_name(at: Micros) -> String {
    format!("snap-{:020}.dssnap", at.max(0))
}

fn parse_snap(name: &str) -> Option<Micros> {
    name.strip_prefix("snap-")?.strip_suffix(".dssnap")?.parse().ok()
}

fn micros(d: std::time::Duration) -> i64 {
    i64::try_from(d.as_micros()).unwrap_or(i64::MAX)
}

impl HistoryStore {
    /// Open for writing (takes the exclusive history lock; `Locked` if held). Creates the folder.
    pub fn open(dir: &Path) -> Result<HistoryStore> {
        HistoryStore::open_with(dir, StoreConfig::default())
    }

    pub fn open_with(dir: &Path, cfg: StoreConfig) -> Result<HistoryStore> {
        dirscape_core::private::create_dir_all(dir)?;
        let lock = dirscape_core::private::options().create(true).read(true).write(true).truncate(false).open(dir.join(LOCK_FILE))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Err(HistoryError::Locked),
            Err(std::fs::TryLockError::Error(e)) => return Err(HistoryError::Io(e)),
        }
        let store = HistoryStore {
            root: dir.to_path_buf(),
            writer: true,
            _lock: Some(lock),
            cfg,
            active: Mutex::new(HashMap::new()),
        };
        store.remove_stale_temps();
        Ok(store)
    }

    /// Open for reading only (no lock). Missing folder = empty history.
    pub fn open_read_only(dir: &Path) -> Result<HistoryStore> {
        Ok(HistoryStore {
            root: dir.to_path_buf(),
            writer: false,
            _lock: None,
            cfg: StoreConfig::default(),
            active: Mutex::new(HashMap::new()),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn need_writer(&self) -> Result<()> {
        if self.writer { Ok(()) } else { Err(HistoryError::Other("history store is read-only".into())) }
    }

    fn vdir(&self, volume_key: &str) -> PathBuf {
        self.root.join(volume_dir_name(volume_key))
    }

    fn volume_dirs(&self) -> Vec<(String, PathBuf)> {
        let mut v = Vec::new();
        if let Ok(rd) = fs::read_dir(&self.root) {
            for e in rd.flatten() {
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    if let Some(n) = e.file_name().to_str() {
                        v.push((n.to_string(), e.path()));
                    }
                }
            }
        }
        v.sort();
        v
    }

    fn remove_stale_temps(&self) {
        for (_, vd) in self.volume_dirs() {
            if let Ok(rd) = fs::read_dir(&vd) {
                for e in rd.flatten() {
                    if e.file_name().to_string_lossy().ends_with(".tmp") {
                        let _ = fs::remove_file(e.path());
                    }
                }
            }
        }
    }

    // ---- snapshots ----------------------------------------------------------------------------

    /// Snapshot files of one volume folder as `(at, path)`, oldest first.
    fn snapshot_files(vd: &Path) -> Vec<(Micros, PathBuf)> {
        let mut v = Vec::new();
        if let Ok(rd) = fs::read_dir(vd) {
            for e in rd.flatten() {
                if let Some(at) = e.file_name().to_str().and_then(parse_snap) {
                    v.push((at, e.path()));
                }
            }
        }
        v.sort();
        v
    }

    /// Record a directory-level snapshot of `index` at `at` unless one younger than
    /// `policy.min_interval` exists (then returns that one). Atomic.
    pub fn record_snapshot(
        &self,
        index: &Index,
        at: Micros,
        policy: &SnapshotPolicy,
    ) -> Result<SnapshotInfo> {
        self.need_writer()?;
        let key = &index.info().key;
        let interval = micros(policy.min_interval);
        if interval > 0 {
            let closest = self
                .list_snapshots(key)?
                .into_iter()
                .filter(|s| (s.at - at).abs() < interval)
                .min_by_key(|s| (s.at - at).abs());
            if let Some(s) = closest {
                return Ok(s);
            }
        }
        let vd = self.vdir(key);
        dirscape_core::private::create_dir_all(&vd)?;
        let table = DirTable::from_index(index, at, policy);
        table.save(&vd.join(snap_name(at)))?;
        Ok(table.info())
    }

    /// Intact snapshots of a volume, oldest first. Corrupt or foreign files are skipped.
    pub fn list_snapshots(&self, volume_key: &str) -> Result<Vec<SnapshotInfo>> {
        let mut out = Vec::new();
        for (_, p) in Self::snapshot_files(&self.vdir(volume_key)) {
            if let Ok(h) = read_header(&p) {
                out.push(h.info);
            }
        }
        out.sort_by_key(|s| s.at);
        Ok(out)
    }

    /// Volume keys that have a history folder.
    pub fn volumes(&self) -> Vec<String> {
        self.volume_dirs().into_iter().map(|(n, _)| n).collect()
    }

    /// Newest intact snapshot of the volume folder at or before `t`.
    fn table_at_or_before(vd: &Path, t: Micros) -> Option<DirTable> {
        for (at, p) in Self::snapshot_files(vd).into_iter().rev() {
            if at <= t {
                if let Ok(tab) = DirTable::load(&p) {
                    return Some(tab);
                }
            }
        }
        None
    }

    /// Load one snapshot (for callers that want to diff two tables themselves).
    pub fn load_snapshot(&self, volume_key: &str, at: Micros) -> Result<DirTable> {
        let p = self.vdir(volume_key).join(snap_name(at));
        if !p.exists() {
            return Err(HistoryError::NoSnapshot(format!("{volume_key} at {at}")));
        }
        DirTable::load(&p)
    }

    // ---- diff / timeline --------------------------------------------------------------------------

    /// Answer `DiffRequest` for the volumes in `indexes` (the live ends). `from` is the newest
    /// snapshot at or before `req.since`; `to` is the live index when `until` is `Now`, else the
    /// newest snapshot at or before `until`. Directory-level, sorted by absolute growth.
    /// `Err(NoSnapshot)` when history does not reach back that far.
    pub fn diff(&self, indexes: &[&Index], req: &DiffRequest, now: Micros) -> Result<DiffResponse> {
        let since = Self::resolve_time(&req.since, now);
        let until = Self::resolve_time(&req.until, now);
        let live_end = matches!(req.until, TimePoint::Now);
        if !live_end && until <= since {
            return Err(HistoryError::Other("`until` must be later than `since`".into()));
        }
        let scope_path = req.path.as_deref().map(Path::new);

        let mut vols: Vec<(PathBuf, Option<&Index>)> = indexes
            .iter()
            .map(|i| (self.vdir(&i.info().key), Some(*i)))
            .collect();
        if !live_end {
            for (_, vd) in self.volume_dirs() {
                if !vols.iter().any(|(p, _)| *p == vd) {
                    vols.push((vd, None));
                }
            }
        }

        let all_floor = SnapshotPolicy {
            min_dir_bytes: 0,
            max_dirs: usize::MAX,
            ..SnapshotPolicy::default()
        };
        let mut entries = Vec::new();
        let (mut net_l, mut net_a) = (0i128, 0i128);
        let mut from_at: Option<Micros> = None;
        let mut to_at: Option<Micros> = None;
        let mut volumes_done = 0;
        for (vd, idx) in vols {
            let Some(a) = Self::table_at_or_before(&vd, since) else { continue };
            let b = if live_end {
                match idx {
                    Some(i) => DirTable::from_index(i, now, &all_floor),
                    None => continue,
                }
            } else {
                match Self::table_at_or_before(&vd, until) {
                    Some(t) => t,
                    None => continue,
                }
            };
            let scope = match scope_path {
                None => String::new(),
                Some(p) => match rel_of(&a.root_path, p, a.case_sensitive) {
                    Some(r) => r,
                    None => continue,
                },
            };
            let out = diff_tables(&a, &b, &scope, req.by);
            volumes_done += 1;
            net_l += i128::from(out.net_logical);
            net_a += i128::from(out.net_allocated);
            entries.extend(out.entries);
            from_at = Some(from_at.map_or(a.at, |x| x.min(a.at)));
            to_at = Some(to_at.map_or(b.at, |x| x.max(b.at)));
        }
        if volumes_done == 0 {
            return Err(HistoryError::NoSnapshot(format!(
                "no snapshot at or before {since} for the requested volumes"
            )));
        }
        entries.sort_by(|x, y| {
            y.delta(req.by)
                .unsigned_abs()
                .cmp(&x.delta(req.by).unsigned_abs())
                .then_with(|| x.path.cmp(&y.path))
        });
        let truncated = entries.len() > req.limit;
        entries.truncate(req.limit);
        let from_at = from_at.unwrap_or(since);
        let to = if live_end {
            live_ref(now)
        } else {
            let at = to_at.unwrap_or(until);
            SnapshotRef { id: at.to_string(), at }
        };
        Ok(DiffResponse {
            from: SnapshotRef { id: from_at.to_string(), at: from_at },
            to,
            entries,
            net_logical: net_l.clamp(i64::MIN as i128, i64::MAX as i128) as i64,
            net_allocated: net_a.clamp(i64::MIN as i128, i64::MAX as i128) as i64,
            truncated,
            estimated: false,
        })
    }

    /// Size of `req.path` (or the whole index) over time, thinned to `max_points`; the last
    /// point is the live value from `indexes` when `to` is `Now`.
    pub fn timeline(
        &self,
        indexes: &[&Index],
        req: &TimelineRequest,
        now: Micros,
    ) -> Result<TimelineResponse> {
        let from_t = Self::resolve_time(&req.from, now);
        let to_t = Self::resolve_time(&req.to, now);
        let live_end = matches!(req.to, TimePoint::Now);
        let want = req.path.as_deref().map(Path::new);

        struct Vol<'a> {
            vd: PathBuf,
            index: Option<&'a Index>,
            root: PathBuf,
            case_sensitive: bool,
        }
        let mut vols: Vec<Vol> = Vec::new();
        for i in indexes {
            vols.push(Vol {
                vd: self.vdir(&i.info().key),
                index: Some(i),
                root: i.info().root_path.clone(),
                case_sensitive: i.info().case_sensitive,
            });
        }
        for (_, vd) in self.volume_dirs() {
            if vols.iter().any(|v| v.vd == vd) {
                continue;
            }
            // Snapshot-only volume: its root comes from its newest snapshot header.
            if let Some((_, p)) = Self::snapshot_files(&vd).into_iter().rev().find(|(_, p)| read_header(p).is_ok()) {
                if let Ok(h) = read_header(&p) {
                    vols.push(Vol { vd, index: None, root: h.root_path, case_sensitive: h.case_sensitive });
                }
            }
        }
        // A concrete path belongs to the volume with the deepest matching root.
        let mut rels: Vec<Option<String>> = vols
            .iter()
            .map(|v| match want {
                None => Some(String::new()),
                Some(p) => rel_of(&v.root, p, v.case_sensitive),
            })
            .collect();
        if want.is_some() {
            let best = (0..vols.len())
                .filter(|&i| rels[i].is_some())
                .max_by_key(|&i| vols[i].root.components().count());
            for (i, r) in rels.iter_mut().enumerate() {
                if Some(i) != best {
                    *r = None;
                }
            }
        }

        let mut series: Vec<Vec<TimelinePoint>> = Vec::new();
        let mut roots: Vec<String> = Vec::new();
        for (v, rel) in vols.iter().zip(rels.iter()) {
            let Some(rel) = rel else { continue };
            let mut pts = Vec::new();
            for (at, p) in Self::snapshot_files(&v.vd) {
                if at < from_t || at > to_t {
                    continue;
                }
                if rel.is_empty() {
                    if let Ok(h) = read_header(&p) {
                        pts.push(header_point(&h));
                    }
                } else if let Ok(t) = DirTable::load(&p) {
                    let r = t.get(rel);
                    pts.push(TimelinePoint {
                        at: t.at,
                        logical: r.map_or(0, |r| r.logical),
                        allocated: r.map_or(0, |r| r.allocated),
                        files: r.map_or(0, |r| r.files),
                    });
                }
            }
            if live_end {
                if let Some(ix) = v.index {
                    let id = if rel.is_empty() {
                        Some(ix.root())
                    } else {
                        ix.lookup(Path::new(&abs_of(&v.root, rel)))
                    };
                    if let Some(t) = id.and_then(|id| ix.totals(id)) {
                        pts.push(TimelinePoint {
                            at: now,
                            logical: t.logical,
                            allocated: t.allocated,
                            files: t.files,
                        });
                    }
                }
            }
            if !pts.is_empty() {
                pts.sort_by_key(|p| p.at);
                series.push(pts);
                roots.push(v.root.to_string_lossy().into_owned());
            }
        }
        let points = match series.len() {
            0 => Vec::new(),
            1 => series.pop().unwrap(),
            _ => merge_series(&series),
        };
        Ok(TimelineResponse {
            path: req.path.clone().unwrap_or_else(|| roots.join("; ")),
            points: thin(points, req.max_points),
        })
    }

    /// Resolve a `TimePoint` to absolute micros.
    pub fn resolve_time(point: &TimePoint, now: Micros) -> Micros {
        match point {
            TimePoint::Ago { seconds } => {
                now.saturating_sub(i64::try_from(*seconds).unwrap_or(i64::MAX).saturating_mul(1_000_000))
            }
            TimePoint::At { micros } => *micros,
            TimePoint::Now => now,
        }
    }

    // ---- change log ---------------------------------------------------------------------------

    /// Append applied changes to the rolling log. Cheap; called per feed batch.
    pub fn append_changes(
        &self,
        volume: VolumeId,
        volume_key: &str,
        changes: &[ChangeRecord],
    ) -> Result<()> {
        self.need_writer()?;
        if changes.is_empty() {
            return Ok(());
        }
        let name = volume_dir_name(volume_key);
        let vd = self.root.join(&name);
        let mut map = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let mut slot = map.remove(&name);
        let r = changelog::append(&vd, volume.0, &mut slot, changes, self.cfg.segment_max_bytes);
        if let Some(s) = slot {
            map.insert(name, s);
        }
        r
    }

    /// Log records for changes that are about to be applied to `index` (preferred: previous
    /// sizes are known). Call this BEFORE `Index::apply_all`.
    pub fn records_before(index: &Index, changes: &[FsChange], at: Micros) -> Vec<ChangeRecord> {
        records::records_before(index, changes, at)
    }

    /// Convert core changes (already applied to `index`, so paths resolve) into log records.
    /// Previous sizes are unknown; see [`HistoryStore::records_before`].
    pub fn records_for(index: &Index, changes: &[FsChange], at: Micros) -> Vec<ChangeRecord> {
        records::records_after(index, changes, at)
    }

    /// Newest-first changes since `since`, at most `limit`.
    pub fn recent_changes(
        &self,
        volume_key: &str,
        since: Micros,
        limit: usize,
    ) -> Result<Vec<ChangeRecord>> {
        Ok(changelog::read_recent(&self.vdir(volume_key), since, limit))
    }

    /// Log records with `since <= at <= until`, oldest first.
    pub fn changes_between(
        &self,
        volume_key: &str,
        since: Micros,
        until: Micros,
    ) -> Result<Vec<ChangeRecord>> {
        Ok(changelog::read_range(&self.vdir(volume_key), since, until))
    }

    /// File-level drill-down: what changed under `dir` (all paths when `None`) between `since`
    /// and `until`, per path, biggest movers first. Complements `diff`, which stops at
    /// directories.
    pub fn file_changes(
        &self,
        volume_key: &str,
        dir: Option<&Path>,
        since: Micros,
        until: Micros,
        limit: usize,
    ) -> Result<Vec<FileChange>> {
        let recs = self.changes_between(volume_key, since, until)?;
        Ok(aggregate_file_changes(&recs, dir, limit))
    }

    // ---- retention ----------------------------------------------------------------------------------

    /// Enforce retention. Returns bytes freed.
    ///
    /// 1. Anything older than `max_age` goes (log segments by their newest record, snapshots by
    ///    time), except the newest snapshot of each volume, which is always kept so a diff has a
    ///    base even after a long gap.
    /// 2. If the folder is still over `max_bytes`, the oldest remaining data goes first, again
    ///    sparing each volume's newest snapshot.
    pub fn prune(&self, policy: &RetentionPolicy, now: Micros) -> Result<u64> {
        self.need_writer()?;
        // Release open segment handles; they are re-opened on the next append.
        self.active.lock().unwrap_or_else(|e| e.into_inner()).clear();
        struct Item {
            path: PathBuf,
            at: Micros,
            size: u64,
            protected: bool,
        }
        let mut items: Vec<Item> = Vec::new();
        let mut total = 0u64;
        for (_, vd) in self.volume_dirs() {
            let snaps = Self::snapshot_files(&vd);
            let newest = snaps.last().map(|(at, _)| *at);
            for (at, p) in snaps {
                let size = fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                total += size;
                items.push(Item { path: p, at, size, protected: Some(at) == newest });
            }
            for seg in changelog::list_segments(&vd) {
                total += seg.size;
                items.push(Item {
                    at: changelog::segment_max_at(&seg),
                    size: seg.size,
                    path: seg.path,
                    protected: false,
                });
            }
        }
        let mut freed = 0u64;
        let cutoff = now.saturating_sub(micros(policy.max_age));
        let mut remove = |it: &Item, total: &mut u64| {
            if fs::remove_file(&it.path).is_ok() {
                *total = total.saturating_sub(it.size);
                freed += it.size;
                true
            } else {
                false
            }
        };
        let mut kept: Vec<Item> = Vec::new();
        for it in items {
            if !it.protected && it.at < cutoff && remove(&it, &mut total) {
                continue;
            }
            kept.push(it);
        }
        if total > policy.max_bytes {
            kept.sort_by_key(|i| i.at);
            for it in &kept {
                if total <= policy.max_bytes {
                    break;
                }
                if !it.protected {
                    remove(it, &mut total);
                }
            }
        }
        Ok(freed)
    }
}

fn header_point(h: &SnapHeader) -> TimelinePoint {
    TimelinePoint { at: h.info.at, logical: h.logical, allocated: h.allocated, files: h.files }
}

/// Sum several per-volume series: at every timestamp each volume contributes its latest value so
/// far. Timestamps before every volume has a first value are dropped.
fn merge_series(series: &[Vec<TimelinePoint>]) -> Vec<TimelinePoint> {
    let start = series.iter().map(|s| s[0].at).max().unwrap_or(0);
    let mut times: Vec<Micros> = series.iter().flatten().map(|p| p.at).filter(|&t| t >= start).collect();
    times.sort_unstable();
    times.dedup();
    times
        .into_iter()
        .map(|t| {
            let mut out = TimelinePoint { at: t, logical: 0, allocated: 0, files: 0 };
            for s in series {
                let i = s.partition_point(|p| p.at <= t);
                let p = &s[i - 1];
                out.logical += p.logical;
                out.allocated += p.allocated;
                out.files += p.files;
            }
            out
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{root_path, sample_index, tiny_index};
    use crate::{ChangeKind, SnapshotPolicy};
    use dirscape_core::{Entry, Locator};
    use dirscape_proto::{DiffKind, SizeBasis};
    use std::time::Duration;

    const DAY: i64 = 86_400 * 1_000_000;

    fn p(rel: &str) -> PathBuf {
        let mut p = PathBuf::from(root_path());
        for part in rel.split('/').filter(|s| !s.is_empty()) {
            p.push(part);
        }
        p
    }

    fn all_dirs() -> SnapshotPolicy {
        SnapshotPolicy { min_dir_bytes: 0, ..SnapshotPolicy::on_demand() }
    }

    fn since_ago(secs: u64) -> DiffRequest {
        DiffRequest {
            since: TimePoint::Ago { seconds: secs },
            until: TimePoint::Now,
            path: None,
            limit: 100,
            by: SizeBasis::Allocated,
        }
    }

    #[test]
    fn snapshot_round_trip_through_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::open(dir.path()).unwrap();
        let idx = sample_index();
        let info = store.record_snapshot(&idx, 5 * DAY, &all_dirs()).unwrap();
        assert_eq!(info.volume_key, "t");
        assert_eq!(info.dirs, 5);
        assert_eq!(info.allocated, (10 << 20) + 4096);
        let listed = store.list_snapshots("t").unwrap();
        assert_eq!(listed, vec![info]);
        let table = store.load_snapshot("t", 5 * DAY).unwrap();
        assert_eq!(table.get("a/big").unwrap().allocated, 5 << 20);
        assert!(store.load_snapshot("t", 1).is_err());
        assert!(store.list_snapshots("other").unwrap().is_empty());
    }

    #[test]
    fn min_interval_returns_existing_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::open(dir.path()).unwrap();
        let idx = sample_index();
        let policy = SnapshotPolicy {
            min_interval: Duration::from_secs(20 * 3600),
            ..all_dirs()
        };
        let a = store.record_snapshot(&idx, DAY, &policy).unwrap();
        let b = store.record_snapshot(&idx, DAY + 3_600_000_000, &policy).unwrap();
        assert_eq!(a, b, "an hour later is inside the interval");
        let c = store.record_snapshot(&idx, 2 * DAY, &policy).unwrap();
        assert_ne!(a.at, c.at);
        assert_eq!(store.list_snapshots("t").unwrap().len(), 2);
        // On demand always records.
        store.record_snapshot(&idx, 2 * DAY + 1, &all_dirs()).unwrap();
        assert_eq!(store.list_snapshots("t").unwrap().len(), 3);
    }

    #[test]
    fn corrupt_snapshot_is_skipped_and_older_one_used() {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::open(dir.path()).unwrap();
        let idx = sample_index();
        store.record_snapshot(&idx, DAY, &all_dirs()).unwrap();
        store.record_snapshot(&idx, 2 * DAY, &all_dirs()).unwrap();
        let bad = dir.path().join("t").join(snap_name(2 * DAY));
        let bytes = fs::read(&bad).unwrap();
        fs::write(&bad, &bytes[..bytes.len() / 2]).unwrap();
        assert_eq!(store.list_snapshots("t").unwrap().len(), 1);
        let resp = store.diff(&[&idx], &since_ago(0), 3 * DAY);
        // `since` = now = 3 days: the intact day-1 snapshot is the base; nothing changed.
        let resp = resp.unwrap();
        assert_eq!(resp.from.at, DAY);
        assert!(resp.entries.is_empty());
    }

    #[test]
    fn diff_against_the_live_index() {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::open(dir.path()).unwrap();
        let mut idx = sample_index();
        let snap_at = 10 * DAY;
        store.record_snapshot(&idx, snap_at, &all_dirs()).unwrap();

        // 3 days later: a/big grows 3 MiB (one file doubled), a new dir appears, ünï is gone.
        let changes = vec![
            dirscape_core::FsChange::Resized {
                target: Locator::path(p("a/big/f2.bin")),
                logical: 5 << 20,
                allocated: 5 << 20,
                modified: 1,
            },
            dirscape_core::FsChange::Created {
                parent: Locator::path(p("")),
                name: "fresh".into(),
                entry: Entry::dir(),
            },
            dirscape_core::FsChange::Created {
                parent: Locator::path(p("fresh")),
                name: "blob".into(),
                entry: Entry::file(2 << 20, 2 << 20),
            },
            dirscape_core::FsChange::Deleted { target: Locator::path(p("ünï")) },
        ];
        idx.apply_all(&changes);
        let now = snap_at + 3 * DAY;
        let resp = store.diff(&[&idx], &since_ago(3 * 86_400), now).unwrap();
        assert_eq!(resp.from.at, snap_at);
        assert_eq!(resp.to.id, "live");
        // Net: +3 MiB (f2) +2 MiB (fresh) -5 MiB (ünï) = 0.
        assert_eq!(resp.net_allocated, 0);
        let find = |rel: &str| {
            let want = p(rel).to_string_lossy().into_owned();
            resp.entries.iter().find(|e| e.path == want).unwrap_or_else(|| panic!("no entry for {rel}"))
        };
        assert_eq!(find("a/big").kind, DiffKind::Grew);
        assert_eq!(find("a/big").delta(SizeBasis::Allocated), 3 << 20);
        assert_eq!(find("fresh").kind, DiffKind::Added);
        assert_eq!(find("ünï").kind, DiffKind::Removed);
        assert_eq!(find("ünï").delta(SizeBasis::Allocated), -(5 << 20));
        // Unchanged directory is not listed.
        assert!(!resp.entries.iter().any(|e| e.path == p("a/small").to_string_lossy()));
        // Sorted by absolute growth.
        let d: Vec<u128> = resp.entries.iter().map(|e| e.delta(SizeBasis::Allocated).unsigned_abs()).collect();
        assert!(d.windows(2).all(|w| w[0] >= w[1]));

        // Path filter and limit.
        let mut req = since_ago(3 * 86_400);
        req.path = Some(p("a").to_string_lossy().into_owned());
        let scoped = store.diff(&[&idx], &req, now).unwrap();
        assert_eq!(scoped.net_allocated, 3 << 20);
        assert!(scoped.entries.iter().all(|e| e.path.starts_with(&*p("a").to_string_lossy())));
        let mut req = since_ago(3 * 86_400);
        req.limit = 1;
        let limited = store.diff(&[&idx], &req, now).unwrap();
        assert_eq!(limited.entries.len(), 1);
        assert!(limited.truncated);
    }

    #[test]
    fn diff_between_two_snapshots_and_no_snapshot_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::open(dir.path()).unwrap();
        let mut idx = sample_index();
        store.record_snapshot(&idx, DAY, &all_dirs()).unwrap();
        idx.apply(&dirscape_core::FsChange::Created {
            parent: Locator::path(p("a/small")),
            name: "more".into(),
            entry: Entry::file(1 << 20, 1 << 20),
        });
        store.record_snapshot(&idx, 2 * DAY, &all_dirs()).unwrap();

        let req = DiffRequest {
            since: TimePoint::At { micros: DAY },
            until: TimePoint::At { micros: 2 * DAY },
            path: None,
            limit: 10,
            by: SizeBasis::Logical,
        };
        let resp = store.diff(&[], &req, 5 * DAY).unwrap();
        assert_eq!((resp.from.at, resp.to.at), (DAY, 2 * DAY));
        assert_eq!(resp.net_logical, 1 << 20);
        assert_eq!(resp.entries.len(), 3, "root, a, a/small grew");

        // History does not reach back before the first snapshot.
        let early = DiffRequest { since: TimePoint::At { micros: DAY - 1 }, ..req.clone() };
        assert!(matches!(store.diff(&[], &early, 5 * DAY), Err(HistoryError::NoSnapshot(_))));
        // until must follow since.
        let bad = DiffRequest { until: TimePoint::At { micros: DAY }, ..req };
        assert!(store.diff(&[], &bad, 5 * DAY).is_err());
    }

    #[test]
    fn timeline_snapshots_plus_live_point() {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::open(dir.path()).unwrap();
        let mut idx = sample_index();
        for d in 1..=4 {
            store.record_snapshot(&idx, d * DAY, &all_dirs()).unwrap();
            idx.apply(&dirscape_core::FsChange::Created {
                parent: Locator::path(p("a/big")),
                name: format!("g{d}"),
                entry: Entry::file(1 << 20, 1 << 20),
            });
        }
        let now = 5 * DAY;
        let req = TimelineRequest {
            path: Some(p("a/big").to_string_lossy().into_owned()),
            from: TimePoint::At { micros: 0 },
            to: TimePoint::Now,
            max_points: 100,
        };
        let t = store.timeline(&[&idx], &req, now).unwrap();
        let sizes: Vec<u64> = t.points.iter().map(|p| p.allocated >> 20).collect();
        assert_eq!(sizes, vec![5, 6, 7, 8, 9], "four snapshots then the live value");
        assert_eq!(t.points.last().unwrap().at, now);
        assert_eq!(t.points.last().unwrap().files, 6);

        // Whole index, thinned.
        let req = TimelineRequest { path: None, max_points: 3, ..req };
        let t = store.timeline(&[&idx], &req, now).unwrap();
        assert_eq!(t.points.len(), 3);
        assert_eq!(t.points.first().unwrap().at, DAY);
        assert_eq!(t.points.last().unwrap().at, now);
        // A bounded range excludes the live point.
        let req = TimelineRequest {
            path: None,
            from: TimePoint::At { micros: 2 * DAY },
            to: TimePoint::At { micros: 3 * DAY },
            max_points: 10,
        };
        let t = store.timeline(&[&idx], &req, now).unwrap();
        assert_eq!(t.points.iter().map(|p| p.at).collect::<Vec<_>>(), vec![2 * DAY, 3 * DAY]);
        // A path no volume contains yields an empty series.
        let req = TimelineRequest { path: Some("/nowhere/else".into()), ..req };
        assert!(store.timeline(&[&idx], &req, now).unwrap().points.is_empty());
    }

    #[test]
    fn timeline_sums_volumes() {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::open(dir.path()).unwrap();
        let (ra, rb) = if cfg!(windows) { (r"C:\x", r"D:\y") } else { ("/x", "/y") };
        let a = tiny_index("va", ra, 100);
        let b = tiny_index("vb", rb, 1000);
        store.record_snapshot(&a, DAY, &all_dirs()).unwrap();
        store.record_snapshot(&b, 2 * DAY, &all_dirs()).unwrap();
        let req = TimelineRequest { path: None, from: TimePoint::At { micros: 0 }, to: TimePoint::Now, max_points: 50 };
        let t = store.timeline(&[&a, &b], &req, 3 * DAY).unwrap();
        // Day 1 is dropped (vb has no value yet); day 2 = 100 + 1000; live = same.
        assert_eq!(t.points.iter().map(|p| (p.at, p.logical)).collect::<Vec<_>>(), vec![(2 * DAY, 1100), (3 * DAY, 1100)]);
        // A path picks its own volume.
        let req = TimelineRequest { path: Some(rb.into()), ..req };
        let t = store.timeline(&[&a, &b], &req, 3 * DAY).unwrap();
        assert_eq!(t.points.iter().map(|p| p.logical).collect::<Vec<_>>(), vec![1000, 1000]);
    }

    #[test]
    fn change_log_round_trip_and_file_drilldown() {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::open_with(dir.path(), StoreConfig { segment_max_bytes: 150 }).unwrap();
        let mut idx = sample_index();
        let mut at = 100;
        for round in 0..6u64 {
            let changes = vec![dirscape_core::FsChange::Resized {
                target: Locator::path(p("a/big/f1.bin")),
                logical: (3 << 20) + (round + 1) * 1000,
                allocated: (3 << 20) + (round + 1) * 1000,
                modified: at,
            }];
            let recs = HistoryStore::records_before(&idx, &changes, at);
            idx.apply_all(&changes);
            store.append_changes(VolumeId(1), "t", &recs).unwrap();
            at += 10;
        }
        let segs = changelog::list_segments(&dir.path().join("t"));
        assert!(segs.len() >= 2, "small segment cap must roll over, got {}", segs.len());

        let recent = store.recent_changes("t", 0, 4).unwrap();
        assert_eq!(recent.len(), 4);
        assert!(recent.windows(2).all(|w| w[0].at >= w[1].at), "newest first");
        assert_eq!(recent[0].at, 150);
        assert_eq!(store.recent_changes("t", 140, 100).unwrap().len(), 2);

        let files = store
            .file_changes("t", Some(&p("a/big")), 0, i64::MAX, 10)
            .unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].added, 6000, "six +1000 steps from the pre-apply sizes");
        assert_eq!(files[0].events, 6);
        assert_eq!(files[0].last_kind, ChangeKind::Resized);
        assert!(store.file_changes("t", Some(&p("a/small")), 0, i64::MAX, 10).unwrap().is_empty());
    }

    #[test]
    fn single_writer_lock_and_read_only_view() {
        let dir = tempfile::tempdir().unwrap();
        let writer = HistoryStore::open(dir.path()).unwrap();
        assert!(matches!(HistoryStore::open(dir.path()), Err(HistoryError::Locked)));
        let idx = sample_index();
        writer.record_snapshot(&idx, DAY, &all_dirs()).unwrap();
        let reader = HistoryStore::open_read_only(dir.path()).unwrap();
        assert_eq!(reader.list_snapshots("t").unwrap().len(), 1);
        assert!(reader.record_snapshot(&idx, 2 * DAY, &all_dirs()).is_err());
        assert!(reader.prune(&RetentionPolicy::default(), 0).is_err());
        drop(writer);
        HistoryStore::open(dir.path()).unwrap();
        // A missing folder is empty history for readers.
        let none = HistoryStore::open_read_only(&dir.path().join("missing")).unwrap();
        assert!(none.list_snapshots("t").unwrap().is_empty());
        assert!(none.recent_changes("t", 0, 5).unwrap().is_empty());
    }

    fn rec(at: i64) -> ChangeRecord {
        ChangeRecord {
            at,
            kind: ChangeKind::Created,
            path: "/x/y".into(),
            from_path: None,
            logical: 10,
            allocated: 10,
            prev_logical: None,
            prev_allocated: None,
            is_dir: false,
        }
    }

    #[test]
    fn prune_by_age_keeps_newest_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::open_with(dir.path(), StoreConfig { segment_max_bytes: 100 }).unwrap();
        let idx = sample_index();
        for d in [1, 5, 40, 41] {
            store.record_snapshot(&idx, d * DAY, &all_dirs()).unwrap();
        }
        for d in [1, 2, 39, 41] {
            store.append_changes(VolumeId(1), "t", &[rec(d * DAY)]).unwrap();
        }
        let now = 42 * DAY;
        let policy = RetentionPolicy { max_age: Duration::from_secs(30 * 86_400), max_bytes: u64::MAX };
        let freed = store.prune(&policy, now).unwrap();
        assert!(freed > 0);
        let snaps: Vec<_> = store.list_snapshots("t").unwrap().iter().map(|s| s.at / DAY).collect();
        assert_eq!(snaps, vec![40, 41]);
        let kept: Vec<_> = store.changes_between("t", 0, i64::MAX).unwrap().iter().map(|r| r.at / DAY).collect();
        assert_eq!(kept, vec![39, 41]);
        // Logging continues after pruning.
        store.append_changes(VolumeId(1), "t", &[rec(42 * DAY)]).unwrap();
        assert_eq!(store.changes_between("t", 0, i64::MAX).unwrap().len(), 3);
    }

    #[test]
    fn prune_by_size_drops_oldest_first_but_not_the_last_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::open_with(dir.path(), StoreConfig { segment_max_bytes: 100 }).unwrap();
        let idx = sample_index();
        for d in 1..=3 {
            store.record_snapshot(&idx, d * DAY, &all_dirs()).unwrap();
            store.append_changes(VolumeId(1), "t", &[rec(d * DAY)]).unwrap();
        }
        let total = |p: &Path| -> u64 {
            fs::read_dir(p).unwrap().flatten().map(|e| fs::metadata(e.path()).unwrap().len()).sum()
        };
        let before = total(&dir.path().join("t"));
        let snap_size = fs::metadata(dir.path().join("t").join(snap_name(3 * DAY))).unwrap().len();
        // Cap just above one snapshot: everything older must go, the newest snapshot stays.
        let policy = RetentionPolicy { max_age: Duration::from_secs(365 * 86_400), max_bytes: snap_size + 10 };
        let freed = store.prune(&policy, 4 * DAY).unwrap();
        let after = total(&dir.path().join("t"));
        assert_eq!(before - after, freed);
        let snaps = store.list_snapshots("t").unwrap();
        assert_eq!(snaps.iter().map(|s| s.at / DAY).collect::<Vec<_>>(), vec![3]);
        assert!(after <= snap_size + 10 + 200, "log of the newest day may remain: {after}");
        // Tiny cap: the protected snapshot is still there.
        store.prune(&RetentionPolicy { max_age: Duration::from_secs(365 * 86_400), max_bytes: 1 }, 4 * DAY).unwrap();
        assert_eq!(store.list_snapshots("t").unwrap().len(), 1);
    }

    #[test]
    fn stale_temp_files_are_cleaned_on_open() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = HistoryStore::open(dir.path()).unwrap();
            store.record_snapshot(&sample_index(), DAY, &all_dirs()).unwrap();
        }
        let tmp = dir.path().join("t").join("snap-00000000000000000009.dssnap.tmp");
        fs::write(&tmp, b"partial").unwrap();
        let _store = HistoryStore::open(dir.path()).unwrap();
        assert!(!tmp.exists());
    }
}
