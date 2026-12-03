//! Identifier and flag types shared by every crate.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::ops::{BitAnd, BitOr, BitOrAssign, Not};

/// Identifies one indexed filesystem (or scan root). Assigned by the service; stable for the
/// lifetime of the index file. Never reused for a different volume while its index file exists.
#[derive(
    Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Debug, Default, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct VolumeId(pub u32);

impl fmt::Display for VolumeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "vol{}", self.0)
    }
}

/// Slot number of an entry inside ONE index. Only meaningful together with the `Index` (and
/// compaction generation) it came from. Never put an `EntryId` on the wire or in a snapshot:
/// use paths there.
#[derive(
    Copy,
    Clone,
    Eq,
    PartialEq,
    Ord,
    PartialOrd,
    Hash,
    Debug,
    Serialize,
    Deserialize,
    bytemuck::Pod,
    bytemuck::Zeroable,
)]
#[serde(transparent)]
#[repr(transparent)]
pub struct EntryId(pub u32);

impl EntryId {
    /// "No entry" (the parent of the root, a failed lookup in raw arrays).
    pub const NONE: EntryId = EntryId(u32::MAX);
    /// The root directory entry of every index.
    pub const ROOT: EntryId = EntryId(0);

    #[inline]
    pub fn is_none(self) -> bool {
        self.0 == u32::MAX
    }
    #[inline]
    pub fn idx(self) -> usize {
        self.0 as usize
    }
}

/// Platform file identity, used for hard-link detection and for resolving change-feed events.
///
/// * NTFS: `lo` = MFT file reference (48-bit record number | 16-bit sequence << 48), `hi` = 0.
///   ReFS (128-bit ids): `lo`/`hi` = low/high 64 bits.
/// * macOS / Linux: `lo` = inode number, `hi` = `st_dev`.
/// * Walk scanners that cannot get ids cheaply: `FileId::NONE` (hard links then cannot be
///   deduplicated; that is accepted and documented).
///
/// Two entries in the same index with an equal non-NONE `FileId` are the SAME file (hard links).
#[derive(
    Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Debug, Default, Serialize, Deserialize,
)]
pub struct FileId {
    pub lo: u64,
    pub hi: u64,
}

impl FileId {
    pub const NONE: FileId = FileId { lo: 0, hi: 0 };
    #[inline]
    pub fn is_none(self) -> bool {
        self.lo == 0 && self.hi == 0
    }
    pub const fn new(lo: u64, hi: u64) -> Self {
        FileId { lo, hi }
    }
}

/// Entry attribute bits. Plain `u32` newtype so it serializes as a number everywhere.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EntryFlags(pub u32);

impl EntryFlags {
    pub const EMPTY: EntryFlags = EntryFlags(0);
    /// A directory (including directory junctions / symlinks-to-dirs, which also carry
    /// `REPARSE_POINT` or `SYMLINK` and are leaves: scanners never descend into them).
    pub const DIR: EntryFlags = EntryFlags(1 << 0);
    /// Symbolic link (never followed).
    pub const SYMLINK: EntryFlags = EntryFlags(1 << 1);
    pub const HIDDEN: EntryFlags = EntryFlags(1 << 2);
    pub const SYSTEM: EntryFlags = EntryFlags(1 << 3);
    pub const READONLY: EntryFlags = EntryFlags(1 << 4);
    /// Online-only cloud placeholder (Windows RECALL_ON_*/OFFLINE, macOS dataless). The scanner
    /// MUST set `allocated = 0` for these; `logical` keeps the real size.
    pub const CLOUD_ONLY: EntryFlags = EntryFlags(1 << 5);
    /// NTFS junction / mount point / other non-symlink reparse point (leaf, not followed).
    pub const REPARSE_POINT: EntryFlags = EntryFlags(1 << 6);
    pub const COMPRESSED: EntryFlags = EntryFlags(1 << 7);
    pub const SPARSE: EntryFlags = EntryFlags(1 << 8);
    pub const ENCRYPTED: EntryFlags = EntryFlags(1 << 9);
    /// `nlink > 1` was observed (the file may have more names than are in this index).
    pub const HARDLINKED: EntryFlags = EntryFlags(1 << 10);
    /// The scanner could not stat/read this entry; sizes are 0 and unknown.
    pub const UNREADABLE: EntryFlags = EntryFlags(1 << 11);
    /// The on-disk name was not valid Unicode and was converted lossily; actions on this entry
    /// must not trust `path()` (use the raw path from the OS, or refuse).
    pub const LOSSY_NAME: EntryFlags = EntryFlags(1 << 12);
    /// Another volume is mounted here (scan did not descend; separate index).
    pub const MOUNT_POINT: EntryFlags = EntryFlags(1 << 13);
    /// INTERNAL: tombstone for a deleted slot. Never set by scanners or feeds.
    pub const DELETED: EntryFlags = EntryFlags(1 << 31);

    #[inline]
    pub const fn bits(self) -> u32 {
        self.0
    }
    #[inline]
    pub const fn contains(self, other: EntryFlags) -> bool {
        self.0 & other.0 == other.0
    }
    #[inline]
    pub const fn intersects(self, other: EntryFlags) -> bool {
        self.0 & other.0 != 0
    }
    #[inline]
    pub fn insert(&mut self, other: EntryFlags) {
        self.0 |= other.0;
    }
    #[inline]
    pub fn remove(&mut self, other: EntryFlags) {
        self.0 &= !other.0;
    }
    #[inline]
    pub const fn is_dir(self) -> bool {
        self.contains(EntryFlags::DIR)
    }
}

impl BitOr for EntryFlags {
    type Output = EntryFlags;
    fn bitor(self, rhs: Self) -> Self {
        EntryFlags(self.0 | rhs.0)
    }
}
impl BitOrAssign for EntryFlags {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}
impl BitAnd for EntryFlags {
    type Output = EntryFlags;
    fn bitand(self, rhs: Self) -> Self {
        EntryFlags(self.0 & rhs.0)
    }
}
impl Not for EntryFlags {
    type Output = EntryFlags;
    fn not(self) -> Self {
        EntryFlags(!self.0)
    }
}
impl fmt::Debug for EntryFlags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "EntryFlags({:#x})", self.0)
    }
}
