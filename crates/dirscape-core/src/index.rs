//! The in-memory index: struct-of-arrays columns, shared name blobs, incremental totals.
//!
//! # Layout
//!
//! Every slot (`EntryId`) has one value in each per-slot column: parent (u32), flags (u32, with
//! the link count in bits 16..24, big counts in a side map), name length (u8, plus a u32 name
//! offset per 32 slots), logical size (u32, big values in a side map), allocated size (u16 code:
//! "same as logical", "logical rounded up to 4 KiB", or 512-byte units; others in a side map),
//! modified and created times (u32 whole seconds since the Unix epoch, see `time_code`), file id
//! (low 32 bits + u16 index into a table of (high word, bits 32..64) pairs), one slot in the
//! children list (u32) and one in the file-id list (u32). That is about 33 bytes per entry plus
//! about 28 bytes per directory for its totals and child range.
//!
//! Names live once in `names` (`\0name\0name\0...`, UTF-8; `\0` separators make prefix, suffix
//! and exact needles possible). Case-insensitive search runs an ASCII case-insensitive matcher
//! (`crate::ci`) straight over that blob, because a name's fold (`fold_name`) is its ASCII
//! lowercase for nearly every name. Names where that is not true (non-ASCII letters with a
//! different lowercase, such as `Ü`, `İ`, `Σ`, KELVIN SIGN) carry `F_SPECIAL`; their real fold is
//! kept in a small side store (`sp_*` columns, plus `Side::special` for names set since the last
//! reorganize). `F_FOLD_ASCII` marks the special names whose fold turns a non-ASCII character
//! into ASCII, the only ones an ASCII needle can miss in the original bytes.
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

pub(crate) use layout::{special_bits, special_of};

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
    /// All name storage in use: the name blob and the special-fold store.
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
    /// `names / slots`.
    pub fn name_bytes_per_entry(&self) -> f64 {
        if self.slots == 0 { 0.0 } else { self.names as f64 / self.slots as f64 }
    }
    /// `(columns + names + side) / slots`: everything the index holds per entry.
    pub fn total_bytes_per_entry(&self) -> f64 {
        if self.slots == 0 {
            0.0
        } else {
            (self.columns + self.names + self.side) as f64 / self.slots as f64
        }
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
/// The name's fold is not its ASCII lowercase; the fold is in the special store
/// (`Index::special_fold`).
pub(crate) const F_SPECIAL: u32 = 1 << 28;
/// Moved to another directory since the last reorganize (base child list entry is stale).
pub(crate) const F_MOVED: u32 = 1 << 27;
/// `F_SPECIAL` name whose fold turns a non-ASCII character into ASCII (KELVIN SIGN -> `k`,
/// `İ` -> `i̇`): an ASCII needle can match its fold but not its original bytes.
pub(crate) const F_FOLD_ASCII: u32 = 1 << 26;
pub(crate) const F_INTERNAL: u32 = F_UNCOUNTED | F_RELOCATED | F_SPECIAL | F_MOVED | F_FOLD_ASCII;
/// Link count code (`NLINK_BIG` = in `Side::big_nlink`).
pub(crate) const F_NLINK: u32 = 0xFF << NLINK_SHIFT;
const NLINK_SHIFT: u32 = 16;
/// Bits a scanner or feed may set: bits 0..16 (`EntryFlags` uses 0..14). Higher bits are
/// dropped.
pub(crate) const F_PUBLIC: u32 = 0xFFFF;

pub(crate) const NONE: u32 = u32::MAX;
const LOG_BIG: u32 = u32::MAX;
const ALLOC_BIG: u16 = u16::MAX;
const ALLOC_EQ_LOGICAL: u16 = u16::MAX - 1;
const ALLOC_ROUND_4K: u16 = u16::MAX - 2;
const HI_BIG: u16 = u16::MAX;
const NLINK_BIG: u32 = 0xFF;
const TIME_BIG: u32 = u32::MAX;
/// Slots per stored name offset (`Cols::name_base`).
pub(crate) const NAME_GROUP: usize = 32;
/// `name_len` value for a name of 255 bytes or more (length in `Side::long_names`).
pub(crate) const LEN_LONG: u8 = u8::MAX;

/// Stored form of a time: whole seconds since the Unix epoch in `1..u32::MAX` (1970-01-01T00:00:01
/// to 2106-02-07), `0` for "unknown" (a zero time). Sub-second digits are dropped. `None` when
/// the value does not fit (before 1970-01-01T00:00:01, after 2106, or a nonzero time under one
/// second); such times are kept exactly in a side map.
#[inline]
pub(crate) fn time_code(t: i64) -> Option<u32> {
    if t == 0 {
        return Some(0);
    }
    let s = t.div_euclid(crate::util::MICROS_PER_SEC);
    (1..i64::from(TIME_BIG)).contains(&s).then_some(s as u32)
}

/// The time an index returns for `t` after storing it (see `time_code`).
pub fn stored_time(t: i64) -> i64 {
    match time_code(t) {
        Some(c) => i64::from(c) * crate::util::MICROS_PER_SEC,
        None => t,
    }
}

/// Sum of the 8 bytes of `w`.
#[inline]
fn byte_sum(w: u64) -> usize {
    const LO: u64 = 0x00FF_00FF_00FF_00FF;
    // Four 16-bit lanes of at most 510 each, then all lanes added into the top one.
    let p = (w & LO) + ((w >> 8) & LO);
    (p.wrapping_mul(0x0001_0001_0001_0001) >> 48) as usize
}

/// Some byte of `w` is 0xFF (`LEN_LONG`).
#[inline]
fn has_ff(w: u64) -> bool {
    let x = !w;
    x.wrapping_sub(0x0101_0101_0101_0101) & !x & 0x8080_8080_8080_8080 != 0
}

/// Sum of `lens[g0..s]` (raw u8 codes) and whether any is `LEN_LONG`, 8 bytes at a time.
#[inline]
fn group_prefix(lens: &[u8], g0: usize, s: usize) -> (usize, bool) {
    let word = |i: usize| u64::from_le_bytes(lens[i..i + 8].try_into().expect("8 bytes"));
    let (mut sum, mut long) = (0usize, false);
    let mut i = g0;
    while i + 8 <= s {
        let w = word(i);
        sum += byte_sum(w);
        long |= has_ff(w);
        i += 8;
    }
    let rem = s - i;
    if rem > 0 {
        if i + 8 <= lens.len() {
            let w = word(i) & ((1u64 << (8 * rem)) - 1);
            sum += byte_sum(w);
            long |= has_ff(w);
        } else {
            for &b in &lens[i..s] {
                sum += usize::from(b);
                long |= b == LEN_LONG;
            }
        }
    }
    (sum, long)
}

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
    /// Name length of each main-region slot (`LEN_LONG`: see `Side::long_names`).
    pub name_len: Col<u8>,
    /// Name offset of main-region slot `NAME_GROUP * k`; later slots of the group follow it.
    pub name_base: Col<u32>,
    pub logical: Col<u32>,
    pub alloc: Col<u16>,
    pub modified: Col<u32>,
    pub created: Col<u32>,
    /// Low 32 bits of the file id; the rest is `Side::hi_table[fid_hi]`.
    pub fid_lo: Col<u32>,
    pub fid_hi: Col<u16>,
    /// CSR children lists (live children of each directory at the last reorganize).
    pub child_list: Col<u32>,
    /// Live slots with a file id at the last reorganize, sorted by (file id, slot).
    pub id_sorted: Col<EntryId>,
    pub names: Col<u8>,
    /// Special store, main region: `F_SPECIAL` slots (ascending), and their folds
    /// `sp_fold[sp_off[i]..sp_off[i + 1]]`.
    pub sp_slot: Col<u32>,
    pub sp_off: Col<u32>,
    pub sp_fold: Col<u8>,
    pub dir_bits: Col<u64>,
    pub dir_cum: Col<u32>,
    /// Start of each directory's child range; it ends where the next directory's starts (the
    /// last one at the end of `child_list`).
    pub d_child_start: Col<u32>,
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
    /// Slots `< main_slots` have their names in slot order in the main region `[0, main_end)`,
    /// located by `name_base` + `name_len`.
    pub main_slots: u32,
    pub main_end: u32,
    pub big_logical: HashMap<u32, u64>,
    pub big_alloc: HashMap<u32, u64>,
    pub big_nlink: HashMap<u32, u32>,
    /// File ids whose (high word, bits 32..64) has no code in `hi_table`.
    pub big_hi: HashMap<u32, (u64, u32)>,
    /// Times that `time_code` cannot store, exactly.
    pub big_modified: HashMap<u32, i64>,
    pub big_created: HashMap<u32, i64>,
    /// `hi_table[code]` = (high word, bits 32..64) of a file id; code 0 is always (0, 0).
    pub hi_table: Vec<(u64, u32)>,
    pub hi_lookup: HashMap<(u64, u32), u16>,
    /// Main-region slots whose name is 255 bytes or longer: slot -> length.
    pub long_names: HashMap<u32, u32>,
    /// Folds of `F_SPECIAL` slots named since the last reorganize (they override `sp_*`).
    pub special: HashMap<u32, Box<str>>,
    /// Main-region slots renamed since the last reorganize: slot -> (offset, length).
    pub renamed: HashMap<u32, (u32, u32)>,
    /// (offset, length) of the names of slots `>= main_slots`, by `slot - main_slots`.
    pub tail_names: Vec<(u32, u32)>,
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
        let mut s = Side { hi_table: vec![(0, 0)], ..Side::default() };
        s.hi_lookup.insert((0, 0), 0);
        s
    }

    fn approx_bytes(&self) -> usize {
        let hm = 48; // rough per-entry cost of a hashbrown entry incl. control bytes
        (self.big_logical.len()
            + self.big_alloc.len()
            + self.big_nlink.len()
            + self.big_hi.len()
            + self.big_modified.len()
            + self.big_created.len()
            + self.hi_lookup.len()
            + self.long_names.len()
            + self.renamed.len()
            + self.id_orig.len())
            * hm
            + self.special.values().map(|v| hm + v.len()).sum::<usize>()
            + self.hi_table.len() * 16
            + self.tail_names.len() * 8
            + self.extra_children.values().map(|v| hm + v.len() * 4).sum::<usize>()
            + self.dirty_groups.values().map(|v| hm + v.len() * 4).sum::<usize>()
    }
}

/// Encoded per-slot values for one entry (before it gets a name). `flags` carries the link count.
pub(crate) struct RawCols {
    pub parent: Vec<u32>,
    pub flags: Vec<u32>,
    pub logical: Vec<u32>,
    pub alloc: Vec<u16>,
    pub modified: Vec<u32>,
    pub created: Vec<u32>,
    pub fid_lo: Vec<u32>,
    pub fid_hi: Vec<u16>,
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
            side: Side::new(),
        }
    }

    pub fn push_entry(&mut self, parent: u32, e: &Entry) {
        let s = self.parent.len() as u32;
        let side = &mut self.side;
        self.parent.push(parent);
        self.flags.push((e.flags.0 & F_PUBLIC) | enc_nlink(side, s, e.nlink));
        self.logical.push(enc_logical(side, s, e.logical));
        self.alloc.push(enc_alloc(side, s, e.allocated, e.logical));
        self.modified.push(enc_time(&mut side.big_modified, s, e.modified));
        self.created.push(enc_time(&mut side.big_created, s, e.created));
        let (lo, hi) = enc_fid(side, s, e.file_id);
        self.fid_lo.push(lo);
        self.fid_hi.push(hi);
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

/// Allocated size as a u16 code: equal to the logical size, the logical size rounded up to
/// 4 KiB, or a 512-byte multiple under 32 MiB; anything else goes to `Side::big_alloc`.
pub(crate) fn enc_alloc(side: &mut Side, s: u32, a: u64, logical: u64) -> u16 {
    let code = if a == logical {
        Some(ALLOC_EQ_LOGICAL)
    } else if logical.checked_next_multiple_of(4096) == Some(a) {
        Some(ALLOC_ROUND_4K)
    } else if a.is_multiple_of(512) && a / 512 < u64::from(ALLOC_ROUND_4K) {
        Some((a / 512) as u16)
    } else {
        None
    };
    match code {
        Some(c) => {
            side.big_alloc.remove(&s);
            c
        }
        None => {
            side.big_alloc.insert(s, a);
            ALLOC_BIG
        }
    }
}

pub(crate) fn enc_time(big: &mut HashMap<u32, i64>, s: u32, t: i64) -> u32 {
    match time_code(t) {
        Some(c) => {
            big.remove(&s);
            c
        }
        None => {
            big.insert(s, t);
            TIME_BIG
        }
    }
}

#[inline]
fn dec_time(code: u32, big: &HashMap<u32, i64>, s: u32) -> i64 {
    match code {
        TIME_BIG => big.get(&s).copied().unwrap_or(0),
        c => i64::from(c) * crate::util::MICROS_PER_SEC,
    }
}

/// (low 32 bits, code of the high word and bits 32..64).
pub(crate) fn enc_fid(side: &mut Side, s: u32, fid: FileId) -> (u32, u16) {
    let key = (fid.hi, (fid.lo >> 32) as u32);
    let lo = fid.lo as u32;
    if let Some(&code) = side.hi_lookup.get(&key) {
        side.big_hi.remove(&s);
        return (lo, code);
    }
    if side.hi_table.len() < usize::from(HI_BIG) {
        let code = side.hi_table.len() as u16;
        side.hi_table.push(key);
        side.hi_lookup.insert(key, code);
        side.big_hi.remove(&s);
        (lo, code)
    } else {
        side.big_hi.insert(s, key);
        (lo, HI_BIG)
    }
}

/// Link count bits for `flags` (`F_NLINK`).
pub(crate) fn enc_nlink(side: &mut Side, s: u32, v: u32) -> u32 {
    let code = if v < NLINK_BIG {
        side.big_nlink.remove(&s);
        v
    } else {
        side.big_nlink.insert(s, v);
        NLINK_BIG
    };
    code << NLINK_SHIFT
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
            ALLOC_ROUND_4K => self.logical_of(s).checked_next_multiple_of(4096).unwrap_or(0),
            v => u64::from(v) * 512,
        }
    }
    #[inline]
    pub(crate) fn modified_of(&self, s: u32) -> i64 {
        dec_time(self.c.modified.get(s as usize), &self.s.big_modified, s)
    }
    #[inline]
    pub(crate) fn created_of(&self, s: u32) -> i64 {
        dec_time(self.c.created.get(s as usize), &self.s.big_created, s)
    }
    #[inline]
    pub(crate) fn fid_of(&self, s: u32) -> FileId {
        let lo = self.c.fid_lo.get(s as usize);
        let (hi, mid) = match self.c.fid_hi.get(s as usize) {
            HI_BIG => self.s.big_hi.get(&s).copied().unwrap_or((0, 0)),
            code => self.s.hi_table.get(usize::from(code)).copied().unwrap_or((0, 0)),
        };
        FileId { lo: u64::from(mid) << 32 | u64::from(lo), hi }
    }
    pub(crate) fn nlink_of(&self, s: u32) -> u32 {
        match (self.fl(s) & F_NLINK) >> NLINK_SHIFT {
            NLINK_BIG => self.s.big_nlink.get(&s).copied().unwrap_or(NLINK_BIG),
            v => v,
        }
    }
    #[inline]
    pub(crate) fn long_len(&self, s: usize, b: u8) -> usize {
        if b == LEN_LONG {
            self.s.long_names.get(&(s as u32)).copied().unwrap_or(u32::from(LEN_LONG)) as usize
        } else {
            usize::from(b)
        }
    }
    /// (offset, length) of main-region slot `s`'s record in the main layout.
    #[inline]
    pub(crate) fn main_span(&self, s: u32) -> (usize, usize) {
        let lens = self.c.name_len.as_slice();
        let s = s as usize;
        let g0 = s & !(NAME_GROUP - 1);
        let (mut sum, long) = group_prefix(lens, g0, s);
        if long {
            let before = &lens[g0..s];
            sum = before.iter().enumerate().map(|(i, &b)| self.long_len(g0 + i, b)).sum();
        }
        let off = self.c.name_base.get(s / NAME_GROUP) as usize + sum + (s - g0);
        (off, self.long_len(s, lens[s]))
    }
    /// (offset, length) of the slot's current name in `names`.
    #[inline]
    pub(crate) fn name_span(&self, s: u32) -> (usize, usize) {
        if s >= self.s.main_slots {
            let t = self.s.tail_names.get((s - self.s.main_slots) as usize).copied();
            let (o, l) = t.unwrap_or((0, 0));
            return (o as usize, l as usize);
        }
        if self.fl(s) & F_RELOCATED != 0
            && let Some(&(o, l)) = self.s.renamed.get(&s) {
                return (o as usize, l as usize);
            }
        self.main_span(s)
    }
    /// Length in bytes of the slot's name.
    #[inline]
    pub(crate) fn name_len_of(&self, s: u32) -> usize {
        self.name_span(s).1
    }
    /// Original name bytes (UTF-8).
    #[inline]
    pub(crate) fn name_bytes(&self, s: u32) -> &[u8] {
        let (p, l) = self.name_span(s);
        self.c.names.as_slice().get(p..p + l).unwrap_or(&[])
    }
    /// Stored fold of an `F_SPECIAL` slot.
    pub(crate) fn special_fold(&self, s: u32) -> Option<&[u8]> {
        if !self.s.special.is_empty()
            && let Some(f) = self.s.special.get(&s) {
                return Some(f.as_bytes());
            }
        let i = self.c.sp_slot.as_slice().binary_search(&s).ok()?;
        let off = self.c.sp_off.as_slice();
        let (a, b) = (*off.get(i)? as usize, *off.get(i + 1)? as usize);
        self.c.sp_fold.as_slice().get(a..b)
    }
    /// Bytes whose ASCII lowercase is the name's fold (`fold_name`): the stored fold of an
    /// `F_SPECIAL` name, otherwise the name itself. Compare with `crate::ci`.
    #[inline]
    pub(crate) fn fold_src(&self, s: u32) -> &[u8] {
        if self.fl(s) & F_SPECIAL != 0
            && let Some(f) = self.special_fold(s) {
                return f;
            }
        self.name_bytes(s)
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
            modified: self.modified_of(s),
            created: self.created_of(s),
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
            let (st, end) = self.child_range(self.rank(id.0));
            let base = self.c.child_list.as_slice().get(st..end).unwrap_or(&[]);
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
    /// Range of directory rank `r`'s base list in `child_list`.
    #[inline]
    pub(crate) fn child_range(&self, r: usize) -> (usize, usize) {
        let starts = self.c.d_child_start.as_slice();
        let st = starts.get(r).copied().unwrap_or(0) as usize;
        let end = starts.get(r + 1).map_or(self.c.child_list.len(), |&e| e as usize);
        (st, end.max(st))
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
            self.children(parent).find(|&c| crate::ci::eq(self.fold_src(c.0), fb))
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
        fn add<T: bytemuck::Pod>(u: &mut MemoryUsage, names: bool, c: &Col<T>) {
            if names {
                u.names += c.used_bytes();
            } else {
                u.columns += c.used_bytes();
            }
            u.heap += c.heap_bytes();
            u.mapped += c.mapped_bytes();
        }
        let c = &self.c;
        let mut u = MemoryUsage { slots: self.slot_count(), ..MemoryUsage::default() };
        add(&mut u, false, &c.parent);
        add(&mut u, false, &c.flags);
        add(&mut u, false, &c.name_len);
        add(&mut u, false, &c.name_base);
        add(&mut u, false, &c.logical);
        add(&mut u, false, &c.alloc);
        add(&mut u, false, &c.modified);
        add(&mut u, false, &c.created);
        add(&mut u, false, &c.fid_lo);
        add(&mut u, false, &c.fid_hi);
        add(&mut u, false, &c.child_list);
        add(&mut u, false, &c.id_sorted);
        add(&mut u, false, &c.dir_bits);
        add(&mut u, false, &c.dir_cum);
        add(&mut u, false, &c.d_child_start);
        add(&mut u, false, &c.d_count);
        add(&mut u, false, &c.d_logical);
        add(&mut u, false, &c.d_alloc);
        add(&mut u, false, &c.d_files);
        add(&mut u, false, &c.d_dirs);
        add(&mut u, true, &c.names);
        add(&mut u, true, &c.sp_slot);
        add(&mut u, true, &c.sp_off);
        add(&mut u, true, &c.sp_fold);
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

    #[test]
    fn group_prefix_matches_byte_loop() {
        let mut r = proptests::Rng::new(9);
        for _ in 0..20_000 {
            let len = 1 + r.below(70) as usize;
            let lens: Vec<u8> = (0..len)
                .map(|_| match r.below(10) {
                    0 => 255,
                    1 => 254,
                    2 => 0,
                    _ => r.below(256) as u8,
                })
                .collect();
            let s = r.below(len as u64) as usize;
            let g0 = s & !(NAME_GROUP - 1);
            let want = (
                lens[g0..s].iter().map(|&b| usize::from(b)).sum::<usize>(),
                lens[g0..s].contains(&LEN_LONG),
            );
            assert_eq!(group_prefix(&lens, g0, s), want, "{lens:?} {g0} {s}");
        }
    }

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
