//! `BulkScanner`: parallel `getattrlistbulk` walk (one directory per rayon task, work stealing
//! across directories through the shared `parwalk` engine).

use crate::parwalk::{self, ChildRec, DirOut, DirSource, DirTask, SubDir};
use crate::sys::{read_bulk, stat_follow, statfs_info};
use dirscape_core::{
    EntryFlags, Error, IndexBuilder, Result, ScanContext, ScanReport, Scanner, ScannerKind,
};
use std::path::Path;
use std::time::Instant;

/// Task flag: this directory is the root of a mount we crossed into.
const CROSSED_MOUNT: u32 = 1;

/// Filesystems never entered even with `cross_filesystems` (no real files, or entering them
/// mounts things).
const PSEUDO_FS: &[&str] = &["devfs", "autofs", "fdesc", "nullfs", "lifs"];

/// `getattrlistbulk` scanner. Needs no privileges (paths protected by TCC / Full Disk Access
/// come back unreadable and are counted as skipped). Hard links share `FileId(fileid, dev)`;
/// dataless (iCloud / File Provider) files are `CLOUD_ONLY` with allocated 0; mount points and
/// automount triggers are leaves unless `cross_filesystems` (triggers always are).
#[derive(Clone, Debug, Default)]
pub struct BulkScanner;

impl BulkScanner {
    pub fn new() -> Self {
        BulkScanner
    }
}

struct BulkSource {
    cross: bool,
}

impl DirSource for BulkSource {
    fn read(&self, task: &DirTask, out: &mut DirOut) {
        if task.flags & CROSSED_MOUNT != 0
            && let Some((ty, _, _, _)) = statfs_info(&task.path)
            && PSEUDO_FS.contains(&ty.as_str())
        {
            return;
        }
        let path = &task.path;
        let mut children = Vec::new();
        let mut notes: Vec<(std::path::PathBuf, String)> = Vec::new();
        let r = read_bulk(path, &mut |r| match r {
            Ok(c) => {
                let mut entry = c.entry;
                if entry.flags.contains(EntryFlags::UNREADABLE) {
                    notes.push((path.join(&c.name), "attributes unavailable".to_string()));
                }
                let mut descend = None;
                if c.is_dir {
                    let is_mount = c.mount_point || (c.dev != 0 && c.dev != task.dev);
                    if c.trigger || (is_mount && !self.cross) {
                        entry.flags.insert(EntryFlags::MOUNT_POINT);
                    } else {
                        descend = Some(SubDir {
                            path: path.join(&c.name),
                            dev: if c.dev != 0 { c.dev } else { task.dev },
                            flags: if is_mount { CROSSED_MOUNT } else { 0 },
                        });
                    }
                }
                children.push(ChildRec { name: c.name, entry, descend });
            }
            Err(msg) => notes.push((path.clone(), msg)),
        });
        if let Err(e) = r {
            out.note(path, e);
        }
        for (p, m) in notes {
            out.note(&p, m);
        }
        out.children = children;
    }
}

impl Scanner for BulkScanner {
    fn kind(&self) -> ScannerKind {
        ScannerKind::MacBulk
    }

    fn scan(
        &self,
        root: &Path,
        builder: &mut IndexBuilder,
        ctx: &ScanContext,
    ) -> Result<ScanReport> {
        let started = Instant::now();
        ctx.cancel.check()?;
        let info = stat_follow(root)?;
        if !info.is_dir {
            return Err(Error::other(format!("not a directory: {}", root.display())));
        }
        let mut root_entry = info.entry;
        root_entry.flags.insert(EntryFlags::DIR);
        builder.set_root_entry(root_entry);
        let source = BulkSource { cross: ctx.options.cross_filesystems };
        parwalk::run(source, root, info.dev, 0, builder, ctx, ScannerKind::MacBulk, started)
    }
}
