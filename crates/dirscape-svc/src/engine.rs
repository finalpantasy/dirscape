//! The engine: owns the volume indexes and answers protocol requests.
//!
//! The SAME engine runs in two places (design: "Service vs fallback"):
//! * inside `dirscape-svc`, served over the IPC transport (`Role::Service`, content reads off);
//! * inside the CLI/UI process when no service is reachable (`Role::Fallback`), reached through
//!   [`dirscape_proto::InProcessClient`].
//!
//! The engine NEVER deletes, moves or compresses anything. With `allow_content_reads` off (the
//! service) it never reads file contents either: `Dupes` then answers `Unsupported` and the
//! client runs the hashing in its own process.

use crate::volume::{self, Phase, Volume};
use crate::view::{self, Scope};
use crate::{log_info, log_warn};
use dirscape_core::util::now_micros;
use dirscape_core::{
    CancelToken, EntryId, Error as CoreError, Index, Query, SearchOptions, SortKey, VolumeId,
    parse, search,
};
use dirscape_history::{start_process_attribution, HistoryError, HistoryStore, LiveWriteFeed, SourceHandle};
use dirscape_proto::*;
use dirscape_scan::ScanPolicy;
use dirscape_sys::dirs::{DataDirs, IndexRole};
use dirscape_tools::cleanup::{DetectorDef, builtin_detectors, load_detectors, run_detectors};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLockReadGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Everything configurable about an engine.
#[derive(Clone)]
pub struct EngineOptions {
    /// What to index. Each root becomes one volume (ids start at 1, in this order).
    pub roots: Vec<PathBuf>,
    pub role: IndexRole,
    pub dirs: DataDirs,
    pub policy: ScanPolicy,
    /// Keep a live change feed per volume and keep applying changes. One-shot callers (CLI
    /// commands) leave this off: they load or scan once and answer.
    pub follow: bool,
    /// Rescan at start even when a stored index exists.
    pub force_rescan: bool,
    /// Rescan a stored index older than this when the volume has no change feed to catch up.
    pub max_index_age: Option<Duration>,
    /// Rescan volumes without a change feed this often. `None` = only on request.
    pub rescan_interval: Option<Duration>,
    pub persist_interval: Duration,
    pub save_on_exit: bool,
    /// Keep daily directory snapshots and the change log (needs a writable history folder).
    pub history: bool,
    /// Record directory snapshots (the service does; the fallback only reads history).
    pub snapshots: bool,
    /// Allow requests that read file contents (`Dupes`). Off in the service.
    pub allow_content_reads: bool,
    /// Who may send `Shutdown` (a user id as `PeerIdentity::user`). `None` = anyone who can
    /// connect (the transport already limits that).
    pub allowed_user: Option<String>,
    pub scan_threads: Option<usize>,
    pub exclude: Vec<PathBuf>,
    /// Cancelling this stops the engine (and a `Shutdown` request cancels it).
    pub cancel: CancelToken,
    /// Name reported in `Hello`.
    pub server_name: String,
}

impl EngineOptions {
    /// Options for the service role.
    pub fn service(roots: Vec<PathBuf>, dirs: DataDirs) -> Self {
        EngineOptions {
            roots,
            role: IndexRole::Service,
            dirs,
            policy: ScanPolicy::default(),
            follow: true,
            force_rescan: false,
            max_index_age: Some(Duration::from_secs(3600)),
            rescan_interval: Some(Duration::from_secs(3600)),
            persist_interval: Duration::from_secs(600),
            save_on_exit: true,
            history: true,
            snapshots: true,
            allow_content_reads: false,
            allowed_user: None,
            scan_threads: None,
            exclude: Vec::new(),
            cancel: CancelToken::new(),
            server_name: "dirscape-svc".into(),
        }
    }

    /// Options for the in-process fallback (CLI, UI): the caller's own rights, a one-shot load
    /// or scan unless `follow` is switched on.
    pub fn fallback(roots: Vec<PathBuf>, dirs: DataDirs) -> Self {
        EngineOptions {
            roots,
            role: IndexRole::Fallback,
            dirs,
            policy: ScanPolicy::default(),
            follow: false,
            force_rescan: false,
            max_index_age: Some(Duration::from_secs(300)),
            rescan_interval: None,
            persist_interval: Duration::from_secs(300),
            save_on_exit: true,
            history: true,
            snapshots: false,
            allow_content_reads: true,
            allowed_user: None,
            scan_threads: None,
            exclude: Vec::new(),
            cancel: CancelToken::new(),
            server_name: "dirscape-inproc".into(),
        }
    }
}

/// State shared by the worker threads and the request handlers.
pub struct Shared {
    pub opts: EngineOptions,
    pub cancel: CancelToken,
    pub history: Option<HistoryStore>,
    pub live: LiveWriteFeed,
    pub(crate) volumes: Vec<Arc<Volume>>,
    started: Instant,
    jobs: Mutex<Vec<JobStatus>>,
    next_job: AtomicU64,
    detectors: Vec<DetectorDef>,
    elevated: bool,
    /// Process-attributing write source (ETW / fanotify) when the rights allow it.
    attribution: Mutex<Option<SourceHandle>>,
    attribution_note: String,
}

impl Shared {
    pub fn new_job(&self, kind: &str, key: &str, message: &str) -> u64 {
        let id = self.next_job.fetch_add(1, Ordering::Relaxed);
        lock(&self.jobs).push(JobStatus {
            id,
            kind: kind.to_string(),
            message: format!("{key}: {message}"),
            done: 0,
            total: None,
        });
        id
    }

    pub fn update_job(&self, job: u64, done: u64, total: Option<u64>) {
        if let Some(j) = lock(&self.jobs).iter_mut().find(|j| j.id == job) {
            j.done = done;
            if total.is_some() {
                j.total = total;
            }
        }
    }

    pub fn update_job_message(&self, job: u64, message: &str) {
        if let Some(j) = lock(&self.jobs).iter_mut().find(|j| j.id == job) {
            j.message = message.to_string();
        }
    }

    pub fn finish_job(&self, job: u64) {
        lock(&self.jobs).retain(|j| j.id != job);
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match m.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    }
}

/// How far indexing has got (for the CLI's "indexing..." note and `wait_ready`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Readiness {
    Ready,
    /// Not everything is searchable yet.
    Building { scanned_entries: u64 },
    /// Some volume could not be indexed at all (messages), the rest may be ready.
    Failed(Vec<String>),
}

pub struct Engine {
    sh: Arc<Shared>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl Engine {
    /// Start one worker thread per root. Returns immediately; use [`wait_ready`](Self::wait_ready).
    pub fn start(opts: EngineOptions) -> Result<Engine, String> {
        if opts.roots.is_empty() {
            return Err("nothing to index: no roots".into());
        }
        if opts.role == IndexRole::Service {
            // The service's data folder holds the whole-disk index: lock it down (or refuse a folder
            // somebody else made) before anything is written under it.
            dirscape_sys::securedir::secure_service_data(&opts.dirs.service_data, opts.allowed_user.as_deref())
                .map_err(|e| format!("cannot use the service data folder {}: {e}", opts.dirs.service_data.display()))?;
        }
        let mut volumes: Vec<Arc<Volume>> = Vec::new();
        let mut keys: Vec<String> = Vec::new();
        let mut elevated = false;
        for (i, root) in opts.roots.iter().enumerate() {
            let probe = dirscape_scan::probe(root);
            if i == 0 {
                elevated = probe.elevated;
            }
            let mut key = probe.volume_key.clone();
            if opts.role == IndexRole::Fallback {
                // Fallback roots are arbitrary folders: one stored index per root, so two
                // folders on one volume do not keep evicting each other's index.
                key = format!("{key}-{:08x}", root_tag(root));
            }
            let mut n = 2;
            while keys.contains(&key) {
                key = format!("{}-{n}", probe.volume_key);
                n += 1;
            }
            keys.push(key.clone());
            volumes.push(Arc::new(Volume::new(VolumeId(i as u32 + 1), root.clone(), key)));
        }

        let history = if opts.history {
            let dir = opts.dirs.history_dir(opts.role);
            match HistoryStore::open(&dir) {
                Ok(h) => Some(h),
                Err(HistoryError::Locked) => HistoryStore::open_read_only(&dir).ok(),
                Err(e) => {
                    log_warn!("history disabled: {e}");
                    None
                }
            }
        } else {
            None
        };
        let mut detectors = builtin_detectors();
        if let Ok((user, _skipped)) = load_detectors(&opts.dirs.detectors_dir()) {
            detectors.extend(user);
        }

        // Process names and byte rates for the live write feed need privileged OS sources
        // (ETW on Windows, fanotify on Linux); everything else reports file-level changes.
        let live = LiveWriteFeed::new(512);
        let (attribution, attribution_note) = if opts.role == IndexRole::Service && elevated {
            match start_process_attribution(&live, &opts.roots) {
                Ok(h) => {
                    let note = format!("process ({})", h.status().source);
                    log_info!("live write attribution: {note}");
                    (Some(h), note)
                }
                Err(e) => {
                    log_info!("live write attribution unavailable: {e}");
                    (None, format!("file-level: {e}"))
                }
            }
        } else {
            let why = if opts.role != IndexRole::Service { "in-process engine" } else { "run the service elevated for process names" };
            (None, format!("file-level: {why}"))
        };

        let sh = Arc::new(Shared {
            cancel: opts.cancel.clone(),
            history,
            live,
            attribution: Mutex::new(attribution),
            attribution_note,
            volumes,
            started: Instant::now(),
            jobs: Mutex::new(Vec::new()),
            next_job: AtomicU64::new(1),
            detectors,
            elevated,
            opts,
        });

        let mut handles = Vec::new();
        for vol in &sh.volumes {
            let (sh2, vol2) = (sh.clone(), vol.clone());
            let name = format!("vol-{}", vol.key);
            let h = std::thread::Builder::new()
                .name(name)
                .spawn(move || volume::run(sh2, vol2))
                .map_err(|e| format!("cannot start a worker thread: {e}"))?;
            handles.push(h);
        }
        log_info!("engine started with {} volume(s)", sh.volumes.len());
        Ok(Engine { sh, workers: Mutex::new(handles) })
    }

    pub fn options(&self) -> &EngineOptions {
        &self.sh.opts
    }

    pub fn cancel_token(&self) -> CancelToken {
        self.sh.cancel.clone()
    }

    /// Current readiness without waiting.
    pub fn readiness(&self) -> Readiness {
        let mut failures = Vec::new();
        let mut building = 0u64;
        let mut all_ready = true;
        for v in &self.sh.volumes {
            if let Phase::Error(m) = v.phase() {
                failures.push(format!("{}: {m}", v.root.display()));
            } else if !v.ready.load(Ordering::Acquire) {
                all_ready = false;
                building += v.scan_entries.load(Ordering::Relaxed);
            }
        }
        if !all_ready {
            Readiness::Building { scanned_entries: building }
        } else if !failures.is_empty() {
            Readiness::Failed(failures)
        } else {
            Readiness::Ready
        }
    }

    /// Block until every volume is searchable (or failed), up to `timeout`. Calls `tick` about
    /// every 250 ms while waiting so a caller can show progress.
    pub fn wait_ready(&self, timeout: Duration, tick: &mut dyn FnMut(&Readiness)) -> Readiness {
        let start = Instant::now();
        let mut last_tick = None::<Instant>;
        loop {
            let r = self.readiness();
            if !matches!(r, Readiness::Building { .. }) {
                return r;
            }
            if last_tick.is_none_or(|t: Instant| t.elapsed() >= Duration::from_millis(250)) {
                tick(&r);
                last_tick = Some(Instant::now());
            }
            if start.elapsed() >= timeout || self.sh.cancel.is_cancelled() {
                return r;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Stop the workers (saving changed indexes) and wait for them. Idempotent.
    pub fn stop(&self) {
        self.sh.cancel.cancel();
        volume::cancel_all(&self.sh.volumes);
        if let Some(h) = lock(&self.sh.attribution).take() {
            h.stop();
        }
        let handles: Vec<JoinHandle<()>> = lock(&self.workers).drain(..).collect();
        for h in handles {
            let _ = h.join();
        }
    }

    /// Run `f` with read access to every searchable index (for client-side work such as local
    /// duplicate hashing). The locks are held for the duration of `f`.
    pub fn with_indexes<R>(&self, f: impl FnOnce(&[&Index]) -> R) -> R {
        let guards: Vec<RwLockReadGuard<'_, Option<Index>>> =
            self.sh.volumes.iter().map(|v| v.read()).collect();
        let idx: Vec<&Index> = guards.iter().filter_map(|g| g.as_ref()).collect();
        f(&idx)
    }

    pub fn volume_roots(&self) -> Vec<PathBuf> {
        self.sh.volumes.iter().map(|v| v.root.clone()).collect()
    }

    // ---- request handling ---------------------------------------------------------------

    fn snapshot(&self, only: Option<&[u32]>) -> Result<Snapshot<'_>, ErrorBody> {
        if let Some(ids) = only {
            for id in ids {
                if !self.sh.volumes.iter().any(|v| v.id.0 == *id) {
                    return Err(ErrorBody::new(ErrorCode::NotFound, format!("no volume with id {id}")));
                }
            }
        }
        let mut guards = Vec::new();
        let mut building = false;
        for v in &self.sh.volumes {
            if only.is_some_and(|ids| !ids.contains(&v.id.0)) {
                continue;
            }
            let g = v.read();
            if g.is_some() {
                guards.push((v.as_ref(), g));
            } else {
                building = true;
            }
        }
        if guards.is_empty() {
            return Err(if building {
                ErrorBody::new(ErrorCode::Busy, "the index is still being built; try again in a moment")
            } else {
                ErrorBody::new(ErrorCode::Unavailable, "no volume has an index")
            });
        }
        Ok(Snapshot { guards })
    }

    fn status(&self) -> StatusResponse {
        let mut volumes = Vec::new();
        for v in &self.sh.volumes {
            let g = v.read();
            let rt = lock(&v.rt);
            let (state, entries, logical, allocated, fs, label, total_bytes, free_bytes, scanned_at) =
                match g.as_ref() {
                    Some(idx) => {
                        let t = v.root_totals(idx);
                        let info = idx.info();
                        (
                            match &rt.phase {
                                Phase::Starting | Phase::Scanning => VolumeState::Scanning {
                                    entries: v.scan_entries.load(Ordering::Relaxed),
                                    bytes: v.scan_bytes.load(Ordering::Relaxed),
                                },
                                Phase::CatchingUp => VolumeState::CatchingUp,
                                Phase::Live => VolumeState::Live,
                                Phase::Static => VolumeState::Static,
                                Phase::Error(m) => VolumeState::Error { message: m.clone() },
                            },
                            idx.len() as u64,
                            t.logical,
                            t.allocated,
                            format!("{:?}", info.fs),
                            info.label.clone(),
                            info.total_bytes,
                            info.free_bytes,
                            idx.meta().scanned_at,
                        )
                    }
                    None => (
                        match &rt.phase {
                            Phase::Error(m) => VolumeState::Error { message: m.clone() },
                            _ => VolumeState::Scanning {
                                entries: v.scan_entries.load(Ordering::Relaxed),
                                bytes: v.scan_bytes.load(Ordering::Relaxed),
                            },
                        },
                        0,
                        0,
                        0,
                        String::new(),
                        String::new(),
                        0,
                        0,
                        0,
                    ),
                };
            volumes.push(VolumeStatus {
                id: v.id.0,
                key: v.key.clone(),
                root: view::path_string(&v.root),
                label,
                fs,
                state,
                entries,
                logical,
                allocated,
                total_bytes,
                free_bytes,
                scanner: rt.scanner.clone(),
                feed: rt.feed.clone(),
                last_scan_at: scanned_at,
                last_change_at: v.last_change.load(Ordering::Relaxed),
                skipped: v.skipped.load(Ordering::Relaxed),
            });
        }
        StatusResponse {
            version: env!("CARGO_PKG_VERSION").to_string(),
            proto: PROTO_VERSION,
            pid: std::process::id(),
            uptime_secs: self.sh.started.elapsed().as_secs(),
            elevated: self.sh.elevated,
            volumes,
            jobs: lock(&self.sh.jobs).clone(),
            memory_bytes: crate::procmem::resident_bytes().unwrap_or(0),
            write_attribution: self.sh.attribution_note.clone(),
        }
    }

    fn search(&self, ctx: &RequestContext, req: SearchRequest) -> Result<SearchResponse, ErrorBody> {
        let query: Query = parse(&req.query).map_err(|e| ErrorBody {
            code: ErrorCode::ParseError,
            message: e.message,
            pos: Some(e.pos),
        })?;
        let snap = self.snapshot(req.volumes.as_deref())?;
        let mut options = SearchOptions::new(now_micros());
        options.limit = req.limit.min(1_000_000);
        options.offset = req.offset;
        options.reverse = req.reverse;
        options.include_dirs = req.include_dirs;
        options.sort = match req.sort {
            SortDto::Relevance => SortKey::Relevance,
            SortDto::Name => SortKey::Name,
            SortDto::Path => SortKey::Path,
            SortDto::Size => SortKey::Size,
            SortDto::Allocated => SortKey::Allocated,
            SortDto::Modified => SortKey::Modified,
            SortDto::Created => SortKey::Created,
        };
        let indexes = snap.indexes();
        let res = search(&indexes, &query, &options, &ctx.cancel).map_err(core_error)?;
        let mut hits = Vec::with_capacity(res.hits.len());
        for h in &res.hits {
            if let Some(idx) = snap.index_of(h.volume.0) {
                if let Some(n) = view::node_dto(h.volume.0, idx, h.id, h.score) {
                    hits.push(n);
                }
            }
        }
        Ok(SearchResponse {
            hits,
            total_matches: res.total_matches,
            elapsed_us: res.elapsed.as_micros() as u64,
        })
    }

    fn scopes<'a>(&self, snap: &'a Snapshot<'_>, path: Option<&str>) -> Result<Vec<Scope<'a>>, ErrorBody> {
        match path {
            None => Ok(snap
                .guards
                .iter()
                .filter_map(|(v, g)| {
                    g.as_ref().map(|idx| Scope { volume: v.id.0, index: idx, id: idx.root() })
                })
                .collect()),
            Some(p) => {
                let (volume, idx, id) = snap.resolve(p)?;
                Ok(vec![Scope { volume, index: idx, id }])
            }
        }
    }

    fn top(&self, req: TopRequest) -> Result<TopResponse, ErrorBody> {
        let start = Instant::now();
        let snap = self.snapshot(None)?;
        let scopes = self.scopes(&snap, req.path.as_deref())?;
        let items = view::top_items(&scopes, req.count.min(100_000), req.by, req.kind);
        let scope = match (&req.path, scopes.first()) {
            (Some(_), Some(s)) => view::node_dto(s.volume, s.index, s.id, 0),
            _ => None,
        };
        Ok(TopResponse { scope, items, elapsed_us: start.elapsed().as_micros() as u64 })
    }

    fn tree(&self, req: TreeRequest) -> Result<TreeResponse, ErrorBody> {
        let start = Instant::now();
        let snap = self.snapshot(None)?;
        let root = match &req.path {
            Some(p) => {
                let (volume, idx, id) = snap.resolve(p)?;
                view::build_tree(volume, idx, id, req.depth.min(64), req.max_children.min(10_000), req.by, req.min_bytes)
            }
            None => {
                // All volumes: a synthetic container is not representable; use the first when
                // there is one volume, else require a path.
                let scopes = self.scopes(&snap, None)?;
                match scopes.as_slice() {
                    [s] => view::build_tree(s.volume, s.index, s.id, req.depth.min(64), req.max_children.min(10_000), req.by, req.min_bytes),
                    _ => {
                        return Err(ErrorBody::new(
                            ErrorCode::BadRequest,
                            "several volumes are indexed: give a path for the tree",
                        ));
                    }
                }
            }
        };
        let root = root.ok_or_else(|| ErrorBody::new(ErrorCode::NotFound, "path is not in the index"))?;
        Ok(TreeResponse { root, elapsed_us: start.elapsed().as_micros() as u64 })
    }

    fn diff(&self, req: DiffRequest) -> Result<DiffResponse, ErrorBody> {
        let snap = self.snapshot(None)?;
        let now = now_micros();
        // With no snapshot old enough (or history off), a diff up to now is estimated from the
        // modification times in the live index; the response is marked `estimated`.
        let live_end = matches!(req.until, TimePoint::Now);
        let estimate = || dirscape_history::estimate::diff_from_mtimes(&snap.indexes(), &req, now);
        match self.sh.history.as_ref() {
            None if live_end => Ok(estimate()),
            None => Err(ErrorBody::new(ErrorCode::Unsupported, "history is disabled")),
            Some(h) => match h.diff(&snap.indexes(), &req, now) {
                Err(HistoryError::NoSnapshot(_)) if live_end => Ok(estimate()),
                r => r.map_err(history_error),
            },
        }
    }

    fn timeline(&self, req: TimelineRequest) -> Result<TimelineResponse, ErrorBody> {
        let h = self
            .sh
            .history
            .as_ref()
            .ok_or_else(|| ErrorBody::new(ErrorCode::Unsupported, "history is disabled"))?;
        let snap = self.snapshot(None)?;
        h.timeline(&snap.indexes(), &req, now_micros()).map_err(history_error)
    }

    fn dupes(
        &self,
        ctx: &RequestContext,
        req: DupesRequest,
        events: &mut dyn EventSink,
    ) -> Result<DupesResponse, ErrorBody> {
        if !self.sh.opts.allow_content_reads {
            return Err(ErrorBody::new(
                ErrorCode::Unsupported,
                "the service never reads file contents; duplicate hashing runs in your own process",
            ));
        }
        let snap = self.snapshot(None)?;
        let mut progress = |p: ProgressDto| {
            let _ = events.send(Event::Progress(p));
        };
        dirscape_tools::dupes::find_duplicates(&snap.indexes(), &req, &ctx.cancel, &mut progress).map_err(|e| match e {
            dirscape_tools::ToolsError::Cancelled => ErrorBody::new(ErrorCode::Cancelled, "cancelled"),
            other => ErrorBody::new(ErrorCode::Internal, other.to_string()),
        })
    }

    fn cleanup(&self, req: CleanupRequest) -> Result<CleanupResponse, ErrorBody> {
        let snap = self.snapshot(None)?;
        let mut findings = run_detectors(&snap.indexes(), &self.sh.detectors, &req);
        findings.sort_by(|a, b| b.allocated.cmp(&a.allocated).then_with(|| a.path.cmp(&b.path)));
        let total_allocated = findings.iter().map(|f| f.allocated).sum();
        Ok(CleanupResponse { findings, total_allocated })
    }

    fn live(&self, ctx: &RequestContext, filter: LiveFilter, events: &mut dyn EventSink) -> Result<Response, ErrorBody> {
        let sub = self.sh.live.subscribe(filter, 50);
        let mut last_beat = Instant::now();
        while !ctx.cancel.is_cancelled() && !self.sh.cancel.is_cancelled() {
            match sub.recv(Duration::from_millis(250)) {
                Ok(Some(ev)) => {
                    if events.send(Event::Write(ev)).is_err() {
                        break;
                    }
                }
                Ok(None) => {}
                Err(()) => break,
            }
            if last_beat.elapsed() >= Duration::from_secs(1) {
                last_beat = Instant::now();
                // Heartbeat: lets a client without new writes notice Ctrl-C / duration limits.
                let beat = Event::Progress(ProgressDto {
                    stage: "heartbeat".into(),
                    done: 0,
                    total: None,
                    message: String::new(),
                });
                if events.send(beat).is_err() {
                    break;
                }
            }
        }
        Ok(Response::Ok)
    }

    fn rescan(&self, req: RescanRequest) -> Result<u64, ErrorBody> {
        let mut subtree: Option<PathBuf> = None;
        let targets: Vec<&Arc<Volume>> = if let Some(id) = req.volume {
            let v = self
                .sh
                .volumes
                .iter()
                .find(|v| v.id.0 == id)
                .ok_or_else(|| ErrorBody::new(ErrorCode::NotFound, format!("no volume with id {id}")))?;
            vec![v]
        } else if let Some(p) = &req.path {
            let path = Path::new(p);
            if !path.is_absolute() || path.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
                return Err(ErrorBody::new(ErrorCode::BadRequest, format!("path must be absolute and clean: {p}")));
            }
            let v = self
                .sh
                .volumes
                .iter()
                .filter_map(|v| {
                    view::root_match_len(&v.root, path, !cfg!(any(windows, target_os = "macos"))).map(|n| (n, v))
                })
                .max_by_key(|(n, _)| *n)
                .map(|(_, v)| v)
                .ok_or_else(|| ErrorBody::new(ErrorCode::Unavailable, format!("{p} is not under an indexed root")))?;
            // Only the named folder is rescanned; a request for the volume root is the full
            // rescan (the volume applies that rule).
            subtree = Some(path.to_path_buf());
            vec![v]
        } else {
            self.sh.volumes.iter().collect()
        };
        let label = match &subtree {
            Some(p) => format!("queued: {}", p.display()),
            None => "queued".to_string(),
        };
        let job = self.sh.new_job("rescan", "all", &label);
        let mut owners = Vec::new();
        for v in &targets {
            owners.push(match &subtree {
                Some(p) => v.request_subtree_rescan(&self.sh, p, job),
                None => v.request_rescan(job),
            });
        }
        if owners.iter().all(|o| *o != job) {
            // Every target already had a rescan pending; ours is redundant.
            self.sh.finish_job(job);
        }
        let first = owners.first().copied().unwrap_or(job);
        Ok(first)
    }
}

/// Read guards over the searchable volumes for the length of one request.
struct Snapshot<'a> {
    guards: Vec<(&'a Volume, RwLockReadGuard<'a, Option<Index>>)>,
}

impl<'a> Snapshot<'a> {
    fn indexes(&self) -> Vec<&Index> {
        self.guards.iter().filter_map(|(_, g)| g.as_ref()).collect()
    }

    fn index_of(&self, volume: u32) -> Option<&Index> {
        self.guards.iter().find(|(v, _)| v.id.0 == volume).and_then(|(_, g)| g.as_ref())
    }

    /// Volume id, index and entry for an absolute path, choosing the deepest matching root.
    fn resolve(&self, path: &str) -> Result<(u32, &Index, EntryId), ErrorBody> {
        let p = Path::new(path);
        if !p.is_absolute() {
            return Err(ErrorBody::new(ErrorCode::BadRequest, format!("path must be absolute: {path}")));
        }
        let mut best: Option<(usize, u32, &Index)> = None;
        for (v, g) in &self.guards {
            let Some(idx) = g.as_ref() else { continue };
            if let Some(n) = view::root_match_len(&v.root, p, idx.info().case_sensitive) {
                if best.is_none_or(|(bn, _, _)| n > bn) {
                    best = Some((n, v.id.0, idx));
                }
            }
        }
        let (_, vol, idx) = best.ok_or_else(|| {
            ErrorBody::new(ErrorCode::Unavailable, format!("{path} is not under an indexed volume"))
        })?;
        let id = idx
            .lookup(p)
            .ok_or_else(|| ErrorBody::new(ErrorCode::NotFound, format!("{path} is not in the index")))?;
        Ok((vol, idx, id))
    }
}

fn core_error(e: CoreError) -> ErrorBody {
    match e {
        CoreError::Cancelled => ErrorBody::new(ErrorCode::Cancelled, "cancelled"),
        other => ErrorBody::new(ErrorCode::Internal, other.to_string()),
    }
}

fn history_error(e: HistoryError) -> ErrorBody {
    match e {
        HistoryError::NoSnapshot(what) => ErrorBody::new(
            ErrorCode::NotFound,
            format!("history does not reach back that far ({what}); snapshots start after the first day of indexing"),
        ),
        other => ErrorBody::new(ErrorCode::Internal, other.to_string()),
    }
}

impl Handler for Engine {
    fn handle(
        &self,
        ctx: &RequestContext,
        request: Request,
        events: &mut dyn EventSink,
    ) -> Result<Response, ErrorBody> {
        if ctx.cancel.is_cancelled() {
            return Err(ErrorBody::new(ErrorCode::Cancelled, "cancelled"));
        }
        match request {
            Request::Hello { .. } => {
                let (server, server_version) = self.server_info();
                Ok(Response::Hello { server, server_version, proto: PROTO_VERSION, pid: std::process::id() })
            }
            Request::Status => Ok(Response::Status(self.status())),
            Request::Search(r) => self.search(ctx, r).map(Response::Search),
            Request::Top(r) => self.top(r).map(Response::Top),
            Request::Tree(r) => self.tree(r).map(Response::Tree),
            Request::Diff(r) => self.diff(r).map(Response::Diff),
            Request::Timeline(r) => self.timeline(r).map(Response::Timeline),
            Request::Dupes(r) => self.dupes(ctx, r, events).map(Response::Dupes),
            Request::Cleanup(r) => self.cleanup(r).map(Response::Cleanup),
            Request::LiveFeedSubscribe { filter } => self.live(ctx, filter, events),
            Request::Rescan(r) => self.rescan(r).map(|job| Response::RescanStarted { job }),
            Request::Cancel { .. } => Ok(Response::Ok),
            Request::Shutdown => {
                if let Some(allowed) = &self.sh.opts.allowed_user {
                    if !ctx.peer.user.is_empty() && &ctx.peer.user != allowed {
                        return Err(ErrorBody::new(ErrorCode::Denied, "only the service's user may stop it"));
                    }
                }
                log_info!("shutdown requested by pid {:?}", ctx.peer.pid);
                self.sh.cancel.cancel();
                Ok(Response::Ok)
            }
        }
    }

    fn server_info(&self) -> (String, String) {
        (self.sh.opts.server_name.clone(), env!("CARGO_PKG_VERSION").to_string())
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Small stable tag of a root path (FNV-1a over its lowercase text) for fallback index names.
fn root_tag(root: &Path) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for b in root.to_string_lossy().to_lowercase().bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

/// The outermost folder at or above `path` that already has a saved in-process (fallback)
/// index, so a command about a subfolder refreshes that index instead of starting another.
pub fn saved_fallback_root(dirs: &DataDirs, path: &Path) -> Option<PathBuf> {
    let index_dir = dirs.index_dir(IndexRole::Fallback);
    path.ancestors()
        .filter(|dir| {
            let key = format!("{}-{:08x}", dirscape_scan::probe(dir).volume_key, root_tag(dir));
            dirscape_core::IndexStore::index_path(&index_dir, &key).is_file()
        })
        .last()
        .map(Path::to_path_buf)
}
