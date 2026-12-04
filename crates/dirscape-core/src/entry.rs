//! The per-entry record and per-volume description.

use crate::ids::{EntryFlags, EntryId, FileId, VolumeId};
use crate::util::Micros;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Numeric part of one directory entry (one NAME of one file). The name itself lives in the
/// index (`Index::name`). `Copy` and small on purpose: the real index stores these as columns.
///
/// Hard links: each name is its own `Entry`; entries with the same non-NONE `file_id` are the
/// same file and its bytes are counted ONCE in totals (the entry with the lowest `EntryId`
/// among the live links is the "counted" one; see `Index::is_counted`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Parent directory. `EntryId::NONE` only for the root.
    pub parent: EntryId,
    pub flags: EntryFlags,
    /// Logical (apparent) size in bytes. 0 for directories unless the platform reports one.
    pub logical: u64,
    /// Allocated (on-disk) size in bytes. 0 for CLOUD_ONLY placeholders and MFT-resident data.
    pub allocated: u64,
    /// Last modification time. 0 = unknown.
    pub modified: Micros,
    /// Creation (birth) time. 0 = unknown.
    pub created: Micros,
    /// Platform file identity (see `FileId`).
    pub file_id: FileId,
    /// Link count as reported by the OS (0 = unknown, 1 = single name).
    pub nlink: u32,
}

impl Entry {
    pub const fn dir() -> Entry {
        Entry {
            parent: EntryId::NONE,
            flags: EntryFlags::DIR,
            logical: 0,
            allocated: 0,
            modified: 0,
            created: 0,
            file_id: FileId::NONE,
            nlink: 1,
        }
    }

    pub const fn file(logical: u64, allocated: u64) -> Entry {
        Entry {
            parent: EntryId::NONE,
            flags: EntryFlags::EMPTY,
            logical,
            allocated,
            modified: 0,
            created: 0,
            file_id: FileId::NONE,
            nlink: 1,
        }
    }

    pub const fn with_times(mut self, modified: Micros, created: Micros) -> Entry {
        self.modified = modified;
        self.created = created;
        self
    }
    pub const fn with_file_id(mut self, id: FileId) -> Entry {
        self.file_id = id;
        self
    }
    pub const fn with_nlink(mut self, nlink: u32) -> Entry {
        self.nlink = nlink;
        self
    }
    pub const fn with_flags(mut self, flags: EntryFlags) -> Entry {
        self.flags = EntryFlags(self.flags.0 | flags.0);
        self
    }

    #[inline]
    pub const fn is_dir(&self) -> bool {
        self.flags.is_dir()
    }
}

/// Which filesystem a volume is. Drives scanner choice and safety rules.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FsKind {
    Ntfs,
    Refs,
    Exfat,
    Fat32,
    Apfs,
    HfsPlus,
    Ext4,
    Btrfs,
    Xfs,
    Zfs,
    /// SMB/NFS/etc. Never trusted for journals.
    Network,
    Other(String),
}

/// Static description of what an index covers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeInfo {
    pub id: VolumeId,
    /// Filesystem-safe unique key used in file names (`<key>.dsidx`): `C`, `vol-1A2B3C4D`,
    /// `root`, `uuid-...`. Lowercase ASCII alphanumerics and `-` only.
    pub key: String,
    /// Absolute path of the indexed root, e.g. `C:\`, `A:\dev`, `/`, `/Volumes/Data`.
    /// `EntryId::ROOT` is this directory; `Index::path()` joins names onto it.
    pub root_path: PathBuf,
    pub label: String,
    pub fs: FsKind,
    /// Whether names compare case-sensitively (ext4, btrfs: yes; NTFS, default APFS: no).
    pub case_sensitive: bool,
    /// Filesystem capacity and free bytes at scan time (0 if unknown).
    pub total_bytes: u64,
    pub free_bytes: u64,
}

impl VolumeInfo {
    /// Minimal info for tests and in-process use.
    pub fn simple(id: VolumeId, key: &str, root_path: impl Into<PathBuf>) -> Self {
        VolumeInfo {
            id,
            key: key.to_string(),
            root_path: root_path.into(),
            label: String::new(),
            fs: FsKind::Other(String::new()),
            case_sensitive: !cfg!(any(windows, target_os = "macos")),
            total_bytes: 0,
            free_bytes: 0,
        }
    }
}

/// Mutable metadata persisted next to the entries.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexMeta {
    /// When the last full scan finished (Micros). 0 = never.
    pub scanned_at: Micros,
    /// Which scanner produced the last full scan.
    pub scanner: Option<crate::scan::ScannerKind>,
    /// Position of the change feed after the last applied change. Empty = none.
    pub cursor: crate::change::ChangeCursor,
    /// Number of entries that could not be attached to a parent during the last build.
    pub orphans: u32,
    /// Bumped by every `compact()`; lets holders of `EntryId`s detect invalidation.
    pub generation: u32,
    /// When the last full scan started (Micros). 0 = unknown. The index keeps whole-second
    /// times, so a change in the same second as a stored time cannot be seen by comparing
    /// times; a feed that reconciles by time re-checks entries stored at or after this second.
    pub scan_started: Micros,
}
