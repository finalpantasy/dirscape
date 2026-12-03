//! Listing directories that appeared after the scan (mkdir, moved in from outside the root),
//! shared by both Linux feeds.

use crate::fsinfo::{join_raw, name_info};
use crate::scanner::list_dir;
use dirscape_core::{Entry, EntryFlags, FsChange, Locator, RescanReason};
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

/// Entry and directory status are equal for index purposes (no need to re-emit).
pub(crate) fn same_entry(a: &Entry, b: &Entry) -> bool {
    let mask = !EntryFlags::DELETED;
    a.logical == b.logical
        && a.allocated == b.allocated
        && a.modified == b.modified
        && a.file_id == b.file_id
        && a.nlink == b.nlink
        && (a.flags & mask) == (b.flags & mask)
}
