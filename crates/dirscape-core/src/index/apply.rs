//! Incremental mutation: `FsChange` application with directory totals kept exact.

use super::*;

impl Index {
    // ----- primitives ----------------------------------------------------------------------

    /// Add `delta` to the totals of directory `d` and every ancestor.
    pub(crate) fn propagate(&mut self, mut d: u32, delta: Delta) {
        if delta.is_zero() {
            return;
        }
        let Cols { parent, dir_bits, dir_cum, d_logical, d_alloc, d_files, d_dirs, .. } =
            &mut self.c;
        let parent = parent.as_slice();
        let (bits, cum) = (dir_bits.as_slice(), dir_cum.as_slice());
        let dl = d_logical.as_mut_slice();
        let da = d_alloc.as_mut_slice();
        let df = d_files.as_mut_slice();
        let dd = d_dirs.as_mut_slice();
        let mut guard = parent.len();
        while d != NONE && guard > 0 {
            let r = rank_raw(bits, cum, d);
            dl[r] = dl[r].wrapping_add(delta.logical);
            da[r] = da[r].wrapping_add(delta.alloc);
            df[r] = df[r].wrapping_add(delta.files);
            dd[r] = dd[r].wrapping_add(delta.dirs);
            d = parent[d as usize];
            guard -= 1;
        }
    }

    /// Change in `x`'s own bytes: its own record (directories) and every ancestor.
    fn adjust_own(&mut self, x: u32, delta: Delta) {
        if self.dir_slot(x) {
            self.propagate(x, delta);
        } else {
            let p = self.parent_slot(x);
            self.propagate(p, delta);
        }
    }

    /// What `x`'s whole subtree adds to its parent's totals.
    fn subtree_delta(&self, x: u32) -> Delta {
        let t = self.totals_of(x);
        Delta {
            logical: t.logical,
            alloc: t.allocated,
            files: t.files as u32,
            dirs: t.dirs as u32 + u32::from(self.dir_slot(x)),
        }
    }

    fn set_flags(&mut self, s: u32, f: u32) {
        self.c.flags.set(s as usize, f);
    }

    fn push_dir_bit(&mut self, is_dir: bool) {
        let s = self.slot_count() - 1; // the slot just pushed
        if s.is_multiple_of(64) {
            let prev = match (self.c.dir_cum.as_slice().last(), self.c.dir_bits.as_slice().last())
            {
                (Some(&c), Some(&b)) => c + b.count_ones(),
                _ => 0,
            };
            self.c.dir_cum.push(prev);
            self.c.dir_bits.push(0);
        }
        if is_dir {
            let w = s >> 6;
            let v = self.c.dir_bits.get(w) | (1u64 << (s & 63));
            self.c.dir_bits.set(w, v);
        }
    }

    /// Room for `extra` more name bytes in the blobs (offsets are u32).
    fn ensure_blob_room(&mut self, extra: usize) -> bool {
        let fits = |me: &Index| me.c.names.len() + extra + 1 < u32::MAX as usize;
        if fits(self) {
            return true;
        }
        let _ = self.reorganize();
        fits(self)
    }

    /// Append a name record to the blob. Returns its (offset, length).
    fn append_record(&mut self, name: &str) -> (u32, u32) {
        let pos = self.c.names.len() as u32;
        self.c.names.extend_from_slice(name.as_bytes());
        self.c.names.push(0);
        (pos, name.len() as u32)
    }

    /// Record `name`'s special fold (or its absence) for slot `s`.
    fn set_special(&mut self, s: u32, name: &str) {
        let f = self.fl(s) & !(F_SPECIAL | F_FOLD_ASCII);
        match special_of(name) {
            Some((fold, adds)) => {
                self.s.special.insert(s, fold);
                self.set_flags(s, f | special_bits(adds));
            }
            None => {
                self.s.special.remove(&s);
                self.set_flags(s, f);
            }
        }
    }

    /// Give an existing slot a new name (appended to the tail).
    fn relocate_name(&mut self, x: u32, name: &str) {
        let span = self.append_record(name);
        if x < self.s.main_slots {
            self.s.renamed.insert(x, span);
            let f = self.fl(x);
            self.set_flags(x, f | F_RELOCATED);
        } else if let Some(t) = self.s.tail_names.get_mut((x - self.s.main_slots) as usize) {
            *t = span;
        }
        self.set_special(x, name);
        self.s.churn += 1;
    }

    fn set_sizes(&mut self, s: u32, logical: u64, allocated: u64) {
        let l = enc_logical(&mut self.s, s, logical);
        let a = enc_alloc(&mut self.s, s, allocated, logical);
        self.c.logical.set(s as usize, l);
        self.c.alloc.set(s as usize, a);
    }

    fn set_fid(&mut self, s: u32, fid: FileId) {
        let old = self.fid_of(s);
        if old == fid {
            return;
        }
        if !old.is_none() && s < self.s.main_slots {
            // `s` may sit in `id_sorted` under `old`: remember the key it is sorted by.
            self.s.id_orig.entry(s).or_insert(old);
        }
        let (lo, h) = enc_fid(&mut self.s, s, fid);
        self.c.fid_lo.set(s as usize, lo);
        self.c.fid_hi.set(s as usize, h);
    }

    fn set_nlink(&mut self, s: u32, n: u32) {
        let bits = enc_nlink(&mut self.s, s, n);
        let f = self.fl(s);
        self.set_flags(s, (f & !F_NLINK) | bits);
    }

    fn set_modified(&mut self, s: u32, t: i64) {
        let code = enc_time(&mut self.s.big_modified, s, t);
        self.c.modified.set(s as usize, code);
    }

    fn group_join(&mut self, fid: FileId, s: u32) {
        let mut m = self.group_members(fid);
        if let Err(pos) = m.binary_search(&EntryId(s)) {
            m.insert(pos, EntryId(s));
        }
        self.s.dirty_groups.insert(fid, m);
        self.s.churn += 1;
    }

    fn group_leave(&mut self, fid: FileId, s: u32) {
        let mut m = self.group_members(fid);
        m.retain(|e| e.0 != s);
        self.s.dirty_groups.insert(fid, m);
        self.s.churn += 1;
    }

    /// Make the lowest live member of `fid`'s group the counted one, moving bytes in totals.
    fn regroup(&mut self, fid: FileId) {
        if fid.is_none() {
            return;
        }
        let members = self.group_members(fid);
        let lowest = members.first().copied();
        for m in members {
            let s = m.0;
            let f = self.fl(s);
            if f & F_DIR != 0 {
                continue;
            }
            let should = Some(m) == lowest;
            let was = f & F_UNCOUNTED == 0;
            if should != was {
                self.set_flags(s, if should { f & !F_UNCOUNTED } else { f | F_UNCOUNTED });
                let d = Delta::bytes(self.logical_of(s), self.alloc_of(s));
                let p = self.parent_slot(s);
                self.propagate(p, if should { d } else { d.neg() });
            }
        }
    }

    fn unlink_child(&mut self, p: u32, x: u32) {
        let r = self.rank(p);
        let c = self.c.d_count.get(r);
        self.c.d_count.set(r, c.saturating_sub(1));
        if let Some(v) = self.s.extra_children.get_mut(&p) {
            v.retain(|&c| c != x);
        }
    }

    fn link_child(&mut self, p: u32, x: u32) {
        let r = self.rank(p);
        let c = self.c.d_count.get(r);
        self.c.d_count.set(r, c + 1);
        self.s.extra_children.entry(p).or_default().push(x);
        self.s.churn += 1;
    }

    fn is_ancestor_or_self(&self, ancestor: u32, mut node: u32) -> bool {
        let mut guard = self.slot_count();
        loop {
            if node == ancestor {
                return true;
            }
            let p = self.parent_slot(node);
            if p == NONE || guard == 0 {
                return false;
            }
            node = p;
            guard -= 1;
        }
    }

    // ----- structural operations -----------------------------------------------------------

    /// Append a new live entry under directory `p`.
    fn push_new(&mut self, p: u32, name: &str, entry: &Entry) -> u32 {
        let s = self.slot_count() as u32;
        let is_dir = entry.is_dir();
        let fid = entry.file_id;
        let mut flags = (entry.flags.0 & F_PUBLIC) | enc_nlink(&mut self.s, s, entry.nlink);
        if !is_dir && !fid.is_none() {
            flags |= F_UNCOUNTED; // contributes nothing until `regroup` says so
        }
        let span = self.append_record(name);
        self.c.parent.push(p);
        self.c.flags.push(flags);
        self.s.tail_names.push(span);
        let l = enc_logical(&mut self.s, s, entry.logical);
        let a = enc_alloc(&mut self.s, s, entry.allocated, entry.logical);
        self.c.logical.push(l);
        self.c.alloc.push(a);
        let m = enc_time(&mut self.s.big_modified, s, entry.modified);
        let c = enc_time(&mut self.s.big_created, s, entry.created);
        self.c.modified.push(m);
        self.c.created.push(c);
        let (lo, h) = enc_fid(&mut self.s, s, fid);
        self.c.fid_lo.push(lo);
        self.c.fid_hi.push(h);
        self.push_dir_bit(is_dir);
        self.set_special(s, name);
        if is_dir {
            let start = self.c.child_list.len() as u32;
            self.c.d_child_start.push(start);
            self.c.d_count.push(0);
            self.c.d_logical.push(entry.logical);
            self.c.d_alloc.push(entry.allocated);
            self.c.d_files.push(0);
            self.c.d_dirs.push(0);
        }
        self.link_child(p, s);
        self.live += 1;
        let (ol, oa) = self.contrib(s);
        self.propagate(
            p,
            Delta { logical: ol, alloc: oa, files: u32::from(!is_dir), dirs: u32::from(is_dir) },
        );
        if !fid.is_none() {
            self.group_join(fid, s);
            self.regroup(fid);
        }
        s
    }

    /// Refresh an existing entry in place (same file/dir type).
    fn upsert(&mut self, x: u32, name: &str, entry: &Entry) {
        let old_fid = self.fid_of(x);
        let new_fid = entry.file_id;
        let is_dir = self.dir_slot(x);
        let (l, a) = self.contrib(x);
        self.adjust_own(x, Delta::bytes(l, a).neg());

        let keep = self.fl(x) & (F_DIR | F_RELOCATED | F_SPECIAL | F_FOLD_ASCII | F_MOVED);
        let mut flags = (entry.flags.0 & F_PUBLIC & !F_DIR) | keep;
        if !is_dir && !new_fid.is_none() {
            flags |= F_UNCOUNTED;
        }
        self.set_flags(x, flags);
        self.set_sizes(x, entry.logical, entry.allocated);
        self.set_modified(x, entry.modified);
        let c = enc_time(&mut self.s.big_created, x, entry.created);
        self.c.created.set(x as usize, c);
        self.set_fid(x, new_fid);
        self.set_nlink(x, entry.nlink);
        if self.name_bytes(x) != name.as_bytes() {
            self.relocate_name(x, name);
        }
        if is_dir || new_fid.is_none() {
            let d = Delta::bytes(self.logical_of(x), self.alloc_of(x));
            self.adjust_own(x, d);
        }
        if old_fid != new_fid && !old_fid.is_none() {
            self.group_leave(old_fid, x);
            self.regroup(old_fid);
        }
        if !new_fid.is_none() {
            if old_fid != new_fid {
                self.group_join(new_fid, x);
            }
            self.regroup(new_fid);
        }
    }

    /// Remove `top` and its whole subtree. Returns the number of removed entries.
    fn remove_subtree(&mut self, top: u32) -> usize {
        let delta = self.subtree_delta(top);
        let p = self.parent_slot(top);
        if p != NONE {
            self.propagate(p, delta.neg());
            self.unlink_child(p, top);
        }
        let mut fids: Vec<(FileId, u32)> = Vec::new();
        let mut removed = 0usize;
        let mut stack = vec![top];
        while let Some(cur) = stack.pop() {
            if self.dir_slot(cur) {
                stack.extend(self.children(EntryId(cur)).map(|c| c.0));
                self.s.extra_children.remove(&cur);
            }
            let f = self.fid_of(cur);
            if !f.is_none() {
                fids.push((f, cur));
            }
            let fl = self.fl(cur);
            self.set_flags(cur, fl | F_DELETED);
            self.s.special.remove(&cur);
            self.s.renamed.remove(&cur);
            removed += 1;
        }
        self.live -= removed;
        self.s.churn += removed;
        for &(f, s) in &fids {
            self.group_leave(f, s);
        }
        fids.sort_unstable();
        fids.dedup_by_key(|(f, _)| *f);
        for (f, _) in fids {
            self.regroup(f);
        }
        removed
    }

    // ----- FsChange --------------------------------------------------------------------------

    /// Apply one change from a feed. Idempotent for `Created`. See `ApplyOutcome`.
    pub fn apply(&mut self, change: &FsChange) -> ApplyOutcome {
        // Feeds report link(2)/unlink(2) for the one name that changed, never for the other
        // names of the same file. Carry the new link count over to them here.
        let unlinked = match change {
            FsChange::Deleted { target } => self.resolve(target).and_then(|id| {
                let x = id.0;
                let fid = self.fid_of(x);
                (id != EntryId::ROOT && !self.dir_slot(x) && !fid.is_none() && self.nlink_of(x) >= 2)
                    .then(|| (fid, self.nlink_of(x)))
            }),
            _ => None,
        };
        let out = self.apply_inner(change);
        if let ApplyOutcome::Done(id) = out {
            match change {
                FsChange::Created { entry, .. } if !entry.is_dir() && !entry.file_id.is_none() && entry.nlink >= 2 => {
                    self.set_link_count(entry.file_id, Some(id.0), entry.nlink);
                }
                FsChange::Deleted { .. } => {
                    if let Some((fid, n)) = unlinked {
                        self.set_link_count(fid, None, n - 1);
                    }
                }
                _ => {}
            }
        }
        self.maybe_reorganize();
        out
    }

    /// Set the link count of every live name of `fid` except `except`, and keep `HARDLINKED` in
    /// step with it (set above one link, cleared at one).
    fn set_link_count(&mut self, fid: FileId, except: Option<u32>, n: u32) {
        let ids: Vec<EntryId> = self.links_of(fid).to_vec();
        for o in ids {
            if Some(o.0) == except {
                continue;
            }
            self.set_nlink(o.0, n);
            let f = self.fl(o.0);
            let h = EntryFlags::HARDLINKED.0;
            self.set_flags(o.0, if n > 1 { f | h } else { f & !h });
        }
    }

    fn apply_inner(&mut self, change: &FsChange) -> ApplyOutcome {
        match change {
            FsChange::Created { parent, name, entry } => {
                let Some(p) = self.resolve(parent) else { return ApplyOutcome::Unresolved };
                if !self.dir_slot(p.0) {
                    return ApplyOutcome::Unresolved;
                }
                if self.slot_count() >= (u32::MAX - 2) as usize || !self.ensure_blob_room(name.len())
                {
                    return ApplyOutcome::RescanRequested { scope: None };
                }
                if let Some(existing) = self.lookup_child(p, name) {
                    if self.dir_slot(existing.0) != entry.is_dir() {
                        // Type changed (file replaced by directory or vice versa): replace.
                        self.remove_subtree(existing.0);
                        return ApplyOutcome::Done(EntryId(self.push_new(p.0, name, entry)));
                    }
                    self.upsert(existing.0, name, entry);
                    return ApplyOutcome::Done(existing);
                }
                ApplyOutcome::Done(EntryId(self.push_new(p.0, name, entry)))
            }
            FsChange::Deleted { target } => {
                let Some(id) = self.resolve(target) else { return ApplyOutcome::Unresolved };
                if id == EntryId::ROOT {
                    return ApplyOutcome::RescanRequested { scope: None };
                }
                self.remove_subtree(id.0);
                ApplyOutcome::Done(id)
            }
            FsChange::Renamed { target, new_parent, new_name } => {
                let Some(id) = self.resolve(target) else { return ApplyOutcome::Unresolved };
                let Some(np) = self.resolve(new_parent) else { return ApplyOutcome::Unresolved };
                if id == EntryId::ROOT || !self.dir_slot(np.0) {
                    return ApplyOutcome::RescanRequested { scope: None };
                }
                if self.is_ancestor_or_self(id.0, np.0) {
                    return ApplyOutcome::RescanRequested { scope: Some(np) };
                }
                if !self.ensure_blob_room(new_name.len()) {
                    return ApplyOutcome::RescanRequested { scope: None };
                }
                if let Some(existing) = self.lookup_child(np, new_name)
                    && existing != id {
                        if self.is_ancestor_or_self(existing.0, id.0) {
                            return ApplyOutcome::RescanRequested { scope: Some(np) };
                        }
                        self.remove_subtree(existing.0);
                    }
                let x = id.0;
                let old_parent = self.parent_slot(x);
                if old_parent != np.0 {
                    let d = self.subtree_delta(x);
                    self.propagate(old_parent, d.neg());
                    self.propagate(np.0, d);
                    self.unlink_child(old_parent, x);
                    let f = self.fl(x);
                    self.set_flags(x, f | F_MOVED);
                    self.c.parent.set(x as usize, np.0);
                    self.link_child(np.0, x);
                }
                if self.name_bytes(x) != new_name.as_bytes() {
                    self.relocate_name(x, new_name);
                }
                ApplyOutcome::Done(id)
            }
            FsChange::Resized { target, logical, allocated, modified } => {
                let Some(id) = self.resolve(target) else { return ApplyOutcome::Unresolved };
                let x = id.0;
                let (bl, ba) = self.contrib(x);
                self.set_sizes(x, *logical, *allocated);
                if *modified != 0 {
                    self.set_modified(x, *modified);
                }
                let (al, aa) = self.contrib(x);
                self.adjust_own(x, Delta::bytes(al, aa).minus(Delta::bytes(bl, ba)));
                ApplyOutcome::Done(id)
            }
            FsChange::AttrsChanged { target, flags, modified } => {
                let Some(id) = self.resolve(target) else { return ApplyOutcome::Unresolved };
                let x = id.0;
                let keep = self.fl(x) & (F_DIR | F_DELETED | F_INTERNAL | F_NLINK);
                self.set_flags(x, (flags.0 & F_PUBLIC & !F_DIR) | keep);
                if *modified != 0 {
                    self.set_modified(x, *modified);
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
}
