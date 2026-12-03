//! Building, reorganizing, compacting and validating the column layout.

use super::*;
use rayon::prelude::*;

/// Write the folded form of `name` into `out` (same byte length as `name`). Returns the real
/// fold when it cannot be stored in place (length changes, or the name contains NUL); `out` is
/// then filled with `0xFF`, which never occurs in UTF-8 and so never matches a search needle.
pub(crate) fn fold_record(name: &str, out: &mut [u8]) -> Option<Box<str>> {
    let b = name.as_bytes();
    debug_assert_eq!(b.len(), out.len());
    if memchr::memchr(0, b).is_none() {
        if b.is_ascii() {
            for (o, &c) in out.iter_mut().zip(b) {
                *o = c.to_ascii_lowercase();
            }
            return None;
        }
        let f = fold_name(name);
        if f.len() == b.len() {
            out.copy_from_slice(f.as_bytes());
            return None;
        }
        out.fill(0xFF);
        return Some(f.into_boxed_str());
    }
    out.fill(0xFF);
    Some(fold_name(name).into_boxed_str())
}

pub(crate) struct Blobs {
    pub name_off: Vec<u32>,
    pub names: Vec<u8>,
    pub folded: Vec<u8>,
    pub special: Vec<(u32, Box<str>)>,
}

const CHUNK: usize = 1 << 15;

/// Normalized (slot-ordered) layout parts; see `Index::normalized_parts`.
pub(crate) struct NormParts {
    pub flags: Vec<u32>,
    pub name_off: Vec<u32>,
    pub names: Vec<u8>,
    pub folded: Vec<u8>,
    pub child_list: Vec<u32>,
    pub child_start: Vec<u32>,
    pub child_len: Vec<u32>,
    pub id_sorted: Vec<EntryId>,
    pub special: HashMap<u32, Box<str>>,
}

/// Lay out `n` names (slot order) as `\0name\0name\0...` twice (original and folded).
pub(crate) fn build_blobs<'a, F>(n: usize, name_of: F) -> Result<Blobs>
where
    F: Fn(usize) -> &'a str + Sync,
{
    let mut name_off = Vec::with_capacity(n);
    let mut pos: u64 = 1;
    for i in 0..n {
        name_off.push(pos as u32);
        pos += name_of(i).len() as u64 + 1;
        if pos > u64::from(u32::MAX) {
            return Err(Error::Build("entry names exceed 4 GiB in total".into()));
        }
    }
    let total = pos as usize;
    let mut names = vec![0u8; total];
    let mut folded = vec![0u8; total];

    let mut parts = Vec::with_capacity(n / CHUNK + 1);
    {
        let mut rest_n: &mut [u8] = &mut names[..];
        let mut rest_f: &mut [u8] = &mut folded[..];
        let mut base = 0usize;
        let mut s = 0usize;
        while s < n {
            let e = (s + CHUNK).min(n);
            let start = name_off[s] as usize;
            let end = if e < n { name_off[e] as usize } else { total };
            let (_, rn) = std::mem::take(&mut rest_n).split_at_mut(start - base);
            let (cn, rn) = rn.split_at_mut(end - start);
            let (_, rf) = std::mem::take(&mut rest_f).split_at_mut(start - base);
            let (cf, rf) = rf.split_at_mut(end - start);
            rest_n = rn;
            rest_f = rf;
            base = end;
            parts.push((s, e, start, cn, cf));
            s = e;
        }
    }
    let name_off_ref = &name_off;
    let special: Vec<(u32, Box<str>)> = parts
        .into_par_iter()
        .flat_map_iter(|(s, e, start, cn, cf)| {
            let mut sp = Vec::new();
            for i in s..e {
                let nm = name_of(i);
                let o = name_off_ref[i] as usize - start;
                let l = nm.len();
                cn[o..o + l].copy_from_slice(nm.as_bytes());
                if let Some(f) = fold_record(nm, &mut cf[o..o + l]) {
                    sp.push((i as u32, f));
                }
            }
            sp
        })
        .collect();
    Ok(Blobs { name_off, names, folded, special })
}

/// Rank structure for the DIR bits of `flags`. Returns (bits, cum, number of directories).
pub(crate) fn build_rank(flags: &[u32]) -> (Vec<u64>, Vec<u32>, usize) {
    let words = flags.len().div_ceil(64);
    let mut bits = vec![0u64; words];
    for (i, f) in flags.iter().enumerate() {
        if f & F_DIR != 0 {
            bits[i >> 6] |= 1 << (i & 63);
        }
    }
    let mut cum = Vec::with_capacity(words);
    let mut acc = 0u32;
    for w in &bits {
        cum.push(acc);
        acc += w.count_ones();
    }
    (bits, cum, acc as usize)
}

/// CSR children lists of every directory from the parent column (live slots only, ascending).
pub(crate) fn build_csr(
    parent: &[u32],
    flags: &[u32],
    bits: &[u64],
    cum: &[u32],
    ndirs: usize,
) -> (Vec<u32>, Vec<u32>, Vec<u32>) {
    let mut cnt = vec![0u32; ndirs];
    let mut prank = vec![0u32; 0];
    prank.reserve(parent.len());
    for s in 0..parent.len() {
        let r = if s == 0 || flags[s] & F_DELETED != 0 {
            u32::MAX
        } else {
            rank_raw(bits, cum, parent[s]) as u32
        };
        prank.push(r);
        if r != u32::MAX {
            cnt[r as usize] += 1;
        }
    }
    let mut start = Vec::with_capacity(ndirs);
    let mut acc = 0u32;
    for &c in &cnt {
        start.push(acc);
        acc += c;
    }
    let mut fill = start.clone();
    let mut list = vec![0u32; acc as usize];
    for (s, &r) in prank.iter().enumerate() {
        if r != u32::MAX {
            let f = &mut fill[r as usize];
            list[*f as usize] = s as u32;
            *f += 1;
        }
    }
    (list, start, cnt)
}

impl Index {
    /// Build a fresh index (no tombstones) from encoded columns and a name source.
    pub(crate) fn assemble<'a, F>(
        info: VolumeInfo,
        meta: IndexMeta,
        raw: RawCols,
        name_of: F,
    ) -> Result<Index>
    where
        F: Fn(usize) -> &'a str + Sync,
    {
        let n = raw.parent.len();
        let blobs = build_blobs(n, name_of)?;
        let RawCols {
            parent,
            mut flags,
            logical,
            alloc,
            modified,
            created,
            fid_lo,
            fid_hi,
            nlink,
            mut side,
        } = raw;
        for (s, f) in blobs.special {
            flags[s as usize] |= F_SPECIAL;
            side.special.insert(s, f);
        }
        let (bits, cum, ndirs) = build_rank(&flags);
        let (child_list, start, cnt) = build_csr(&parent, &flags, &bits, &cum, ndirs);
        side.main_slots = n as u32;
        side.main_end = blobs.names.len() as u32;
        let mut idx = Index {
            info,
            meta,
            c: Cols {
                parent: parent.into(),
                flags: flags.into(),
                name_off: blobs.name_off.into(),
                logical: logical.into(),
                alloc: alloc.into(),
                modified: modified.into(),
                created: created.into(),
                fid_lo: fid_lo.into(),
                fid_hi: fid_hi.into(),
                nlink: nlink.into(),
                child_list: child_list.into(),
                id_sorted: Col::default(),
                names: blobs.names.into(),
                folded: blobs.folded.into(),
                dir_bits: bits.into(),
                dir_cum: cum.into(),
                d_child_start: start.into(),
                d_child_len: cnt.clone().into(),
                d_count: cnt.into(),
                d_logical: vec![0u64; ndirs].into(),
                d_alloc: vec![0u64; ndirs].into(),
                d_files: vec![0u32; ndirs].into(),
                d_dirs: vec![0u32; ndirs].into(),
            },
            s: side,
            live: n,
        };
        idx.c.id_sorted = idx.build_id_sorted().into();
        idx.mark_uncounted_from_runs();
        idx.recompute_totals();
        Ok(idx)
    }

    /// Live slots with a file id, sorted by (file id, slot).
    pub(crate) fn build_id_sorted(&self) -> Vec<EntryId> {
        let n = self.slot_count();
        let mut keyed: Vec<(u64, u64, u32)> = (0..n as u32)
            .into_par_iter()
            .filter_map(|s| {
                if !self.live_slot(s) {
                    return None;
                }
                let f = self.fid_of(s);
                (!f.is_none()).then_some((f.lo, f.hi, s))
            })
            .collect();
        keyed.par_sort_unstable();
        keyed.into_iter().map(|k| EntryId(k.2)).collect()
    }

    /// Set `F_UNCOUNTED` on every non-directory group member except the group's lowest slot.
    fn mark_uncounted_from_runs(&mut self) {
        let ids: Vec<u32> = self.c.id_sorted.as_slice().iter().map(|e| e.0).collect();
        let mut i = 0;
        while i < ids.len() {
            let key = self.fid_of(ids[i]);
            let mut j = i + 1;
            while j < ids.len() && self.fid_of(ids[j]) == key {
                j += 1;
            }
            for (k, &s) in ids[i..j].iter().enumerate() {
                let f = self.c.flags.get(s as usize);
                let f = if k == 0 || f & F_DIR != 0 { f & !F_UNCOUNTED } else { f | F_UNCOUNTED };
                self.c.flags.set(s as usize, f);
            }
            i = j;
        }
    }

    /// Live slots in preorder (parents before children) following the child lists.
    pub(crate) fn preorder(&self) -> Vec<u32> {
        let mut order = Vec::with_capacity(self.live);
        let mut stack = vec![0u32];
        while let Some(s) = stack.pop() {
            order.push(s);
            if order.len() > self.slot_count() {
                break; // corrupt child lists; validation reports it
            }
            if self.dir_slot(s) {
                stack.extend(self.children(EntryId(s)).map(|c| c.0));
            }
        }
        order
    }

    /// Recompute every directory total from scratch (bottom-up over the tree).
    pub(crate) fn recompute_totals(&mut self) {
        let t = self.computed_totals();
        self.c.d_logical = t.0.into();
        self.c.d_alloc = t.1.into();
        self.c.d_files = t.2.into();
        self.c.d_dirs = t.3.into();
    }

    /// Directory totals computed from scratch: (logical, alloc, files, dirs) per dir rank.
    pub(crate) fn computed_totals(&self) -> (Vec<u64>, Vec<u64>, Vec<u32>, Vec<u32>) {
        let nd = self.c.d_count.len();
        let mut dl = vec![0u64; nd];
        let mut da = vec![0u64; nd];
        let mut df = vec![0u32; nd];
        let mut dd = vec![0u32; nd];
        let order = self.preorder();
        for &s in order.iter().rev() {
            let (l, a, f, d) = if self.dir_slot(s) {
                let r = self.rank(s);
                let (ol, oa) = (self.logical_of(s), self.alloc_of(s));
                dl[r] = dl[r].wrapping_add(ol);
                da[r] = da[r].wrapping_add(oa);
                (dl[r], da[r], df[r], dd[r].wrapping_add(1))
            } else {
                let (l, a) = self.contrib(s);
                (l, a, 1, 0)
            };
            if s == 0 {
                continue;
            }
            let p = self.parent_slot(s);
            let rp = self.rank(p);
            dl[rp] = dl[rp].wrapping_add(l);
            da[rp] = da[rp].wrapping_add(a);
            df[rp] = df[rp].wrapping_add(f);
            dd[rp] = dd[rp].wrapping_add(d);
        }
        (dl, da, df, dd)
    }

    /// Churn above which `apply` reorganizes.
    pub(crate) fn churn_limit(&self) -> usize {
        (self.slot_count() / 8).max(1 << 16)
    }

    pub(crate) fn maybe_reorganize(&mut self) {
        if self.s.churn > self.churn_limit() {
            // Only fails when names exceed 4 GiB, which `apply` guards against.
            let _ = self.reorganize();
        }
    }

    /// Blobs, flags, child lists and the file-id list rebuilt in slot order (what `reorganize`
    /// installs and what `store` writes), computed without changing `self`.
    pub(crate) fn normalized_parts(&self) -> Result<NormParts> {
        let n = self.slot_count();
        let blobs = build_blobs(n, |i| if self.live_slot(i as u32) { self.name_str(i as u32) } else { "" })?;
        let mut flags = self.c.flags.as_slice().to_vec();
        for f in flags.iter_mut() {
            *f &= !(F_RELOCATED | F_MOVED | F_SPECIAL);
        }
        let mut special = HashMap::with_capacity(blobs.special.len());
        for (s, f) in blobs.special {
            flags[s as usize] |= F_SPECIAL;
            special.insert(s, f);
        }
        let ndirs = self.c.d_count.len();
        let (child_list, child_start, child_len) = build_csr(
            self.c.parent.as_slice(),
            &flags,
            self.c.dir_bits.as_slice(),
            self.c.dir_cum.as_slice(),
            ndirs,
        );
        Ok(NormParts {
            flags,
            name_off: blobs.name_off,
            names: blobs.names,
            folded: blobs.folded,
            child_list,
            child_start,
            child_len,
            id_sorted: self.build_id_sorted(),
            special,
        })
    }

    /// True when `s` is a live slot (for filtering side maps).
    fn live_key(&self, s: u32) -> bool {
        (s as usize) < self.slot_count() && self.c.flags.get(s as usize) & F_DELETED == 0
    }

    /// Side map entries of live slots only.
    pub(crate) fn live_side<V: Copy>(&self, m: &HashMap<u32, V>) -> HashMap<u32, V> {
        m.iter().filter(|(k, _)| self.live_key(**k)).map(|(k, v)| (*k, *v)).collect()
    }

    /// Rewrite name blobs, child lists and the file-id list in slot order, dropping garbage.
    /// Keeps every `EntryId`.
    pub(crate) fn reorganize(&mut self) -> Result<()> {
        let n = self.slot_count();
        let p = self.normalized_parts()?;
        self.c.flags = p.flags.into();
        self.c.name_off = p.name_off.into();
        self.c.names = p.names.into();
        self.c.folded = p.folded.into();
        self.c.child_list = p.child_list.into();
        self.c.d_child_start = p.child_start.into();
        self.c.d_child_len = p.child_len.clone().into();
        self.c.d_count = p.child_len.into();
        self.c.id_sorted = p.id_sorted.into();
        self.s.special = p.special;
        self.s.main_slots = n as u32;
        self.s.main_end = self.c.names.len() as u32;
        self.s.renamed.clear();
        self.s.tail_owner.clear();
        self.s.extra_children.clear();
        self.s.dirty_groups.clear();
        self.s.id_orig.clear();
        self.s.big_logical = self.live_side(&self.s.big_logical);
        self.s.big_alloc = self.live_side(&self.s.big_alloc);
        self.s.big_nlink = self.live_side(&self.s.big_nlink);
        self.s.big_hi = self.live_side(&self.s.big_hi);
        self.s.churn = 0;
        Ok(())
    }

    /// True when blobs, child lists and the id list are in slot order with no pending churn.
    pub(crate) fn is_normalized(&self) -> bool {
        self.s.main_slots as usize == self.slot_count()
            && self.s.tail_owner.is_empty()
            && self.s.renamed.is_empty()
            && self.s.extra_children.is_empty()
            && self.s.dirty_groups.is_empty()
            && self.s.id_orig.is_empty()
            && self.s.churn == 0
    }

    /// Drop tombstones and renumber. INVALIDATES every `EntryId` held outside the index:
    /// `meta().generation` is incremented. Returns `old slot -> new EntryId` (`NONE` for
    /// removed slots).
    pub fn compact(&mut self) -> Vec<EntryId> {
        let n = self.slot_count();
        let mut remap = vec![EntryId::NONE; n];
        let mut old_of: Vec<u32> = Vec::with_capacity(self.live);
        for s in 0..n as u32 {
            if self.live_slot(s) {
                remap[s as usize] = EntryId(old_of.len() as u32);
                old_of.push(s);
            }
        }
        let m = old_of.len();
        let mut raw = RawCols::with_capacity(m);
        raw.side.hi_table = self.s.hi_table.clone();
        raw.side.hi_lookup = self.s.hi_lookup.clone();
        for (j, &s) in old_of.iter().enumerate() {
            let j = j as u32;
            let si = s as usize;
            let p = self.c.parent.get(si);
            raw.parent.push(if p == NONE { NONE } else { remap[p as usize].0 });
            raw.flags.push(self.c.flags.get(si) & !(F_INTERNAL));
            let l = self.c.logical.get(si);
            if l == LOG_BIG {
                raw.side.big_logical.insert(j, self.logical_of(s));
            }
            raw.logical.push(l);
            let a = self.c.alloc.get(si);
            if a == ALLOC_BIG {
                raw.side.big_alloc.insert(j, self.alloc_of(s));
            }
            raw.alloc.push(a);
            raw.modified.push(self.c.modified.get(si));
            raw.created.push(self.c.created.get(si));
            raw.fid_lo.push(self.c.fid_lo.get(si));
            let h = self.c.fid_hi.get(si);
            if h == HI_BIG {
                raw.side.big_hi.insert(j, self.fid_of(s).hi);
            }
            raw.fid_hi.push(h);
            let nl = self.c.nlink.get(si);
            if nl == NLINK_BIG {
                raw.side.big_nlink.insert(j, self.nlink_of(s));
            }
            raw.nlink.push(nl);
        }
        let mut meta = self.meta.clone();
        meta.generation = meta.generation.wrapping_add(1);
        let rebuilt = {
            let me = &*self;
            Index::assemble(me.info.clone(), meta, raw, |j| me.name_str(old_of[j]))
        };
        match rebuilt {
            Ok(idx) => {
                *self = idx;
                remap
            }
            // Cannot happen (the same names fit before); keep the index as it is.
            Err(_) => (0..n as u32)
                .map(|s| if self.live_slot(s) { EntryId(s) } else { EntryId::NONE })
                .collect(),
        }
    }

    /// Full structural check of an index read from disk. Never panics on bad data.
    pub(crate) fn validate(&self) -> Result<()> {
        let bad = |m: &str| Err(Error::Corrupt(m.to_string()));
        let n = self.slot_count();
        let c = &self.c;
        if n == 0 || n >= (u32::MAX - 2) as usize {
            return bad("slot count out of range");
        }
        for len in [
            c.flags.len(),
            c.name_off.len(),
            c.logical.len(),
            c.alloc.len(),
            c.modified.len(),
            c.created.len(),
            c.fid_lo.len(),
            c.fid_hi.len(),
            c.nlink.len(),
        ] {
            if len != n {
                return bad("column length mismatch");
            }
        }
        let flags = c.flags.as_slice();
        let parent = c.parent.as_slice();
        if parent[0] != NONE || flags[0] & F_DIR == 0 || flags[0] & F_DELETED != 0 {
            return bad("slot 0 is not a live root directory");
        }
        // Rank structure.
        let (bits, cum, ndirs) = build_rank(flags);
        if c.dir_bits.as_slice() != bits.as_slice() || c.dir_cum.as_slice() != cum.as_slice() {
            return bad("directory rank structure mismatch");
        }
        for len in [
            c.d_child_start.len(),
            c.d_child_len.len(),
            c.d_count.len(),
            c.d_logical.len(),
            c.d_alloc.len(),
            c.d_files.len(),
            c.d_dirs.len(),
        ] {
            if len != ndirs {
                return bad("directory column length mismatch");
            }
        }
        // Parents.
        let mut live = 0usize;
        for s in 0..n {
            if flags[s] & F_DELETED != 0 {
                continue;
            }
            if flags[s] & (F_RELOCATED | F_MOVED) != 0 {
                return bad("stale layout flags");
            }
            live += 1;
            if s == 0 {
                continue;
            }
            let p = parent[s] as usize;
            if p >= n || flags[p] & (F_DELETED | F_DIR) != F_DIR {
                return Err(Error::Corrupt(format!("entry {s} has an invalid parent")));
            }
        }
        if live != self.live {
            return bad("live count mismatch");
        }
        // Names: monotonic offsets into well-formed blobs.
        let names = c.names.as_slice();
        let folded = c.folded.as_slice();
        if names.len() != folded.len()
            || names.len() != self.s.main_end as usize
            || names.is_empty()
            || self.s.main_slots as usize != n
        {
            return bad("name blob size mismatch");
        }
        if std::str::from_utf8(names).is_err() {
            return bad("names are not UTF-8");
        }
        if memchr::memchr_iter(0, folded).count() != n + 1 || folded[folded.len() - 1] != 0 {
            return bad("name blob separators");
        }
        let offs = c.name_off.as_slice();
        let mut prev = 0usize;
        for &o in offs {
            let o = o as usize;
            if o <= prev || o >= names.len() || folded[o - 1] != 0 || names[o - 1] != 0 {
                return bad("name offsets");
            }
            prev = o;
        }
        for (s, f) in flags.iter().enumerate() {
            if f & F_SPECIAL != 0 && f & F_DELETED == 0 && !self.s.special.contains_key(&(s as u32))
            {
                return bad("missing special fold");
            }
        }
        // Child lists: every live non-root slot listed exactly once, under its parent.
        let list = c.child_list.as_slice();
        let mut seen = vec![false; n];
        let mut listed = 0usize;
        let mut r = 0usize;
        for s in 0..n {
            if flags[s] & F_DIR == 0 {
                continue;
            }
            let st = c.d_child_start.get(r) as usize;
            let ln = c.d_child_len.get(r) as usize;
            let Some(kids) = list.get(st..st.saturating_add(ln)) else {
                return bad("child range out of bounds");
            };
            if flags[s] & F_DELETED == 0 && c.d_count.get(r) as usize != ln {
                return bad("child count mismatch");
            }
            for &k in kids {
                let k = k as usize;
                if k >= n || seen[k] || parent[k] as usize != s || flags[k] & F_DELETED != 0 {
                    return bad("child list entry");
                }
                seen[k] = true;
                listed += 1;
            }
            r += 1;
        }
        if listed + 1 != live {
            return bad("child lists do not cover every entry");
        }
        // Reachability from the root (rules out parent cycles).
        if self.preorder().len() != live {
            return bad("entries unreachable from the root");
        }
        // File-id list: sorted, live, complete; hard-link flags consistent.
        let ids = c.id_sorted.as_slice();
        let mut with_id = 0usize;
        for s in 0..n {
            if flags[s] & F_DELETED == 0 {
                if !self.fid_of(s as u32).is_none() {
                    with_id += 1;
                } else if flags[s] & F_UNCOUNTED != 0 {
                    return bad("hard link flag without a file id");
                }
            }
        }
        if ids.len() != with_id {
            return bad("file id list size");
        }
        let mut prev: Option<(FileId, u32)> = None;
        for e in ids {
            let s = e.0;
            if s as usize >= n || flags[s as usize] & F_DELETED != 0 {
                return bad("file id list entry");
            }
            let key = (self.fid_of(s), s);
            let first_of_group = prev.is_none_or(|p| p.0 != key.0);
            if prev.is_some_and(|p| p >= key) {
                return bad("file id list order");
            }
            let f = flags[s as usize];
            let want_uncounted = !first_of_group && f & F_DIR == 0;
            if (f & F_UNCOUNTED != 0) != want_uncounted {
                return bad("hard link flags");
            }
            prev = Some(key);
        }
        // Totals.
        let (dl, da, df, dd) = self.computed_totals();
        if c.d_logical.as_slice() != dl.as_slice()
            || c.d_alloc.as_slice() != da.as_slice()
            || c.d_files.as_slice() != df.as_slice()
            || c.d_dirs.as_slice() != dd.as_slice()
        {
            // Dead directories keep stale totals; compare live ones only.
            let mut r = 0usize;
            for s in 0..n {
                if flags[s] & F_DIR == 0 {
                    continue;
                }
                if flags[s] & F_DELETED == 0
                    && (c.d_logical.get(r) != dl[r]
                        || c.d_alloc.get(r) != da[r]
                        || c.d_files.get(r) != df[r]
                        || c.d_dirs.get(r) != dd[r])
                {
                    return bad("directory totals");
                }
                r += 1;
            }
        }
        Ok(())
    }
}
