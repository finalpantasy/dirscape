//! The in-memory index: struct-of-arrays columns, shared name blobs, incremental totals.
//!
//! # Layout
//!
//! Every slot (`EntryId`) has one value in each per-slot column: parent (u32), flags (u32),
//! name offset (u32), logical size (u32, big values in a side map), allocated size (u32 in
//! 512-byte units or "same as logical", odd values in a side map), modified and created times
//! (i64), file id (u64 + u16 index into a table of high words), link count (u8, big values in a
//! side map), one slot in the children list (u32) and one in the file-id list (u32). That is 55
//! bytes per entry plus about 32 bytes per directory for its totals and child range.
//!
//! Names live once in `names` (`\0name\0name\0...`, UTF-8) and once case-folded in `folded`
//! with the SAME byte layout, so one offset serves both and search can run `memmem` straight over
//! the folded blob (`\0` separators make prefix/suffix/exact needles possible). Names whose fold
//! changes byte length (rare Unicode) carry `F_SPECIAL`: their folded record is `0xFF` filler and
//! the real fold is in a side map.
//!
//! # Mutation without renumbering
//!
//! `apply` keeps `EntryId`s stable. New slots are appended; deleted slots become tombstones.
//! New and renamed names are appended to the "tail" of the blobs; moved entries are listed in a
//! per-directory overflow; changed hard-link groups go to a side map. When this churn passes a
//! threshold, `reorganize` rewrites blobs, child lists and the file-id list in slot order (still
//! no renumbering). `compact` drops tombstones and renumbers.
//!
//! # Totals
//!
//! Each directory stores its subtree totals; every change walks the parent chain once. Hard
//! links: entries sharing a non-NONE `FileId` form a group; only the lowest live `EntryId` of the
//! group contributes bytes (`F_UNCOUNTED` marks the others). Directories always count.

use crate::change::{FsChange, Locator};
use crate::col::Col;
use crate::entry::{Entry, IndexMeta, VolumeInfo};
use crate::error::{Error, Result};
use crate::ids::{EntryFlags, EntryId, FileId};
use crate::util::fold_name;
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

mod apply;
mod layout;
#[cfg(test)]
pub(crate) mod proptests;
#[cfg(test)]
mod reference;

pub(crate) use layout::fold_record;

/// Aggregate over a subtree. Hard-linked files contribute bytes once (see `Index::is_counted`).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    /// Sum of logical sizes, including the queried entry itself.
    pub logical: u64,
    /// Sum of allocated (on-disk) sizes, including the queried entry itself.
    pub allocated: u64,
    /// Number of non-directory entries in the subtree (every name counts, including extra
    /// hard-link names; only the BYTES are deduplicated).
    pub files: u64,
    /// Number of directories in the subtree, EXCLUDING the queried entry itself.
    pub dirs: u64,
}

/// What `Index::apply` did with one change.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// Applied; the entry that was created/updated/removed/moved (for a delete, the removed
    /// subtree's top slot, now a tombstone).
    Done(EntryId),
    /// The target (or the new parent) is not in the index. The change was ignored; if this
    /// happens often the caller should request a rescan of the affected directory.
    Unresolved,
    /// The feed asked for a rescan (or the change could not be applied safely). `scope` is the
    /// directory to rescan, `None` = everything.
    RescanRequested { scope: Option<EntryId> },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApplySummary {
    pub applied: usize,
    pub unresolved: usize,
    /// Scopes for which a rescan was requested (`None` = whole index). Empty = none needed.
    pub rescans: Vec<Option<EntryId>>,
}

/// Where an index's memory goes (see `Index::memory_usage`). Byte counts.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct MemoryUsage {
    /// Per-slot and per-directory columns in use (excluding names), wherever they live.
    pub columns: usize,
    /// Both name blobs (original + case-folded) in use.
    pub names: usize,
    /// Estimated side tables (big values, overflow lists, pending changes).
    pub side: usize,
    /// Heap reserved by columns and blobs (capacity, not just use) plus `side`.
    pub heap: usize,
    /// Bytes served from the private file mapping (resident only when touched).
    pub mapped: usize,
    /// Allocated slots (including tombstones).
    pub slots: usize,
}

impl MemoryUsage {
    /// `columns / slots`: the "bytes per entry" figure, names excluded.
    pub fn column_bytes_per_entry(&self) -> f64 {
        if self.slots == 0 { 0.0 } else { self.columns as f64 / self.slots as f64 }
    }
}

// ---------------------------------------------------------------------------------------------
// Internal flag bits and encodings
// ---------------------------------------------------------------------------------------------

pub(crate) const F_DIR: u32 = EntryFlags::DIR.0;
pub(crate) const F_DELETED: u32 = EntryFlags::DELETED.0;
/// A hard-link name that is not the counted one (its bytes are not in any total).
pub(crate) const F_UNCOUNTED: u32 = 1 << 30;
/// A main-region slot whose current name lives in the tail (`Side::renamed`).
pub(crate) const F_RELOCATED: u32 = 1 << 29;
/// Folded name is not byte-length-preserving; real fold in `Side::special`.
pub(crate) const F_SPECIAL: u32 = 1 << 28;
/// Moved to another directory since the last reorganize (base child list entry is stale).
pub(crate) const F_MOVED: u32 = 1 << 27;
pub(crate) const F_INTERNAL: u32 = F_UNCOUNTED | F_RELOCATED | F_SPECIAL | F_MOVED;
/// Bits a scanner or feed may set (everything except the internal ones and DELETED).
pub(crate) const F_PUBLIC: u32 = !(F_INTERNAL | F_DELETED);

pub(crate) const NONE: u32 = u32::MAX;
const LOG_BIG: u32 = u32::MAX;
const ALLOC_BIG: u32 = u32::MAX;
const ALLOC_EQ_LOGICAL: u32 = u32::MAX - 1;
const HI_BIG: u16 = u16::MAX;
const NLINK_BIG: u8 = u8::MAX;

#[inline]
pub(crate) fn rank_raw(bits: &[u64], cum: &[u32], s: u32) -> usize {
    let w = (s >> 6) as usize;
    let mask = (1u64 << (s & 63)) - 1;
    cum[w] as usize + (bits[w] & mask).count_ones() as usize
}

/// Wrapping delta applied to directory totals.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Delta {
    pub logical: u64,
    pub alloc: u64,
    pub files: u32,
    pub dirs: u32,
}

impl Delta {
    pub fn bytes(logical: u64, alloc: u64) -> Delta {
        Delta { logical, alloc, files: 0, dirs: 0 }
    }
    pub fn neg(self) -> Delta {
        Delta {
            logical: self.logical.wrapping_neg(),
            alloc: self.alloc.wrapping_neg(),
            files: self.files.wrapping_neg(),
            dirs: self.dirs.wrapping_neg(),
        }
    }
    pub fn minus(self, o: Delta) -> Delta {
        Delta {
            logical: self.logical.wrapping_sub(o.logical),
            alloc: self.alloc.wrapping_sub(o.alloc),
            files: self.files.wrapping_sub(o.files),
            dirs: self.dirs.wrapping_sub(o.dirs),
        }
    }
    pub fn is_zero(&self) -> bool {
        *self == Delta::default()
    }
}

// ---------------------------------------------------------------------------------------------
// Storage
// ---------------------------------------------------------------------------------------------

/// Every column of one index. Per-slot columns have `slot_count` values; `d_*` columns have one
/// value per directory slot (dead ones included), addressed by `rank` (number of directory slots
/// before it); `dir_bits`/`dir_cum` are the rank structure.
#[derive(Clone, Default)]
pub(crate) struct Cols {
    pub parent: Col<u32>,
    pub flags: Col<u32>,
    pub name_off: Col<u32>,
    pub logical: Col<u32>,
    pub alloc: Col<u32>,
    pub modified: Col<i64>,
    pub created: Col<i64>,
    pub fid_lo: Col<u64>,
    pub fid_hi: Col<u16>,
    pub nlink: Col<u8>,
    /// CSR children lists (live children of each directory at the last reorganize).
    pub child_list: Col<u32>,
    /// Live slots with a file id at the last reorganize, sorted by (file id, slot).
    pub id_sorted: Col<EntryId>,
    pub names: Col<u8>,
    pub folded: Col<u8>,
    pub dir_bits: Col<u64>,
    pub dir_cum: Col<u32>,
    pub d_child_start: Col<u32>,
    pub d_child_len: Col<u32>,
    /// Live child count (maintained exactly).
    pub d_count: Col<u32>,
    pub d_logical: Col<u64>,
    pub d_alloc: Col<u64>,
    pub d_files: Col<u32>,
    pub d_dirs: Col<u32>,
}

/// Small side tables.
#[derive(Clone, Debug, Default)]
pub(crate) struct Side {
    /// Slots `< main_slots` have monotonic `name_off` into the main region `[0, main_end)`.
    pub main_slots: u32,
    pub main_end: u32,
    pub big_logical: HashMap<u32, u64>,
    pub big_alloc: HashMap<u32, u64>,
    pub big_nlink: HashMap<u32, u32>,
    pub big_hi: HashMap<u32, u64>,
    /// `hi_table[code]` = high word of a file id; code 0 is always 0.
    pub hi_table: Vec<u64>,
    pub hi_lookup: HashMap<u64, u16>,
    pub special: HashMap<u32, Box<str>>,
    /// Main-region slots renamed since the last reorganize: slot -> current name offset.
    pub renamed: HashMap<u32, u32>,
    /// (offset, slot) of every record appended past `main_end`, ascending offset.
    pub tail_owner: Vec<(u32, u32)>,
    /// Children added to a directory since the last reorganize.
    pub extra_children: HashMap<u32, Vec<u32>>,
    /// Hard-link groups changed since the last reorganize: exact live members, ascending.
    pub dirty_groups: HashMap<FileId, Vec<EntryId>>,
    /// Slots in `id_sorted` whose file id changed: the key they are sorted under.
    pub id_orig: HashMap<u32, FileId>,
    pub churn: usize,
}

impl Side {
    pub fn new() -> Side {
        let mut s = Side { hi_table: vec![0], ..Side::default() };
        s.hi_lookup.insert(0, 0);
        s
    }

    fn approx_bytes(&self) -> usize {
        let hm = 48; // rough per-entry cost of a hashbrown entry incl. control bytes
        (self.big_logical.len()
            + self.big_alloc.len()
            + self.big_nlink.len()
            + self.big_hi.len()
            + self.hi_lookup.len()
            + self.renamed.len()
            + self.id_orig.len())
            * hm
            + self.special.values().map(|v| hm + v.len()).sum::<usize>()
            + self.hi_table.len() * 8
            + self.tail_owner.len() * 8
            + self.extra_children.values().map(|v| hm + v.len() * 4).sum::<usize>()
            + self.dirty_groups.values().map(|v| hm + v.len() * 4).sum::<usize>()
    }
}

/// Encoded per-slot values for one entry (before it gets a name).
pub(crate) struct RawCols {
    pub parent: Vec<u32>,
    pub flags: Vec<u32>,
    pub logical: Vec<u32>,
    pub alloc: Vec<u32>,
    pub modified: Vec<i64>,
    pub created: Vec<i64>,
    pub fid_lo: Vec<u64>,
    pub fid_hi: Vec<u16>,
    pub nlink: Vec<u8>,
    pub side: Side,
}

impl RawCols {
    pub fn with_capacity(n: usize) -> RawCols {
        RawCols {
            parent: Vec::with_capacity(n),
            flags: Vec::with_capacity(n),
            logical: Vec::with_capacity(n),
            alloc: Vec::with_capacity(n),
            modified: Vec::with_capacity(n),
            created: Vec::with_capacity(n),
            fid_lo: Vec::with_capacity(n),
            fid_hi: Vec::with_capacity(n),
            nlink: Vec::with_capacity(n),
            side: Side::new(),
        }
    }

    pub fn push_entry(&mut self, parent: u32, e: &Entry) {
        let s = self.parent.len() as u32;
        self.parent.push(parent);
        self.flags.push(e.flags.0 & F_PUBLIC);
        self.logical.push(enc_logical(&mut self.side, s, e.logical));
        self.alloc.push(enc_alloc(&mut self.side, s, e.allocated, e.logical));
        self.modified.push(e.modified);
        self.created.push(e.created);
        self.fid_lo.push(e.file_id.lo);
        self.fid_hi.push(enc_hi(&mut self.side, s, e.file_id.hi));
        self.nlink.push(enc_nlink(&mut self.side, s, e.nlink));
    }
}

pub(crate) fn enc_logical(side: &mut Side, s: u32, v: u64) -> u32 {
    if v < u64::from(LOG_BIG) {
        side.big_logical.remove(&s);
        v as u32
    } else {
        side.big_logical.insert(s, v);
        LOG_BIG
    }
}

pub(crate) fn enc_alloc(side: &mut Side, s: u32, a: u64, logical: u64) -> u32 {
    if a.is_multiple_of(512) && a / 512 < u64::from(ALLOC_EQ_LOGICAL) {
        side.big_alloc.remove(&s);
        (a / 512) as u32
    } else if a == logical {
        side.big_alloc.remove(&s);
        ALLOC_EQ_LOGICAL
    } else {
        side.big_alloc.insert(s, a);
        ALLOC_BIG
    }
}

pub(crate) fn enc_hi(side: &mut Side, s: u32, hi: u64) -> u16 {
    if let Some(&code) = side.hi_lookup.get(&hi) {
        side.big_hi.remove(&s);
        return code;
    }
    if side.hi_table.len() < usize::from(HI_BIG) {
        let code = side.hi_table.len() as u16;
        side.hi_table.push(hi);
        side.hi_lookup.insert(hi, code);
        side.big_hi.remove(&s);
        code
    } else {
        side.big_hi.insert(s, hi);
        HI_BIG
    }
}

pub(crate) fn enc_nlink(side: &mut Side, s: u32, v: u32) -> u8 {
    if v < u32::from(NLINK_BIG) {
        side.big_nlink.remove(&s);
        v as u8
    } else {
        side.big_nlink.insert(s, v);
        NLINK_BIG
    }
}

// ---------------------------------------------------------------------------------------------
// Builder
// ---------------------------------------------------------------------------------------------

/// Collects entries from a scanner and produces an `Index`.
///
/// Three ways to add entries, freely mixable:
/// * `add`: parent already exists (EntryId known). Natural for directory walks.
/// * `add_unordered`: parent known only by key (NTFS MFT parent reference). Resolved in
///   `finish`. Directory entries are found by `entry.file_id.lo`.
/// * `graft`: attach a whole `IndexBuilder::fragment()` (built by a worker thread) under a
///   parent. Parallel walks build one fragment per subtree and graft them from one thread.
pub struct IndexBuilder {
    info: Option<VolumeInfo>,
    /// Concatenated names; name `i` is `names[ends[i]..ends[i + 1]]` (a fragment omits the leading 0).
    names: Vec<u8>,
    ends: Vec<u32>,
    entries: Vec<Entry>,
    /// (entry, parent key) for entries added with `add_unordered`.
    pending: Vec<(EntryId, u64)>,
    root_key: Option<u64>,
    meta: IndexMeta,
    /// Names passed 4 GiB in total; `finish` fails.
    overflow: bool,
}

impl IndexBuilder {
    /// A builder for a whole volume. Slot 0 is the root directory (name `""`).
    pub fn new(info: VolumeInfo) -> Self {
        let mut root = Entry::dir();
        root.parent = EntryId::NONE;
        IndexBuilder {
            info: Some(info),
            names: Vec::new(),
            // ends[0] = start of name 0; ends[i + 1] = end of name i (the root's is empty).
            ends: vec![0, 0],
            entries: vec![root],
            pending: Vec::new(),
            root_key: None,
            meta: IndexMeta::default(),
            overflow: false,
        }
    }

    /// A builder for a subtree, to be `graft`ed into a volume builder. The FIRST entry added
    /// (with `parent = EntryId::NONE`) is the fragment's top; every later `add` must name an
    /// `EntryId` returned by this fragment.
    pub fn fragment() -> Self {
        IndexBuilder {
            info: None,
            names: Vec::new(),
            ends: Vec::new(),
            entries: Vec::new(),
            pending: Vec::new(),
            root_key: None,
            meta: IndexMeta::default(),
            overflow: false,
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

    fn push_name(&mut self, name: &str) {
        if self.names.len() + name.len() > u32::MAX as usize {
            self.overflow = true;
        } else {
            self.names.extend_from_slice(name.as_bytes());
        }
        self.ends.push(self.names.len() as u32);
    }

    /// Add an entry under an existing parent. `entry.parent` is overwritten.
    ///
    /// Panics (programming error) if `parent` is out of range, or `NONE` anywhere except the
    /// first add of a fragment.
    pub fn add(&mut self, parent: EntryId, name: &str, mut entry: Entry) -> EntryId {
        if parent.is_none() {
            assert!(
                self.info.is_none() && self.entries.is_empty(),
                "IndexBuilder::add with no parent is only valid for the first entry of a fragment"
            );
        } else {
            assert!(parent.idx() < self.entries.len(), "IndexBuilder::add: parent out of range");
        }
        entry.parent = parent;
        let id = EntryId(self.entries.len() as u32);
        self.push_name(name);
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
        self.push_name(name);
        self.entries.push(entry);
        self.pending.push((id, parent_key));
        id
    }

    /// Attach a finished fragment under `parent`. Returns the new id of the fragment's top
    /// (`EntryId::NONE` if the fragment was empty).
    pub fn graft(&mut self, parent: EntryId, fragment: IndexBuilder) -> EntryId {
        assert!(fragment.info.is_none(), "graft needs an IndexBuilder::fragment()");
        assert!(parent.idx() < self.entries.len(), "graft: parent out of range");
        if fragment.entries.is_empty() {
            return EntryId::NONE;
        }
        let base = self.entries.len() as u32;
        self.entries.reserve(fragment.entries.len());
        for (i, mut e) in fragment.entries.into_iter().enumerate() {
            e.parent = if i == 0 { parent } else { EntryId(e.parent.0 + base) };
            self.entries.push(e);
        }
        self.overflow |= fragment.overflow;
        let name_base = self.names.len();
        if name_base + fragment.names.len() > u32::MAX as usize {
            self.overflow = true;
            self.ends.extend(std::iter::repeat_n(name_base as u32, fragment.ends.len()));
        } else {
            self.names.extend_from_slice(&fragment.names);
            self.ends.extend(fragment.ends.iter().map(|&e| e + name_base as u32));
        }
        EntryId(base)
    }

    fn name_at(&self, i: usize) -> &str {
        let (s, e) = (self.ends[i] as usize, self.ends[i + 1] as usize);
        // Names were pushed whole from `&str`s, so each range is valid UTF-8.
        std::str::from_utf8(&self.names[s..e]).unwrap_or("")
    }

    fn ensure_orphan_dir(&mut self, slot: &mut Option<EntryId>) -> EntryId {
        if let Some(id) = *slot {
            return id;
        }
        let mut e = Entry::dir();
        e.parent = EntryId::ROOT;
        e.flags.insert(EntryFlags::SYSTEM);
        let id = EntryId(self.entries.len() as u32);
        self.push_name("<orphaned>");
        self.entries.push(e);
        *slot = Some(id);
        id
    }

    /// Resolve unordered parents, repair cycles, validate, and produce the index.
    pub fn finish(mut self) -> Result<Index> {
        let info = self
            .info
            .take()
            .ok_or_else(|| Error::Build("finish() on a fragment builder".into()))?;
        if self.entries.len() >= (u32::MAX - 2) as usize {
            return Err(Error::Build("too many entries for one index".into()));
        }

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
        let pending = std::mem::take(&mut self.pending);
        for &(id, key) in &pending {
            let parent = match dir_by_key.get(&key) {
                Some(&p) if p != id => p,
                _ => {
                    orphans += 1;
                    self.ensure_orphan_dir(&mut orphan_dir)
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
                        orphans += 1;
                        let od = self.ensure_orphan_dir(&mut orphan_dir);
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
        if self.overflow {
            return Err(Error::Build("entry names exceed 4 GiB in total".into()));
        }

        let mut meta = std::mem::take(&mut self.meta);
        meta.orphans = orphans;
        let n = self.entries.len();
        let mut raw = RawCols::with_capacity(n);
        for (i, e) in self.entries.iter().enumerate() {
            let p = if i == 0 { NONE } else { e.parent.0 };
            let mut e2 = *e;
            if i == 0 {
                e2.flags.insert(EntryFlags::DIR);
            }
            raw.push_entry(p, &e2);
        }
        drop(std::mem::take(&mut self.entries));
        let b = &self;
        Index::assemble(info, meta, raw, |i| b.name_at(i))
    }
}

// ---------------------------------------------------------------------------------------------
// Index
// ---------------------------------------------------------------------------------------------

/// The live index of one volume. Single-writer; wrap in `RwLock` to share.
#[derive(Clone)]
pub struct Index {
    pub(crate) info: VolumeInfo,
    pub(crate) meta: IndexMeta,
    pub(crate) c: Cols,
    pub(crate) s: Side,
    pub(crate) live: usize,
}

impl std::fmt::Debug for Index {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Index")
            .field("info", &self.info)
            .field("meta", &self.meta)
            .field("live", &self.live)
            .field("slots", &self.slot_count())
            .finish_non_exhaustive()
    }
}

impl Index {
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
        self.c.parent.len()
    }
    /// True when more than a quarter of the slots are tombstones (time to `compact`).
    pub fn needs_compaction(&self) -> bool {
        self.slot_count() > 1024 && self.live * 4 < self.slot_count() * 3
    }

    // ----- raw slot accessors (crate-internal; `s` must be < slot_count) --------------------

    #[inline]
    pub(crate) fn fl(&self, s: u32) -> u32 {
        self.c.flags.get(s as usize)
    }
    #[inline]
    pub(crate) fn live_slot(&self, s: u32) -> bool {
        (s as usize) < self.slot_count() && self.fl(s) & F_DELETED == 0
    }
    #[inline]
    pub(crate) fn dir_slot(&self, s: u32) -> bool {
        self.fl(s) & F_DIR != 0
    }
    #[inline]
    pub(crate) fn parent_slot(&self, s: u32) -> u32 {
        self.c.parent.get(s as usize)
    }
    #[inline]
    pub(crate) fn rank(&self, s: u32) -> usize {
        rank_raw(self.c.dir_bits.as_slice(), self.c.dir_cum.as_slice(), s)
    }
    #[inline]
    pub(crate) fn logical_of(&self, s: u32) -> u64 {
        match self.c.logical.get(s as usize) {
            LOG_BIG => self.s.big_logical.get(&s).copied().unwrap_or(u64::from(LOG_BIG)),
            v => u64::from(v),
        }
    }
    #[inline]
    pub(crate) fn alloc_of(&self, s: u32) -> u64 {
        match self.c.alloc.get(s as usize) {
            ALLOC_BIG => self.s.big_alloc.get(&s).copied().unwrap_or(0),
            ALLOC_EQ_LOGICAL => self.logical_of(s),
            v => u64::from(v) * 512,
        }
    }
    #[inline]
    pub(crate) fn fid_of(&self, s: u32) -> FileId {
        let lo = self.c.fid_lo.get(s as usize);
        let hi = match self.c.fid_hi.get(s as usize) {
            HI_BIG => self.s.big_hi.get(&s).copied().unwrap_or(0),
            code => self.s.hi_table.get(usize::from(code)).copied().unwrap_or(0),
        };
        FileId { lo, hi }
    }
    pub(crate) fn nlink_of(&self, s: u32) -> u32 {
        match self.c.nlink.get(s as usize) {
            NLINK_BIG => self.s.big_nlink.get(&s).copied().unwrap_or(u32::from(NLINK_BIG)),
            v => u32::from(v),
        }
    }
    /// Offset of the slot's current name record in both blobs.
    #[inline]
    pub(crate) fn name_pos(&self, s: u32) -> usize {
        if self.fl(s) & F_RELOCATED != 0
            && let Some(&p) = self.s.renamed.get(&s) {
                return p as usize;
            }
        self.c.name_off.get(s as usize) as usize
    }
    #[inline]
    pub(crate) fn record_len(&self, pos: usize) -> usize {
        let f = self.c.folded.as_slice();
        if pos >= f.len() {
            return 0;
        }
        memchr::memchr(0, &f[pos..]).unwrap_or(f.len() - pos)
    }
    /// Original name bytes (UTF-8).
    #[inline]
    pub(crate) fn name_bytes(&self, s: u32) -> &[u8] {
        let p = self.name_pos(s);
        let l = self.record_len(p);
        &self.c.names.as_slice()[p..p + l]
    }
    /// Case-folded name bytes (`fold_name` of the name).
    #[inline]
    pub(crate) fn folded_bytes(&self, s: u32) -> &[u8] {
        if self.fl(s) & F_SPECIAL != 0
            && let Some(f) = self.s.special.get(&s) {
                return f.as_bytes();
            }
        let p = self.name_pos(s);
        let l = self.record_len(p);
        &self.c.folded.as_slice()[p..p + l]
    }
    #[inline]
    pub(crate) fn name_str(&self, s: u32) -> &str {
        std::str::from_utf8(self.name_bytes(s)).unwrap_or("\u{FFFD}")
    }
    #[inline]
    pub(crate) fn counted_slot(&self, s: u32) -> bool {
        let f = self.fl(s);
        f & F_DIR != 0 || f & F_UNCOUNTED == 0
    }
    /// Bytes this slot contributes to totals (0 for uncounted hard links).
    #[inline]
    pub(crate) fn contrib(&self, s: u32) -> (u64, u64) {
        if self.counted_slot(s) { (self.logical_of(s), self.alloc_of(s)) } else { (0, 0) }
    }
    pub(crate) fn totals_of(&self, s: u32) -> Totals {
        if self.dir_slot(s) {
            let r = self.rank(s);
            Totals {
                logical: self.c.d_logical.get(r),
                allocated: self.c.d_alloc.get(r),
                files: u64::from(self.c.d_files.get(r)),
                dirs: u64::from(self.c.d_dirs.get(r)),
            }
        } else {
            let (l, a) = self.contrib(s);
            Totals { logical: l, allocated: a, files: 1, dirs: 0 }
        }
    }

    // ----- public read API ---------------------------------------------------------------

    #[inline]
    pub fn is_live(&self, id: EntryId) -> bool {
        self.live_slot(id.0)
    }

    /// The numeric record of a live entry.
    pub fn entry(&self, id: EntryId) -> Option<Entry> {
        if !self.is_live(id) {
            return None;
        }
        let s = id.0;
        Some(Entry {
            parent: EntryId(self.parent_slot(s)),
            flags: EntryFlags(self.fl(s) & F_PUBLIC),
            logical: self.logical_of(s),
            allocated: self.alloc_of(s),
            modified: self.c.modified.get(s as usize),
            created: self.c.created.get(s as usize),
            file_id: self.fid_of(s),
            nlink: self.nlink_of(s),
        })
    }
    /// The entry's name (UTF-8; `""` for the root).
    pub fn name(&self, id: EntryId) -> Option<&str> {
        self.is_live(id).then(|| self.name_str(id.0))
    }
    pub fn parent(&self, id: EntryId) -> Option<EntryId> {
        if !self.is_live(id) {
            return None;
        }
        let p = self.parent_slot(id.0);
        (p != NONE).then_some(EntryId(p))
    }

    /// Children of a directory, in creation order (callers sort). Empty for files and for ids
    /// that are not live.
    pub fn children(&self, id: EntryId) -> impl Iterator<Item = EntryId> + '_ {
        let (base, extra): (&[u32], &[u32]) = if self.is_live(id) && self.dir_slot(id.0) {
            let r = self.rank(id.0);
            let st = self.c.d_child_start.get(r) as usize;
            let ln = self.c.d_child_len.get(r) as usize;
            let list = self.c.child_list.as_slice();
            let base = list.get(st..st + ln).unwrap_or(&[]);
            let extra = self.s.extra_children.get(&id.0).map(|v| v.as_slice()).unwrap_or(&[]);
            (base, extra)
        } else {
            (&[], &[])
        };
        let flags = self.c.flags.as_slice();
        let parent = self.c.parent.as_slice();
        let pid = id.0;
        base.iter()
            .copied()
            .filter(move |&c| flags[c as usize] & (F_DELETED | F_MOVED) == 0)
            .chain(extra.iter().copied().filter(move |&c| {
                flags[c as usize] & F_DELETED == 0 && parent[c as usize] == pid
            }))
            .map(EntryId)
    }
    pub fn child_count(&self, id: EntryId) -> usize {
        if self.is_live(id) && self.dir_slot(id.0) {
            self.c.d_count.get(self.rank(id.0)) as usize
        } else {
            0
        }
    }

    /// Every live entry id, ascending.
    pub fn iter_ids(&self) -> impl Iterator<Item = EntryId> + '_ {
        self.c
            .flags
            .as_slice()
            .iter()
            .enumerate()
            .filter(|(_, f)| **f & F_DELETED == 0)
            .map(|(i, _)| EntryId(i as u32))
    }

    /// Distance from the root (root = 0).
    pub fn depth(&self, id: EntryId) -> Option<u32> {
        if !self.is_live(id) {
            return None;
        }
        let parent = self.c.parent.as_slice();
        let mut cur = id.0;
        let mut d = 0u32;
        while parent[cur as usize] != NONE && (d as usize) < parent.len() {
            d += 1;
            cur = parent[cur as usize];
        }
        Some(d)
    }

    /// Full path: `info.root_path` joined with the names from the root down to `id`.
    pub fn path(&self, id: EntryId) -> Option<PathBuf> {
        if !self.is_live(id) {
            return None;
        }
        let mut parts: Vec<&str> = Vec::new();
        let mut cur = id.0;
        while cur != 0 && cur != NONE && parts.len() <= self.slot_count() {
            parts.push(self.name_str(cur));
            cur = self.parent_slot(cur);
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
        if self.info.case_sensitive {
            let nb = name.as_bytes();
            self.children(parent).find(|&c| self.name_bytes(c.0) == nb)
        } else {
            let folded = fold_name(name);
            let fb = folded.as_bytes();
            self.children(parent).find(|&c| self.folded_bytes(c.0) == fb)
        }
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
                self.links_of(*fid).first().copied()
            }
            Locator::Child { parent, name } => {
                let p = self.resolve(parent)?;
                self.lookup_child(p, name)
            }
        }
    }

    /// All live names of one file identity (hard links), ascending id; the first is counted.
    pub fn links_of(&self, fid: FileId) -> &[EntryId] {
        if fid.is_none() {
            return &[];
        }
        if let Some(v) = self.s.dirty_groups.get(&fid) {
            return v;
        }
        let (a, b) = self.sorted_run(fid);
        &self.c.id_sorted.as_slice()[a..b]
    }

    /// Whether this entry's bytes count toward totals. Directories and entries without a file id
    /// always count; for hard links only the lowest-id live name counts.
    pub fn is_counted(&self, id: EntryId) -> bool {
        self.is_live(id) && self.counted_slot(id.0)
    }

    /// Recursive totals of a subtree (includes `id`'s own size). `None` if not live.
    /// Directories read their maintained aggregate: O(1).
    pub fn totals(&self, id: EntryId) -> Option<Totals> {
        self.is_live(id).then(|| self.totals_of(id.0))
    }

    /// Totals for every slot at once (tombstones get `Totals::default()`).
    pub fn all_totals(&self) -> Vec<Totals> {
        (0..self.slot_count() as u32)
            .map(|s| if self.live_slot(s) { self.totals_of(s) } else { Totals::default() })
            .collect()
    }

    /// Where this index's memory goes.
    pub fn memory_usage(&self) -> MemoryUsage {
        let c = &self.c;
        let col_list: [(usize, usize, usize); 21] = [
            (c.parent.used_bytes(), c.parent.heap_bytes(), c.parent.mapped_bytes()),
            (c.flags.used_bytes(), c.flags.heap_bytes(), c.flags.mapped_bytes()),
            (c.name_off.used_bytes(), c.name_off.heap_bytes(), c.name_off.mapped_bytes()),
            (c.logical.used_bytes(), c.logical.heap_bytes(), c.logical.mapped_bytes()),
            (c.alloc.used_bytes(), c.alloc.heap_bytes(), c.alloc.mapped_bytes()),
            (c.modified.used_bytes(), c.modified.heap_bytes(), c.modified.mapped_bytes()),
            (c.created.used_bytes(), c.created.heap_bytes(), c.created.mapped_bytes()),
            (c.fid_lo.used_bytes(), c.fid_lo.heap_bytes(), c.fid_lo.mapped_bytes()),
            (c.fid_hi.used_bytes(), c.fid_hi.heap_bytes(), c.fid_hi.mapped_bytes()),
            (c.nlink.used_bytes(), c.nlink.heap_bytes(), c.nlink.mapped_bytes()),
            (c.child_list.used_bytes(), c.child_list.heap_bytes(), c.child_list.mapped_bytes()),
            (c.id_sorted.used_bytes(), c.id_sorted.heap_bytes(), c.id_sorted.mapped_bytes()),
            (c.dir_bits.used_bytes(), c.dir_bits.heap_bytes(), c.dir_bits.mapped_bytes()),
            (c.dir_cum.used_bytes(), c.dir_cum.heap_bytes(), c.dir_cum.mapped_bytes()),
            (c.d_child_start.used_bytes(), c.d_child_start.heap_bytes(), c.d_child_start.mapped_bytes()),
            (c.d_child_len.used_bytes(), c.d_child_len.heap_bytes(), c.d_child_len.mapped_bytes()),
            (c.d_count.used_bytes(), c.d_count.heap_bytes(), c.d_count.mapped_bytes()),
            (c.d_logical.used_bytes(), c.d_logical.heap_bytes(), c.d_logical.mapped_bytes()),
            (c.d_alloc.used_bytes(), c.d_alloc.heap_bytes(), c.d_alloc.mapped_bytes()),
            (c.d_files.used_bytes(), c.d_files.heap_bytes(), c.d_files.mapped_bytes()),
            (c.d_dirs.used_bytes(), c.d_dirs.heap_bytes(), c.d_dirs.mapped_bytes()),
        ];
        let mut u = MemoryUsage { slots: self.slot_count(), ..MemoryUsage::default() };
        for (used, heap, mapped) in col_list {
            u.columns += used;
            u.heap += heap;
            u.mapped += mapped;
        }
        for b in [&c.names, &c.folded] {
            u.names += b.used_bytes();
            u.heap += b.heap_bytes();
            u.mapped += b.mapped_bytes();
        }
        u.side = self.s.approx_bytes();
        u.heap += u.side;
        u
    }

    // ----- file-id groups ------------------------------------------------------------------

    /// Sort key of a slot in `id_sorted` (its file id at the last reorganize).
    #[inline]
    fn sort_key(&self, s: u32) -> FileId {
        if !self.s.id_orig.is_empty()
            && let Some(&f) = self.s.id_orig.get(&s) {
                return f;
            }
        self.fid_of(s)
    }

    /// Range of `id_sorted` holding `fid` (valid only for groups not in `dirty_groups`).
    fn sorted_run(&self, fid: FileId) -> (usize, usize) {
        let ids = self.c.id_sorted.as_slice();
        let a = ids.partition_point(|e| self.sort_key(e.0) < fid);
        let mut b = a;
        while b < ids.len() && self.sort_key(ids[b].0) == fid {
            b += 1;
        }
        (a, b)
    }

    /// Current live members of a group, ascending.
    pub(crate) fn group_members(&self, fid: FileId) -> Vec<EntryId> {
        let raw: &[EntryId] = match self.s.dirty_groups.get(&fid) {
            Some(v) => v,
            None => {
                let (a, b) = self.sorted_run(fid);
                &self.c.id_sorted.as_slice()[a..b]
            }
        };
        raw.iter().copied().filter(|e| self.live_slot(e.0) && self.fid_of(e.0) == fid).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::change::RescanReason;
    use crate::ids::VolumeId;

    fn info() -> VolumeInfo {
        let mut i =
            VolumeInfo::simple(VolumeId(1), "t", if cfg!(windows) { "C:\\data" } else { "/data" });
        i.case_sensitive = false;
        i
    }

    fn p(rel: &str) -> PathBuf {
        let mut b = PathBuf::from(if cfg!(windows) { "C:\\data" } else { "/data" });
        for part in rel.split('/').filter(|s| !s.is_empty()) {
            b.push(part);
        }
        b
    }

    /// root
    ///  a/            (dir)
    ///    x.bin 100/128   (FileId 42/7, nlink 2)
    ///    sub/
    ///      y.bin 10/4096
    ///  b/
    ///    link1 100/128   (same FileId as x.bin)
    ///  c.txt 5/4096
    fn sample() -> (Index, [EntryId; 7]) {
        let mut b = IndexBuilder::new(info());
        let a = b.add(EntryId::ROOT, "a", Entry::dir());
        let x =
            b.add(a, "x.bin", Entry::file(100, 128).with_file_id(FileId::new(42, 7)).with_nlink(2));
        let sub = b.add(a, "sub", Entry::dir());
        let y = b.add(sub, "y.bin", Entry::file(10, 4096));
        let bd = b.add(EntryId::ROOT, "b", Entry::dir());
        let l = b.add(
            bd,
            "link1",
            Entry::file(100, 128).with_file_id(FileId::new(42, 7)).with_nlink(2),
        );
        let c = b.add(EntryId::ROOT, "c.txt", Entry::file(5, 4096));
        (b.finish().unwrap(), [a, x, bd, l, c, sub, y])
    }

    #[test]
    fn totals_count_hard_links_once() {
        let (idx, [a, x, bd, l, c, _sub, _y]) = sample();
        assert!(idx.is_counted(x));
        assert!(!idx.is_counted(l));
        let root = idx.totals(EntryId::ROOT).unwrap();
        assert_eq!(root.logical, 100 + 10 + 5);
        assert_eq!(root.allocated, 128 + 4096 + 4096);
        assert_eq!(root.files, 4);
        assert_eq!(root.dirs, 3);
        assert_eq!(idx.totals(a).unwrap().logical, 110);
        assert_eq!(idx.totals(bd).unwrap().logical, 0, "second link carries no bytes");
        assert_eq!(idx.totals(c).unwrap().files, 1);
        let all = idx.all_totals();
        for id in idx.iter_ids() {
            assert_eq!(all[id.idx()], idx.totals(id).unwrap(), "all_totals mismatch at {id:?}");
        }
    }

    #[test]
    fn children_path_lookup() {
        let (idx, [a, x, ..]) = sample();
        let names: Vec<_> = idx.children(EntryId::ROOT).map(|c| idx.name(c).unwrap()).collect();
        assert_eq!(names, ["a", "b", "c.txt"]);
        assert_eq!(idx.path(x).unwrap(), p("a/x.bin"));
        assert_eq!(idx.lookup(&p("a/x.bin")), Some(x));
        assert_eq!(idx.lookup(&p("A/X.BIN")), Some(x), "case-insensitive volume");
        assert_eq!(idx.lookup(&p("a")), Some(a));
        assert_eq!(idx.lookup(&p("")), Some(EntryId::ROOT));
        assert_eq!(idx.lookup(&p("a/nope")), None);
        assert_eq!(idx.depth(x), Some(2));
        assert_eq!(idx.path(EntryId::ROOT).unwrap(), p(""));
    }

    #[test]
    fn unordered_and_graft() {
        let mut b = IndexBuilder::new(info());
        b.set_root_key(5);
        // children listed before their parents, MFT style
        let f = b.add_unordered(
            100,
            "deep.txt",
            Entry::file(7, 4096).with_file_id(FileId::new(300, 0)),
        );
        let d = b.add_unordered(5, "dir", Entry::dir().with_file_id(FileId::new(100, 0)));
        let lost = b.add_unordered(999, "lost.txt", Entry::file(1, 1));
        let mut frag = IndexBuilder::fragment();
        let top = frag.add(EntryId::NONE, "grafted", Entry::dir());
        frag.add(top, "g.txt", Entry::file(3, 3));
        let g = b.graft(EntryId::ROOT, frag);
        let idx = b.finish().unwrap();
        assert_eq!(idx.path(f).unwrap(), p("dir/deep.txt"));
        assert_eq!(idx.parent(d), Some(EntryId::ROOT));
        assert_eq!(idx.path(lost).unwrap(), p("<orphaned>/lost.txt"));
        assert_eq!(idx.meta().orphans, 1);
        assert_eq!(idx.name(g), Some("grafted"));
        assert_eq!(idx.child_count(g), 1);
        assert_eq!(idx.totals(EntryId::ROOT).unwrap().logical, 7 + 1 + 3);
    }

    #[test]
    fn unordered_cycle_is_broken() {
        let mut b = IndexBuilder::new(info());
        b.set_root_key(5);
        let a = b.add_unordered(2, "a", Entry::dir().with_file_id(FileId::new(1, 0)));
        let c = b.add_unordered(1, "c", Entry::dir().with_file_id(FileId::new(2, 0)));
        let idx = b.finish().unwrap();
        assert!(idx.path(a).is_some() && idx.path(c).is_some());
        assert_eq!(idx.meta().orphans, 1);
    }

    #[test]
    fn apply_create_resize_attrs() {
        let (mut idx, [a, ..]) = sample();
        let out = idx.apply(&FsChange::Created {
            parent: Locator::path(p("a")),
            name: "new.txt".into(),
            entry: Entry::file(50, 4096),
        });
        let ApplyOutcome::Done(n) = out else { panic!("{out:?}") };
        assert_eq!(idx.path(n).unwrap(), p("a/new.txt"));
        assert_eq!(idx.totals(a).unwrap().logical, 160);
        // Created again = upsert, same slot.
        let again = idx.apply(&FsChange::Created {
            parent: Locator::path(p("a")),
            name: "NEW.txt".into(),
            entry: Entry::file(60, 4096),
        });
        assert_eq!(again, ApplyOutcome::Done(n));
        assert_eq!(idx.name(n), Some("NEW.txt"));
        assert_eq!(idx.totals(a).unwrap().logical, 170);

        idx.apply(&FsChange::Resized {
            target: Locator::path(p("a/new.txt")),
            logical: 1,
            allocated: 4096,
            modified: 99,
        });
        assert_eq!(idx.entry(n).unwrap().logical, 1);
        assert_eq!(idx.entry(n).unwrap().modified, 99);

        idx.apply(&FsChange::AttrsChanged {
            target: Locator::path(p("a")),
            flags: EntryFlags::HIDDEN,
            modified: 0,
        });
        let fl = idx.entry(a).unwrap().flags;
        assert!(fl.contains(EntryFlags::DIR | EntryFlags::HIDDEN), "DIR preserved");
    }

    #[test]
    fn apply_delete_subtree_and_hardlink_handover() {
        let (mut idx, [a, x, bd, l, ..]) = sample();
        let live_before = idx.len();
        assert_eq!(
            idx.apply(&FsChange::Deleted { target: Locator::path(p("a")) }),
            ApplyOutcome::Done(a)
        );
        assert_eq!(idx.len(), live_before - 4);
        assert!(idx.entry(x).is_none() && idx.path(x).is_none());
        assert!(idx.is_counted(l), "second link becomes the counted one");
        assert_eq!(idx.totals(bd).unwrap().logical, 100);
        assert_eq!(idx.totals(EntryId::ROOT).unwrap().logical, 105);
        assert_eq!(idx.lookup(&p("a/x.bin")), None);
        assert_eq!(
            idx.apply(&FsChange::Deleted { target: Locator::path(p("a")) }),
            ApplyOutcome::Unresolved
        );
    }

    #[test]
    fn apply_rename_move_and_replace() {
        let (mut idx, [a, x, bd, ..]) = sample();
        // Move a/sub into b as "moved".
        let sub = idx.lookup(&p("a/sub")).unwrap();
        let out = idx.apply(&FsChange::Renamed {
            target: Locator::path(p("a/sub")),
            new_parent: Locator::path(p("b")),
            new_name: "moved".into(),
        });
        assert_eq!(out, ApplyOutcome::Done(sub));
        assert!(idx.lookup(&p("b/moved/y.bin")).is_some());
        assert_eq!(idx.totals(a).unwrap().logical, 100);
        assert_eq!(idx.totals(bd).unwrap().logical, 10);
        // Rename onto an existing name replaces it.
        let out = idx.apply(&FsChange::Renamed {
            target: Locator::child(Locator::path(p("a")), "x.bin"),
            new_parent: Locator::path(p("")),
            new_name: "c.txt".into(),
        });
        assert_eq!(out, ApplyOutcome::Done(x));
        assert_eq!(idx.lookup(&p("c.txt")), Some(x));
        // Moving a directory into itself asks for a rescan.
        let out = idx.apply(&FsChange::Renamed {
            target: Locator::path(p("b")),
            new_parent: Locator::path(p("b/moved")),
            new_name: "loop".into(),
        });
        assert!(matches!(out, ApplyOutcome::RescanRequested { .. }));
    }

    #[test]
    fn locator_by_file_id() {
        let (mut idx, [_a, x, _bd, l, ..]) = sample();
        assert_eq!(idx.resolve(&Locator::Id(FileId::new(42, 7))), Some(x));
        let out = idx
            .apply(&FsChange::Deleted { target: Locator::child(Locator::path(p("b")), "link1") });
        assert_eq!(out, ApplyOutcome::Done(l));
        assert_eq!(idx.links_of(FileId::new(42, 7)), &[x]);
    }

    #[test]
    fn link_counts_follow_creates_and_deletes_of_other_names() {
        let (mut idx, [_a, x, _bd, l, ..]) = sample();
        let fid = FileId::new(42, 7);
        // A third name appears: the feed reports only that name, with the new count.
        let out = idx.apply(&FsChange::Created {
            parent: Locator::path(p("b")),
            name: "link2".into(),
            entry: Entry::file(100, 128).with_file_id(fid).with_nlink(3).with_flags(EntryFlags::HARDLINKED),
        });
        assert!(matches!(out, ApplyOutcome::Done(_)));
        for id in [x, l] {
            let e = idx.entry(id).unwrap();
            assert_eq!(e.nlink, 3, "old names learn the new count");
            assert!(e.flags.contains(EntryFlags::HARDLINKED));
        }
        // One name goes away: the others drop to two.
        idx.apply(&FsChange::Deleted { target: Locator::child(Locator::path(p("b")), "link2") });
        assert_eq!(idx.entry(x).unwrap().nlink, 2);
        assert_eq!(idx.entry(l).unwrap().nlink, 2);
        // Down to one name: the flag clears.
        idx.apply(&FsChange::Deleted { target: Locator::child(Locator::path(p("b")), "link1") });
        let e = idx.entry(x).unwrap();
        assert_eq!(e.nlink, 1);
        assert!(!e.flags.contains(EntryFlags::HARDLINKED));
    }

    #[test]
    fn rescan_needed_resolves_scope() {
        let (mut idx, [a, ..]) = sample();
        let out = idx.apply(&FsChange::RescanNeeded {
            scope: Some(Locator::path(p("a"))),
            reason: RescanReason::Overflow,
        });
        assert_eq!(out, ApplyOutcome::RescanRequested { scope: Some(a) });
        let s = idx.apply_all(&[
            FsChange::RescanNeeded { scope: None, reason: RescanReason::Requested },
            FsChange::Deleted { target: Locator::path(p("zzz")) },
        ]);
        assert_eq!(s.unresolved, 1);
        assert_eq!(s.rescans, vec![None]);
    }

    #[test]
    fn compact_renumbers() {
        let (mut idx, [a, _x, _bd, l, c, ..]) = sample();
        idx.apply(&FsChange::Deleted { target: Locator::path(p("a")) });
        let live = idx.len();
        let before_total = idx.totals(EntryId::ROOT).unwrap();
        let gen_before = idx.meta().generation;
        let remap = idx.compact();
        assert_eq!(idx.slot_count(), live);
        assert!(remap[a.idx()].is_none());
        assert!(!remap[l.idx()].is_none() && !remap[c.idx()].is_none());
        assert_eq!(idx.totals(EntryId::ROOT).unwrap(), before_total);
        assert_eq!(idx.meta().generation, gen_before + 1);
        assert_eq!(idx.lookup(&p("b/link1")), Some(remap[l.idx()]));
    }
}
