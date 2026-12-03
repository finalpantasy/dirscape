//! Parallel directory-walk engine shared by the Linux (`statx`) and macOS (`getattrlistbulk`)
//! scanners. The macOS crate includes this same file with `#[path]`.
//!
//! Workers in a dedicated rayon pool read one directory each (work stealing: a worker pushes
//! the subdirectories it finds onto its own deque, idle workers steal them) and send one
//! `Listing` per directory to the calling thread, which alone touches the `IndexBuilder`.
//! Every entry is copied into the builder exactly once.
//!
//! Termination: each listing says how many child tasks it spawned; a child is spawned only
//! AFTER its parent's listing was sent, so the receiver always knows a directory's EntryId
//! before that directory's own listing arrives, and `received == expected` means done.

use dirscape_core::{
    Entry, EntryId, Error, IndexBuilder, Result, ScanContext, ScanIssue, ScanPhase, ScanProgress,
    ScanReport, ScannerKind,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub(crate) const MAX_ISSUES: usize = 100;

/// A directory to read.
#[derive(Clone, Debug)]
pub(crate) struct DirTask {
    /// Absolute path (raw bytes preserved).
    pub path: PathBuf,
    /// Depth of this directory (root = 0).
    pub depth: u32,
    /// Device of this directory (mount-crossing checks for its children).
    pub dev: u64,
    /// Scanner-specific bits (for example "this is a crossed mount: check for pseudo fs").
    pub flags: u32,
}

/// Where a child directory leads, if the source thinks it should be descended into.
#[derive(Clone, Debug)]
pub(crate) struct SubDir {
    pub path: PathBuf,
    pub dev: u64,
    pub flags: u32,
}

pub(crate) struct ChildRec {
    pub name: String,
    pub entry: Entry,
    pub descend: Option<SubDir>,
}

#[derive(Default)]
pub(crate) struct DirOut {
    pub children: Vec<ChildRec>,
    pub skipped: u64,
    pub issues: Vec<ScanIssue>,
}

impl DirOut {
    pub(crate) fn note(&mut self, path: &Path, msg: impl ToString) {
        self.skipped += 1;
        if self.issues.len() < MAX_ISSUES {
            self.issues.push(ScanIssue { path: path.to_path_buf(), message: msg.to_string() });
        }
    }
}

/// Reads one directory. Called concurrently from pool threads.
pub(crate) trait DirSource: Send + Sync + 'static {
    fn read(&self, task: &DirTask, out: &mut DirOut);
}

struct Listing {
    node: u64,
    children: Vec<(String, Entry, Option<u64>)>,
    spawned: u64,
    skipped: u64,
    issues: Vec<ScanIssue>,
    current: PathBuf,
}

struct Shared<S> {
    source: S,
    tx: mpsc::Sender<Listing>,
    abort: AtomicBool,
    cancel: dirscape_core::CancelToken,
    next_node: AtomicU64,
    exclude: Vec<PathBuf>,
    max_depth: Option<u32>,
}

impl<S> Shared<S> {
    fn stopped(&self) -> bool {
        self.abort.load(Ordering::Relaxed) || self.cancel.is_cancelled()
    }
}

fn process<S: DirSource>(shared: Arc<Shared<S>>, task: DirTask, node: u64) {
    let mut out = DirOut::default();
    if !shared.stopped() {
        shared.source.read(&task, &mut out);
    }
    let check_exclude = !shared.exclude.is_empty()
        && shared.exclude.iter().any(|x| x.starts_with(&task.path) || task.path.starts_with(x));
    let may_descend = shared.max_depth.is_none_or(|m| task.depth < m);
    let mut children = Vec::with_capacity(out.children.len());
    let mut subtasks: Vec<(DirTask, u64)> = Vec::new();
    for c in out.children {
        if check_exclude {
            let p = match &c.descend {
                Some(s) => s.path.clone(),
                None => task.path.join(&c.name),
            };
            if shared.exclude.iter().any(|x| p.starts_with(x)) {
                continue;
            }
        }
        let mut child_node = None;
        if let Some(sub) = c.descend
            && may_descend
            && !shared.stopped()
        {
            let n = shared.next_node.fetch_add(1, Ordering::Relaxed);
            child_node = Some(n);
            subtasks.push((
                DirTask { path: sub.path, depth: task.depth + 1, dev: sub.dev, flags: sub.flags },
                n,
            ));
        }
        children.push((c.name, c.entry, child_node));
    }
    let listing = Listing {
        node,
        children,
        spawned: subtasks.len() as u64,
        skipped: out.skipped,
        issues: out.issues,
        current: task.path,
    };
    if shared.tx.send(listing).is_err() {
        // Receiver gone (scan cancelled): do not start more work.
        shared.abort.store(true, Ordering::Relaxed);
        return;
    }
    // Spawn children only after the parent listing is queued (see module docs). Children
    // spawned here are still read even if a cancel arrives now: they see `stopped()` and send
    // an empty listing, which keeps the count consistent.
    for (t, n) in subtasks {
        let sh = shared.clone();
        rayon::spawn(move || process(sh, t, n));
    }
}

/// Walk `root` with `source`, filling `builder` (whose root entry the caller already set).
#[allow(clippy::too_many_arguments)]
pub(crate) fn run<S: DirSource>(
    source: S,
    root: &Path,
    root_dev: u64,
    root_flags: u32,
    builder: &mut IndexBuilder,
    ctx: &ScanContext,
    kind: ScannerKind,
    started: Instant,
) -> Result<ScanReport> {
    ctx.cancel.check()?;
    let threads = ctx
        .options
        .threads
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()).min(8))
        .max(1);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|i| format!("dirscape-scan-{i}"))
        .build()
        .map_err(|e| Error::other(format!("scan thread pool: {e}")))?;
    let (tx, rx) = mpsc::channel::<Listing>();
    let shared = Arc::new(Shared {
        source,
        tx,
        abort: AtomicBool::new(false),
        cancel: ctx.cancel.clone(),
        next_node: AtomicU64::new(1),
        exclude: ctx.options.exclude.clone(),
        max_depth: ctx.options.max_depth,
    });
    // Make sure stray tasks stop if we return early.
    struct AbortOnDrop<S>(Arc<Shared<S>>);
    impl<S> Drop for AbortOnDrop<S> {
        fn drop(&mut self) {
            self.0.abort.store(true, Ordering::Relaxed);
        }
    }
    let guard = AbortOnDrop(shared.clone());
    {
        let sh = shared.clone();
        let root_task =
            DirTask { path: root.to_path_buf(), depth: 0, dev: root_dev, flags: root_flags };
        pool.spawn(move || process(sh, root_task, 0));
    }
    // The workers hold the only remaining senders once `shared` and `guard` are the sole Arcs
    // here; keep ours alive (needed for `abort`), the channel stays open while tasks run.

    let mut known: HashMap<u64, EntryId> = HashMap::new();
    known.insert(0, EntryId::ROOT);
    let mut pending: HashMap<u64, Listing> = HashMap::new();
    let mut expected: u64 = 1;
    let mut received: u64 = 0;
    let mut count: u64 = 1;
    let mut bytes: u64 = 0;
    let mut skipped: u64 = 0;
    let mut issues: Vec<ScanIssue> = Vec::new();
    let mut last_report = Instant::now();
    let mut current: Option<PathBuf> = None;

    while received < expected {
        if ctx.cancel.is_cancelled() {
            drop(guard);
            return Err(Error::Cancelled);
        }
        let listing = match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(l) => l,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                ctx.progress.report(&ScanProgress {
                    phase: ScanPhase::Enumerating,
                    entries: count,
                    bytes,
                    errors: skipped,
                    current: current.clone(),
                });
                last_report = Instant::now();
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(Error::other("scan workers stopped unexpectedly"));
            }
        };
        received += 1;
        expected += listing.spawned;
        let mut stack: Vec<(EntryId, Listing)> = Vec::new();
        match known.remove(&listing.node) {
            Some(id) => stack.push((id, listing)),
            None => {
                pending.insert(listing.node, listing);
            }
        }
        while let Some((parent, l)) = stack.pop() {
            skipped += l.skipped;
            for i in l.issues {
                if issues.len() < MAX_ISSUES {
                    issues.push(i);
                }
            }
            for (name, entry, child) in l.children {
                bytes += entry.logical;
                let id = builder.add(parent, &name, entry);
                count += 1;
                if let Some(n) = child {
                    match pending.remove(&n) {
                        Some(cl) => stack.push((id, cl)),
                        None => {
                            known.insert(n, id);
                        }
                    }
                }
            }
            current = Some(l.current);
        }
        if last_report.elapsed() >= Duration::from_millis(100) {
            last_report = Instant::now();
            ctx.progress.report(&ScanProgress {
                phase: ScanPhase::Enumerating,
                entries: count,
                bytes,
                errors: skipped,
                current: current.clone(),
            });
        }
    }
    drop(guard);
    if ctx.cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    ctx.progress.report(&ScanProgress {
        phase: ScanPhase::Finishing,
        entries: count,
        bytes,
        errors: skipped,
        current: None,
    });
    Ok(ScanReport {
        scanner: kind,
        entries: count,
        elapsed: started.elapsed(),
        skipped,
        issues,
        start_cursor: None,
    })
}
