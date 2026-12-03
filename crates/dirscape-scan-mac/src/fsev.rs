//! Pure FSEvents logic: flag constants, cursor encoding, resume decisions and the translation
//! of a batch of raw FSEvents into `FsChange`s.
//!
//! FSEvents (with `kFSEventStreamCreateFlagFileEvents`) reports one path per event with a set
//! of item flags that may be coalesced (`Created | Modified | Removed` on one path), so the
//! translation is state based: the current state of each path decides between an upsert
//! (`Created`, which `Index::apply` treats as create-or-update) and `Deleted`. Renames arrive as
//! two `ItemRenamed` events (old path, which no longer exists, and new path); they are paired
//! by inode (`fileID` from `kFSEventStreamCreateFlagUseExtendedData`), or by adjacency when no
//! inode is available, and become one `Renamed`. Events earlier in a batch than a directory
//! rename are stat'ed at the directory's new location but reported at the old one, so the
//! index sees them in order.

use crate::attrbuf::Converted;
use dirscape_core::util::now_micros;
use dirscape_core::{ChangeCursor, FsChange, Locator, RescanReason, WriteEvent};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

// --- FSEventStreamEventFlags (FSEvents.h) ---
pub(crate) const MUST_SCAN_SUB_DIRS: u32 = 0x0000_0001;
pub(crate) const USER_DROPPED: u32 = 0x0000_0002;
pub(crate) const KERNEL_DROPPED: u32 = 0x0000_0004;
pub(crate) const EVENT_IDS_WRAPPED: u32 = 0x0000_0008;
pub(crate) const HISTORY_DONE: u32 = 0x0000_0010;
pub(crate) const ROOT_CHANGED: u32 = 0x0000_0020;
pub(crate) const MOUNT: u32 = 0x0000_0040;
pub(crate) const UNMOUNT: u32 = 0x0000_0080;
pub(crate) const ITEM_CREATED: u32 = 0x0000_0100;
#[allow(dead_code)] // FSEvents ABI value, not used by the translation
pub(crate) const ITEM_REMOVED: u32 = 0x0000_0200;
#[allow(dead_code)] // FSEvents ABI value, not used by the translation
pub(crate) const ITEM_INODE_META_MOD: u32 = 0x0000_0400;
pub(crate) const ITEM_RENAMED: u32 = 0x0000_0800;
pub(crate) const ITEM_MODIFIED: u32 = 0x0000_1000;
#[allow(dead_code)] // FSEvents ABI value, not used by the translation
pub(crate) const ITEM_FINDER_INFO_MOD: u32 = 0x0000_2000;
#[allow(dead_code)] // FSEvents ABI value, not used by the translation
pub(crate) const ITEM_CHANGE_OWNER: u32 = 0x0000_4000;
#[allow(dead_code)] // FSEvents ABI value, not used by the translation
pub(crate) const ITEM_XATTR_MOD: u32 = 0x0000_8000;
pub(crate) const ITEM_IS_FILE: u32 = 0x0001_0000;
pub(crate) const ITEM_IS_DIR: u32 = 0x0002_0000;
pub(crate) const ITEM_IS_SYMLINK: u32 = 0x0004_0000;
#[allow(dead_code)] // FSEvents ABI value, not used by the translation
pub(crate) const OWN_EVENT: u32 = 0x0008_0000;
#[allow(dead_code)] // FSEvents ABI value, not used by the translation
pub(crate) const ITEM_IS_HARDLINK: u32 = 0x0010_0000;
#[allow(dead_code)] // FSEvents ABI value, not used by the translation
pub(crate) const ITEM_IS_LAST_HARDLINK: u32 = 0x0020_0000;
#[allow(dead_code)] // FSEvents ABI value, not used by the translation
pub(crate) const ITEM_CLONED: u32 = 0x0040_0000;

// --- FSEventStreamCreateFlags ---
pub(crate) const CREATE_USE_CF_TYPES: u32 = 0x01;
pub(crate) const CREATE_NO_DEFER: u32 = 0x02;
pub(crate) const CREATE_WATCH_ROOT: u32 = 0x04;
pub(crate) const CREATE_FILE_EVENTS: u32 = 0x10;
pub(crate) const CREATE_USE_EXTENDED_DATA: u32 = 0x40;

/// `kFSEventStreamEventIdSinceNow`.
pub(crate) const SINCE_NOW: u64 = u64::MAX;

const TYPE_BITS: u32 = ITEM_IS_FILE | ITEM_IS_DIR | ITEM_IS_SYMLINK;
const STRUCTURE: u32 = ITEM_CREATED | ITEM_RENAMED;

/// Most entries one new-directory listing emits before asking for a scoped rescan instead.
pub(crate) const NEW_TREE_BUDGET: usize = 200_000;

/// One event as the callback delivered it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RawEvent {
    pub path: PathBuf,
    pub flags: u32,
    pub id: u64,
    /// `fileID` from the extended data (macOS 10.13+).
    pub inode: Option<u64>,
}

/// Current state of paths (lstat semantics), real `getattrlist` in production.
pub(crate) trait MacFs {
    fn stat(&self, path: &Path) -> Option<Converted>;
    /// Children of a directory, `None` when it cannot be read.
    fn list(&self, path: &Path) -> Option<Vec<Converted>>;
}

/// Feed cursor: `[last event id, volume UUID hash]`.
pub(crate) fn encode_cursor(event_id: u64, uuid_hash: u64) -> ChangeCursor {
    ChangeCursor::from_u64s(&[event_id, uuid_hash])
}

pub(crate) fn decode_cursor(c: &ChangeCursor) -> Option<(u64, u64)> {
    match c.to_u64s()?.as_slice() {
        [id, uuid] => Some((*id, *uuid)),
        _ => None,
    }
}

/// 16 UUID bytes -> the hash stored in the cursor (0 is reserved for "no UUID").
pub(crate) fn uuid_hash(bytes: &[u8; 16]) -> u64 {
    if bytes.iter().all(|&b| b == 0) {
        return 0;
    }
    let mut a = [0u8; 8];
    let mut b = [0u8; 8];
    a.copy_from_slice(&bytes[..8]);
    b.copy_from_slice(&bytes[8..]);
    let h = u64::from_le_bytes(a) ^ u64::from_le_bytes(b).rotate_left(29);
    if h == 0 { 1 } else { h }
}

/// How to start the stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResumePlan {
    /// No cursor: start now.
    Fresh,
    /// Replay history after this event id.
    Resume(u64),
    /// The cursor cannot be used (other volume, event ids reset, no persistent history): start
    /// now and rescan.
    Reset,
}

/// Decide from the stored cursor, the volume's current UUID hash (0 = the volume keeps no
/// FSEvents history, e.g. network or read-only) and `FSEventsGetCurrentEventId()`.
pub(crate) fn plan_resume(
    resume: Option<&ChangeCursor>,
    uuid_now: u64,
    current_id: u64,
) -> ResumePlan {
    let Some(c) = resume else { return ResumePlan::Fresh };
    if c.is_none() {
        return ResumePlan::Fresh;
    }
    match decode_cursor(c) {
        Some((id, uuid))
            if uuid != 0 && uuid == uuid_now && id != 0 && id != SINCE_NOW && id <= current_id =>
        {
            ResumePlan::Resume(id)
        }
        _ => ResumePlan::Reset,
    }
}

/// `p` (as FSEvents reports it: the canonical path) in the index's spelling, `None` when it is
/// outside the root.
pub(crate) fn map_path(p: &Path, real_root: &Path, root: &Path) -> Option<PathBuf> {
    if let Ok(rest) = p.strip_prefix(real_root) {
        return Some(if rest.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(rest)
        });
    }
    if p.starts_with(root) {
        return Some(p.to_path_buf());
    }
    None
}

/// Result of translating one batch.
#[derive(Debug, Default)]
pub(crate) struct Translated {
    pub changes: Vec<FsChange>,
    pub writes: Vec<WriteEvent>,
    /// `HistoryDone` seen (replay of a resumed stream finished).
    pub history_done: bool,
    /// Highest event id in the batch (0 if none).
    pub max_id: u64,
}

pub(crate) struct FsevTranslator {
    /// Root in the index's spelling.
    pub root: PathBuf,
    /// Canonical root (what FSEvents reports).
    pub real_root: PathBuf,
    /// Device of the root: new directories on another device are mount-point leaves.
    pub root_dev: u64,
}

fn parent_and_name(p: &Path) -> Option<(PathBuf, String)> {
    let parent = p.parent()?.to_path_buf();
    let name = p.file_name()?.to_string_lossy().into_owned();
    Some((parent, name))
}

/// Rewrite `p` by a directory rename `old -> new` if `p` is at or below `old`.
fn rebase(p: &Path, old: &Path, new: &Path) -> Option<PathBuf> {
    let rest = p.strip_prefix(old).ok()?;
    Some(if rest.as_os_str().is_empty() { new.to_path_buf() } else { new.join(rest) })
}

impl FsevTranslator {
    fn scope(&self, p: Option<&PathBuf>) -> Option<Locator> {
        match p {
            Some(p) if *p != self.root => Some(Locator::Path(p.clone())),
            _ => None,
        }
    }

    /// Translate one batch (events in id order).
    pub(crate) fn translate(&self, events: &[RawEvent], fs: &dyn MacFs) -> Translated {
        let mut t = Translated::default();
        let mapped: Vec<Option<PathBuf>> =
            events.iter().map(|e| map_path(&e.path, &self.real_root, &self.root)).collect();
        for e in events {
            if e.id != crate::fsev::SINCE_NOW {
                t.max_id = t.max_id.max(e.id);
            }
        }

        // 1. Pair renames (both sides inside the root).
        let exists: Vec<Option<bool>> = events
            .iter()
            .zip(&mapped)
            .map(|(e, m)| match m {
                Some(p) if e.flags & ITEM_RENAMED != 0 => Some(fs.stat(p).is_some()),
                _ => None,
            })
            .collect();
        // partner[i] = j: i (gone) and j (appeared) are one rename, emitted at max(i, j).
        let mut partner: Vec<Option<usize>> = vec![None; events.len()];
        for g in 0..events.len() {
            if exists[g] != Some(false) || partner[g].is_some() {
                continue;
            }
            let ty = events[g].flags & TYPE_BITS;
            let found = match events[g].inode {
                Some(ino) => {
                    let candidates = (g + 1..events.len()).chain((0..g).rev());
                    let mut hit = None;
                    for j in candidates {
                        if exists[j] == Some(true)
                            && partner[j].is_none()
                            && events[j].inode == Some(ino)
                        {
                            hit = Some(j);
                            break;
                        }
                    }
                    hit
                }
                None => {
                    let j = g + 1;
                    (j < events.len()
                        && exists[j] == Some(true)
                        && partner[j].is_none()
                        && events[j].inode.is_none()
                        && events[j].flags & TYPE_BITS == ty)
                        .then_some(j)
                }
            };
            if let Some(j) = found {
                partner[g] = Some(j);
                partner[j] = Some(g);
            }
        }
        // Directory renames, for stat'ing earlier events at their current location.
        let mut dir_renames: Vec<(usize, PathBuf, PathBuf)> = Vec::new();
        for g in 0..events.len() {
            if let Some(j) = partner[g]
                && exists[g] == Some(false)
                && events[g].flags & ITEM_IS_DIR != 0
                && let (Some(old), Some(new)) = (&mapped[g], &mapped[j])
            {
                dir_renames.push((g.max(j), old.clone(), new.clone()));
            }
        }
        dir_renames.sort_by_key(|r| r.0);
        let now_path = |i: usize, p: &Path| -> PathBuf {
            let mut cur = p.to_path_buf();
            for (k, old, new) in &dir_renames {
                if *k > i
                    && let Some(r) = rebase(&cur, old, new)
                {
                    cur = r;
                }
            }
            cur
        };

        // 2. Translate in order.
        let mut upserted: HashSet<PathBuf> = HashSet::new();
        let mut deleted: HashSet<PathBuf> = HashSet::new();
        for (i, e) in events.iter().enumerate() {
            let f = e.flags;
            if f & HISTORY_DONE != 0 {
                t.history_done = true;
            }
            if f & EVENT_IDS_WRAPPED != 0 {
                t.changes.push(FsChange::RescanNeeded {
                    scope: None,
                    reason: RescanReason::JournalReset,
                });
                continue;
            }
            if f & ROOT_CHANGED != 0 {
                t.changes
                    .push(FsChange::RescanNeeded { scope: None, reason: RescanReason::WatchLost });
                continue;
            }
            if f & MUST_SCAN_SUB_DIRS != 0 {
                let reason = if f & (USER_DROPPED | KERNEL_DROPPED) != 0 {
                    RescanReason::Overflow
                } else {
                    RescanReason::Requested
                };
                let scope = if f & (USER_DROPPED | KERNEL_DROPPED) != 0 {
                    None
                } else {
                    self.scope(mapped[i].as_ref())
                };
                if mapped[i].is_some() || scope.is_none() {
                    t.changes.push(FsChange::RescanNeeded { scope, reason });
                }
                continue;
            }
            let Some(p) = mapped[i].clone() else { continue };
            if f & (MOUNT | UNMOUNT) != 0 {
                t.changes.push(FsChange::RescanNeeded {
                    scope: self.scope(Some(&p)),
                    reason: RescanReason::Requested,
                });
                continue;
            }
            if f & HISTORY_DONE != 0 && f & !HISTORY_DONE == 0 {
                continue;
            }
            // Second half of a rename pair: emit the rename.
            if let Some(j) = partner[i] {
                if j > i {
                    continue; // emitted when the later half arrives
                }
                let (old_i, new_i) = if exists[i] == Some(false) { (i, j) } else { (j, i) };
                let (Some(old), Some(new)) = (mapped[old_i].clone(), mapped[new_i].clone()) else {
                    continue;
                };
                if old == self.root {
                    t.changes.push(FsChange::RescanNeeded {
                        scope: None,
                        reason: RescanReason::WatchLost,
                    });
                    continue;
                }
                let Some((new_parent, fallback)) = parent_and_name(&new) else { continue };
                let snew = now_path(i, &new);
                let new_name = match fs.stat(&snew) {
                    Some(c) if snew == new && !c.name.is_empty() => c.name,
                    _ => fallback,
                };
                upserted.retain(|u| !u.starts_with(&old));
                deleted.retain(|d| !d.starts_with(&new));
                t.changes.push(FsChange::Renamed {
                    target: Locator::Path(old),
                    new_parent: Locator::Path(new_parent),
                    new_name,
                });
                continue;
            }
            if p == self.root {
                if fs.stat(&now_path(i, &p)).is_none() {
                    t.changes.push(FsChange::RescanNeeded {
                        scope: None,
                        reason: RescanReason::WatchLost,
                    });
                }
                continue;
            }
            let sp = now_path(i, &p);
            match fs.stat(&sp) {
                Some(c) => {
                    if f & ITEM_MODIFIED != 0
                        && !c.is_dir
                        && c.entry.flags.0 & dirscape_core::EntryFlags::SYMLINK.0 == 0
                    {
                        t.writes.push(WriteEvent {
                            at: now_micros(),
                            path: p.clone(),
                            bytes: 0,
                            pid: None,
                            process: None,
                        });
                    }
                    // The stat is the current state, so a second upsert of the same path in
                    // this batch adds nothing (renames and deletes clear the set).
                    if upserted.contains(&p) {
                        continue;
                    }
                    let Some((parent, fallback)) = parent_and_name(&p) else { continue };
                    if self.under_deleted(&parent, &deleted) {
                        continue;
                    }
                    deleted.remove(&p);
                    upserted.insert(p.clone());
                    // The on-disk name (exact case) when stat'ed in place; the event's name
                    // when the entry has since moved with a renamed directory.
                    let name =
                        if sp == p && !c.name.is_empty() { c.name.clone() } else { fallback };
                    let mut entry = c.entry;
                    let leaf = c.is_dir
                        && (c.mount_point
                            || (c.dev != 0 && self.root_dev != 0 && c.dev != self.root_dev));
                    if leaf {
                        entry.flags.insert(dirscape_core::EntryFlags::MOUNT_POINT);
                    }
                    t.changes.push(FsChange::Created {
                        parent: Locator::Path(parent),
                        name,
                        entry,
                    });
                    if c.is_dir && !leaf && f & STRUCTURE != 0 {
                        let mut budget = NEW_TREE_BUDGET;
                        self.walk_new(&p, &sp, fs, &mut budget, &mut t.changes, &mut upserted);
                    }
                }
                None => {
                    if deleted.contains(&p) || self.under_deleted(&p, &deleted) {
                        continue;
                    }
                    upserted.retain(|u| !u.starts_with(&p));
                    deleted.insert(p.clone());
                    t.changes.push(FsChange::Deleted { target: Locator::Path(p) });
                }
            }
        }
        t
    }

    fn under_deleted(&self, p: &Path, deleted: &HashSet<PathBuf>) -> bool {
        if deleted.is_empty() {
            return false;
        }
        let mut cur = Some(p);
        while let Some(c) = cur {
            if c == self.root {
                return false;
            }
            if deleted.contains(c) {
                return true;
            }
            cur = c.parent();
        }
        false
    }

    /// Emit `Created` for everything below a new directory (`top` = index spelling, `real` =
    /// where it is now). Stops with a scoped `RescanNeeded` when the budget runs out.
    fn walk_new(
        &self,
        top: &Path,
        real: &Path,
        fs: &dyn MacFs,
        budget: &mut usize,
        out: &mut Vec<FsChange>,
        upserted: &mut HashSet<PathBuf>,
    ) {
        let mut stack = vec![(top.to_path_buf(), real.to_path_buf())];
        while let Some((dir, real_dir)) = stack.pop() {
            let Some(children) = fs.list(&real_dir) else { continue };
            for c in children {
                if *budget == 0 {
                    out.push(FsChange::RescanNeeded {
                        scope: Some(Locator::Path(top.to_path_buf())),
                        reason: RescanReason::Unresolvable,
                    });
                    return;
                }
                *budget -= 1;
                let path = dir.join(&c.name);
                let mut entry = c.entry;
                let leaf =
                    c.mount_point || (c.dev != 0 && self.root_dev != 0 && c.dev != self.root_dev);
                if c.is_dir && leaf {
                    entry.flags.insert(dirscape_core::EntryFlags::MOUNT_POINT);
                }
                upserted.insert(path.clone());
                out.push(FsChange::Created {
                    parent: Locator::Path(dir.clone()),
                    name: c.name.clone(),
                    entry,
                });
                if c.is_dir && !leaf {
                    stack.push((path, real_dir.join(&c.name)));
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use dirscape_core::{Entry, EntryFlags, FileId};
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    /// In-memory filesystem: path -> (is_dir, inode, size).
    #[derive(Default)]
    pub(crate) struct FakeFs {
        pub map: Mutex<BTreeMap<PathBuf, (bool, u64, u64)>>,
    }

    impl FakeFs {
        pub(crate) fn add(&self, p: &str, dir: bool, ino: u64, size: u64) {
            self.map.lock().unwrap().insert(PathBuf::from(p), (dir, ino, size));
        }
        pub(crate) fn rm(&self, p: &str) {
            let p = PathBuf::from(p);
            self.map.lock().unwrap().retain(|k, _| !k.starts_with(&p));
        }
        pub(crate) fn mv(&self, a: &str, b: &str) {
            let (a, b) = (PathBuf::from(a), PathBuf::from(b));
            let mut m = self.map.lock().unwrap();
            let moved: Vec<_> =
                m.iter().filter(|(k, _)| k.starts_with(&a)).map(|(k, v)| (k.clone(), *v)).collect();
            for (k, v) in moved {
                m.remove(&k);
                m.insert(rebase(&k, &a, &b).unwrap(), v);
            }
        }
        fn conv(p: &Path, v: (bool, u64, u64)) -> Converted {
            let mut entry = if v.0 { Entry::dir() } else { Entry::file(v.2, v.2) };
            entry.file_id = FileId { lo: v.1, hi: 1 };
            Converted {
                name: p.file_name().unwrap().to_string_lossy().into_owned(),
                entry,
                is_dir: v.0,
                dev: 1,
                mount_point: false,
                trigger: false,
            }
        }
    }

    impl MacFs for FakeFs {
        fn stat(&self, p: &Path) -> Option<Converted> {
            self.map.lock().unwrap().get(p).map(|v| Self::conv(p, *v))
        }
        fn list(&self, p: &Path) -> Option<Vec<Converted>> {
            let m = self.map.lock().unwrap();
            if !m.get(p)?.0 {
                return None;
            }
            Some(
                m.iter()
                    .filter(|(k, _)| k.parent() == Some(p))
                    .map(|(k, v)| Self::conv(k, *v))
                    .collect(),
            )
        }
    }

    fn tr() -> FsevTranslator {
        FsevTranslator { root: "/r".into(), real_root: "/private/r".into(), root_dev: 1 }
    }

    fn ev(p: &str, flags: u32, id: u64, ino: Option<u64>) -> RawEvent {
        RawEvent { path: PathBuf::from(p), flags, id, inode: ino }
    }

    fn created(t: &Translated) -> Vec<String> {
        t.changes
            .iter()
            .filter_map(|c| match c {
                FsChange::Created { parent: Locator::Path(p), name, .. } => {
                    Some(p.join(name).display().to_string().replace('\\', "/"))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn cursor_and_resume_plan() {
        let c = encode_cursor(1234, 99);
        assert_eq!(decode_cursor(&c), Some((1234, 99)));
        assert_eq!(plan_resume(None, 99, 5000), ResumePlan::Fresh);
        assert_eq!(plan_resume(Some(&ChangeCursor::NONE), 99, 5000), ResumePlan::Fresh);
        assert_eq!(plan_resume(Some(&c), 99, 5000), ResumePlan::Resume(1234));
        assert_eq!(plan_resume(Some(&c), 98, 5000), ResumePlan::Reset, "other volume");
        assert_eq!(plan_resume(Some(&c), 99, 1000), ResumePlan::Reset, "ids went backwards");
        assert_eq!(
            plan_resume(Some(&encode_cursor(5, 0)), 0, 5000),
            ResumePlan::Reset,
            "no history"
        );
        assert_eq!(plan_resume(Some(&ChangeCursor::from_u64s(&[1])), 99, 5000), ResumePlan::Reset);
        assert_eq!(uuid_hash(&[0; 16]), 0);
        assert_ne!(uuid_hash(&[1; 16]), 0);
    }

    #[test]
    fn map_paths() {
        let r = Path::new("/r");
        let real = Path::new("/private/r");
        assert_eq!(map_path(Path::new("/private/r/a/b"), real, r), Some(PathBuf::from("/r/a/b")));
        assert_eq!(map_path(Path::new("/private/r"), real, r), Some(PathBuf::from("/r")));
        assert_eq!(map_path(Path::new("/r/x"), real, r), Some(PathBuf::from("/r/x")));
        assert_eq!(map_path(Path::new("/private/rr/x"), real, r), None);
        assert_eq!(map_path(Path::new("/other"), real, r), None);
    }

    #[test]
    fn create_modify_delete() {
        let fs = FakeFs::default();
        fs.add("/r/a.txt", false, 10, 5);
        let t = tr().translate(
            &[
                ev("/private/r/a.txt", ITEM_CREATED | ITEM_IS_FILE, 1, Some(10)),
                ev("/private/r/a.txt", ITEM_MODIFIED | ITEM_IS_FILE, 2, Some(10)),
                ev("/private/r/gone.txt", ITEM_CREATED | ITEM_REMOVED | ITEM_IS_FILE, 3, Some(11)),
                ev("/elsewhere/x", ITEM_CREATED | ITEM_IS_FILE, 4, Some(12)),
            ],
            &fs,
        );
        assert_eq!(created(&t), vec!["/r/a.txt"], "modification after create is deduped");
        assert!(t.changes.contains(&FsChange::Deleted { target: Locator::path("/r/gone.txt") }));
        assert_eq!(t.changes.len(), 2);
        assert_eq!(t.writes.len(), 1);
        assert_eq!(t.max_id, 4);
    }

    #[test]
    fn rename_pairs_by_inode_in_either_order() {
        let fs = FakeFs::default();
        fs.add("/r/new.txt", false, 7, 1);
        for order in [[0usize, 1], [1, 0]] {
            let evs = [
                ev("/private/r/old.txt", ITEM_RENAMED | ITEM_IS_FILE, 1, Some(7)),
                ev("/private/r/new.txt", ITEM_RENAMED | ITEM_IS_FILE, 2, Some(7)),
            ];
            let batch: Vec<RawEvent> = order.iter().map(|&i| evs[i].clone()).collect();
            let t = tr().translate(&batch, &fs);
            assert_eq!(
                t.changes,
                vec![FsChange::Renamed {
                    target: Locator::path("/r/old.txt"),
                    new_parent: Locator::path("/r"),
                    new_name: "new.txt".into()
                }]
            );
        }
    }

    #[test]
    fn rename_without_inode_pairs_adjacent_and_moves_across_root() {
        let fs = FakeFs::default();
        fs.add("/r/b", true, 3, 0);
        fs.add("/r/b/f", false, 4, 9);
        let t = tr().translate(
            &[
                ev("/private/r/a", ITEM_RENAMED | ITEM_IS_DIR, 1, None),
                ev("/private/r/b", ITEM_RENAMED | ITEM_IS_DIR, 2, None),
            ],
            &fs,
        );
        assert!(matches!(&t.changes[..], [FsChange::Renamed { .. }]));
        // Moved out of the root: delete. Moved in: create + list the subtree.
        let t = tr().translate(
            &[
                ev("/private/r/x", ITEM_RENAMED | ITEM_IS_FILE, 1, Some(50)),
                ev("/elsewhere/x", ITEM_RENAMED | ITEM_IS_FILE, 2, Some(50)),
                ev("/elsewhere/b", ITEM_RENAMED | ITEM_IS_DIR, 3, Some(3)),
                ev("/private/r/b", ITEM_RENAMED | ITEM_IS_DIR, 4, Some(3)),
            ],
            &fs,
        );
        assert_eq!(t.changes[0], FsChange::Deleted { target: Locator::path("/r/x") });
        assert_eq!(created(&t), vec!["/r/b", "/r/b/f"]);
    }

    #[test]
    fn events_before_a_dir_rename_are_stated_at_the_new_place() {
        // mkdir a; touch a/f; mv a b  -> Created a, Created a/f, Renamed a -> b.
        let fs = FakeFs::default();
        fs.add("/r/b", true, 3, 0);
        fs.add("/r/b/f", false, 4, 2);
        let t = tr().translate(
            &[
                ev("/private/r/a", ITEM_CREATED | ITEM_IS_DIR, 1, Some(3)),
                ev("/private/r/a/f", ITEM_CREATED | ITEM_IS_FILE, 2, Some(4)),
                ev("/private/r/a", ITEM_RENAMED | ITEM_IS_DIR, 3, Some(3)),
                ev("/private/r/b", ITEM_RENAMED | ITEM_IS_DIR, 4, Some(3)),
            ],
            &fs,
        );
        assert_eq!(created(&t), vec!["/r/a", "/r/a/f"]);
        assert_eq!(
            t.changes.last(),
            Some(&FsChange::Renamed {
                target: Locator::path("/r/a"),
                new_parent: Locator::path("/r"),
                new_name: "b".into()
            })
        );
    }

    #[test]
    fn special_flags() {
        let fs = FakeFs::default();
        let t = tr().translate(
            &[
                ev("/private/r/sub", MUST_SCAN_SUB_DIRS, 1, None),
                ev("/private/r", MUST_SCAN_SUB_DIRS | KERNEL_DROPPED, 2, None),
                ev("/private/r", ROOT_CHANGED, 3, None),
                ev("", HISTORY_DONE, 4, None),
                ev("/", EVENT_IDS_WRAPPED, 5, None),
            ],
            &fs,
        );
        assert_eq!(
            t.changes,
            vec![
                FsChange::RescanNeeded {
                    scope: Some(Locator::path("/r/sub")),
                    reason: RescanReason::Requested
                },
                FsChange::RescanNeeded { scope: None, reason: RescanReason::Overflow },
                FsChange::RescanNeeded { scope: None, reason: RescanReason::WatchLost },
                FsChange::RescanNeeded { scope: None, reason: RescanReason::JournalReset },
            ]
        );
        assert!(t.history_done);
    }

    #[test]
    fn deleted_tree_reports_only_the_top() {
        let fs = FakeFs::default();
        let t = tr().translate(
            &[
                ev("/private/r/d", ITEM_REMOVED | ITEM_IS_DIR, 1, Some(1)),
                ev("/private/r/d/x", ITEM_REMOVED | ITEM_IS_FILE, 2, Some(2)),
                ev("/private/r", ITEM_REMOVED | ITEM_IS_DIR, 3, Some(9)),
            ],
            &fs,
        );
        assert_eq!(
            t.changes,
            vec![
                FsChange::Deleted { target: Locator::path("/r/d") },
                FsChange::RescanNeeded { scope: None, reason: RescanReason::WatchLost },
            ]
        );
    }

    #[test]
    fn new_dir_budget_and_mount_leaf() {
        let fs = FakeFs::default();
        fs.add("/r/big", true, 1, 0);
        for i in 0..10 {
            fs.add(&format!("/r/big/f{i}"), false, 100 + i, 1);
        }
        let mut t = Translated::default();
        let mut up = HashSet::new();
        let mut budget = 4;
        tr().walk_new(
            Path::new("/r/big"),
            Path::new("/r/big"),
            &fs,
            &mut budget,
            &mut t.changes,
            &mut up,
        );
        assert_eq!(created(&t).len(), 4);
        assert!(matches!(
            t.changes.last(),
            Some(FsChange::RescanNeeded { reason: RescanReason::Unresolvable, .. })
        ));
        // A directory on another device is a leaf.
        struct Other;
        impl MacFs for Other {
            fn stat(&self, p: &Path) -> Option<Converted> {
                Some(Converted {
                    name: p.file_name()?.to_string_lossy().into_owned(),
                    entry: Entry::dir(),
                    is_dir: true,
                    dev: 2,
                    mount_point: false,
                    trigger: false,
                })
            }
            fn list(&self, _: &Path) -> Option<Vec<Converted>> {
                panic!("must not list a mount point")
            }
        }
        let t =
            tr().translate(&[ev("/private/r/vol", ITEM_CREATED | ITEM_IS_DIR, 1, None)], &Other);
        let FsChange::Created { entry, .. } = &t.changes[0] else { panic!() };
        assert!(entry.flags.contains(EntryFlags::MOUNT_POINT));
    }

    #[test]
    fn moved_then_deleted_in_one_batch() {
        // mkdir d; touch d/f; mv d e; rm -r e  -> nothing exists at the end.
        let fs = FakeFs::default();
        fs.add("/r/d", true, 1, 0);
        fs.add("/r/d/f", false, 2, 3);
        fs.mv("/r/d", "/r/e");
        fs.rm("/r/e");
        let t = tr().translate(
            &[
                ev("/private/r/d", ITEM_CREATED | ITEM_IS_DIR, 1, Some(1)),
                ev("/private/r/d/f", ITEM_CREATED | ITEM_IS_FILE, 2, Some(2)),
                ev("/private/r/d", ITEM_RENAMED | ITEM_IS_DIR, 3, Some(1)),
                ev("/private/r/e", ITEM_RENAMED | ITEM_REMOVED | ITEM_IS_DIR, 4, Some(1)),
                ev("/private/r/e/f", ITEM_REMOVED | ITEM_IS_FILE, 5, Some(2)),
            ],
            &fs,
        );
        assert!(created(&t).is_empty(), "{:?}", t.changes);
        assert!(t.changes.contains(&FsChange::Deleted { target: Locator::path("/r/d") }));
        assert!(t.changes.contains(&FsChange::Deleted { target: Locator::path("/r/e") }));
    }

    #[test]
    fn garbage_never_panics() {
        let fs = FakeFs::default();
        fs.add("/r/a", true, 1, 0);
        let mut seed = 0x1234_5678u32;
        let mut evs = Vec::new();
        for i in 0..500u64 {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            let p = match seed % 5 {
                0 => "/private/r/a",
                1 => "/private/r",
                2 => "",
                3 => "/private/r/a/b/c",
                _ => "/x",
            };
            evs.push(ev(p, seed, i, seed.is_multiple_of(3).then_some(u64::from(seed % 4))));
        }
        let _ = tr().translate(&evs, &fs);
    }
}
