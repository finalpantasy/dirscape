//! Test oracle: the original Vec-based reference index, kept verbatim (renamed) so property
//! tests can compare the struct-of-arrays index against it.
#![allow(dead_code)]


use crate::change::{FsChange, Locator};
use crate::entry::{Entry, IndexMeta, VolumeInfo};
use crate::error::{Error, Result};
use crate::ids::{EntryFlags, EntryId, FileId};
use crate::util::fold_name;
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use super::{ApplyOutcome, ApplySummary, Totals};

// ---------------------------------------------------------------------------------------------
// Builder
// ---------------------------------------------------------------------------------------------

/// Collects entries from a scanner and produces an `RefIndex`.
///
/// Three ways to add entries, freely mixable:
/// * `add`: parent already exists (EntryId known). Natural for directory walks.
/// * `add_unordered`: parent known only by key (NTFS MFT parent reference). Resolved in
///   `finish`. Directory entries are found by `entry.file_id.lo`.
/// * `graft`: attach a whole `RefBuilder::fragment()` (built by a worker thread) under a
///   parent. Parallel walks build one fragment per subtree and graft them from one thread.
pub struct RefBuilder {
    info: Option<VolumeInfo>,
    names: Vec<Box<str>>,
    entries: Vec<Entry>,
    /// (entry, parent key) for entries added with `add_unordered`.
    pending: Vec<(EntryId, u64)>,
    root_key: Option<u64>,
    meta: IndexMeta,
}

impl RefBuilder {
    /// A builder for a whole volume. Slot 0 is the root directory (name `""`).
    pub fn new(info: VolumeInfo) -> Self {
        let mut root = Entry::dir();
        root.parent = EntryId::NONE;
        RefBuilder {
            info: Some(info),
            names: vec!["".into()],
            entries: vec![root],
            pending: Vec::new(),
            root_key: None,
            meta: IndexMeta::default(),
        }
    }

    /// A builder for a subtree, to be `graft`ed into a volume builder. The FIRST entry added
    /// (with `parent = EntryId::NONE`) is the fragment's top; every later `add` must name an
    /// `EntryId` returned by this fragment.
    pub fn fragment() -> Self {
        RefBuilder {
            info: None,
            names: Vec::new(),
            entries: Vec::new(),
            pending: Vec::new(),
            root_key: None,
            meta: IndexMeta::default(),
        }
    }

    /// Number of slots so far (including the root).
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Set the root directory's own attributes (times, flags, file id). `DIR` is forced on and
    /// `parent` forced to NONE. Volume builders only.
    pub fn set_root_entry(&mut self, mut entry: Entry) {
        assert!(self.info.is_some(), "set_root_entry on a fragment builder");
        entry.parent = EntryId::NONE;
        entry.flags.insert(EntryFlags::DIR);
        self.entries[0] = entry;
    }

    /// Declare the key under which `add_unordered` children refer to the root directory
    /// (NTFS: the root's MFT reference, e.g. record 5).
    pub fn set_root_key(&mut self, key: u64) {
        self.root_key = Some(key);
    }

    pub fn meta_mut(&mut self) -> &mut IndexMeta {
        &mut self.meta
    }

    /// Add an entry under an existing parent. `entry.parent` is overwritten.
    ///
    /// Panics (programming error) if `parent` is out of range, or `NONE` anywhere except the
    /// first add of a fragment.
    pub fn add(&mut self, parent: EntryId, name: &str, mut entry: Entry) -> EntryId {
        if parent.is_none() {
            assert!(
                self.info.is_none() && self.entries.is_empty(),
                "RefBuilder::add with no parent is only valid for the first entry of a fragment"
            );
        } else {
            assert!(parent.idx() < self.entries.len(), "RefBuilder::add: parent out of range");
        }
        entry.parent = parent;
        let id = EntryId(self.entries.len() as u32);
        self.names.push(name.into());
        self.entries.push(entry);
        id
    }

    /// Add an entry whose parent is identified by key (the parent directory's
    /// `entry.file_id.lo`, or the key given to `set_root_key`). Unknown keys end up under a
    /// synthetic `<orphaned>` directory and are counted in `IndexMeta::orphans`.
    pub fn add_unordered(&mut self, parent_key: u64, name: &str, mut entry: Entry) -> EntryId {
        assert!(self.info.is_some(), "add_unordered on a fragment builder");
        entry.parent = EntryId::NONE;
        let id = EntryId(self.entries.len() as u32);
        self.names.push(name.into());
        self.entries.push(entry);
        self.pending.push((id, parent_key));
        id
    }

    /// Attach a finished fragment under `parent`. Returns the new id of the fragment's top
    /// (`EntryId::NONE` if the fragment was empty).
    pub fn graft(&mut self, parent: EntryId, fragment: RefBuilder) -> EntryId {
        assert!(fragment.info.is_none(), "graft needs an RefBuilder::fragment()");
        assert!(parent.idx() < self.entries.len(), "graft: parent out of range");
        if fragment.entries.is_empty() {
            return EntryId::NONE;
        }
        let base = self.entries.len() as u32;
        let frag_pending: std::collections::HashSet<u32> =
            fragment.pending.iter().map(|(id, _)| id.0).collect();
        for (i, mut e) in fragment.entries.into_iter().enumerate() {
            if i == 0 {
                e.parent = parent;
            } else if !frag_pending.contains(&(i as u32)) {
                e.parent = EntryId(e.parent.0 + base);
            }
            self.entries.push(e);
        }
        self.names.extend(fragment.names);
        for (id, key) in fragment.pending {
            self.pending.push((EntryId(id.0 + base), key));
        }
        EntryId(base)
    }

    /// Resolve unordered parents, repair cycles, validate, and produce the index.
    pub fn finish(mut self) -> Result<RefIndex> {
        let info = self
            .info
            .take()
            .ok_or_else(|| Error::Build("finish() on a fragment builder".into()))?;

        // Directory key map for unordered parents.
        let mut dir_by_key: HashMap<u64, EntryId> = HashMap::new();
        for (i, e) in self.entries.iter().enumerate() {
            if i != 0 && e.is_dir() && e.file_id.lo != 0 {
                dir_by_key.entry(e.file_id.lo).or_insert(EntryId(i as u32));
            }
        }
        if let Some(rk) = self.root_key {
            dir_by_key.insert(rk, EntryId::ROOT);
        }

        let mut orphan_dir: Option<EntryId> = None;
        let mut orphans: u32 = 0;

        for k in 0..self.pending.len() {
            let (id, key) = self.pending[k];
            let parent = match dir_by_key.get(&key) {
                Some(&p) if p != id => p,
                _ => {
                    orphans += 1;
                    ensure_orphan_dir(&mut self.names, &mut self.entries, &mut orphan_dir)
                }
            };
            self.entries[id.idx()].parent = parent;
        }

        // Every non-root entry must now have a parent.
        for (i, e) in self.entries.iter().enumerate().skip(1) {
            if e.parent.is_none() || e.parent.idx() >= self.entries.len() {
                return Err(Error::Build(format!("entry {i} has no valid parent")));
            }
        }

        // Break parent cycles (possible with corrupt MFT data): reattach under <orphaned>.
        let mut state = vec![0u8; self.entries.len()]; // 0 unvisited, 1 on path, 2 reaches root
        state[0] = 2;
        for start in 1..state.len() {
            if state[start] != 0 {
                continue;
            }
            let mut path: Vec<usize> = Vec::new();
            let mut cur = start;
            loop {
                match state[cur] {
                    2 => break,
                    1 => {
                        // cur is on the current path: a cycle. Cut it here.
                        orphans += 1;
                        let od =
                            ensure_orphan_dir(&mut self.names, &mut self.entries, &mut orphan_dir);
                        if state.len() <= od.idx() {
                            state.resize(od.idx() + 1, 2);
                        }
                        self.entries[cur].parent = od;
                        break;
                    }
                    _ => {
                        state[cur] = 1;
                        path.push(cur);
                        cur = self.entries[cur].parent.idx();
                    }
                }
            }
            for p in path {
                state[p] = 2;
            }
        }

        // Parents must be directories.
        for (i, e) in self.entries.iter().enumerate().skip(1) {
            if !self.entries[e.parent.idx()].is_dir() {
                return Err(Error::Build(format!("entry {i} has a non-directory parent")));
            }
        }

        let mut meta = self.meta;
        meta.orphans = orphans;
        RefIndex::from_parts(info, meta, self.names, self.entries)
    }
}

fn ensure_orphan_dir(
    names: &mut Vec<Box<str>>,
    entries: &mut Vec<Entry>,
    slot: &mut Option<EntryId>,
) -> EntryId {
    *slot.get_or_insert_with(|| {
        let mut e = Entry::dir();
        e.parent = EntryId::ROOT;
        e.flags.insert(EntryFlags::SYSTEM);
        let id = EntryId(entries.len() as u32);
        names.push("<orphaned>".into());
        entries.push(e);
        id
    })
}

// ---------------------------------------------------------------------------------------------
// RefIndex
// ---------------------------------------------------------------------------------------------

/// The live index of one volume. Single-writer; wrap in `RwLock` to share.
#[derive(Clone, Debug)]
pub struct RefIndex {
    info: VolumeInfo,
    meta: IndexMeta,
    names: Vec<Box<str>>,
    entries: Vec<Entry>,
    // Derived, rebuilt by `from_parts`.
    children: Vec<Vec<EntryId>>,
    /// Live entries per file identity, ascending by EntryId. First = the counted link.
    by_id: HashMap<FileId, Vec<EntryId>>,
    live: usize,
}

impl RefIndex {
    /// Rebuild all derived structures from raw columns. Used by `RefBuilder::finish` and by
    /// persistence. Validates structure; returns `Error::Corrupt` on bad input.
    pub fn from_parts(
        info: VolumeInfo,
        meta: IndexMeta,
        names: Vec<Box<str>>,
        entries: Vec<Entry>,
    ) -> Result<RefIndex> {
        let n = entries.len();
        if n == 0 || names.len() != n {
            return Err(Error::Corrupt("entry/name column length mismatch".into()));
        }
        if entries[0].parent != EntryId::NONE
            || !entries[0].is_dir()
            || entries[0].flags.contains(EntryFlags::DELETED)
        {
            return Err(Error::Corrupt("slot 0 is not a live root directory".into()));
        }
        let mut children = vec![Vec::new(); n];
        let mut by_id: HashMap<FileId, Vec<EntryId>> = HashMap::new();
        let mut live = 0usize;
        for (i, e) in entries.iter().enumerate() {
            if e.flags.contains(EntryFlags::DELETED) {
                continue;
            }
            live += 1;
            if !e.file_id.is_none() {
                by_id.entry(e.file_id).or_default().push(EntryId(i as u32));
            }
            if i == 0 {
                continue;
            }
            let p = e.parent;
            if p.is_none()
                || p.idx() >= n
                || entries[p.idx()].flags.contains(EntryFlags::DELETED)
                || !entries[p.idx()].is_dir()
            {
                return Err(Error::Corrupt(format!("entry {i} has an invalid parent")));
            }
            children[p.idx()].push(EntryId(i as u32));
        }
        Ok(RefIndex { info, meta, names, entries, children, by_id, live })
    }

    pub fn raw_parts(&self) -> (&VolumeInfo, &IndexMeta, &[Box<str>], &[Entry]) {
        (&self.info, &self.meta, &self.names, &self.entries)
    }

    pub fn info(&self) -> &VolumeInfo {
        &self.info
    }
    pub fn meta(&self) -> &IndexMeta {
        &self.meta
    }
    pub fn meta_mut(&mut self) -> &mut IndexMeta {
        &mut self.meta
    }
    pub fn root(&self) -> EntryId {
        EntryId::ROOT
    }
    /// Live entries (the root counts).
    pub fn len(&self) -> usize {
        self.live
    }
    pub fn is_empty(&self) -> bool {
        self.live == 0
    }
    /// Allocated slots including tombstones. `EntryId`s are `< slot_count()`.
    pub fn slot_count(&self) -> usize {
        self.entries.len()
    }
    /// True when more than a quarter of the slots are tombstones (time to `compact`).
    pub fn needs_compaction(&self) -> bool {
        self.entries.len() > 1024 && self.live * 4 < self.entries.len() * 3
    }

    #[inline]
    pub fn is_live(&self, id: EntryId) -> bool {
        id.idx() < self.entries.len() && !self.entries[id.idx()].flags.contains(EntryFlags::DELETED)
    }

    /// The numeric record of a live entry, with times at the index's stored precision
    /// (`super::stored_time`: whole seconds in the common range).
    pub fn entry(&self, id: EntryId) -> Option<Entry> {
        self.is_live(id).then(|| {
            let mut e = self.entries[id.idx()];
            e.modified = super::stored_time(e.modified);
            e.created = super::stored_time(e.created);
            e
        })
    }
    /// The entry's name (UTF-8; `""` for the root).
    pub fn name(&self, id: EntryId) -> Option<&str> {
        self.is_live(id).then(|| &*self.names[id.idx()])
    }
    pub fn parent(&self, id: EntryId) -> Option<EntryId> {
        let e = self.entry(id)?;
        (!e.parent.is_none()).then_some(e.parent)
    }

    /// Children of a directory, in creation order (callers sort). Empty for files and for ids
    /// that are not live.
    pub fn children(&self, id: EntryId) -> impl Iterator<Item = EntryId> + '_ {
        let slice: &[EntryId] = if self.is_live(id) { &self.children[id.idx()] } else { &[] };
        slice.iter().copied()
    }
    pub fn child_count(&self, id: EntryId) -> usize {
        if self.is_live(id) { self.children[id.idx()].len() } else { 0 }
    }

    /// Every live entry id, ascending.
    pub fn iter_ids(&self) -> impl Iterator<Item = EntryId> + '_ {
        (0..self.entries.len() as u32)
            .map(EntryId)
            .filter(|id| !self.entries[id.idx()].flags.contains(EntryFlags::DELETED))
    }

    /// Distance from the root (root = 0).
    pub fn depth(&self, id: EntryId) -> Option<u32> {
        let mut cur = self.entry(id)?;
        let mut d = 0;
        while !cur.parent.is_none() {
            d += 1;
            cur = self.entries[cur.parent.idx()];
        }
        Some(d)
    }

    /// Full path: `info.root_path` joined with the names from the root down to `id`.
    pub fn path(&self, id: EntryId) -> Option<PathBuf> {
        if !self.is_live(id) {
            return None;
        }
        let mut parts: Vec<&str> = Vec::new();
        let mut cur = id;
        while cur != EntryId::ROOT {
            parts.push(&self.names[cur.idx()]);
            cur = self.entries[cur.idx()].parent;
        }
        let mut p = self.info.root_path.clone();
        for part in parts.iter().rev() {
            p.push(part);
        }
        Some(p)
    }

    fn names_eq(&self, a: &str, b: &str) -> bool {
        if self.info.case_sensitive {
            a == b
        } else if a.is_ascii() && b.is_ascii() {
            a.eq_ignore_ascii_case(b)
        } else {
            fold_name(a) == fold_name(b)
        }
    }

    /// Direct child of `parent` named `name` (case rules from `VolumeInfo::case_sensitive`).
    pub fn lookup_child(&self, parent: EntryId, name: &str) -> Option<EntryId> {
        self.children(parent).find(|&c| self.names_eq(&self.names[c.idx()], name))
    }

    /// Find an entry by absolute path. `None` if outside the root or absent.
    pub fn lookup(&self, path: &Path) -> Option<EntryId> {
        fn comps(p: &Path) -> Vec<String> {
            p.components()
                .filter(|c| !matches!(c, Component::CurDir))
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect()
        }
        let root = comps(&self.info.root_path);
        let target = comps(path);
        if target.len() < root.len() {
            return None;
        }
        // Prefix / root components compare case-insensitively on case-insensitive volumes.
        for (r, t) in root.iter().zip(target.iter()) {
            if !self.names_eq(r, t) {
                return None;
            }
        }
        let mut cur = EntryId::ROOT;
        for comp in &target[root.len()..] {
            if comp == ".." {
                return None;
            }
            cur = self.lookup_child(cur, comp)?;
        }
        Some(cur)
    }

    /// Resolve a change-feed locator to a live entry.
    pub fn resolve(&self, loc: &Locator) -> Option<EntryId> {
        match loc {
            Locator::Path(p) => self.lookup(p),
            Locator::Id(fid) => {
                if fid.is_none() {
                    return None;
                }
                self.by_id.get(fid).and_then(|v| v.first().copied())
            }
            Locator::Child { parent, name } => {
                let p = self.resolve(parent)?;
                self.lookup_child(p, name)
            }
        }
    }

    /// All live names of one file identity (hard links), ascending id; the first is counted.
    pub fn links_of(&self, fid: FileId) -> &[EntryId] {
        if fid.is_none() { &[] } else { self.by_id.get(&fid).map(|v| v.as_slice()).unwrap_or(&[]) }
    }

    /// Whether this entry's bytes count toward totals. Directories and entries without a file id
    /// always count; for hard links only the lowest-id live name counts.
    pub fn is_counted(&self, id: EntryId) -> bool {
        match self.entry(id) {
            None => false,
            Some(e) if e.is_dir() || e.file_id.is_none() => true,
            Some(e) => self.by_id.get(&e.file_id).and_then(|v| v.first()) == Some(&id),
        }
    }

    /// Recursive totals of a subtree (includes `id`'s own size). `None` if not live.
    /// Reference cost: O(subtree). The production index maintains these incrementally.
    pub fn totals(&self, id: EntryId) -> Option<Totals> {
        if !self.is_live(id) {
            return None;
        }
        let mut t = Totals::default();
        let mut stack = vec![id];
        while let Some(cur) = stack.pop() {
            let e = &self.entries[cur.idx()];
            if self.is_counted(cur) {
                t.logical += e.logical;
                t.allocated += e.allocated;
            }
            if e.is_dir() {
                if cur != id {
                    t.dirs += 1;
                }
                stack.extend(self.children[cur.idx()].iter().copied());
            } else {
                t.files += 1;
            }
        }
        Some(t)
    }

    /// Totals for every slot at once (tombstones get `Totals::default()`), in one pass.
    pub fn all_totals(&self) -> Vec<Totals> {
        let n = self.entries.len();
        let mut out = vec![Totals::default(); n];
        let mut order = Vec::with_capacity(self.live);
        let mut stack = vec![EntryId::ROOT];
        while let Some(cur) = stack.pop() {
            order.push(cur);
            stack.extend(self.children[cur.idx()].iter().copied());
        }
        for &cur in order.iter().rev() {
            let e = &self.entries[cur.idx()];
            let mut t = out[cur.idx()];
            if self.is_counted(cur) {
                t.logical += e.logical;
                t.allocated += e.allocated;
            }
            if !e.is_dir() {
                t.files += 1;
            }
            out[cur.idx()] = t;
            if !e.parent.is_none() {
                let p = &mut out[e.parent.idx()];
                p.logical += t.logical;
                p.allocated += t.allocated;
                p.files += t.files;
                p.dirs += t.dirs + u64::from(e.is_dir());
            }
        }
        out
    }

    // ----- mutation ------------------------------------------------------------------------

    fn by_id_insert(&mut self, fid: FileId, id: EntryId) {
        if fid.is_none() {
            return;
        }
        let v = self.by_id.entry(fid).or_default();
        if let Err(pos) = v.binary_search(&id) {
            v.insert(pos, id);
        }
    }
    fn by_id_remove(&mut self, fid: FileId, id: EntryId) {
        if fid.is_none() {
            return;
        }
        if let Some(v) = self.by_id.get_mut(&fid) {
            v.retain(|&x| x != id);
            if v.is_empty() {
                self.by_id.remove(&fid);
            }
        }
    }

    fn push_entry(&mut self, parent: EntryId, name: &str, mut entry: Entry) -> EntryId {
        entry.parent = parent;
        entry.flags.remove(EntryFlags::DELETED);
        let id = EntryId(self.entries.len() as u32);
        self.by_id_insert(entry.file_id, id);
        self.names.push(name.into());
        self.entries.push(entry);
        self.children.push(Vec::new());
        self.children[parent.idx()].push(id);
        self.live += 1;
        id
    }

    /// Remove `top` and its whole subtree. Returns the number of removed entries.
    fn remove_subtree(&mut self, top: EntryId) -> usize {
        let parent = self.entries[top.idx()].parent;
        if !parent.is_none() {
            self.children[parent.idx()].retain(|&c| c != top);
        }
        let mut removed = 0;
        let mut stack = vec![top];
        while let Some(cur) = stack.pop() {
            stack.append(&mut self.children[cur.idx()]);
            let fid = self.entries[cur.idx()].file_id;
            self.by_id_remove(fid, cur);
            self.entries[cur.idx()].flags.insert(EntryFlags::DELETED);
            self.names[cur.idx()] = "".into();
            removed += 1;
        }
        self.live -= removed;
        removed
    }

    fn is_ancestor_or_self(&self, ancestor: EntryId, mut node: EntryId) -> bool {
        loop {
            if node == ancestor {
                return true;
            }
            let p = self.entries[node.idx()].parent;
            if p.is_none() {
                return false;
            }
            node = p;
        }
    }

    /// Apply one change from a feed. Idempotent for `Created`. See `ApplyOutcome`.
    pub fn apply(&mut self, change: &FsChange) -> ApplyOutcome {
        let unlinked = match change {
            FsChange::Deleted { target } => self.resolve(target).and_then(|id| {
                let e = &self.entries[id.idx()];
                (id != EntryId::ROOT && !e.is_dir() && !e.file_id.is_none() && e.nlink >= 2)
                    .then_some((e.file_id, e.nlink))
            }),
            _ => None,
        };
        let out = self.apply_inner(change);
        if let ApplyOutcome::Done(id) = out {
            match change {
                FsChange::Created { entry, .. } if !entry.is_dir() && !entry.file_id.is_none() && entry.nlink >= 2 => {
                    self.set_link_count(entry.file_id, Some(id), entry.nlink);
                }
                FsChange::Deleted { .. } => {
                    if let Some((fid, n)) = unlinked {
                        self.set_link_count(fid, None, n - 1);
                    }
                }
                _ => {}
            }
        }
        out
    }

    fn set_link_count(&mut self, fid: FileId, except: Option<EntryId>, n: u32) {
        let ids: Vec<EntryId> = self.by_id.get(&fid).cloned().unwrap_or_default();
        for o in ids {
            if Some(o) == except {
                continue;
            }
            let e = &mut self.entries[o.idx()];
            e.nlink = n;
            if n > 1 {
                e.flags.insert(EntryFlags::HARDLINKED);
            } else {
                e.flags.remove(EntryFlags::HARDLINKED);
            }
        }
    }

    fn apply_inner(&mut self, change: &FsChange) -> ApplyOutcome {
        match change {
            FsChange::Created { parent, name, entry } => {
                let Some(p) = self.resolve(parent) else { return ApplyOutcome::Unresolved };
                if !self.entries[p.idx()].is_dir() {
                    return ApplyOutcome::Unresolved;
                }
                if let Some(existing) = self.lookup_child(p, name) {
                    // Upsert: refresh in place, keep the slot.
                    let old = self.entries[existing.idx()];
                    let mut new = *entry;
                    new.parent = p;
                    new.flags.remove(EntryFlags::DELETED);
                    if old.is_dir() != new.is_dir() {
                        // Type changed (file replaced by directory or vice versa): replace.
                        self.remove_subtree(existing);
                        let id = self.push_entry(p, name, new);
                        return ApplyOutcome::Done(id);
                    }
                    self.by_id_remove(old.file_id, existing);
                    self.by_id_insert(new.file_id, existing);
                    self.entries[existing.idx()] = new;
                    self.names[existing.idx()] = name.as_str().into();
                    return ApplyOutcome::Done(existing);
                }
                ApplyOutcome::Done(self.push_entry(p, name, *entry))
            }
            FsChange::Deleted { target } => {
                let Some(id) = self.resolve(target) else { return ApplyOutcome::Unresolved };
                if id == EntryId::ROOT {
                    return ApplyOutcome::RescanRequested { scope: None };
                }
                self.remove_subtree(id);
                ApplyOutcome::Done(id)
            }
            FsChange::Renamed { target, new_parent, new_name } => {
                let Some(id) = self.resolve(target) else { return ApplyOutcome::Unresolved };
                let Some(np) = self.resolve(new_parent) else { return ApplyOutcome::Unresolved };
                if id == EntryId::ROOT || !self.entries[np.idx()].is_dir() {
                    return ApplyOutcome::RescanRequested { scope: None };
                }
                if self.is_ancestor_or_self(id, np) {
                    return ApplyOutcome::RescanRequested { scope: Some(np) };
                }
                if let Some(existing) = self.lookup_child(np, new_name) {
                    // Oracle fix (matches the production index): replacing a directory that
                    // contains the moved entry is impossible on a real filesystem.
                    if existing != id && self.is_ancestor_or_self(existing, id) {
                        return ApplyOutcome::RescanRequested { scope: Some(np) };
                    }
                    if existing != id {
                        self.remove_subtree(existing);
                    }
                }
                let old_parent = self.entries[id.idx()].parent;
                self.children[old_parent.idx()].retain(|&c| c != id);
                self.entries[id.idx()].parent = np;
                self.names[id.idx()] = new_name.as_str().into();
                self.children[np.idx()].push(id);
                ApplyOutcome::Done(id)
            }
            FsChange::Resized { target, logical, allocated, modified } => {
                let Some(id) = self.resolve(target) else { return ApplyOutcome::Unresolved };
                let e = &mut self.entries[id.idx()];
                e.logical = *logical;
                e.allocated = *allocated;
                if *modified != 0 {
                    e.modified = *modified;
                }
                ApplyOutcome::Done(id)
            }
            FsChange::AttrsChanged { target, flags, modified } => {
                let Some(id) = self.resolve(target) else { return ApplyOutcome::Unresolved };
                let e = &mut self.entries[id.idx()];
                let keep = e.flags & (EntryFlags::DIR | EntryFlags::DELETED);
                e.flags = (*flags & !(EntryFlags::DIR | EntryFlags::DELETED)) | keep;
                if *modified != 0 {
                    e.modified = *modified;
                }
                ApplyOutcome::Done(id)
            }
            FsChange::RescanNeeded { scope, .. } => {
                let scope = scope.as_ref().and_then(|l| self.resolve(l));
                ApplyOutcome::RescanRequested { scope }
            }
        }
    }

    /// Apply a batch in order.
    pub fn apply_all(&mut self, changes: &[FsChange]) -> ApplySummary {
        let mut s = ApplySummary::default();
        for c in changes {
            match self.apply(c) {
                ApplyOutcome::Done(_) => s.applied += 1,
                ApplyOutcome::Unresolved => s.unresolved += 1,
                ApplyOutcome::RescanRequested { scope } => s.rescans.push(scope),
            }
        }
        s
    }

    /// Drop tombstones and renumber. INVALIDATES every `EntryId` held outside the index:
    /// `meta().generation` is incremented. Returns `old slot -> new EntryId` (`NONE` for
    /// removed slots).
    pub fn compact(&mut self) -> Vec<EntryId> {
        let n = self.entries.len();
        let mut remap = vec![EntryId::NONE; n];
        let mut next = 0u32;
        for i in 0..n {
            if !self.entries[i].flags.contains(EntryFlags::DELETED) {
                remap[i] = EntryId(next);
                next += 1;
            }
        }
        let mut names = Vec::with_capacity(next as usize);
        let mut entries = Vec::with_capacity(next as usize);
        for i in 0..n {
            if remap[i].is_none() {
                continue;
            }
            let mut e = self.entries[i];
            if !e.parent.is_none() {
                e.parent = remap[e.parent.idx()];
            }
            names.push(std::mem::take(&mut self.names[i]));
            entries.push(e);
        }
        let mut meta = self.meta.clone();
        meta.generation = meta.generation.wrapping_add(1);
        let rebuilt = RefIndex::from_parts(self.info.clone(), meta, names, entries)
            .expect("compaction of a valid index stays valid");
        *self = rebuilt;
        remap
    }
}
