//! Pure translation of path-level kernel events (inotify, fanotify) into `FsChange`s.
//!
//! The OS layers turn watch descriptors / file handles into directory paths and push
//! `PathEvent`s here in kernel order; the translator stats the affected path through a
//! `StatSource` (real `statx` in production, a fake in tests), pairs inotify move cookies, keeps
//! everything outside the indexed root out, and coalesces repeated modifications.

use crate::fsinfo::{join_raw, name_info};
use dirscape_core::{Entry, FsChange, Locator, RescanReason};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// One kernel event, with the directory already resolved to an absolute path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PathEvent {
    Create {
        dir: PathBuf,
        name: Vec<u8>,
    },
    Delete {
        dir: PathBuf,
        name: Vec<u8>,
    },
    Modify {
        dir: PathBuf,
        name: Vec<u8>,
    },
    Attrib {
        dir: PathBuf,
        name: Vec<u8>,
    },
    /// inotify half-rename; paired with `MovedTo` by cookie. fanotify without `FAN_RENAME`
    /// uses cookie 0, which never pairs.
    MovedFrom {
        dir: PathBuf,
        name: Vec<u8>,
        cookie: u32,
    },
    MovedTo {
        dir: PathBuf,
        name: Vec<u8>,
        cookie: u32,
    },
    /// Whole rename (fanotify `FAN_RENAME`).
    Rename {
        old_dir: PathBuf,
        old_name: Vec<u8>,
        new_dir: PathBuf,
        new_name: Vec<u8>,
    },
    /// Kernel queue overflowed: events were lost everywhere.
    Overflow,
    /// A directory can no longer be watched (unmount, root moved/deleted). `None` = the root.
    Lost {
        dir: Option<PathBuf>,
    },
}

/// Current state of a path (lstat semantics). `None` = does not exist / unreadable.
pub(crate) trait StatSource {
    fn stat(&self, path: &Path) -> Option<Entry>;
}

pub(crate) struct Translator {
    root: PathBuf,
    /// Unpaired `MovedFrom`s of this batch: (cookie, full old path).
    pending_from: Vec<(u32, PathBuf)>,
    /// Paths already reported as `Resized` in this batch (later modifications are redundant:
    /// the stat is taken at translation time).
    resized: HashSet<PathBuf>,
    /// Renames reported in this batch (old path, new path), in order.
    moves: Vec<(PathBuf, PathBuf)>,
    /// Creations whose path no longer existed when they were translated (`moves.len()` at
    /// that point, dir, name). A directory renamed later in the batch usually took them along;
    /// `flush` looks for them at the renamed location.
    unresolved: Vec<(usize, PathBuf, Vec<u8>)>,
}

impl Translator {
    pub(crate) fn new(root: PathBuf) -> Self {
        Translator {
            root,
            pending_from: Vec::new(),
            resized: HashSet::new(),
            moves: Vec::new(),
            unresolved: Vec::new(),
        }
    }

    fn inside(&self, p: &Path) -> bool {
        p.starts_with(&self.root)
    }

    /// Whether a `MovedFrom` is still waiting for its `MovedTo`, or a creation could not be
    /// found (its directory was probably renamed and that event is still queued).
    pub(crate) fn has_pending(&self) -> bool {
        !self.pending_from.is_empty() || !self.unresolved.is_empty()
    }

    fn touch(&mut self, p: &Path) {
        if !self.resized.is_empty() {
            self.resized.remove(p);
        }
    }

    fn created(&mut self, dir: &Path, name: &[u8], st: &dyn StatSource, out: &mut Vec<FsChange>) {
        let path = join_raw(dir, name);
        self.touch(&path);
        if let Some(mut entry) = st.stat(&path) {
            let (name, nflags) = name_info(name);
            entry.flags.insert(nflags);
            out.push(FsChange::Created { parent: Locator::Path(dir.to_path_buf()), name, entry });
        } else {
            self.unresolved.push((self.moves.len(), dir.to_path_buf(), name.to_vec()));
        }
    }

    fn deleted(&mut self, path: PathBuf, out: &mut Vec<FsChange>) {
        self.touch(&path);
        if path == self.root {
            out.push(FsChange::RescanNeeded { scope: None, reason: RescanReason::WatchLost });
        } else {
            out.push(FsChange::Deleted { target: Locator::Path(path) });
        }
    }

    fn renamed(
        &mut self,
        old: PathBuf,
        new_dir: &Path,
        new_name: &[u8],
        st: &dyn StatSource,
        out: &mut Vec<FsChange>,
    ) {
        let new = join_raw(new_dir, new_name);
        match (self.inside(&old), self.inside(new_dir)) {
            (true, true) => {
                if old == self.root {
                    out.push(FsChange::RescanNeeded {
                        scope: None,
                        reason: RescanReason::WatchLost,
                    });
                    return;
                }
                self.touch(&old);
                self.touch(&new);
                self.moves.push((old.clone(), new.clone()));
                let (name, _) = name_info(new_name);
                out.push(FsChange::Renamed {
                    target: Locator::Path(old),
                    new_parent: Locator::Path(new_dir.to_path_buf()),
                    new_name: name,
                });
            }
            (true, false) => self.deleted(old, out),
            (false, true) => self.created(new_dir, new_name, st, out),
            (false, false) => {}
        }
    }

    /// Translate one event, appending to `out`.
    pub(crate) fn push(&mut self, ev: PathEvent, st: &dyn StatSource, out: &mut Vec<FsChange>) {
        match ev {
            PathEvent::Create { dir, name } => {
                if self.inside(&dir) {
                    self.created(&dir, &name, st, out);
                }
            }
            PathEvent::Delete { dir, name } => {
                if self.inside(&dir) {
                    self.deleted(join_raw(&dir, &name), out);
                }
            }
            PathEvent::Modify { dir, name } => {
                if !self.inside(&dir) {
                    return;
                }
                let path = join_raw(&dir, &name);
                if self.resized.contains(&path) {
                    return;
                }
                if let Some(e) = st.stat(&path)
                    && !e.is_dir()
                {
                    out.push(FsChange::Resized {
                        target: Locator::Path(path.clone()),
                        logical: e.logical,
                        allocated: e.allocated,
                        modified: e.modified,
                    });
                    self.resized.insert(path);
                }
            }
            PathEvent::Attrib { dir, name } => {
                if !self.inside(&dir) {
                    return;
                }
                // A file's attribute change includes its link count (a new hard link
                // elsewhere), so files get the whole current entry as an upsert. Directories
                // get flags only: an upsert would make the feeds treat them as new trees.
                let path = join_raw(&dir, &name);
                match st.stat(&path) {
                    Some(mut e) if e.is_dir() => {
                        self.touch(&path);
                        let (_, nflags) = name_info(&name);
                        e.flags.insert(nflags);
                        out.push(FsChange::AttrsChanged {
                            target: Locator::Path(path),
                            flags: e.flags,
                            modified: e.modified,
                        });
                    }
                    Some(_) => self.created(&dir, &name, st, out),
                    None => {}
                }
            }
            PathEvent::MovedFrom { dir, name, cookie } => {
                let old = join_raw(&dir, &name);
                if cookie == 0 {
                    if self.inside(&dir) {
                        self.deleted(old, out);
                    }
                } else {
                    self.pending_from.push((cookie, old));
                }
            }
            PathEvent::MovedTo { dir, name, cookie } => {
                let pos = (cookie != 0)
                    .then(|| self.pending_from.iter().position(|(c, _)| *c == cookie))
                    .flatten();
                match pos {
                    Some(i) => {
                        let (_, old) = self.pending_from.remove(i);
                        self.renamed(old, &dir, &name, st, out);
                    }
                    None => {
                        if self.inside(&dir) {
                            self.created(&dir, &name, st, out);
                        }
                    }
                }
            }
            PathEvent::Rename { old_dir, old_name, new_dir, new_name } => {
                let old = join_raw(&old_dir, &old_name);
                self.renamed(old, &new_dir, &new_name, st, out);
            }
            PathEvent::Overflow => {
                out.push(FsChange::RescanNeeded { scope: None, reason: RescanReason::Overflow });
            }
            PathEvent::Lost { dir } => {
                let scope = dir.filter(|d| self.inside(d) && *d != self.root).map(Locator::Path);
                out.push(FsChange::RescanNeeded { scope, reason: RescanReason::WatchLost });
            }
        }
    }

    /// End of a batch: unpaired `MovedFrom`s were moved out of the watched tree (deleted), and
    /// creations that could not be stat'ed are looked for where later renames of this batch
    /// took them (reported at that current path, after the renames).
    pub(crate) fn flush(&mut self, st: &dyn StatSource, out: &mut Vec<FsChange>) {
        for (_, old) in std::mem::take(&mut self.pending_from) {
            if self.inside(&old) {
                self.deleted(old, out);
            }
        }
        let moves = std::mem::take(&mut self.moves);
        for (k, dir, name) in std::mem::take(&mut self.unresolved) {
            let path = join_raw(&dir, &name);
            let mut cur = path.clone();
            for (old, new) in moves.get(k..).unwrap_or(&[]) {
                if let Ok(rest) = cur.strip_prefix(old) {
                    cur = if rest.as_os_str().is_empty() { new.clone() } else { new.join(rest) };
                }
            }
            if cur == path || !self.inside(&cur) || cur == self.root {
                continue;
            }
            let (Some(parent), Some(leaf)) = (cur.parent(), cur.file_name()) else { continue };
            if let Some(mut entry) = st.stat(&cur) {
                let raw = leaf.as_encoded_bytes();
                let (name, nflags) = name_info(raw);
                entry.flags.insert(nflags);
                out.push(FsChange::Created {
                    parent: Locator::Path(parent.to_path_buf()),
                    name,
                    entry,
                });
            }
        }
        self.resized.clear();
    }
}

/// Per event: its directory paths, and `Some((old, new))` when it renamed a directory.
pub(crate) type RenameFix = (Vec<PathBuf>, Option<(PathBuf, PathBuf)>);

/// fanotify resolves directory handles to CURRENT paths, after later renames may already have
/// happened. Walk a batch backwards and undo, for each event, the directory renames that come
/// after it, so every event carries the path that was valid when it happened.
///
/// `events[i]` = (paths of event i, `Some((old, new))` if event i renamed a directory).
pub(crate) fn undo_later_renames(events: &mut [RenameFix]) {
    // Latest rename first.
    let mut undo: Vec<(PathBuf, PathBuf)> = Vec::new(); // (new prefix, old prefix)
    for (paths, rename) in events.iter_mut().rev() {
        for p in paths.iter_mut() {
            for (new, old) in &undo {
                if let Ok(rest) = p.strip_prefix(new) {
                    *p = if rest.as_os_str().is_empty() { old.clone() } else { old.join(rest) };
                }
            }
        }
        if let Some((old, new)) = rename {
            for p in [&mut *old, &mut *new] {
                for (n, o) in &undo {
                    if let Ok(rest) = p.strip_prefix(n) {
                        *p = if rest.as_os_str().is_empty() { o.clone() } else { o.join(rest) };
                    }
                }
            }
            undo.push((new.clone(), old.clone()));
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use dirscape_core::EntryFlags;
    use std::collections::HashMap;

    /// In-memory filesystem: path -> entry.
    #[derive(Default)]
    pub(crate) struct FakeFs(pub HashMap<PathBuf, Entry>);
    impl StatSource for FakeFs {
        fn stat(&self, path: &Path) -> Option<Entry> {
            self.0.get(path).copied()
        }
    }

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    fn fs(files: &[(&str, Entry)]) -> FakeFs {
        FakeFs(files.iter().map(|(k, v)| (p(k), *v)).collect())
    }

    #[test]
    fn create_delete_modify() {
        let st = fs(&[("/r/a.txt", Entry::file(10, 4096)), ("/r/.h", Entry::file(1, 0))]);
        let mut t = Translator::new(p("/r"));
        let mut out = Vec::new();
        t.push(PathEvent::Create { dir: p("/r"), name: b"a.txt".to_vec() }, &st, &mut out);
        t.push(PathEvent::Create { dir: p("/r"), name: b"gone".to_vec() }, &st, &mut out);
        t.push(PathEvent::Modify { dir: p("/r"), name: b"a.txt".to_vec() }, &st, &mut out);
        t.push(PathEvent::Modify { dir: p("/r"), name: b"a.txt".to_vec() }, &st, &mut out);
        t.push(PathEvent::Attrib { dir: p("/r"), name: b".h".to_vec() }, &st, &mut out);
        t.push(PathEvent::Delete { dir: p("/r"), name: b"b".to_vec() }, &st, &mut out);
        t.push(PathEvent::Create { dir: p("/elsewhere"), name: b"a.txt".to_vec() }, &st, &mut out);
        t.flush(&st, &mut out);
        assert_eq!(out.len(), 4, "{out:#?}");
        assert!(
            matches!(&out[0], FsChange::Created { name, entry, .. } if name == "a.txt" && entry.logical == 10)
        );
        assert!(matches!(&out[1], FsChange::Resized { logical: 10, allocated: 4096, .. }));
        assert!(
            matches!(&out[2], FsChange::Created { entry, .. } if entry.flags.contains(EntryFlags::HIDDEN))
        );
        assert_eq!(out[3], FsChange::Deleted { target: Locator::Path(p("/r/b")) });
    }

    #[test]
    fn creation_inside_a_dir_renamed_later_is_found_at_flush() {
        // mkdir a; touch a/f; mv a b -- all read after the rename happened.
        let st = fs(&[("/r/b", Entry::dir()), ("/r/b/f", Entry::file(3, 4096))]);
        let mut t = Translator::new(p("/r"));
        let mut out = Vec::new();
        t.push(PathEvent::Create { dir: p("/r/a"), name: b"f".to_vec() }, &st, &mut out);
        t.push(PathEvent::Create { dir: p("/r/a"), name: b"gone".to_vec() }, &st, &mut out);
        t.push(
            PathEvent::MovedFrom { dir: p("/r"), name: b"a".to_vec(), cookie: 9 },
            &st,
            &mut out,
        );
        t.push(PathEvent::MovedTo { dir: p("/r"), name: b"b".to_vec(), cookie: 9 }, &st, &mut out);
        assert_eq!(out.len(), 1, "{out:#?}");
        t.flush(&st, &mut out);
        assert_eq!(out.len(), 2, "{out:#?}");
        assert!(matches!(&out[1], FsChange::Created { parent: Locator::Path(d), name, .. }
            if d == &p("/r/b") && name == "f"));
        // Nothing carries over into the next batch.
        t.flush(&st, &mut out);
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn modify_after_recreate_is_reported_again() {
        let st = fs(&[("/r/f", Entry::file(5, 0))]);
        let mut t = Translator::new(p("/r"));
        let mut out = Vec::new();
        t.push(PathEvent::Modify { dir: p("/r"), name: b"f".to_vec() }, &st, &mut out);
        t.push(PathEvent::Delete { dir: p("/r"), name: b"f".to_vec() }, &st, &mut out);
        t.push(PathEvent::Create { dir: p("/r"), name: b"f".to_vec() }, &st, &mut out);
        t.push(PathEvent::Modify { dir: p("/r"), name: b"f".to_vec() }, &st, &mut out);
        assert_eq!(out.len(), 4);
    }

    #[test]
    fn cookie_pairing() {
        let st = fs(&[("/r/new", Entry::dir()), ("/r/in", Entry::file(3, 0))]);
        let mut t = Translator::new(p("/r"));
        let mut out = Vec::new();
        t.push(
            PathEvent::MovedFrom { dir: p("/r"), name: b"old".to_vec(), cookie: 5 },
            &st,
            &mut out,
        );
        t.push(
            PathEvent::MovedFrom { dir: p("/r"), name: b"out".to_vec(), cookie: 6 },
            &st,
            &mut out,
        );
        assert!(t.has_pending());
        t.push(
            PathEvent::MovedTo { dir: p("/r"), name: b"new".to_vec(), cookie: 5 },
            &st,
            &mut out,
        );
        t.push(PathEvent::MovedTo { dir: p("/r"), name: b"in".to_vec(), cookie: 9 }, &st, &mut out);
        t.flush(&st, &mut out);
        assert!(!t.has_pending());
        assert_eq!(
            out[0],
            FsChange::Renamed {
                target: Locator::Path(p("/r/old")),
                new_parent: Locator::Path(p("/r")),
                new_name: "new".into()
            }
        );
        assert!(matches!(&out[1], FsChange::Created { name, .. } if name == "in"));
        assert_eq!(out[2], FsChange::Deleted { target: Locator::Path(p("/r/out")) });
        assert_eq!(out.len(), 3);
    }

    #[test]
    fn rename_across_root_boundary() {
        let st = fs(&[("/r/x", Entry::file(1, 0))]);
        let mut t = Translator::new(p("/r"));
        let mut out = Vec::new();
        let ev = |od: &str, on: &str, nd: &str, nn: &str| PathEvent::Rename {
            old_dir: p(od),
            old_name: on.as_bytes().to_vec(),
            new_dir: p(nd),
            new_name: nn.as_bytes().to_vec(),
        };
        t.push(ev("/r", "a", "/r", "b"), &st, &mut out); // inside -> inside
        t.push(ev("/r", "c", "/tmp", "c"), &st, &mut out); // moved out
        t.push(ev("/tmp", "x", "/r", "x"), &st, &mut out); // moved in
        t.push(ev("/tmp", "y", "/tmp", "z"), &st, &mut out); // unrelated
        t.push(ev("/", "r", "/", "r2"), &st, &mut out); // root itself moved
        assert_eq!(out.len(), 4, "{out:#?}");
        assert!(matches!(out[0], FsChange::Renamed { .. }));
        assert_eq!(out[1], FsChange::Deleted { target: Locator::Path(p("/r/c")) });
        assert!(matches!(&out[2], FsChange::Created { name, .. } if name == "x"));
        assert!(matches!(out[3], FsChange::RescanNeeded { scope: None, .. }));
    }

    #[test]
    fn overflow_and_lost() {
        let st = FakeFs::default();
        let mut t = Translator::new(p("/r"));
        let mut out = Vec::new();
        t.push(PathEvent::Overflow, &st, &mut out);
        t.push(PathEvent::Lost { dir: Some(p("/r/mnt")) }, &st, &mut out);
        t.push(PathEvent::Lost { dir: None }, &st, &mut out);
        assert_eq!(out[0], FsChange::RescanNeeded { scope: None, reason: RescanReason::Overflow });
        assert_eq!(
            out[1],
            FsChange::RescanNeeded {
                scope: Some(Locator::Path(p("/r/mnt"))),
                reason: RescanReason::WatchLost
            }
        );
        assert_eq!(out[2], FsChange::RescanNeeded { scope: None, reason: RescanReason::WatchLost });
    }

    #[test]
    fn undo_renames() {
        // e0: create /r/B/x (resolved late: dir A was renamed to B by e1)
        // e1: rename dir /r/A -> /r/B
        // e2: rename dir /r/B -> /r/C/B? (dir C/B), e3: create /r/C/B/y
        let mut ev = vec![
            (vec![p("/r/C/B")], None),
            (vec![], Some((p("/r/A"), p("/r/C/B")))),
            (vec![], Some((p("/r/C/B"), p("/r/D")))),
            (vec![p("/r/D")], None),
        ];
        // After e2 the dir is at /r/D; the resolver reported current paths for e0 and e1 too.
        ev[0].0 = vec![p("/r/D")];
        ev[1].1 = Some((p("/r/A"), p("/r/D")));
        undo_later_renames(&mut ev);
        assert_eq!(ev[3].0, vec![p("/r/D")]);
        assert_eq!(ev[2].1, Some((p("/r/C/B"), p("/r/D"))));
        assert_eq!(ev[1].1, Some((p("/r/A"), p("/r/C/B"))));
        assert_eq!(ev[0].0, vec![p("/r/A")]);
    }
}
