//! Privileged change feed: one fanotify filesystem mark with `FAN_REPORT_DFID_NAME`.
//!
//! Needs `CAP_SYS_ADMIN` (filesystem mark) and `CAP_DAC_READ_SEARCH` (`open_by_handle_at`).
//! Every event names the parent directory by file handle plus the entry name; handles are
//! resolved to paths with `open_by_handle_at` + `/proc/self/fd` (cached), and a batch is walked
//! backwards to undo directory renames that happened after an event (see
//! `translate::undo_later_renames`). `FAN_RENAME` (Linux 5.17+) gives whole renames; older
//! kernels fall back to `FAN_MOVED_FROM`/`FAN_MOVED_TO`, which cannot be paired (a moved
//! directory then becomes Deleted + Created with its subtree re-listed). Events outside the
//! indexed root are dropped. Gives the writing PID for the live write feed.
//! Not resumable (cursor empty, `FeedStart::Fresh`).

use crate::fsinfo::{CAP_DAC_READ_SEARCH, CAP_SYS_ADMIN, cap_eff_has, join_raw, map_to_root};
use crate::kbuf::*;
use crate::newtree::{NEW_TREE_BUDGET, walk_new_tree};
use crate::queue::EventQueue;
use crate::reader::FdReader;
use crate::sys::{LiveStat, cstring, statx_path};
use crate::translate::{PathEvent, RenameFix, StatSource, Translator, undo_later_renames};
use dirscape_core::util::now_micros;
use dirscape_core::{
    CancelToken, ChangeCursor, ChangeFeed, EntryFlags, Error, FeedBatch, FeedKind, FsChange,
    Locator, RescanReason, Result, WriteEvent,
};
use std::collections::HashMap;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const QUEUE_CAP: usize = 1_000_000;
const CACHE_CAP: usize = 65_536;
const MAX_HANDLE_SZ: usize = 128;

// fanotify_init / fanotify_mark flags (linux/fanotify.h).
const FAN_CLOEXEC: u32 = 0x1;
const FAN_NONBLOCK: u32 = 0x2;
const FAN_CLASS_NOTIF: u32 = 0x0;
const FAN_REPORT_DIR_FID: u32 = 0x400;
const FAN_REPORT_NAME: u32 = 0x800;
const FAN_MARK_ADD: u32 = 0x1;
const FAN_MARK_FILESYSTEM: u32 = 0x100;

/// Whether this process may use fanotify filesystem marks and resolve file handles.
pub fn privileged() -> bool {
    std::fs::read_to_string("/proc/self/status")
        .map(|s| cap_eff_has(&s, CAP_SYS_ADMIN) && cap_eff_has(&s, CAP_DAC_READ_SEARCH))
        .unwrap_or(false)
}

/// fanotify feed (see module docs).
pub struct FanotifyFeed {
    root: PathBuf,
    real_root: PathBuf,
    root_dev: u64,
    mount_fd: OwnedFd,
    root_handle: Option<(i32, Vec<u8>)>,
    queue: Arc<EventQueue<FanEvent>>,
    _reader: FdReader,
    translator: Translator,
    cache: HashMap<(i32, Vec<u8>), Option<PathBuf>>,
    comm: HashMap<i32, Option<String>>,
    has_rename: bool,
}

fn same_event(a: &FanEvent, b: &FanEvent) -> bool {
    a.mask & FAN_MODIFY != 0 && a.mask == b.mask && a.pid == b.pid && a.records == b.records
}

/// `name_to_handle_at(AT_FDCWD, path)` -> (handle_type, bytes).
fn handle_of(path: &Path) -> Option<(i32, Vec<u8>)> {
    let c = cstring(path).ok()?;
    let mut buf = vec![0u8; 8 + MAX_HANDLE_SZ];
    buf[..4].copy_from_slice(&(MAX_HANDLE_SZ as u32).to_ne_bytes());
    let mut mount_id: libc::c_int = 0;
    // SAFETY: `buf` is a `struct file_handle` header followed by MAX_HANDLE_SZ bytes, as
    // declared in `handle_bytes`; `c` is NUL-terminated; `mount_id` is writable.
    let r = unsafe {
        libc::name_to_handle_at(
            libc::AT_FDCWD,
            c.as_ptr(),
            buf.as_mut_ptr().cast::<libc::file_handle>(),
            &mut mount_id,
            0,
        )
    };
    if r != 0 {
        return None;
    }
    let n = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    let ty = i32::from_ne_bytes([buf[4], buf[5], buf[6], buf[7]]);
    Some((ty, buf.get(8..8 + n)?.to_vec()))
}

impl FanotifyFeed {
    /// Mark the whole filesystem that holds `root`. Fails (and the caller falls back to
    /// inotify) without the capabilities, on kernels without `FAN_REPORT_DFID_NAME` (< 5.9), or
    /// on filesystems that cannot encode file handles.
    pub fn open(root: &Path) -> Result<FanotifyFeed> {
        if !privileged() {
            return Err(Error::Unsupported(
                "fanotify needs CAP_SYS_ADMIN and CAP_DAC_READ_SEARCH".into(),
            ));
        }
        let info = statx_path(root, true)?;
        if !info.is_dir {
            return Err(Error::other(format!("not a directory: {}", root.display())));
        }
        let init =
            FAN_CLASS_NOTIF | FAN_CLOEXEC | FAN_NONBLOCK | FAN_REPORT_DIR_FID | FAN_REPORT_NAME;
        let ev_flags = (libc::O_RDONLY | libc::O_CLOEXEC | libc::O_LARGEFILE) as u32;
        // SAFETY: plain syscall without pointers.
        let raw = unsafe { libc::fanotify_init(init, ev_flags) };
        if raw < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: fresh descriptor owned exclusively here.
        let fd = Arc::new(unsafe { OwnedFd::from_raw_fd(raw) });
        let c = cstring(root)?;
        let base = FAN_CREATE
            | FAN_DELETE
            | FAN_MODIFY
            | FAN_CLOSE_WRITE
            | FAN_ATTRIB
            | FAN_DELETE_SELF
            | FAN_MOVE_SELF
            | FAN_ONDIR;
        let mark = |mask: u64| -> std::io::Result<()> {
            // SAFETY: valid fanotify fd, NUL-terminated path.
            let r = unsafe {
                libc::fanotify_mark(
                    fd.as_raw_fd(),
                    FAN_MARK_ADD | FAN_MARK_FILESYSTEM,
                    mask,
                    libc::AT_FDCWD,
                    c.as_ptr(),
                )
            };
            if r == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
        };
        let has_rename = match mark(base | FAN_RENAME) {
            Ok(()) => true,
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => {
                mark(base | FAN_MOVED_FROM | FAN_MOVED_TO)?;
                false
            }
            Err(e) => return Err(e.into()),
        };
        // SAFETY: NUL-terminated path; the result is checked.
        let mfd =
            unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
        if mfd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: fresh descriptor owned exclusively here.
        let mount_fd = unsafe { OwnedFd::from_raw_fd(mfd) };
        let queue = Arc::new(EventQueue::new(QUEUE_CAP));
        let reader = FdReader::spawn(
            "dirscape-fanotify",
            fd.clone(),
            queue.clone(),
            256 * 1024,
            decode_fanotify,
            same_event,
        )?;
        let real_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        Ok(FanotifyFeed {
            root: root.to_path_buf(),
            real_root,
            root_dev: info.dev,
            mount_fd,
            root_handle: handle_of(root),
            queue,
            _reader: reader,
            translator: Translator::new(root.to_path_buf()),
            cache: HashMap::new(),
            comm: HashMap::new(),
            has_rename,
        })
    }

    /// Whether the kernel supports `FAN_RENAME` (whole renames) for this mark.
    pub fn reports_renames(&self) -> bool {
        self.has_rename
    }

    /// Directory handle -> path in the index's spelling (`None`: gone or outside the root).
    fn resolve(&mut self, h: &FileHandle) -> Option<PathBuf> {
        let key = (h.handle_type, h.bytes.clone());
        if let Some(p) = self.cache.get(&key) {
            return p.clone();
        }
        let mut buf = Vec::with_capacity(8 + h.bytes.len());
        buf.extend_from_slice(&(h.bytes.len() as u32).to_ne_bytes());
        buf.extend_from_slice(&h.handle_type.to_ne_bytes());
        buf.extend_from_slice(&h.bytes);
        // SAFETY: `buf` is a complete `struct file_handle` (header + handle_bytes bytes);
        // mount_fd is an open descriptor on the marked filesystem.
        let fd = unsafe {
            libc::open_by_handle_at(
                self.mount_fd.as_raw_fd(),
                buf.as_mut_ptr().cast::<libc::file_handle>(),
                libc::O_PATH | libc::O_CLOEXEC,
            )
        };
        let path = if fd < 0 {
            None
        } else {
            // SAFETY: fresh descriptor owned exclusively here (closed on drop).
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd()))
                .ok()
                .filter(|p| !p.as_os_str().as_bytes().ends_with(b" (deleted)"))
                .and_then(|p| map_to_root(&p, &self.real_root, &self.root))
        };
        if self.cache.len() >= CACHE_CAP {
            self.cache.clear();
        }
        self.cache.insert(key, path.clone());
        path
    }

    /// New directories in `out[start..]`: list their contents (moved in from outside the
    /// root, or created with children before we looked). Other devices become mount leaves.
    fn list_new_dirs(&self, start: usize, out: &mut Vec<FsChange>) {
        let end = out.len();
        for i in start..end {
            let top = match &mut out[i] {
                FsChange::Created { parent: Locator::Path(p), name, entry }
                    if entry.is_dir() && !entry.flags.contains(EntryFlags::SYMLINK) =>
                {
                    if entry.file_id.hi != self.root_dev {
                        entry.flags.insert(EntryFlags::MOUNT_POINT);
                        continue;
                    }
                    p.join(&*name)
                }
                _ => continue,
            };
            let mut budget = NEW_TREE_BUDGET;
            let mut extra = Vec::new();
            walk_new_tree(&top, self.root_dev, &mut budget, &mut extra, &mut |_, _| {});
            out.extend(extra);
        }
    }

    fn process_name(&mut self, pid: i32) -> Option<String> {
        if pid <= 0 {
            return None;
        }
        if self.comm.len() > 4096 {
            self.comm.clear();
        }
        self.comm
            .entry(pid)
            .or_insert_with(|| {
                std::fs::read_to_string(format!("/proc/{pid}/comm"))
                    .ok()
                    .map(|s| s.trim_end().to_string())
            })
            .clone()
    }
}

/// One event after handle resolution, before translation.
enum Resolved {
    Overflow,
    Lost,
    /// Entry names; the directories (old, new for a rename) are in the parallel fix-up list.
    Ev {
        mask: u64,
        pid: i32,
        names: Vec<Vec<u8>>,
        /// Full path of the (first) name at its CURRENT location.
        now: PathBuf,
    },
}

impl ChangeFeed for FanotifyFeed {
    fn kind(&self) -> FeedKind {
        FeedKind::Fanotify
    }

    fn current_cursor(&self) -> ChangeCursor {
        ChangeCursor::NONE
    }

    fn next_batch(&mut self, timeout: Duration, cancel: &CancelToken) -> Result<FeedBatch> {
        let d = self.queue.wait_drain(timeout, cancel);
        if let Some(e) = d.error {
            return Err(Error::other(format!("fanotify feed failed: {e}")));
        }
        // 1. Resolve handles in kernel order.
        let mut resolved: Vec<Resolved> = Vec::with_capacity(d.items.len());
        let mut fix: Vec<RenameFix> = Vec::with_capacity(d.items.len());
        let mut todo: std::collections::VecDeque<FanEvent> = d.items.into();
        let mut rounds = 0;
        loop {
            while let Some(ev) = todo.pop_front() {
                if ev.mask & FAN_Q_OVERFLOW != 0 {
                    resolved.push(Resolved::Overflow);
                    fix.push((Vec::new(), None));
                    continue;
                }
                let is_dir = ev.mask & FAN_ONDIR != 0;
                if ev.mask & (FAN_DELETE_SELF | FAN_MOVE_SELF) != 0 {
                    let rec = ev
                        .record(FAN_EVENT_INFO_TYPE_DFID_NAME)
                        .or_else(|| ev.record(FAN_EVENT_INFO_TYPE_DFID));
                    let is_root = rec.is_some_and(|r| {
                        self.root_handle.as_ref().is_some_and(|(t, b)| {
                            *t == r.handle.handle_type && *b == r.handle.bytes
                        })
                    });
                    if is_root {
                        resolved.push(Resolved::Lost);
                        fix.push((Vec::new(), None));
                    }
                    if is_dir {
                        self.cache.clear();
                    }
                    continue;
                }
                let (recs, rename) = if ev.mask & FAN_RENAME != 0 {
                    match (
                        ev.record(FAN_EVENT_INFO_TYPE_OLD_DFID_NAME),
                        ev.record(FAN_EVENT_INFO_TYPE_NEW_DFID_NAME),
                    ) {
                        (Some(o), Some(n)) => (vec![o.clone(), n.clone()], true),
                        _ => continue,
                    }
                } else {
                    match ev.record(FAN_EVENT_INFO_TYPE_DFID_NAME) {
                        Some(r) => (vec![r.clone()], false),
                        None => continue,
                    }
                };
                let mut dirs = Vec::new();
                let mut names = Vec::new();
                let mut ok = true;
                for r in &recs {
                    match self.resolve(&r.handle) {
                        Some(p) => dirs.push(p),
                        None if rename => dirs.push(PathBuf::from("/\0outside")),
                        None => {
                            ok = false;
                            break;
                        }
                    }
                    names.push(r.name.clone());
                }
                if !ok {
                    continue;
                }
                if is_dir && ev.mask & (FAN_RENAME | FAN_MOVED_FROM | FAN_DELETE) != 0 {
                    self.cache.clear();
                }
                let full: Vec<PathBuf> =
                    dirs.iter().zip(&names).map(|(d, n)| join_raw(d, n)).collect();
                let dir_rename = (rename && is_dir).then(|| (full[0].clone(), full[1].clone()));
                fix.push((dirs, dir_rename));
                let now = full.first().cloned().unwrap_or_default();
                resolved.push(Resolved::Ev { mask: ev.mask, pid: ev.pid, names, now });
            }
            // Handles resolve to CURRENT paths: a rename that already moved a directory has
            // already queued its event, so read it into this batch (step 2 needs it to put the
            // earlier events back at their old paths).
            rounds += 1;
            if resolved.is_empty() || rounds > 10 {
                break;
            }
            let more = self.queue.drain_more(Duration::from_millis(15));
            if more.is_empty() {
                break;
            }
            todo.extend(more);
        }
        // 2. Undo directory renames that happened after each event.
        undo_later_renames(&mut fix);
        // 3. Translate in order.
        let mut out = Vec::new();
        let mut writes = Vec::new();
        for (r, (fixed, _)) in resolved.into_iter().zip(fix) {
            let start = out.len();
            match r {
                Resolved::Overflow => {
                    self.translator.push(PathEvent::Overflow, &LiveStat, &mut out)
                }
                Resolved::Lost => {
                    self.translator.push(PathEvent::Lost { dir: None }, &LiveStat, &mut out)
                }
                Resolved::Ev { mask, pid, mut names, now } => {
                    let dirs = fixed;
                    if mask & FAN_RENAME != 0 {
                        let (Some(nn), Some(on)) = (names.pop(), names.pop()) else { continue };
                        self.translator.push(
                            PathEvent::Rename {
                                old_dir: dirs[0].clone(),
                                old_name: on,
                                new_dir: dirs[1].clone(),
                                new_name: nn,
                            },
                            &LiveStat,
                            &mut out,
                        );
                    } else {
                        let dir = dirs[0].clone();
                        let Some(name) = names.pop() else { continue };
                        if name.is_empty() || name == b"." {
                            continue;
                        }
                        if mask & (FAN_CREATE | FAN_DELETE | FAN_MOVED_FROM | FAN_MOVED_TO) != 0 {
                            // A plain create or delete says what happened. Merged events
                            // (create + delete of one name) are decided by the state of the
                            // path NOW, at its current location (`now`: the directory as
                            // resolved before undoing later renames).
                            let created = mask & (FAN_CREATE | FAN_MOVED_TO) != 0;
                            let deleted = mask & (FAN_DELETE | FAN_MOVED_FROM) != 0;
                            let exists = if created && deleted {
                                LiveStat.stat(&now).is_some()
                            } else {
                                created
                            };
                            let pe = if exists {
                                PathEvent::Create { dir: dir.clone(), name: name.clone() }
                            } else {
                                PathEvent::Delete { dir: dir.clone(), name: name.clone() }
                            };
                            self.translator.push(pe, &LiveStat, &mut out);
                        }
                        if mask & (FAN_MODIFY | FAN_CLOSE_WRITE) != 0 {
                            self.translator.push(
                                PathEvent::Modify { dir: dir.clone(), name: name.clone() },
                                &LiveStat,
                                &mut out,
                            );
                            if mask & FAN_MODIFY != 0 && dir.starts_with(&self.root) {
                                writes.push(WriteEvent {
                                    at: now_micros(),
                                    path: join_raw(&dir, &name),
                                    bytes: 0,
                                    pid: u32::try_from(pid).ok(),
                                    process: self.process_name(pid),
                                });
                            }
                        }
                        if mask & FAN_ATTRIB != 0 {
                            self.translator.push(
                                PathEvent::Attrib { dir, name },
                                &LiveStat,
                                &mut out,
                            );
                        }
                    }
                }
            }
            self.list_new_dirs(start, &mut out);
        }
        let start = out.len();
        self.translator.flush(&LiveStat, &mut out);
        self.list_new_dirs(start, &mut out);
        if d.overflowed {
            out.push(FsChange::RescanNeeded { scope: None, reason: RescanReason::Overflow });
        }
        Ok(FeedBatch { changes: out, cursor: ChangeCursor::NONE, writes })
    }
}
