//! Unprivileged change feed: recursive inotify watches.
//!
//! * `open_feed` watches the root at once; `attach(&index)` adds a watch for every indexed
//!   directory and re-lists any directory whose mtime moved since the scan read it (changes
//!   made between the scan and the watch), emitting the difference.
//! * New directories get a watch BEFORE they are listed, so nothing created inside them is
//!   missed. Directory renames re-key the watch paths of the whole subtree.
//! * `IN_Q_OVERFLOW` (and a user-space backlog over its cap) -> `RescanNeeded(None, Overflow)`.
//! * Watch limit (`ENOSPC`, `fs.inotify.max_user_watches`): directories that cannot be watched
//!   are polled instead (mtime, at most every second, 4096 per pass, round robin). A polled
//!   directory whose mtime moved yields `RescanNeeded(Some(dir), WatchLost)`. Polled
//!   directories are promoted to real watches when watches are freed.
//! * Not resumable: cursor is empty and `open_feed` always reports `FeedStart::Fresh`.
//! * Live write feed: file-level only (`pid`/`process` are `None`, `bytes` is 0).

use crate::fsinfo::{join_raw, name_info};
use crate::kbuf::*;
use crate::newtree::{NEW_TREE_BUDGET, racy_from, same_entry, walk_new_tree};
use crate::queue::EventQueue;
use crate::reader::FdReader;
use crate::scanner::list_dir;
use crate::sys::{LiveStat, cstring, statx_path};
use crate::translate::{PathEvent, Translator};
use dirscape_core::util::now_micros;
use dirscape_core::{
    CancelToken, ChangeCursor, ChangeFeed, Entry, EntryFlags, EntryId, Error, FeedBatch, FeedKind,
    FsChange, Index, Locator, RescanReason, Result, WriteEvent,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const WATCH_MASK: u32 = IN_CREATE
    | IN_DELETE
    | IN_MOVED_FROM
    | IN_MOVED_TO
    | IN_MODIFY
    | IN_CLOSE_WRITE
    | IN_ATTRIB
    | IN_DELETE_SELF
    | IN_MOVE_SELF
    | IN_ONLYDIR
    | IN_EXCL_UNLINK;

/// Raw events buffered in user space before the feed reports an overflow.
const QUEUE_CAP: usize = 1_000_000;
const POLL_EVERY: Duration = Duration::from_secs(1);
const POLL_PER_PASS: usize = 4096;

struct Polled {
    path: PathBuf,
    mtime: i64,
}

enum Watch {
    Added,
    Limit,
    Failed,
}

/// inotify feed (see module docs).
pub struct InotifyFeed {
    root: PathBuf,
    root_dev: u64,
    queue: Arc<EventQueue<InotifyEvent>>,
    _reader: FdReader,
    w: Watches,
    poll_pos: usize,
    last_poll: Instant,
    translator: Translator,
    pending: Vec<FsChange>,
}

/// The watch table (separate from the feed so a walk callback can borrow it alone).
struct Watches {
    fd: Arc<OwnedFd>,
    wd_path: HashMap<i32, PathBuf>,
    path_wd: BTreeMap<PathBuf, i32>,
    polled: Vec<Polled>,
    limited: bool,
    freed: usize,
}

fn same_event(a: &InotifyEvent, b: &InotifyEvent) -> bool {
    a.mask & IN_MODIFY != 0 && a.wd == b.wd && a.mask == b.mask && a.name == b.name
}

impl InotifyFeed {
    /// Start an inotify instance watching `root` (more watches are added by `attach`).
    pub fn open(root: &Path) -> Result<InotifyFeed> {
        let info = statx_path(root, true)?;
        if !info.is_dir {
            return Err(Error::other(format!("not a directory: {}", root.display())));
        }
        // SAFETY: plain syscall without pointers.
        let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: `raw` is a fresh descriptor we own exclusively.
        let fd = Arc::new(unsafe { OwnedFd::from_raw_fd(raw) });
        let queue = Arc::new(EventQueue::new(QUEUE_CAP));
        let reader = FdReader::spawn(
            "dirscape-inotify",
            fd.clone(),
            queue.clone(),
            64 * 1024,
            decode_inotify,
            same_event,
        )?;
        let mut feed = InotifyFeed {
            root: root.to_path_buf(),
            root_dev: info.dev,
            queue,
            _reader: reader,
            w: Watches {
                fd,
                wd_path: HashMap::new(),
                path_wd: BTreeMap::new(),
                polled: Vec::new(),
                limited: false,
                freed: 0,
            },
            poll_pos: 0,
            last_poll: Instant::now(),
            translator: Translator::new(root.to_path_buf()),
            pending: Vec::new(),
        };
        // The root may itself be a symlink to a directory: follow it (no IN_DONT_FOLLOW).
        match feed.w.add_watch(root, WATCH_MASK) {
            Ok(_) => Ok(feed),
            Err(e) => Err(Error::other(format!(
                "inotify_add_watch {}: {}",
                root.display(),
                std::io::Error::from_raw_os_error(e)
            ))),
        }
    }

    /// Number of directories with a live inotify watch.
    pub fn watched_dirs(&self) -> usize {
        self.w.wd_path.len()
    }

    /// Number of directories that hit the watch limit and are polled instead.
    pub fn polled_dirs(&self) -> usize {
        self.w.polled.len()
    }
}

impl Watches {
    fn add_watch(&mut self, path: &Path, mask: u32) -> std::result::Result<i32, i32> {
        let c = cstring(path).map_err(|_| libc::EINVAL)?;
        // SAFETY: valid fd and NUL-terminated path.
        let wd = unsafe { libc::inotify_add_watch(self.fd.as_raw_fd(), c.as_ptr(), mask) };
        if wd < 0 {
            return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO));
        }
        if let Some(old) = self.wd_path.insert(wd, path.to_path_buf())
            && old != path
            && self.path_wd.get(&old) == Some(&wd)
        {
            self.path_wd.remove(&old);
        }
        self.path_wd.insert(path.to_path_buf(), wd);
        Ok(wd)
    }

    fn watch_dir(&mut self, path: &Path, mtime: i64) -> Watch {
        if !self.limited {
            match self.add_watch(path, WATCH_MASK | IN_DONT_FOLLOW) {
                Ok(_) => return Watch::Added,
                Err(libc::ENOSPC) => {
                    self.limited = true;
                    self.freed = 0;
                }
                Err(_) => return Watch::Failed,
            }
        }
        self.polled.push(Polled { path: path.to_path_buf(), mtime });
        Watch::Limit
    }

    /// Paths (and their wds) at or below `top`.
    fn watched_under(&self, top: &Path) -> Vec<(PathBuf, i32)> {
        self.path_wd
            .range(top.to_path_buf()..)
            .take_while(|(p, _)| p.starts_with(top))
            .map(|(p, w)| (p.clone(), *w))
            .collect()
    }

    fn rekey(&mut self, old: &Path, new: &Path) {
        for (p, wd) in self.watched_under(old) {
            let Ok(rest) = p.strip_prefix(old) else { continue };
            let np = if rest.as_os_str().is_empty() { new.to_path_buf() } else { new.join(rest) };
            self.path_wd.remove(&p);
            self.path_wd.insert(np.clone(), wd);
            self.wd_path.insert(wd, np);
        }
        for pd in &mut self.polled {
            if let Ok(rest) = pd.path.strip_prefix(old) {
                pd.path =
                    if rest.as_os_str().is_empty() { new.to_path_buf() } else { new.join(rest) };
            }
        }
    }

    fn unwatch_under(&mut self, top: &Path) {
        for (p, wd) in self.watched_under(top) {
            // SAFETY: valid fd; removing a stale wd just fails with EINVAL.
            unsafe { libc::inotify_rm_watch(self.fd.as_raw_fd(), wd) };
            self.path_wd.remove(&p);
            self.wd_path.remove(&wd);
        }
        self.polled.retain(|pd| !pd.path.starts_with(top));
    }
}

impl InotifyFeed {
    /// Watch and list a directory that is new to the index. Each directory's watch is added
    /// before it is listed, so later creations inside it arrive as events.
    fn adopt_new_dir(&mut self, dir: &Path, entry: &Entry, out: &mut Vec<FsChange>) {
        self.w.watch_dir(dir, entry.modified);
        let mut budget = NEW_TREE_BUDGET;
        let w = &mut self.w;
        walk_new_tree(dir, self.root_dev, &mut budget, out, &mut |p, e| {
            w.watch_dir(p, e.modified);
        });
    }

    /// Compare a directory on disk with the index and emit the difference.
    fn relist_against(&mut self, index: &Index, id: EntryId, dir: &Path, out: &mut Vec<FsChange>) {
        let Ok(children) = list_dir(dir) else { return };
        let mut seen: HashSet<EntryId> = HashSet::new();
        let racy = racy_from(index);
        for (raw, mut entry, is_dir, dev) in children {
            let (name, _) = name_info(&raw);
            let real_dir = is_dir && !entry.flags.contains(EntryFlags::SYMLINK);
            if real_dir && dev != self.root_dev {
                entry.flags.insert(EntryFlags::MOUNT_POINT);
            }
            let existing = index.lookup_child(id, &name);
            let was_dir = existing.and_then(|c| index.entry(c)).is_some_and(|e| e.is_dir());
            if let Some(c) = existing {
                seen.insert(c);
                if index.entry(c).is_some_and(|old| same_entry(&old, &entry, racy)) {
                    continue;
                }
            }
            out.push(FsChange::Created { parent: Locator::Path(dir.to_path_buf()), name, entry });
            if real_dir && dev == self.root_dev && !was_dir {
                self.adopt_new_dir(&join_raw(dir, &raw), &entry, out);
            }
        }
        for c in index.children(id) {
            if !seen.contains(&c)
                && let Some(n) = index.name(c)
            {
                out.push(FsChange::Deleted { target: Locator::Path(dir.join(n)) });
            }
        }
    }

    fn process(&mut self, ev: InotifyEvent, out: &mut Vec<FsChange>, writes: &mut Vec<WriteEvent>) {
        if ev.mask & IN_Q_OVERFLOW != 0 {
            self.translator.push(PathEvent::Overflow, &LiveStat, out);
            return;
        }
        if ev.mask & IN_IGNORED != 0 {
            if let Some(p) = self.w.wd_path.remove(&ev.wd)
                && self.w.path_wd.get(&p) == Some(&ev.wd)
            {
                self.w.path_wd.remove(&p);
            }
            self.w.freed += 1;
            return;
        }
        let Some(dir) = self.w.wd_path.get(&ev.wd).cloned() else { return };
        if ev.mask & IN_UNMOUNT != 0 {
            let lost = if dir == self.root { None } else { Some(dir) };
            self.translator.push(PathEvent::Lost { dir: lost }, &LiveStat, out);
            return;
        }
        if ev.name.is_empty() {
            if ev.mask & (IN_DELETE_SELF | IN_MOVE_SELF) != 0 && dir == self.root {
                self.translator.push(PathEvent::Lost { dir: None }, &LiveStat, out);
            }
            return;
        }
        let name = ev.name;
        let pe = if ev.mask & IN_CREATE != 0 {
            PathEvent::Create { dir, name }
        } else if ev.mask & IN_DELETE != 0 {
            PathEvent::Delete { dir, name }
        } else if ev.mask & IN_MOVED_FROM != 0 {
            PathEvent::MovedFrom { dir, name, cookie: ev.cookie }
        } else if ev.mask & IN_MOVED_TO != 0 {
            PathEvent::MovedTo { dir, name, cookie: ev.cookie }
        } else if ev.mask & (IN_MODIFY | IN_CLOSE_WRITE) != 0 {
            PathEvent::Modify { dir, name }
        } else if ev.mask & IN_ATTRIB != 0 {
            PathEvent::Attrib { dir, name }
        } else {
            return;
        };
        let start = out.len();
        self.translator.push(pe, &LiveStat, out);
        self.after_translate(start, out, writes);
    }

    /// Keep the watch table in step with what was just emitted.
    fn after_translate(
        &mut self,
        start: usize,
        out: &mut Vec<FsChange>,
        writes: &mut Vec<WriteEvent>,
    ) {
        let end = out.len();
        for i in start..end {
            match out[i].clone() {
                FsChange::Created { parent: Locator::Path(dir), name, entry }
                    if entry.is_dir() && !entry.flags.contains(EntryFlags::SYMLINK) =>
                {
                    if entry.file_id.hi != self.root_dev {
                        if let FsChange::Created { entry, .. } = &mut out[i] {
                            entry.flags.insert(EntryFlags::MOUNT_POINT);
                        }
                        continue;
                    }
                    self.adopt_new_dir(&dir.join(&name), &entry, out);
                }
                FsChange::Renamed {
                    target: Locator::Path(old),
                    new_parent: Locator::Path(np),
                    new_name,
                } => {
                    self.w.rekey(&old, &np.join(&new_name));
                }
                FsChange::Deleted { target: Locator::Path(p) } => self.w.unwatch_under(&p),
                FsChange::Resized { target: Locator::Path(p), .. } => writes.push(WriteEvent {
                    at: now_micros(),
                    path: p,
                    bytes: 0,
                    pid: None,
                    process: None,
                }),
                _ => {}
            }
        }
    }

    fn poll_unwatched(&mut self, out: &mut Vec<FsChange>) {
        if self.w.polled.is_empty() || self.last_poll.elapsed() < POLL_EVERY {
            return;
        }
        self.last_poll = Instant::now();
        let n = self.w.polled.len().min(POLL_PER_PASS);
        let mut promote: Vec<usize> = Vec::new();
        for _ in 0..n {
            if self.w.polled.is_empty() {
                break;
            }
            if self.poll_pos >= self.w.polled.len() {
                self.poll_pos = 0;
            }
            let i = self.poll_pos;
            match statx_path(&self.w.polled[i].path, false) {
                Ok(info) if info.is_dir => {
                    if info.entry.modified != self.w.polled[i].mtime {
                        self.w.polled[i].mtime = info.entry.modified;
                        out.push(FsChange::RescanNeeded {
                            scope: Some(Locator::Path(self.w.polled[i].path.clone())),
                            reason: RescanReason::WatchLost,
                        });
                    }
                    if promote.len() < self.w.freed {
                        promote.push(i);
                    }
                    self.poll_pos += 1;
                }
                _ => {
                    // Gone: its parent reports (or polls) the removal.
                    self.w.polled.swap_remove(i);
                }
            }
        }
        // Watches were freed since the limit was hit: try to move polled dirs back to inotify.
        let mut done: Vec<usize> = Vec::new();
        for i in promote {
            let Some(p) = self.w.polled.get(i).map(|p| p.path.clone()) else { continue };
            match self.w.add_watch(&p, WATCH_MASK | IN_DONT_FOLLOW) {
                Ok(_) => done.push(i),
                Err(_) => break,
            }
        }
        self.w.freed = self.w.freed.saturating_sub(done.len());
        done.sort_unstable();
        for i in done.into_iter().rev() {
            self.w.polled.swap_remove(i);
        }
        if self.w.polled.is_empty() {
            self.w.limited = false;
        }
    }
}

impl ChangeFeed for InotifyFeed {
    fn kind(&self) -> FeedKind {
        FeedKind::Inotify
    }

    fn current_cursor(&self) -> ChangeCursor {
        ChangeCursor::NONE
    }

    fn attach(&mut self, index: &Index) -> Result<()> {
        self.w.polled.clear();
        self.w.limited = false;
        let mut pending = Vec::new();
        let mut vanished: Vec<PathBuf> = Vec::new();
        let skip = EntryFlags::SYMLINK
            | EntryFlags::MOUNT_POINT
            | EntryFlags::REPARSE_POINT
            | EntryFlags::UNREADABLE;
        let racy = racy_from(index);
        let ids: Vec<EntryId> = index.iter_ids().collect();
        for id in ids {
            let Some(e) = index.entry(id) else { continue };
            if !e.is_dir() || e.flags.intersects(skip) {
                continue;
            }
            let Some(path) = index.path(id) else { continue };
            if vanished.iter().any(|v| path.starts_with(v)) {
                continue;
            }
            let info = match statx_path(&path, id == EntryId::ROOT) {
                Ok(i) if i.is_dir => i,
                _ => {
                    if id != EntryId::ROOT {
                        pending.push(FsChange::Deleted { target: Locator::Path(path.clone()) });
                    }
                    vanished.push(path);
                    continue;
                }
            };
            if id == EntryId::ROOT {
                let _ = self.w.add_watch(&path, WATCH_MASK);
            } else {
                self.w.watch_dir(&path, info.entry.modified);
            }
            // The index keeps whole seconds: compare at that precision, and re-list a directory
            // whose stored time is in or after the scan-start second (a change later in that
            // same second would not show).
            if dirscape_core::stored_time(info.entry.modified) != e.modified || e.modified >= racy {
                self.relist_against(index, id, &path, &mut pending);
            }
        }
        self.pending.extend(pending);
        Ok(())
    }

    fn next_batch(&mut self, timeout: Duration, cancel: &CancelToken) -> Result<FeedBatch> {
        let mut out = std::mem::take(&mut self.pending);
        let mut writes = Vec::new();
        let wait = if out.is_empty() { timeout } else { Duration::ZERO };
        let d = self.queue.wait_drain(wait, cancel);
        if let Some(e) = d.error {
            return Err(Error::other(format!("inotify feed failed: {e}")));
        }
        for ev in d.items {
            self.process(ev, &mut out, &mut writes);
        }
        // The second half of a rename, or the rename that moved a new file's directory, is
        // normally queued right behind: keep reading briefly while anything is unresolved.
        let mut rounds = 0;
        while self.translator.has_pending() && rounds < 10 {
            rounds += 1;
            let more = self.queue.drain_more(Duration::from_millis(20));
            if more.is_empty() {
                break;
            }
            for ev in more {
                self.process(ev, &mut out, &mut writes);
            }
        }
        let start = out.len();
        self.translator.flush(&LiveStat, &mut out);
        self.after_translate(start, &mut out, &mut writes);
        if d.overflowed {
            out.push(FsChange::RescanNeeded { scope: None, reason: RescanReason::Overflow });
        }
        self.poll_unwatched(&mut out);
        Ok(FeedBatch { changes: out, cursor: ChangeCursor::NONE, writes })
    }
}
