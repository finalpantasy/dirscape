//! Windows file attributes and reparse tags -> `EntryFlags`. Shared by the MFT parser, the USN
//! feed and the directory walk so every scanner classifies entries the same way.

use crate::ntfs::{IO_REPARSE_TAG_LX_SYMLINK, IO_REPARSE_TAG_MOUNT_POINT, IO_REPARSE_TAG_SYMLINK};
use dirscape_core::EntryFlags;

pub const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
pub const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
pub const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;
pub const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
pub const FILE_ATTRIBUTE_SPARSE_FILE: u32 = 0x200;
pub const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
pub const FILE_ATTRIBUTE_COMPRESSED: u32 = 0x800;
pub const FILE_ATTRIBUTE_OFFLINE: u32 = 0x1000;
pub const FILE_ATTRIBUTE_ENCRYPTED: u32 = 0x4000;
pub const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x40000;
pub const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x400000;

/// Attributes that mark an online-only cloud placeholder (design call 5).
pub const CLOUD_MASK: u32 =
    FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_OPEN | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;

/// Name-surrogate reparse points (symlinks, junctions, volume mount points) point somewhere
/// else: scanners never descend into them. Other tags (cloud files, dedup, WOF) do not.
#[inline]
pub fn is_name_surrogate(tag: u32) -> bool {
    tag & 0x2000_0000 != 0
}

/// Classification of one object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Class {
    pub flags: EntryFlags,
    /// Never descend (symlink, junction, mount point).
    pub leaf: bool,
}

/// Map attributes (+ reparse tag when `FILE_ATTRIBUTE_REPARSE_POINT` is set; pass 0 when
/// unknown) to entry flags. `is_dir` comes from the caller because the MFT keeps the directory
/// bit in the record header rather than in `$STANDARD_INFORMATION`.
pub fn classify(attributes: u32, reparse_tag: u32, is_dir: bool) -> Class {
    let mut f = EntryFlags::EMPTY;
    if is_dir {
        f.insert(EntryFlags::DIR);
    }
    let map = [
        (FILE_ATTRIBUTE_READONLY, EntryFlags::READONLY),
        (FILE_ATTRIBUTE_HIDDEN, EntryFlags::HIDDEN),
        (FILE_ATTRIBUTE_SYSTEM, EntryFlags::SYSTEM),
        (FILE_ATTRIBUTE_SPARSE_FILE, EntryFlags::SPARSE),
        (FILE_ATTRIBUTE_COMPRESSED, EntryFlags::COMPRESSED),
        (FILE_ATTRIBUTE_ENCRYPTED, EntryFlags::ENCRYPTED),
    ];
    for (bit, flag) in map {
        if attributes & bit != 0 {
            f.insert(flag);
        }
    }
    if attributes & CLOUD_MASK != 0 {
        f.insert(EntryFlags::CLOUD_ONLY);
    }
    let mut leaf = false;
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        if reparse_tag == IO_REPARSE_TAG_SYMLINK || reparse_tag == IO_REPARSE_TAG_LX_SYMLINK {
            f.insert(EntryFlags::SYMLINK);
            leaf = true;
        } else if is_name_surrogate(reparse_tag) || reparse_tag == IO_REPARSE_TAG_MOUNT_POINT {
            f.insert(EntryFlags::REPARSE_POINT);
            leaf = true;
        } else if reparse_tag == 0 && is_dir {
            // Tag unknown: be safe and do not follow a directory reparse point.
            f.insert(EntryFlags::REPARSE_POINT);
            leaf = true;
        }
    }
    Class { flags: f, leaf }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies() {
        let c = classify(FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_READONLY, 0, false);
        assert!(c.flags.contains(EntryFlags::HIDDEN | EntryFlags::READONLY));
        assert!(!c.leaf);

        let c = classify(FILE_ATTRIBUTE_REPARSE_POINT, IO_REPARSE_TAG_SYMLINK, true);
        assert!(c.flags.contains(EntryFlags::SYMLINK | EntryFlags::DIR));
        assert!(c.leaf);

        let c = classify(FILE_ATTRIBUTE_REPARSE_POINT, IO_REPARSE_TAG_MOUNT_POINT, true);
        assert!(c.flags.contains(EntryFlags::REPARSE_POINT));
        assert!(c.leaf);

        // OneDrive folder: cloud reparse tag, not a name surrogate: descend.
        let c = classify(
            FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_RECALL_ON_OPEN,
            0x9000_601A,
            true,
        );
        assert!(!c.leaf);
        assert!(!c.flags.contains(EntryFlags::REPARSE_POINT));
        assert!(c.flags.contains(EntryFlags::CLOUD_ONLY));

        let c = classify(FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, 0, false);
        assert!(c.flags.contains(EntryFlags::CLOUD_ONLY));
    }
}
