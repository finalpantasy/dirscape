//! One indexed volume: its shared state and the worker thread that keeps it current
//! (design: "Index lifecycle", contracts.md section 3).

use crate::engine::{EngineOptions, Shared};
use crate::{log_debug, log_info, log_warn};
use crate::rescan::{CASE_SENSITIVE, CursorHold, RescanScope, apply_with_hold, effective_scope, queue_subtree, subtree_changes};
use crate::view::root_match_len;
use dirscape_core::util::now_micros;
use dirscape_core::{
    CancelToken, ChangeFeed, Error as CoreError, FeedStart, Index, IndexBuilder,
    IndexStore, NullProgress, OpenedFeed, ProgressSink, ScanContext, ScanOptions, ScanProgress, Scanner, Totals,
    VolumeId,
};
use dirscape_history::{HistoryStore, RetentionPolicy, SnapshotPolicy};
use dirscape_scan::{choose_scanner, open_change_feed, volume_info};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

/// What a volume is doing, for `status`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    Starting,
    Scanning,
    CatchingUp,
    Live,
    Static,
    Error(String),
}

pub struct Runtime {
    pub phase: Phase,
    pub scanner: String,
    pub feed: String,
}

#[derive(Default)]
pub struct Commands {
    /// A full rescan was requested; the job id that asked first.
    pub rescan_job: Option<u64>,
    /// Pending subtree rescans (path, job). Ignored while a full rescan is pending.
    pub scoped: Vec<(PathBuf, u64)>,
}

pub struct Volume {
    pub id: VolumeId,
    pub root: PathBuf,
    pub key: String,
    pub index: RwLock<Option<Index>>,
    pub rt: Mutex<Runtime>,
    pub scan_entries: AtomicU64,
    pub scan_bytes: AtomicU64,
    pub skipped: AtomicU64,
    pub last_change: AtomicI64,
    /// Count of applied live changes (invalidates cached totals).
    pub applied: AtomicU64,
    /// True once the volume has an index to search, or failed for good.
    pub ready: AtomicBool,
    cmds: Mutex<Commands>,
    cv: Condvar,
    totals_cache: Mutex<Option<(Instant, u64, u32, Totals)>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match m.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    }
}

impl Volume {
    pub fn new(id: VolumeId, root: PathBuf, key: String) -> Volume {
        Volume {
            id,
            root,
            key,
            index: RwLock::new(None),
            rt: Mutex::new(Runtime { phase: Phase::Starting, scanner: String::new(), feed: "None".into() }),
            scan_entries: AtomicU64::new(0),
            scan_bytes: AtomicU64::new(0),
            skipped: AtomicU64::new(0),
            last_change: AtomicI64::new(0),
            applied: AtomicU64::new(0),
            ready: AtomicBool::new(false),
            cmds: Mutex::new(Commands::default()),
            cv: Condvar::new(),
            totals_cache: Mutex::new(None),
        }
    }

    pub fn read(&self) -> std::sync::RwLockReadGuard<'_, Option<Index>> {
        match self.index.read() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, Option<Index>> {
        match self.index.write() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }

    pub fn set_phase(&self, phase: Phase) {
        lock(&self.rt).phase = phase;
    }

    pub fn phase(&self) -> Phase {
        lock(&self.rt).phase.clone()
    }

    /// Queue a full rescan. Returns the job id that is (now) responsible for it.
    pub fn request_rescan(&self, job: u64) -> u64 {
        let mut c = lock(&self.cmds);
        let id = *c.rescan_job.get_or_insert(job);
        self.cv.notify_all();
        id
    }

    /// Queue a rescan of one directory subtree (a path at or above the volume root means the
    /// whole volume). Returns the job responsible for it. Jobs of requests that this one
    /// absorbed are finished here.
    pub fn request_subtree_rescan(&self, sh: &Shared, path: &Path, job: u64) -> u64 {
        if root_match_len(path, &self.root, CASE_SENSITIVE).is_some() {
            return self.request_rescan(job);
        }
        let mut absorbed = Vec::new();
        let owner = {
            let mut c = lock(&self.cmds);
            if let Some(full) = c.rescan_job {
                full
            } else {
                let o = queue_subtree(&mut c.scoped, path, job, &mut absorbed);
                self.cv.notify_all();
                o
            }
        };
        for j in absorbed {
            sh.finish_job(j);
        }
        owner
    }

    /// Take the pending full rescan. Subtree requests are settled by it, so their jobs end here.
    fn take_rescan(&self, sh: &Shared) -> Option<u64> {
        let (job, covered) = {
            let mut c = lock(&self.cmds);
            let job = c.rescan_job.take()?;
            (job, std::mem::take(&mut c.scoped))
        };
        for (_, j) in covered {
            sh.finish_job(j);
        }
        Some(job)
    }

    fn take_subtree_rescans(&self) -> Vec<(PathBuf, u64)> {
        std::mem::take(&mut lock(&self.cmds).scoped)
    }

    pub fn wake(&self) {
        self.cv.notify_all();
    }

    fn wait_command(&self, timeout: Duration) {
        let g = lock(&self.cmds);
        if g.rescan_job.is_some() || !g.scoped.is_empty() {
            return;
        }
        let _ = self.cv.wait_timeout(g, timeout);
    }

    fn install(&self, index: Index) {
        *self.write() = Some(index);
        self.applied.fetch_add(1, Ordering::Relaxed);
        self.ready.store(true, Ordering::Release);
    }

    /// Root totals, cached for a couple of seconds while changes keep arriving.
    pub fn root_totals(&self, index: &Index) -> Totals {
        let applied = self.applied.load(Ordering::Relaxed);
        let generation = index.meta().generation;
        let mut c = lock(&self.totals_cache);
        if let Some((at, a, g, t)) = *c {
            if a == applied && g == generation || at.elapsed() < Duration::from_secs(2) {
                return t;
            }
        }
        let t = index.totals(index.root()).unwrap_or_default();
        *c = Some((Instant::now(), applied, generation, t));
        t
    }
}

struct VolProgress {
    sh: Arc<Shared>,
    vol: Arc<Volume>,
    job: u64,
}

impl ProgressSink for VolProgress {
    fn report(&self, p: &ScanProgress) {
        self.vol.scan_entries.store(p.entries, Ordering::Relaxed);
        self.vol.scan_bytes.store(p.bytes, Ordering::Relaxed);
        self.vol.skipped.store(p.errors, Ordering::Relaxed);
        self.sh.update_job(self.job, p.entries, None);
    }
}

fn describe(e: &CoreError) -> String {
    e.to_string()
}

/// Thread entry point.
pub fn run(sh: Arc<Shared>, vol: Arc<Volume>) {
    match volume_main(&sh, &vol) {
        Ok(()) => {}
        Err(msg) => {
            log_warn!("volume {} ({}): {}", vol.key, vol.root.display(), msg);
            vol.set_phase(Phase::Error(msg));
            vol.ready.store(true, Ordering::Release);
        }
    }
}

enum ScanFail {
    Cancelled,
    Failed(String),
}

fn volume_main(sh: &Arc<Shared>, vol: &Arc<Volume>) -> Result<(), String> {
    let o: &EngineOptions = &sh.opts;
    let path = IndexStore::index_path(&o.dirs.index_dir(o.role), &vol.key);
    let store = match IndexStore::acquire(&path) {
        Ok(s) => s,
        Err(CoreError::Locked(_)) => return follow_foreign_writer(sh, vol, &path),
        Err(e) => return Err(format!("cannot open the index store {}: {e}", path.display())),
    };

    let mut feed: Option<Box<dyn ChangeFeed>> = None;
    let mut need_scan = true;
    match store.load() {
        Ok(Some(index)) if same_root(index.info().root_path.as_path(), &vol.root) => {
            let age_micros = now_micros().saturating_sub(index.meta().scanned_at);
            let mut resumed = false;
            let mut feed_exists = false;
            if o.follow {
                match open_change_feed(&vol.root, Some(&index.meta().cursor), &o.policy) {
                    Ok(Some(OpenedFeed { feed: mut f, start })) => {
                        feed_exists = true;
                        if start == FeedStart::Resumed {
                            match f.attach(&index) {
                                Ok(()) => {
                                    feed = Some(f);
                                    resumed = true;
                                }
                                Err(e) => log_warn!("{}: feed attach failed: {e}", vol.key),
                            }
                        } else {
                            log_info!("{}: change feed cannot resume ({start:?}); rescanning", vol.key);
                        }
                    }
                    Ok(None) => {}
                    Err(e) => log_warn!("{}: cannot open change feed: {e}", vol.key),
                }
            }
            need_scan = if o.force_rescan {
                true
            } else if resumed {
                false
            } else if feed_exists {
                true
            } else {
                match o.max_index_age {
                    Some(max) => age_micros > max.as_micros() as i64,
                    None => false,
                }
            };
            {
                let mut rt = lock(&vol.rt);
                rt.scanner = index.meta().scanner.map(|k| format!("{k:?}")).unwrap_or_default();
                rt.feed = feed.as_ref().map(|f| format!("{:?}", f.kind())).unwrap_or_else(|| "None".into());
                rt.phase = if resumed { Phase::CatchingUp } else { Phase::Static };
            }
            vol.last_change.store(index.meta().scanned_at, Ordering::Relaxed);
            vol.install(index);
        }
        Ok(Some(_)) => log_warn!("{}: stored index is for a different root; rescanning", vol.key),
        Ok(None) => {}
        Err(e) => log_warn!("{}: stored index unusable ({e}); rescanning", vol.key),
    }

    let mut dirty = false;
    let mut last_save = Instant::now();
    // None = due now. (`Instant::now() - 1 h` panics on a machine that booted less than an hour ago.)
    let mut last_housekeeping = None::<Instant>;
    let mut last_prune = Instant::now();
    let mut feed_failures = 0u32;
    let mut next_auto_rescan = None::<Instant>;
    let mut pending_scan_job: Option<u64> = if need_scan { Some(sh.new_job("scan", &vol.key, "queued")) } else { None };

    // Tracks feed-reported lost events so the stored cursor never passes an unfinished rescan.
    let mut hold = CursorHold::default();

    loop {
        if sh.cancel.is_cancelled() {
            break;
        }
        if pending_scan_job.is_none() {
            pending_scan_job = vol.take_rescan(sh);
        }
        if let Some(job) = pending_scan_job.take() {
            match full_scan(sh, vol, &store, job, feed.take()) {
                Ok((index_feed, saved)) => {
                    feed = index_feed;
                    dirty = !saved;
                    last_save = Instant::now();
                    feed_failures = 0;
                    last_housekeeping = None;
                    // The scan replaced the index and the feed (its cursor was taken before
                    // the scan started), so earlier lost-event bookkeeping is settled.
                    hold.reset();
                }
                Err(ScanFail::Cancelled) => {
                    sh.finish_job(job);
                    break;
                }
                Err(ScanFail::Failed(msg)) => {
                    sh.finish_job(job);
                    // The old feed is gone and the index may be stale: never advance a cursor.
                    hold.freeze();
                    let had_index = vol.read().is_some();
                    if had_index {
                        // Keep serving the old index; report the problem in the log only.
                        log_warn!("{}: rescan failed: {msg}", vol.key);
                        vol.set_phase(Phase::Static);
                    } else {
                        return Err(msg);
                    }
                }
            }
            sh.finish_job(job);
            next_auto_rescan = auto_rescan_deadline(o, feed.is_some());
            continue;
        }

        let subtrees = vol.take_subtree_rescans();
        if !subtrees.is_empty() {
            let mut cancelled = false;
            for (path, job) in subtrees {
                match subtree_rescan(sh, vol, &path, job) {
                    Ok(()) => {
                        dirty = true;
                        if let Some(c) = hold.rescan_done(&RescanScope::Subtree(path)) {
                            set_cursor(vol, c);
                        }
                    }
                    Err(ScanFail::Cancelled) => cancelled = true,
                    Err(ScanFail::Failed(msg)) => {
                        // Could not merge the subtree: fall back to the full rescan, which
                        // is always correct.
                        log_warn!("{}: rescan of {} failed ({msg}); rescanning the volume", vol.key, path.display());
                        queue_full_rescan(sh, vol, "queued: a partial rescan failed");
                    }
                }
                sh.finish_job(job);
                if cancelled {
                    break;
                }
            }
            if cancelled {
                break;
            }
            continue;
        }

        match feed.as_mut() {
            Some(f) => match f.next_batch(Duration::from_millis(400), &sh.cancel) {
                Ok(batch) => {
                    if matches!(vol.phase(), Phase::CatchingUp | Phase::Static) {
                        vol.set_phase(Phase::Live);
                    }
                    if !batch.changes.is_empty() || !batch.writes.is_empty() {
                        let lost = apply_batch(sh, vol, batch, &mut hold);
                        dirty = true;
                        queue_lost_event_rescans(sh, vol, &lost);
                    }
                }
                Err(CoreError::Cancelled) => break,
                Err(e) => {
                    feed_failures += 1;
                    log_warn!("{}: change feed failed ({e}); {} so far", vol.key, feed_failures);
                    feed = None;
                    hold.freeze();
                    if feed_failures < 3 {
                        queue_full_rescan(sh, vol, "queued: the change feed failed");
                    } else {
                        vol.set_phase(Phase::Static);
                        next_auto_rescan = auto_rescan_deadline(o, false);
                    }
                }
            },
            None => vol.wait_command(Duration::from_millis(250)),
        }

        // ---- housekeeping ---------------------------------------------------------------
        if let Some(t) = next_auto_rescan {
            if Instant::now() >= t && feed.is_none() {
                next_auto_rescan = None;
                queue_full_rescan(sh, vol, "queued: scheduled");
            }
        }
        if dirty && last_save.elapsed() >= o.persist_interval {
            if save(&store, vol) {
                dirty = false;
            }
            last_save = Instant::now();
        }
        if last_housekeeping.is_none_or(|t| t.elapsed() >= Duration::from_secs(3600)) {
            last_housekeeping = Some(Instant::now());
            snapshot(sh, vol);
        }
        if last_prune.elapsed() >= Duration::from_secs(24 * 3600) {
            last_prune = Instant::now();
            if let Some(h) = &sh.history {
                if let Err(e) = h.prune(&RetentionPolicy::default(), now_micros()) {
                    log_warn!("history prune failed: {e}");
                }
            }
        }
    }

    if dirty && o.save_on_exit {
        save(&store, vol);
    }
    Ok(())
}

fn same_root(a: &Path, b: &Path) -> bool {
    a == b
        || dirscape_core::util::fold_name(&a.to_string_lossy()) == dirscape_core::util::fold_name(&b.to_string_lossy())
}

fn auto_rescan_deadline(o: &EngineOptions, has_feed: bool) -> Option<Instant> {
    if has_feed {
        return None;
    }
    o.rescan_interval.map(|d| Instant::now() + d)
}

fn save(store: &IndexStore, vol: &Volume) -> bool {
    let g = vol.read();
    match g.as_ref() {
        Some(index) => match store.save(index) {
            Ok(()) => {
                log_debug!("{}: index saved ({} entries)", vol.key, index.len());
                true
            }
            Err(e) => {
                log_warn!("{}: cannot save the index: {}", vol.key, describe(&e));
                false
            }
        },
        None => true,
    }
}

fn snapshot(sh: &Shared, vol: &Volume) {
    let Some(h) = &sh.history else { return };
    if !sh.opts.snapshots {
        return;
    }
    let g = vol.read();
    if let Some(index) = g.as_ref() {
        if let Err(e) = h.record_snapshot(index, now_micros(), &SnapshotPolicy::default()) {
            log_warn!("{}: history snapshot failed: {e}", vol.key);
        }
    }
}

/// Full scan (initial or rescan). Opens the change feed BEFORE scanning so changes made during
/// the scan are buffered. On success the new index is saved and installed, and the new feed
/// (if the volume has one) is returned together with "was saved".
#[allow(clippy::type_complexity)]
fn full_scan(
    sh: &Arc<Shared>,
    vol: &Arc<Volume>,
    store: &IndexStore,
    job: u64,
    old_feed: Option<Box<dyn ChangeFeed>>,
) -> Result<(Option<Box<dyn ChangeFeed>>, bool), ScanFail> {
    let o = &sh.opts;
    drop(old_feed);
    vol.set_phase(Phase::Scanning);
    vol.scan_entries.store(0, Ordering::Relaxed);
    vol.scan_bytes.store(0, Ordering::Relaxed);
    sh.update_job_message(job, &format!("scanning {}", vol.root.display()));
    let started = Instant::now();

    let mut feed = None;
    if o.follow {
        match open_change_feed(&vol.root, None, &o.policy) {
            Ok(Some(OpenedFeed { feed: f, .. })) => feed = Some(f),
            Ok(None) => {}
            Err(e) => log_warn!("{}: cannot open change feed: {e}", vol.key),
        }
    }
    let start_cursor = feed.as_ref().map(|f| f.current_cursor());

    let info = volume_info(&vol.root, vol.id);
    let mut builder = IndexBuilder::new(info);
    let scan_started = now_micros();
    let scanner = choose_scanner(&vol.root, &o.policy);
    let ctx = ScanContext {
        options: ScanOptions {
            threads: o.scan_threads,
            cross_filesystems: false,
            exclude: o.exclude.clone(),
            max_depth: None,
        },
        cancel: sh.cancel.clone(),
        progress: Arc::new(VolProgress { sh: sh.clone(), vol: vol.clone(), job }),
    };
    let report = match scanner.scan(&vol.root, &mut builder, &ctx) {
        Ok(r) => r,
        Err(CoreError::Cancelled) => return Err(ScanFail::Cancelled),
        Err(e) => return Err(ScanFail::Failed(format!("scan failed: {e}"))),
    };
    {
        let meta = builder.meta_mut();
        meta.scanned_at = now_micros();
        meta.scan_started = scan_started;
        meta.scanner = Some(report.scanner);
        meta.cursor = report.start_cursor.clone().or(start_cursor).unwrap_or_default();
    }
    let index = builder.finish().map_err(|e| ScanFail::Failed(format!("index build failed: {e}")))?;
    if let Some(f) = feed.as_mut() {
        if let Err(e) = f.attach(&index) {
            log_warn!("{}: feed attach failed: {e}", vol.key);
            feed = None;
        }
    }
    let saved = match store.save(&index) {
        Ok(()) => true,
        Err(e) => {
            log_warn!("{}: cannot save the index: {e}", vol.key);
            false
        }
    };
    let entries = index.len();
    {
        let mut rt = lock(&vol.rt);
        rt.scanner = format!("{:?}", report.scanner);
        rt.feed = feed.as_ref().map(|f| format!("{:?}", f.kind())).unwrap_or_else(|| "None".into());
        rt.phase = if feed.is_some() { Phase::Live } else { Phase::Static };
    }
    vol.skipped.store(report.skipped, Ordering::Relaxed);
    vol.last_change.store(now_micros(), Ordering::Relaxed);
    if let Some(issue) = report.issues.first() {
        log_debug!("{}: {} unreadable entries, first: {} ({})", vol.key, report.skipped, issue.path.display(), issue.message);
    }
    vol.install(index);
    log_info!(
        "{}: indexed {} entries in {:.1}s with {:?} (feed {})",
        vol.key,
        entries,
        started.elapsed().as_secs_f64(),
        report.scanner,
        if feed.is_some() { "on" } else { "off" }
    );
    snapshot(sh, vol);
    Ok((feed, saved))
}

/// Apply a feed batch. Returns the rescans the feed asked for (none = nothing was lost).
///
/// History contract: change-log records are taken BEFORE the batch is applied (the previous size
/// of every touched path is still in the index), appended after, and the live write feed gets
/// either the feed's own process-level events or, when it has none, file-level events made from
/// the same records.
///
/// Cursor contract: the index's stored cursor does not move past a batch that asked for a
/// rescan, or past any batch while such a rescan is unfinished (see `rescan::CursorHold`).
fn apply_batch(
    sh: &Arc<Shared>,
    vol: &Arc<Volume>,
    batch: dirscape_core::FeedBatch,
    hold: &mut CursorHold,
) -> Vec<RescanScope> {
    let now = now_micros();
    let (scopes, records) = {
        let mut g = vol.write();
        let Some(index) = g.as_mut() else { return Vec::new() };
        let records = if sh.history.is_some() || batch.writes.is_empty() {
            HistoryStore::records_before(index, &batch.changes, now)
        } else {
            Vec::new()
        };
        let (summary, scopes) = apply_with_hold(index, &batch.changes, &batch.cursor, hold);
        if index.needs_compaction() {
            index.compact();
        }
        vol.applied.fetch_add(summary.applied as u64, Ordering::Relaxed);
        if summary.applied > 0 {
            vol.last_change.store(now, Ordering::Relaxed);
        }
        (scopes, records)
    };
    if let Some(h) = &sh.history {
        if !records.is_empty() {
            if let Err(e) = h.append_changes(vol.id, &vol.key, &records) {
                log_warn!("{}: cannot append to the change log: {e}", vol.key);
            }
        }
    }
    if batch.writes.is_empty() {
        sh.live.publish_records(&records);
    } else {
        sh.live.publish(&batch.writes);
    }
    scopes
}

/// Store a cursor released by the hold (all pending rescans finished).
fn set_cursor(vol: &Volume, cursor: dirscape_core::ChangeCursor) {
    if let Some(index) = vol.write().as_mut() {
        index.meta_mut().cursor = cursor;
    }
}

/// Queue a full rescan without leaking the job when one is already pending.
fn queue_full_rescan(sh: &Shared, vol: &Volume, why: &str) {
    let job = sh.new_job("rescan", &vol.key, why);
    if vol.request_rescan(job) != job {
        sh.finish_job(job);
    }
}

/// Queue what the feed said it lost: a subtree rescan per scope, or one full rescan.
fn queue_lost_event_rescans(sh: &Shared, vol: &Volume, scopes: &[RescanScope]) {
    if scopes.iter().any(|s| *s == RescanScope::Full) {
        queue_full_rescan(sh, vol, "queued: the change feed lost events");
        return;
    }
    for s in scopes {
        if let RescanScope::Subtree(p) = s {
            let job = sh.new_job("rescan", &vol.key, &format!("queued: the change feed lost events under {}", p.display()));
            if vol.request_subtree_rescan(sh, p, job) != job {
                sh.finish_job(job);
            }
        }
    }
}

/// Rescan one directory subtree in place and merge the result into the live index. Only the
/// differences are applied, so the rest of the volume (and its search results) never blink.
fn subtree_rescan(sh: &Arc<Shared>, vol: &Arc<Volume>, scope: &Path, job: u64) -> Result<(), ScanFail> {
    let o = &sh.opts;
    let started = Instant::now();
    let (info, dir) = {
        let g = vol.read();
        let Some(index) = g.as_ref() else {
            return Err(ScanFail::Failed("no index to merge into yet".into()));
        };
        match effective_scope(index, scope) {
            Some(dir) => (index.info().clone(), dir),
            None => return Err(ScanFail::Failed(format!("{} is not in the index", scope.display()))),
        }
    };
    sh.update_job_message(job, &format!("{}: rescanning {}", vol.key, dir.display()));

    let mut fresh_info = info;
    fresh_info.root_path = dir.clone();
    let mut builder = IndexBuilder::new(fresh_info);
    let ctx = ScanContext {
        options: ScanOptions {
            threads: o.scan_threads,
            cross_filesystems: false,
            exclude: o.exclude.clone(),
            max_depth: None,
        },
        cancel: sh.cancel.clone(),
        progress: Arc::new(NullProgress),
    };
    // The portable walker accepts any directory as its root; the volume-wide scanners (MFT,
    // USN enumeration) do not.
    match dirscape_scan::WalkScanner::new().scan(&dir, &mut builder, &ctx) {
        Ok(_) => {}
        Err(CoreError::Cancelled) => return Err(ScanFail::Cancelled),
        Err(e) => return Err(ScanFail::Failed(format!("scan failed: {e}"))),
    }
    let fresh = builder.finish().map_err(|e| ScanFail::Failed(format!("index build failed: {e}")))?;

    let mut g = vol.write();
    let Some(index) = g.as_mut() else { return Ok(()) };
    let changes = subtree_changes(index, &dir, &fresh);
    let summary = index.apply_all(&changes);
    if summary.unresolved > 0 || !summary.rescans.is_empty() {
        return Err(ScanFail::Failed(format!(
            "{} merge changes did not apply cleanly",
            summary.unresolved + summary.rescans.len()
        )));
    }
    if index.needs_compaction() {
        index.compact();
    }
    vol.applied.fetch_add(summary.applied.max(1) as u64, Ordering::Relaxed);
    vol.last_change.store(now_micros(), Ordering::Relaxed);
    log_info!(
        "{}: rescanned {} in {:.1}s ({} changes)",
        vol.key,
        dir.display(),
        started.elapsed().as_secs_f64(),
        changes.len()
    );
    Ok(())
}

/// Another process holds the writer lock for this index (a second `ds` run on the same root, or
/// a service). Serve its saved index read-only; wait for the first save if there is none yet.
fn follow_foreign_writer(sh: &Arc<Shared>, vol: &Arc<Volume>, path: &Path) -> Result<(), String> {
    log_info!("{}: index is being written by another process; reading it", vol.key);
    vol.set_phase(Phase::Scanning);
    let started = Instant::now();
    loop {
        if sh.cancel.is_cancelled() {
            return Ok(());
        }
        match IndexStore::peek(path) {
            Ok(Some(index)) => {
                lock(&vol.rt).scanner = index.meta().scanner.map(|k| format!("{k:?}")).unwrap_or_default();
                vol.install(index);
                vol.set_phase(Phase::Static);
                break;
            }
            Ok(None) => {}
            Err(e) => log_debug!("{}: peek failed: {e}", vol.key),
        }
        if started.elapsed() > Duration::from_secs(300) {
            return Err("the index is locked by another process that has not produced one".into());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    while !sh.cancel.is_cancelled() {
        vol.wait_command(Duration::from_millis(250));
    }
    Ok(())
}

pub fn cancel_all(volumes: &[Arc<Volume>]) {
    for v in volumes {
        v.wake();
    }
}

#[allow(dead_code)]
fn _assert_send(_: &CancelToken) {}
