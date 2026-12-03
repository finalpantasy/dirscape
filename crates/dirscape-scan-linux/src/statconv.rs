//! Pure conversion from `statx` fields to an index `Entry`. Shared by the scanner and both
//! change feeds so a file looks identical whichever path produced it.

use crate::fsinfo::makedev;
use dirscape_core::util::unix_to_micros;
use dirscape_core::{Entry, EntryFlags, FileId};

pub(crate) const S_IFMT: u32 = 0o170_000;
pub(crate) const S_IFDIR: u32 = 0o040_000;
pub(crate) const S_IFLNK: u32 = 0o120_000;

// statx mask / attribute bits (linux/stat.h).
pub(crate) const STATX_BTIME: u32 = 0x800;
pub(crate) const STATX_ATTR_COMPRESSED: u64 = 0x4;
pub(crate) const STATX_ATTR_IMMUTABLE: u64 = 0x10;
pub(crate) const STATX_ATTR_ENCRYPTED: u64 = 0x800;
pub(crate) const STATX_ATTR_AUTOMOUNT: u64 = 0x1000;
pub(crate) const STATX_ATTR_MOUNT_ROOT: u64 = 0x2000;

/// The statx fields Dirscape uses, copied out of the kernel struct.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct StatFields {
    pub mask: u32,
    pub mode: u32,
    pub nlink: u32,
    pub ino: u64,
    pub dev_major: u32,
    pub dev_minor: u32,
    pub size: u64,
    pub blocks: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub btime_sec: i64,
    pub btime_nsec: u32,
    pub attributes: u64,
    pub attributes_mask: u64,
}

/// What the scanner needs besides the entry: type and mount facts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StatInfo {
    pub entry: Entry,
    /// A real directory (not a symlink to one).
    pub is_dir: bool,
    pub dev: u64,
    /// `Some(true)` when statx says this is the root of a mount, `None` when the kernel does
    /// not report `STATX_ATTR_MOUNT_ROOT` (callers then compare `dev`).
    pub mount_root: Option<bool>,
    /// An automount trigger (autofs): never descended into.
    pub automount: bool,
}

impl StatFields {
    pub(crate) fn file_type(&self) -> u32 {
        self.mode & S_IFMT
    }

    /// Convert to an `Entry` (`parent` left as NONE). Name-derived flags are added by callers.
    pub(crate) fn to_info(self) -> StatInfo {
        let ft = self.file_type();
        let is_dir = ft == S_IFDIR;
        let dev = makedev(self.dev_major, self.dev_minor);
        let allocated = self.blocks.saturating_mul(512);
        let mut e = if is_dir { Entry::dir() } else { Entry::file(self.size, allocated) };
        e.allocated = allocated;
        e.modified = unix_to_micros(self.mtime_sec, self.mtime_nsec);
        if self.mask & STATX_BTIME != 0 {
            e.created = unix_to_micros(self.btime_sec, self.btime_nsec);
        }
        e.file_id = FileId::new(self.ino, dev);
        e.nlink = self.nlink;
        if ft == S_IFLNK {
            e.flags.insert(EntryFlags::SYMLINK);
        }
        if !is_dir && self.nlink > 1 {
            e.flags.insert(EntryFlags::HARDLINKED);
        }
        let attrs = self.attributes & self.attributes_mask;
        if attrs & STATX_ATTR_COMPRESSED != 0 {
            e.flags.insert(EntryFlags::COMPRESSED);
        }
        if attrs & STATX_ATTR_ENCRYPTED != 0 {
            e.flags.insert(EntryFlags::ENCRYPTED);
        }
        if attrs & STATX_ATTR_IMMUTABLE != 0 {
            e.flags.insert(EntryFlags::READONLY);
        }
        // Sparse: fewer bytes allocated than the logical size, by more than one block's slack.
        if !is_dir && ft != S_IFLNK && self.size > 0 && allocated + 4096 < self.size {
            e.flags.insert(EntryFlags::SPARSE);
        }
        let mount_root = (self.attributes_mask & STATX_ATTR_MOUNT_ROOT != 0)
            .then_some(self.attributes & STATX_ATTR_MOUNT_ROOT != 0);
        let automount = attrs & STATX_ATTR_AUTOMOUNT != 0;
        StatInfo { entry: e, is_dir, dev, mount_root, automount }
    }
}

/// Entry for a name that exists but could not be stat'ed.
pub(crate) fn unreadable_entry() -> Entry {
    let mut e = Entry::file(0, 0);
    e.flags.insert(EntryFlags::UNREADABLE);
    e
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(size: u64, blocks: u64) -> StatFields {
        StatFields {
            mask: 0xFFF,
            mode: 0o100_644,
            nlink: 1,
            ino: 42,
            dev_major: 8,
            dev_minor: 1,
            size,
            blocks,
            mtime_sec: 1_600_000_000,
            mtime_nsec: 500,
            btime_sec: 1_500_000_000,
            btime_nsec: 0,
            attributes: 0,
            attributes_mask: STATX_ATTR_MOUNT_ROOT,
        }
    }

    #[test]
    fn regular_file() {
        let i = file(1000, 8).to_info();
        assert!(!i.is_dir);
        assert_eq!(i.entry.logical, 1000);
        assert_eq!(i.entry.allocated, 4096);
        assert_eq!(i.entry.file_id, FileId::new(42, 0x801));
        assert_eq!(i.entry.modified, 1_600_000_000_000_000);
        assert_eq!(i.entry.created, 1_500_000_000_000_000);
        assert_eq!(i.mount_root, Some(false));
        assert_eq!(i.entry.flags, EntryFlags::EMPTY);
    }

    #[test]
    fn dir_symlink_hardlink_sparse() {
        let mut d = file(4096, 8);
        d.mode = 0o040_755;
        d.attributes = STATX_ATTR_MOUNT_ROOT;
        let i = d.to_info();
        assert!(i.is_dir && i.entry.is_dir());
        assert_eq!(i.entry.logical, 0);
        assert_eq!(i.entry.allocated, 4096);
        assert_eq!(i.mount_root, Some(true));

        let mut l = file(7, 0);
        l.mode = 0o120_777;
        let i = l.to_info();
        assert!(!i.is_dir && i.entry.flags.contains(EntryFlags::SYMLINK));

        let mut h = file(10, 8);
        h.nlink = 3;
        assert!(h.to_info().entry.flags.contains(EntryFlags::HARDLINKED));

        let s = file(1 << 30, 8);
        assert!(s.to_info().entry.flags.contains(EntryFlags::SPARSE));

        let mut nb = file(1, 8);
        nb.mask = 0x7FF; // no BTIME
        nb.attributes_mask = 0;
        let i = nb.to_info();
        assert_eq!(i.entry.created, 0);
        assert_eq!(i.mount_root, None);
    }
}
