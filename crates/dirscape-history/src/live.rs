//! The live write feed: in-memory fan-out of write events with per-file and per-process rate
//! aggregation.
//!
//! Sources (see `source`) call [`LiveWriteFeed::publish`] with raw events. The feed
//! * coalesces repeated writes to one file by one process inside a batch,
//! * keeps a sliding window (default 5 s) of bytes per file and per process, giving bytes/sec,
//! * keeps a ring of recent events to prime new subscribers and answer `snapshot`,
//! * fans every event out to subscribers whose [`LiveFilter`] matches. Subscriber queues are
//!   bounded; a subscriber that stops reading loses events instead of stalling the feed.
//!
//! Time comes from the events themselves (`WriteEvent::at`), so aggregation is deterministic.

use crate::util::path_under;
use crate::{ChangeKind, ChangeRecord};
use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use dirscape_core::{Micros, WriteEvent};
use dirscape_proto::{LiveFilter, WriteEventDto, WriteKind};
use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

const BUCKET_US: i64 = 100_000;

#[derive(Clone, Debug)]
pub struct LiveConfig {
    /// Recent events kept for priming subscribers and `snapshot`.
    pub ring_capacity: usize,
    /// Window over which bytes/sec is measured.
    pub window: Duration,
    /// Upper bound on distinct files tracked for rates; stale ones are dropped first.
    pub max_tracked_paths: usize,
    /// Per-subscriber queue length.
    pub subscriber_queue: usize,
}

impl Default for LiveConfig {
    fn default() -> Self {
        LiveConfig {
            ring_capacity: 1024,
            window: Duration::from_secs(5),
            max_tracked_paths: 50_000,
            subscriber_queue: 4096,
        }
    }
}

/// Current write rate of one file.
#[derive(Clone, Debug, PartialEq)]
pub struct FileRate {
    pub path: String,
    pub bytes_per_sec: f64,
    /// Bytes seen for this file since it was first tracked.
    pub total_bytes: u64,
    pub last_at: Micros,
    pub pid: Option<u32>,
    pub process: Option<String>,
}

/// Current write rate of one process.
#[derive(Clone, Debug, PartialEq)]
pub struct ProcessRate {
    pub pid: u32,
    pub process: Option<String>,
    pub bytes_per_sec: f64,
    pub total_bytes: u64,
    pub last_at: Micros,
}

#[derive(Default)]
struct RateWindow {
    /// `(bucket start, bytes)`, ascending.
    buckets: VecDeque<(i64, u64)>,
}

impl RateWindow {
    fn add(&mut self, at: Micros, bytes: u64, window_us: i64) {
        let b = at - at.rem_euclid(BUCKET_US);
        match self.buckets.iter().rposition(|(t, _)| *t <= b) {
            Some(i) if self.buckets[i].0 == b => self.buckets[i].1 += bytes,
            Some(i) => self.buckets.insert(i + 1, (b, bytes)),
            None => self.buckets.push_front((b, bytes)),
        }
        let newest = self.buckets.back().map_or(b, |x| x.0);
        while self.buckets.front().is_some_and(|f| f.0 < newest - window_us) {
            self.buckets.pop_front();
        }
    }

    /// Bytes per second as of `now`: bytes inside the window divided by the observed span
    /// (at least 1 s, at most the window), so one burst reads as its size per second rather than
    /// an unbounded spike.
    fn rate(&self, now: Micros, window_us: i64) -> f64 {
        let from = now - window_us;
        let mut sum = 0u64;
        let mut first: Option<i64> = None;
        for &(t, n) in &self.buckets {
            if t >= from && t <= now {
                sum += n;
                first.get_or_insert(t);
            }
        }
        let Some(first) = first else { return 0.0 };
        let span = ((now - first) as f64 / 1e6).clamp(1.0, window_us as f64 / 1e6);
        sum as f64 / span
    }
}

struct PathStat {
    win: RateWindow,
    total: u64,
    last_at: Micros,
    pid: Option<u32>,
    process: Option<String>,
}

struct ProcStat {
    win: RateWindow,
    total: u64,
    last_at: Micros,
    process: Option<String>,
}

struct Sub {
    filter: LiveFilter,
    tx: Sender<WriteEventDto>,
}

struct Inner {
    cfg: LiveConfig,
    ring: VecDeque<WriteEventDto>,
    subs: Vec<Sub>,
    paths: HashMap<String, PathStat>,
    procs: HashMap<u32, ProcStat>,
    names: HashMap<u32, String>,
    latest: Micros,
    publishes: u64,
}

impl Inner {
    fn window_us(&self) -> i64 {
        i64::try_from(self.cfg.window.as_micros()).unwrap_or(i64::MAX / 4)
    }

    fn push(
        &mut self,
        kind: WriteKind,
        path: String,
        at: Micros,
        bytes: u64,
        pid: Option<u32>,
        mut process: Option<String>,
    ) {
        let w = self.window_us();
        self.latest = self.latest.max(at);
        if let Some(pid) = pid {
            match &process {
                Some(n) => {
                    self.names.insert(pid, n.clone());
                }
                None => process = self.names.get(&pid).cloned(),
            }
        }
        let mut rate = 0.0;
        if bytes > 0 || kind == WriteKind::Written {
            let st = self.paths.entry(path.clone()).or_insert_with(|| PathStat {
                win: RateWindow::default(),
                total: 0,
                last_at: at,
                pid,
                process: process.clone(),
            });
            st.win.add(at, bytes, w);
            st.total += bytes;
            st.last_at = st.last_at.max(at);
            if pid.is_some() {
                st.pid = pid;
                st.process = process.clone();
            }
            rate = st.win.rate(at, w);
            if let Some(pid) = pid {
                let ps = self.procs.entry(pid).or_insert_with(|| ProcStat {
                    win: RateWindow::default(),
                    total: 0,
                    last_at: at,
                    process: process.clone(),
                });
                ps.win.add(at, bytes, w);
                ps.total += bytes;
                ps.last_at = ps.last_at.max(at);
                if process.is_some() {
                    ps.process = process.clone();
                }
            }
        }
        let dto = WriteEventDto { at, kind, path, bytes, bytes_per_sec: rate, pid, process };
        if self.cfg.ring_capacity > 0 {
            if self.ring.len() >= self.cfg.ring_capacity {
                self.ring.pop_front();
            }
            self.ring.push_back(dto.clone());
        }
        self.subs.retain(|s| {
            if !matches(&s.filter, &dto) {
                return true;
            }
            !matches!(s.tx.try_send(dto.clone()), Err(TrySendError::Disconnected(_)))
        });
    }

    fn gc(&mut self) {
        let w = self.window_us();
        let cutoff = self.latest - 2 * w;
        self.paths.retain(|_, s| s.last_at >= cutoff);
        self.procs.retain(|_, s| s.last_at >= cutoff);
        if self.paths.len() > self.cfg.max_tracked_paths {
            let mut by_age: Vec<(Micros, String)> =
                self.paths.iter().map(|(k, s)| (s.last_at, k.clone())).collect();
            by_age.sort();
            let drop_n = self.paths.len() - self.cfg.max_tracked_paths * 9 / 10;
            for (_, k) in by_age.into_iter().take(drop_n) {
                self.paths.remove(&k);
            }
        }
        if self.names.len() > 10_000 {
            self.names.clear();
        }
    }
}

fn matches(f: &LiveFilter, e: &WriteEventDto) -> bool {
    if let Some(prefix) = f.path_prefix.as_deref().filter(|p| !p.is_empty()) {
        if !path_under(Path::new(&e.path), Path::new(prefix)) {
            return false;
        }
    }
    f.min_bytes_per_sec == 0 || e.bytes_per_sec >= f.min_bytes_per_sec as f64
}

/// Fan-out of write events to subscribers (`LiveFeedSubscribe` connections, the UI's live
/// panel). Cheap when nobody listens. Aggregates repeated writes to one path into rate figures.
/// Cloning gives another handle to the same feed; subscriptions end when every handle is gone.
#[derive(Clone)]
pub struct LiveWriteFeed {
    inner: Arc<Mutex<Inner>>,
}

/// A live subscription.
pub struct Subscription {
    rx: Receiver<WriteEventDto>,
}

impl LiveWriteFeed {
    /// `ring_capacity` recent events are kept so a new subscriber can be primed.
    pub fn new(ring_capacity: usize) -> Self {
        Self::with_config(LiveConfig { ring_capacity, ..LiveConfig::default() })
    }

    pub fn with_config(cfg: LiveConfig) -> Self {
        LiveWriteFeed {
            inner: Arc::new(Mutex::new(Inner {
                cfg,
                ring: VecDeque::new(),
                subs: Vec::new(),
                paths: HashMap::new(),
                procs: HashMap::new(),
                names: HashMap::new(),
                latest: 0,
                publishes: 0,
            })),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Publish raw events from a change feed (`FeedBatch::writes`) or from a process-attribution
    /// source. Writes by one process to one file inside the batch are merged into one event
    /// (bytes summed, newest time). Every event is a `Written` event.
    pub fn publish(&self, events: &[WriteEvent]) {
        if events.is_empty() {
            return;
        }
        struct Item {
            path: String,
            at: Micros,
            bytes: u64,
            pid: Option<u32>,
            process: Option<String>,
        }
        let mut items: Vec<Item> = Vec::new();
        let mut index: HashMap<(String, Option<u32>), usize> = HashMap::new();
        for e in events {
            let path = e.path.to_string_lossy().into_owned();
            match index.get(&(path.clone(), e.pid)) {
                Some(&i) => {
                    let it = &mut items[i];
                    it.bytes = it.bytes.saturating_add(e.bytes);
                    it.at = it.at.max(e.at);
                    if e.process.is_some() {
                        it.process = e.process.clone();
                    }
                }
                None => {
                    index.insert((path.clone(), e.pid), items.len());
                    items.push(Item {
                        path,
                        at: e.at,
                        bytes: e.bytes,
                        pid: e.pid,
                        process: e.process.clone(),
                    });
                }
            }
        }
        let mut g = self.lock();
        for it in items {
            g.push(WriteKind::Written, it.path, it.at, it.bytes, it.pid, it.process);
        }
        g.publishes += 1;
        if g.publishes % 256 == 0 || g.paths.len() > g.cfg.max_tracked_paths {
            g.gc();
        }
    }

    /// File-level events from applied change-log records, for platforms or modes that cannot
    /// attribute writes to a process (no pid, no process name). Attribute changes are skipped;
    /// a resize reports the bytes the file grew by when the previous size is known.
    pub fn publish_records(&self, records: &[ChangeRecord]) {
        if records.is_empty() {
            return;
        }
        let mut g = self.lock();
        for r in records {
            let (kind, bytes) = match r.kind {
                ChangeKind::Created => (WriteKind::Created, if r.is_dir { 0 } else { r.logical }),
                ChangeKind::Deleted => (WriteKind::Deleted, 0),
                ChangeKind::Renamed => (WriteKind::Renamed, 0),
                ChangeKind::Resized if !r.is_dir => (
                    WriteKind::Written,
                    r.prev_logical.map_or(0, |p| r.logical.saturating_sub(p)),
                ),
                ChangeKind::Resized | ChangeKind::Attrs => continue,
            };
            g.push(kind, r.path.clone(), r.at, bytes, None, None);
        }
        g.publishes += 1;
        if g.publishes % 256 == 0 {
            g.gc();
        }
    }

    /// New subscription; `prime` = replay up to this many recent matching events first.
    pub fn subscribe(&self, filter: LiveFilter, prime: usize) -> Subscription {
        let mut g = self.lock();
        let (tx, rx) = bounded(g.cfg.subscriber_queue.max(prime).max(1));
        let backlog: Vec<&WriteEventDto> = g.ring.iter().filter(|e| matches(&filter, e)).collect();
        let skip = backlog.len().saturating_sub(prime);
        for e in backlog.into_iter().skip(skip) {
            let _ = tx.try_send(e.clone());
        }
        g.subs.push(Sub { filter, tx });
        Subscription { rx }
    }

    /// Most recent matching events, newest first (for `ds watch --once` and MCP snapshots).
    pub fn snapshot(&self, filter: &LiveFilter, limit: usize) -> Vec<WriteEventDto> {
        let g = self.lock();
        g.ring.iter().rev().filter(|e| matches(filter, e)).take(limit).cloned().collect()
    }

    /// Busiest files right now (as of `now`), highest bytes/sec first.
    pub fn top_files(&self, now: Micros, limit: usize) -> Vec<FileRate> {
        let g = self.lock();
        let w = g.window_us();
        let mut v: Vec<FileRate> = g
            .paths
            .iter()
            .filter_map(|(p, s)| {
                let r = s.win.rate(now, w);
                (r > 0.0).then(|| FileRate {
                    path: p.clone(),
                    bytes_per_sec: r,
                    total_bytes: s.total,
                    last_at: s.last_at,
                    pid: s.pid,
                    process: s.process.clone(),
                })
            })
            .collect();
        v.sort_by(|a, b| b.bytes_per_sec.total_cmp(&a.bytes_per_sec).then_with(|| a.path.cmp(&b.path)));
        v.truncate(limit);
        v
    }

    /// Busiest processes right now (as of `now`); empty when the platform cannot attribute
    /// writes.
    pub fn top_processes(&self, now: Micros, limit: usize) -> Vec<ProcessRate> {
        let g = self.lock();
        let w = g.window_us();
        let mut v: Vec<ProcessRate> = g
            .procs
            .iter()
            .filter_map(|(pid, s)| {
                let r = s.win.rate(now, w);
                (r > 0.0).then(|| ProcessRate {
                    pid: *pid,
                    process: s.process.clone(),
                    bytes_per_sec: r,
                    total_bytes: s.total,
                    last_at: s.last_at,
                })
            })
            .collect();
        v.sort_by(|a, b| b.bytes_per_sec.total_cmp(&a.bytes_per_sec).then(a.pid.cmp(&b.pid)));
        v.truncate(limit);
        v
    }
}

impl Subscription {
    /// Wait for the next event; `None` on timeout. `Err(())` once the feed is dropped (events
    /// already queued are still delivered first).
    pub fn recv(&self, timeout: Duration) -> std::result::Result<Option<WriteEventDto>, ()> {
        match self.rx.recv_timeout(timeout) {
            Ok(e) => Ok(Some(e)),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => Ok(None),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => Err(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn ev(at_ms: i64, path: &str, bytes: u64, pid: Option<u32>, name: Option<&str>) -> WriteEvent {
        WriteEvent {
            at: at_ms * 1000,
            path: PathBuf::from(path),
            bytes,
            pid,
            process: name.map(String::from),
        }
    }

    #[test]
    fn rate_over_window_and_burst_floor() {
        let feed = LiveWriteFeed::new(16);
        // 1 MB in one burst: read as 1 MB/s (span floor of 1 s), not a spike.
        feed.publish(&[ev(10_000, "/a", 1_000_000, Some(1), Some("x"))]);
        let s = feed.snapshot(&LiveFilter::default(), 10);
        assert_eq!(s.len(), 1);
        assert!((s[0].bytes_per_sec - 1_000_000.0).abs() < 1.0);
        // A steady 100 KB every second for 5 s: ~100 KB/s.
        let feed = LiveWriteFeed::new(16);
        for i in 0..6 {
            feed.publish(&[ev(1_000 * i, "/b", 100_000, Some(2), None)]);
        }
        let top = feed.top_files(5_000 * 1000, 5);
        assert_eq!(top.len(), 1);
        let r = top[0].bytes_per_sec;
        assert!((95_000.0..=125_000.0).contains(&r), "rate {r}");
        assert_eq!(top[0].total_bytes, 600_000);
        // Long after, the window is empty.
        assert!(feed.top_files(60_000 * 1000, 5).is_empty());
    }

    #[test]
    fn per_process_aggregation_and_names() {
        let feed = LiveWriteFeed::new(16);
        feed.publish(&[
            ev(0, "/a", 500, Some(7), Some("zip.exe")),
            ev(10, "/b", 1500, Some(7), None), // name remembered from the first event
            ev(20, "/c", 100, Some(8), Some("ls")),
        ]);
        let procs = feed.top_processes(100 * 1000, 10);
        assert_eq!(procs.len(), 2);
        assert_eq!(procs[0].pid, 7);
        assert_eq!(procs[0].process.as_deref(), Some("zip.exe"));
        assert_eq!(procs[0].total_bytes, 2000);
        let snap = feed.snapshot(&LiveFilter::default(), 10);
        assert_eq!(snap[1].process.as_deref(), Some("zip.exe"));
        assert_eq!(feed.top_files(100 * 1000, 1)[0].path, "/b");
    }

    #[test]
    fn batch_coalescing_merges_same_file_and_process() {
        let feed = LiveWriteFeed::new(16);
        feed.publish(&[
            ev(0, "/a", 100, Some(1), None),
            ev(5, "/a", 200, Some(1), None),
            ev(7, "/a", 50, Some(2), None), // different process: separate event
        ]);
        let s = feed.snapshot(&LiveFilter::default(), 10);
        assert_eq!(s.len(), 2);
        let one = s.iter().find(|e| e.pid == Some(1)).unwrap();
        assert_eq!(one.bytes, 300);
        assert_eq!(one.at, 5000);
    }

    #[test]
    fn subscribers_filter_prime_and_disconnect() {
        let feed = LiveWriteFeed::new(3);
        for i in 0..5 {
            feed.publish(&[ev(i, &format!("/d/f{i}"), 10, None, None)]);
        }
        // Ring keeps the last 3; prime 2 replays the newest two in order.
        let sub = feed.subscribe(LiveFilter::default(), 2);
        let got: Vec<_> = (0..2).map(|_| sub.recv(Duration::from_millis(50)).unwrap().unwrap().path).collect();
        assert_eq!(got, vec!["/d/f3", "/d/f4"]);
        assert_eq!(sub.recv(Duration::from_millis(10)), Ok(None));

        let only_x = feed.subscribe(
            LiveFilter { path_prefix: Some("/x".into()), min_bytes_per_sec: 0 },
            0,
        );
        feed.publish(&[ev(10, "/d/other", 10, None, None), ev(11, "/x/yes", 10, None, None)]);
        assert_eq!(only_x.recv(Duration::from_millis(50)).unwrap().unwrap().path, "/x/yes");
        assert_eq!(only_x.recv(Duration::from_millis(10)), Ok(None));

        let fast = feed.subscribe(LiveFilter { path_prefix: None, min_bytes_per_sec: 1000 }, 0);
        feed.publish(&[ev(20, "/slow", 10, None, None), ev(21, "/fast", 5000, None, None)]);
        assert_eq!(fast.recv(Duration::from_millis(50)).unwrap().unwrap().path, "/fast");

        drop(feed);
        assert_eq!(fast.recv(Duration::from_millis(10)), Err(()));
    }

    #[test]
    fn slow_subscriber_does_not_block() {
        let feed = LiveWriteFeed::with_config(LiveConfig { subscriber_queue: 2, ..LiveConfig::default() });
        let sub = feed.subscribe(LiveFilter::default(), 0);
        for i in 0..10 {
            feed.publish(&[ev(i, &format!("/f{i}"), 1, None, None)]);
        }
        assert!(sub.recv(Duration::from_millis(10)).unwrap().is_some());
        assert!(sub.recv(Duration::from_millis(10)).unwrap().is_some());
        assert_eq!(sub.recv(Duration::from_millis(10)), Ok(None));
    }

    #[test]
    fn records_become_file_level_events() {
        use crate::ChangeKind::*;
        let mk = |kind, path: &str, logical, prev: Option<u64>, is_dir| ChangeRecord {
            at: 1000,
            kind,
            path: path.into(),
            from_path: None,
            logical,
            allocated: logical,
            prev_logical: prev,
            prev_allocated: prev,
            is_dir,
        };
        let feed = LiveWriteFeed::new(16);
        feed.publish_records(&[
            mk(Created, "/n", 50, None, false),
            mk(Resized, "/g", 300, Some(100), false),
            mk(Resized, "/dir", 5, Some(1), true),
            mk(Attrs, "/g", 300, Some(300), false),
            mk(Deleted, "/n", 0, Some(50), false),
        ]);
        let s = feed.snapshot(&LiveFilter::default(), 10);
        assert_eq!(s.len(), 3);
        assert_eq!(s[0].kind, WriteKind::Deleted);
        assert_eq!((s[1].kind, s[1].bytes), (WriteKind::Written, 200));
        assert_eq!((s[2].kind, s[2].bytes), (WriteKind::Created, 50));
        assert!(s.iter().all(|e| e.pid.is_none() && e.process.is_none()));
    }

    #[test]
    fn gc_bounds_tracked_paths() {
        let feed = LiveWriteFeed::with_config(LiveConfig { max_tracked_paths: 100, ..LiveConfig::default() });
        for i in 0..500 {
            feed.publish(&[ev(i, &format!("/f{i}"), 10, None, None)]);
        }
        assert!(feed.lock().paths.len() <= 110);
    }
}
