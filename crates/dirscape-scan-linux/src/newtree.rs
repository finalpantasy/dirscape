//! Listing directories that appeared after the scan (mkdir, moved in from outside the root),
//! shared by both Linux feeds.

use crate::fsinfo::{join_raw, name_info};
use crate::scanner::list_dir;
use dirscape_core::{Entry, EntryFlags, FsChange, Index, Locator, Micros, RescanReason, stored_time};
use std::path::{Path, PathBuf};

/// Most entries one new-directory walk emits before it gives up and asks for a scoped rescan.
pub(crate) const NEW_TREE_BUDGET: usize = 200_000;

/// Emit `Created` for everything below `top` (not `top` itself). `on_dir` runs for each
/// directory BEFORE it is listed (inotify adds its watch there, so nothing created after the
/// listing can be missed). Directories on another device are emitted as `MOUNT_POINT` leaves.
pub(crate) fn walk_new_tree(
    top: &Path,
    root_dev: u64,
    budget: &mut usize,
    out: &mut Vec<FsChange>,
    on_dir: &mut dyn FnMut(&Path, &Entry),
) {
    let mut stack: Vec<PathBuf> = vec![top.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(children) = list_dir(&dir) else { continue };
        for (raw, mut entry, is_dir, dev) in children {
            let (name, _) = name_info(&raw);
            let mut descend = false;
            if is_dir && !entry.flags.contains(EntryFlags::SYMLINK) {
                if dev != root_dev {
                    entry.flags.insert(EntryFlags::MOUNT_POINT);
                } else {
                    descend = true;
                }
            }
            let path = join_raw(&dir, &raw);
            out.push(FsChange::Created { parent: Locator::Path(dir.clone()), name, entry });
            if *budget == 0 {
                out.push(FsChange::RescanNeeded {
                    scope: Some(Locator::Path(top.to_path_buf())),
                    reason: RescanReason::Unresolvable,
                });
                return;
            }
            *budget -= 1;
            if descend {
                on_dir(&path, &entry);
                stack.push(path);
            }
        }
    }
}

/// First stored time that may hide a change made later in the same second: the start of the
/// second the last full scan started in (0 when unknown, so every time counts).
pub(crate) fn racy_from(index: &Index) -> Micros {
    let s = index.meta().scan_started;
    s - s.rem_euclid(1_000_000)
}

/// Entry and directory status are equal for index purposes (no need to re-emit). Times compare
/// at the precision the index keeps (`stored_time`), since one side usually comes from it, and
/// a time at or after `racy` never counts as equal (it may hide a same-second change).
pub(crate) fn same_entry(a: &Entry, b: &Entry, racy: Micros) -> bool {
    let t = stored_time(a.modified);
    let mask = !EntryFlags::DELETED;
    a.logical == b.logical
        && a.allocated == b.allocated
        && t == stored_time(b.modified)
        && t < racy
        && a.file_id == b.file_id
        && a.nlink == b.nlink
        && (a.flags & mask) == (b.flags & mask)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_stat_matches_the_same_entry_read_back_from_the_index() {
        // statx gives microseconds; the index keeps whole seconds.
        let mut fresh = Entry::dir();
        fresh.modified = 1_764_000_000_123_456;
        let mut stored = fresh;
        stored.modified = stored_time(fresh.modified);
        assert_ne!(stored.modified, fresh.modified);
        let racy = stored.modified + 1_000_000;
        assert!(same_entry(&stored, &fresh, racy));
        // Stored at or after the scan-start second: may hide a change, never equal.
        assert!(!same_entry(&stored, &fresh, stored.modified));
        stored.modified -= 1_000_000;
        assert!(!same_entry(&stored, &fresh, racy));
    }
}
